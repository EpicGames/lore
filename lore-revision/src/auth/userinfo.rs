// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::FuturesOrdered;
use lore_credential::get_domain_or_empty;
use lore_credential::insecure_decode_token;
use lore_credential::is_expired;
use lore_credential::is_token_expired;
use lore_credential::token_store::vulnerable_all_tokens;
use lore_credential::verify_jwt_usage_for_remote;
use lore_error_set::prelude::*;
use lore_transport::Connection;
use lore_transport::ResolvedUser;
use lore_transport::UserService;
use serde::Serialize;

use crate::errors::*;
use crate::event::LoreEvent;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_warn;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::util::serde::u8_as_bool;

#[error_set]
pub enum UserInfoError {
    Cancelled,
    Disconnected,
    NotAuthenticated,
    NotAuthorized,
    NoRemote,
    Maintenance,
    NotFound,
    AddressNotFound,
    NotSupported,
    Oversized,
    SlowDown,
}

/// Event data resolving a user identity to a display name.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreAuthUserInfoEventData {
    /// User identity
    pub id: LoreString,
    /// Display name for the user
    pub name: LoreString,
}

/// Event data describing a stored authentication identity.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreAuthIdentityEventData {
    /// Auth service URL
    pub auth_url: LoreString,
    /// Resource ID (empty for authentication tokens)
    pub resource: LoreString,
    /// User identity
    pub user_id: LoreString,
    /// Comma-separated list of authorized root domains
    pub authorized_domains: LoreString,
    /// Expiry time in milliseconds since UNIX epoch, or 0 if unavailable
    pub expires: u64,
    /// Cached token (only populated when requested)
    pub token: LoreString,
    /// The token's claims as a JSON object (only populated when requested)
    pub claims: LoreString,
}

struct UserServiceAccess {
    service: Arc<dyn UserService>,
    user_url: String,
    token: String,
}

/// Exchanges the caller's authentication token for a repository-scoped one
/// and looks up the user directory the connection's server advertises.
async fn open_user_service(
    remote: &Connection,
    repository: RepositoryId,
    identity: &str,
) -> Result<UserServiceAccess, UserInfoError> {
    let auth_endpoint = remote.auth_endpoint();
    let directory = remote.user_directory();
    let user_url = directory.url().to_string();
    let execution = execution_context();
    let globals = execution.globals();

    if user_url.is_empty() {
        lore_debug!("No user service advertised, resolving from the supplied token only");
        // Either supplied credential describes the bearer, and the token-only
        // service decodes it locally without sending it anywhere. The identity
        // token comes first, as it does in the token store.
        let supplied = if globals.identity_token().is_empty() {
            globals.access_token()
        } else {
            globals.identity_token()
        };
        return Ok(UserServiceAccess {
            service: directory.service(),
            user_url,
            token: supplied.to_string(),
        });
    }

    lore_debug!(
        "Get authorization token for identity {identity} using auth url {auth_endpoint} for service {user_url}"
    );
    let user_domain = get_domain_or_empty(&user_url);
    let token = lore_transport::auth::exchange::exchange(
        auth_endpoint,
        identity,
        repository,
        user_domain.clone(),
        globals.identity_token(),
        globals.access_token(),
    )
    .await
    .forward::<UserInfoError>("Failed authorization token exchange")?;

    let claims = insecure_decode_token(&token)
        .map_err(|err| {
            UserInfoError::internal_with_context(err, "decoding the user service token")
        })?
        .claims;
    verify_jwt_usage_for_remote(&claims, &user_domain)
        .forward::<UserInfoError>("The token is not suitable for the user service")?;

    Ok(UserServiceAccess {
        service: directory.service(),
        user_url,
        token,
    })
}

/// Resolves user IDs to display names.
///
/// Requires a repository context. If the current user's id is in the input
/// list and a local JWT token is cached for that identity, emits that single
/// event from the decoded local token (no network call). All other ids — and
/// the current user id if no local token is present — are resolved via the
/// `UserService` the connection advertises. Against a server with no auth
/// service and no directory, that is the token-only service, which answers
/// every id with itself (see [`open_user_service`]).
///
/// The service is asked in requests of at most [`MAX_USER_INFO_BATCH_SIZE`]
/// distinct ids, as [`resolve_user_info_batched`] describes: the call succeeds
/// when at least one request succeeds, and an id whose request failed gets no
/// event.
///
/// Emits an [`LoreEvent::AuthUserInfo`] event per resolved user. The event's
/// `id` field always echoes the requested id; the `name` field comes from
/// the decoded token's `name` (falling back to `preferred_username`, then
/// `id`) for the local fast path, or from the service for the remote path.
/// Because the local path reads a cached token captured at login, a name
/// change made server-side since then is not reflected until the token is
/// refreshed.
///
/// An offline or local-only call emits an event for the current user alone, and
/// only from an identity token supplied to the call: both the auth service and
/// the auth URL the token store is keyed by come from the connection. Every
/// other id is left for the caller to display raw.
pub(crate) async fn resolve_user_info(
    repository: Arc<RepositoryContext>,
    ids: LoreArray<LoreString>,
) -> Result<(), UserInfoError> {
    let execution = execution_context();
    let globals = execution.globals();
    let current_user_id = execution.user_id().await;

    let local_only = globals.offline_or_local();
    let remote = if local_only {
        lore_debug!("Resolving user info from local tokens only");
        None
    } else {
        Some(
            repository
                .remote()
                .await
                .forward::<UserInfoError>("Not connected")?,
        )
    };
    let auth_url = remote
        .as_ref()
        .map_or_default(|remote| remote.auth_url().to_string());

    let user_ids_vec: Vec<String> = ids
        .as_slice()
        .iter()
        .map(LoreString::as_str)
        .map(ToString::to_string)
        .collect();

    // Fast path: if the current user id is in the list and a local JWT token
    // is cached for that identity, decode the name locally instead of calling
    // the auth service.
    //
    // All occurrences of the current user id are stripped from the list so
    // the remote call never emits a duplicate event for the id already
    // resolved locally.
    let (has_current_user, mut remaining_ids) =
        strip_current_user(user_ids_vec, current_user_id.as_str());
    if has_current_user {
        if let Some(user_info) = caller_info(&auth_url, current_user_id.as_str()).await {
            lore_debug!("User info fast path: current user resolved from local token");
            LoreEvent::AuthUserInfo(LoreAuthUserInfoEventData {
                // Echo the input id rather than the token's `sub` claim —
                // downstream consumers (e.g. the CLI formatter) index by
                // the id they asked for, and OIDC providers can return
                // sub claims in a slightly different form than what the
                // caller supplied.
                id: current_user_id.clone().into(),
                name: display_name(&user_info).into(),
            })
            .send();
        } else {
            // No local token for the current user — let it ride with the rest
            // so the auth service can resolve it.
            remaining_ids.push(current_user_id.clone());
        }
    }

    let Some(remote) = remote.filter(|_| !remaining_ids.is_empty()) else {
        return Ok(());
    };

    let service_access = open_user_service(&remote, repository.id, &current_user_id).await?;
    let correlation_id = globals.correlation_id.to_string();

    lore_debug!(
        "Start user info request on repository {} for {} unresolved id(s)",
        repository.id,
        remaining_ids.len()
    );
    resolve_user_info_batched(
        service_access.service.as_ref(),
        &service_access.user_url,
        &service_access.token,
        repository.id,
        remaining_ids,
        &correlation_id,
        |user| {
            LoreEvent::AuthUserInfo(LoreAuthUserInfoEventData {
                id: user.user_id.into(),
                name: user.user_name.into(),
            })
            .send();
        },
    )
    .await?;

    lore_debug!("User info query successful");

    Ok(())
}

/// The most user IDs [`resolve_user_info_batched`] sends in one user service
/// request.
const MAX_USER_INFO_BATCH_SIZE: usize = 100;

/// The most user service requests [`resolve_user_info_batched`] runs
/// concurrently, each on its own connection.
const MAX_USER_INFO_CONCURRENT_REQUESTS: usize = 4;

/// Resolves the distinct ids of `user_ids` through `service`, in requests of
/// at most [`MAX_USER_INFO_BATCH_SIZE`] ids, and passes each resolved user to
/// `on_resolved` in the order of the requests.
///
/// A failed request does not stop the other requests, and the users they
/// resolve are still passed on. Fails with the error of the first failed
/// request only when every request fails. On cancellation, stops admitting new
/// requests, drains those already in flight, and returns `Cancelled`.
#[lore_macro::test_pub]
async fn resolve_user_info_batched(
    service: &dyn UserService,
    user_url: &str,
    token: &str,
    repository: RepositoryId,
    user_ids: Vec<String>,
    correlation_id: &str,
    mut on_resolved: impl FnMut(ResolvedUser),
) -> Result<(), UserInfoError> {
    let keep: Vec<bool> = {
        let mut seen = HashSet::with_capacity(user_ids.len());
        user_ids.iter().map(|id| seen.insert(id.as_str())).collect()
    };
    let user_ids: Vec<String> = user_ids
        .into_iter()
        .zip(keep)
        .filter_map(|(id, keep)| keep.then_some(id))
        .collect();
    let num_batches = user_ids.len().div_ceil(MAX_USER_INFO_BATCH_SIZE);

    let cancellation = CancellationCheck::current();
    let mut in_flight = FuturesOrdered::new();
    let mut next_batch = 0;
    let mut first_error = None;
    let mut failed_requests = 0;

    loop {
        while in_flight.len() < MAX_USER_INFO_CONCURRENT_REQUESTS
            && next_batch < num_batches
            && cancellation.check().is_ok()
        {
            let start = next_batch * MAX_USER_INFO_BATCH_SIZE;
            let end = (start + MAX_USER_INFO_BATCH_SIZE).min(user_ids.len());
            in_flight.push_back(service.get_user_info(
                user_url,
                token,
                repository,
                &user_ids[start..end],
                correlation_id,
            ));
            next_batch += 1;
        }

        let Some(response) = in_flight.next().await else {
            break;
        };
        match response {
            Ok(resolved) => resolved.into_iter().for_each(&mut on_resolved),
            Err(err) => {
                failed_requests += 1;
                first_error.get_or_insert(err);
            }
        }
    }

    cancellation.check()?;
    let Some(err) = first_error else {
        return Ok(());
    };
    if failed_requests == num_batches {
        return Err(err).forward::<UserInfoError>("Failed user service request");
    }
    lore_warn!(
        "{failed_requests} of {num_batches} user info requests on repository {repository} failed, the first with: {err}"
    );
    Ok(())
}

/// Boxed version of [`resolve_user_info`] for cross-crate use.
pub fn resolve_user_info_boxed(
    repository: Arc<RepositoryContext>,
    ids: LoreArray<LoreString>,
) -> crate::BoxFuture<'static, Result<(), UserInfoError>> {
    Box::pin(resolve_user_info(repository, ids))
}

/// Emits the authorization (access) token for the repository as an
/// [`LoreEvent::AuthIdentity`] event, as [`access_token_event`] describes.
pub async fn repository_access_token(
    repository: Arc<RepositoryContext>,
    with_token: bool,
    with_claims: bool,
) -> Result<(), UserInfoError> {
    let (remote, user_id) = caller_connection(&repository).await?;
    let auth_url = remote.auth_url().to_string();
    let remote_domain = get_domain_or_empty(remote.remote_url());

    let execution = execution_context();
    let globals = execution.globals();

    lore_debug!("Get authorization token for identity {user_id} using auth url {auth_url}");
    let token = lore_transport::auth::exchange::exchange(
        remote.auth_endpoint(),
        user_id.as_str(),
        repository.id,
        remote_domain,
        globals.identity_token(),
        globals.access_token(),
    )
    .await
    .forward::<UserInfoError>("Failed authorization token exchange")?;

    LoreEvent::AuthIdentity(access_token_event(
        auth_url,
        repository.id,
        user_id,
        token,
        with_token,
        with_claims,
    )?)
    .send();

    Ok(())
}

/// The [`LoreEvent::AuthIdentity`] data for the authorization `token` of
/// `user_id` on `repository`. It carries the token only with `with_token`, and
/// the token's claims as compact JSON only with `with_claims`, which fails with
/// `NotSupported` when `token` is not a JWT.
#[lore_macro::test_pub]
fn access_token_event(
    auth_url: String,
    repository: RepositoryId,
    user_id: String,
    token: String,
    with_token: bool,
    with_claims: bool,
) -> Result<LoreAuthIdentityEventData, UserInfoError> {
    // Expiry and authorized domains come from the token itself, matching what
    // `auth list` reports for stored authorization entries.
    let (authorized_domains, expires) = match lore_credential::insecure_decode_token(&token) {
        Ok(decoded) => (
            decoded.claims.acceptable_root_domains().join(", "),
            decoded.claims.expires.saturating_mul(1000),
        ),
        Err(_) => (String::new(), 0),
    };
    let claims = if with_claims {
        lore_credential::insecure_decode_claims(&token)
            .map_err(|err| NotSupported {
                operation: format!("showing the claims of a token that is not a JWT: {err}"),
            })?
            .to_string()
    } else {
        String::new()
    };
    let token = if with_token { token } else { String::new() };

    Ok(LoreAuthIdentityEventData {
        auth_url: auth_url.into(),
        resource: repository.to_string().into(),
        user_id: user_id.into(),
        authorized_domains: authorized_domains.into(),
        expires,
        token: token.into(),
        claims: claims.into(),
    })
}

/// Strip every occurrence of the current-user id from the input list.
/// Returns whether the current user was present (so the fast path should
/// run once) and the remaining ids (preserving input order).
#[lore_macro::test_pub]
fn strip_current_user(ids: Vec<String>, current_user_id: &str) -> (bool, Vec<String>) {
    let mut has_current = false;
    let mut remaining = Vec::with_capacity(ids.len());
    for id in ids {
        if id == current_user_id {
            has_current = true;
        } else {
            remaining.push(id);
        }
    }
    (has_current, remaining)
}

/// Event data carrying a user token along with the identity it belongs to.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreAuthUserTokenEventData {
    /// User identity
    pub id: LoreString,
    /// Display name for the user
    pub name: LoreString,
    /// The token string, or empty when the caller did not ask for it
    pub token: LoreString,
    /// Preferred username from the token
    pub preferred_username: LoreString,
    /// Non-zero if the identity is a service account
    #[serde(with = "u8_as_bool")]
    pub flag_service_account: u8,
    /// Expiry time of `token` in milliseconds since UNIX epoch, or 0 if unavailable
    pub expires: u64,
    /// When the stored refresh token stops working, in milliseconds since the UNIX epoch. 0
    /// if there is no refresh token, or if the provider did not give a deadline.
    pub refresh_expires: u64,
    /// Non-zero if a refresh token is stored for the identity
    #[serde(with = "u8_as_bool")]
    pub refreshable: u8,
    /// Non-zero if `token` has not expired, or if it has but the stored refresh token can still
    /// renew it
    #[serde(with = "u8_as_bool")]
    pub session_valid: u8,
}

/// Result of resolving a user identity from locally cached JWT tokens.
#[derive(Debug, Clone)]
pub struct ResolvedIdentity {
    pub id: String,
    pub name: String,
    /// Full user info from locally cached token, if available.
    ///
    /// The contained [`UserInfo::token`] was loaded without domain filtering
    /// and must not be sent to remote endpoints without first validating the
    /// recipient domain against the token's acceptable root domains via
    /// [`auth::verify_jwt_usage_for_remote`]. Use this field only for local
    /// display purposes (names, expiry, service account flag).
    pub local_user_info: Option<lore_credential::UserInfo>,
    /// The deadline of the refresh token stored beside the token in `local_user_info`, in
    /// milliseconds since the UNIX epoch, or `Some(0)` when the provider named none. `None`
    /// without one, and when the token was supplied rather than read from the store, as a
    /// supplied token is never refreshed.
    pub refresh_expires: Option<u64>,
}

impl ResolvedIdentity {
    /// Whether the token in `local_user_info` is still valid, or a stored refresh token can
    /// still renew it.
    pub fn session_valid(&self) -> bool {
        self.local_user_info
            .as_ref()
            .is_some_and(|info| token_session_valid(info, self.refresh_expires))
    }
}

/// Whether a login described by `info` is still usable: its token has not expired (measured
/// against `lifetime_ms` or `iat` and `received_at` when available), or a refresh token can still
/// renew it.
pub fn token_session_valid(info: &lore_credential::UserInfo, refresh_expires: Option<u64>) -> bool {
    if !is_token_expired(
        info.issued_at,
        info.expires,
        info.received_at,
        info.lifetime_ms,
    ) {
        return true;
    }
    match refresh_expires {
        Some(0) => true,
        Some(refresh_expires) => !is_expired(refresh_expires),
        None => false,
    }
}

fn display_name(info: &lore_credential::UserInfo) -> String {
    if !info.name.is_empty() {
        info.name.clone()
    } else if !info.preferred_username.is_empty() {
        info.preferred_username.clone()
    } else {
        info.id.clone()
    }
}

/// Resolves user IDs to identity information using locally stored JWT tokens.
///
/// Does not require a repository context or network access. Decodes locally
/// cached JWT tokens to extract display names. For user IDs without a local
/// token, returns the raw user ID as the display name.
///
/// When resolved from local tokens, `local_user_info` is populated with the
/// full decoded token data (including the token string itself).
///
/// For remote resolution of user IDs (e.g. other users), use
/// [`resolve_user_info`] or [`user_display_name`] which perform a proper
/// authorization exchange scoped to a repository.
#[lore_macro::test_pub]
pub(crate) async fn resolve_local_user_info(
    auth_url: &str,
    user_ids: &[String],
) -> Vec<ResolvedIdentity> {
    let mut results = vec![];
    let execution = execution_context();
    let globals = execution.globals();
    let own_identity = globals.identity().unwrap_or_default();

    for user_id in user_ids {
        // Pass an empty pre-populated tokens to user_info, if not querying your own info
        let (identity_token, access_token) = if user_id == own_identity {
            (globals.identity_token(), globals.access_token())
        } else {
            ("", "")
        };

        if let Some(info) = lore_credential::user_info(
            auth_url,
            user_id,
            vulnerable_all_tokens(),
            identity_token,
            access_token,
        )
        .await
        {
            let name = display_name(&info);
            let refresh_expires = if identity_token.is_empty() {
                lore_credential::token_store::load_refresh_expires(auth_url, user_id).await
            } else {
                None
            };
            results.push(ResolvedIdentity {
                id: info.id.clone(),
                name,
                local_user_info: Some(info),
                refresh_expires,
            });
        } else {
            results.push(ResolvedIdentity {
                id: user_id.clone(),
                name: user_id.clone(),
                local_user_info: None,
                refresh_expires: None,
            });
        }
    }

    results
}

/// Boxed version of [`resolve_local_user_info`] for cross-crate use.
pub fn resolve_local_user_info_boxed<'a>(
    auth_url: &'a str,
    user_ids: &'a [String],
) -> crate::BoxFuture<'a, Vec<ResolvedIdentity>> {
    Box::pin(resolve_local_user_info(auth_url, user_ids))
}

/// The connection of `repository`, and the ID the caller connects as.
async fn caller_connection(
    repository: &Arc<RepositoryContext>,
) -> Result<(Arc<Connection>, String), UserInfoError> {
    let remote = repository
        .remote()
        .await
        .forward::<UserInfoError>("Not connected")?;
    Ok((remote, execution_context().user_id().await))
}

/// What the caller's own identity token says of them, `user_id` being the ID they connect as: the
/// token supplied to the call, or else the one stored for them at `auth_url`. `None` without one,
/// and where only an access token is supplied. Any stored token does, whatever its recipients, as
/// it's decoded locally and sent nowhere.
async fn caller_info(auth_url: &str, user_id: &str) -> Option<lore_credential::UserInfo> {
    let execution = execution_context();
    let globals = execution.globals();
    lore_credential::user_info(
        auth_url,
        user_id,
        vulnerable_all_tokens(),
        globals.identity_token(),
        globals.access_token(),
    )
    .await
}

/// Resolves a single user ID to a display name.
///
/// Requires a repository context. If the requested ID matches the current
/// user, returns the name from the locally cached JWT token (no network
/// call). Otherwise asks the connection's `UserService` with a token cleared
/// for it (see [`open_user_service`]).
///
/// Falls back to returning the raw user ID string if the service cannot
/// resolve the name.
pub async fn user_display_name(
    repository: Arc<RepositoryContext>,
    id: &str,
) -> Result<String, UserInfoError> {
    let (remote, user_id) = caller_connection(&repository).await?;
    if user_id == id
        && let Some(user_info) = caller_info(remote.auth_url(), user_id.as_str()).await
    {
        return Ok(display_name(&user_info));
    }

    let service_access = open_user_service(&remote, repository.id, &user_id).await?;
    let correlation_id = execution_context().globals().correlation_id.to_string();

    lore_debug!(
        "Start user info request for {id} on repository {}",
        repository.id
    );
    let Ok(resolved) = service_access
        .service
        .get_user_info(
            &service_access.user_url,
            &service_access.token,
            repository.id,
            &[id.to_string()],
            &correlation_id,
        )
        .await
        .inspect_err(|err| {
            lore_debug!("User info request returned error {err}, resolving to user ID");
        })
    else {
        return Ok(id.to_string());
    };

    if let Some(user) = resolved.first() {
        lore_debug!(
            "User info query successful, {id} resolved to user name {}",
            user.user_name
        );
        return Ok(user.user_name.clone());
    }

    lore_debug!("User info request for {id} returned nothing, resolving to user id");
    Ok(id.to_string())
}

/// The ID of the user `user` names, by name or by ID: the caller's for the ID they connect as and
/// for the username their token carries, the one supplied to the call or else the one stored for
/// them, and otherwise as the connection's `UserService` knows the user ([`find_user`]). `None`
/// where the service knows no single user of the name and none of the ID. Against a server that
/// names no such service, the caller's is also the display name their token carries, and any other
/// name is taken as an ID.
///
/// Requires a repository context. Asks the service with a token cleared for it (see
/// [`open_user_service`]), and asks nothing for the caller's own ID and username.
pub(crate) async fn known_user_id(
    repository: Arc<RepositoryContext>,
    user: &str,
) -> Result<Option<String>, UserInfoError> {
    let (remote, identity) = caller_connection(&repository).await?;
    if user == remote.identity() {
        return Ok(Some(user.to_owned()));
    }
    let execution = execution_context();
    let globals = execution.globals();
    let caller = caller_info(remote.auth_url(), &identity)
        .await
        .or_else(|| lore_credential::user_info_from_token(globals.access_token().to_owned()));
    // Where a service can tell whether several users share the name, only it decides.
    if let Some(caller) = caller
        && (caller.preferred_username == user
            || (remote.user_directory().url().is_empty() && caller.name == user))
    {
        return Ok(Some(caller.id));
    }
    let access = open_user_service(&remote, repository.id, &identity).await?;
    find_user(
        access.service.as_ref(),
        &access.user_url,
        &access.token,
        repository.id,
        user,
        globals.correlation_id.as_str(),
    )
    .await
}

/// The ID of the user of `service` that `user` names, by display name, or else by ID, which costs a
/// second lookup. `None` where neither lookup finds one user. Fails as the first lookup that fails
/// does, so that a name isn't taken for the ID of another user.
#[lore_macro::test_pub]
async fn find_user(
    service: &dyn UserService,
    user_url: &str,
    token: &str,
    repository: RepositoryId,
    user: &str,
    correlation_id: &str,
) -> Result<Option<String>, UserInfoError> {
    let named = service
        .get_user_id(user_url, token, repository, user, correlation_id)
        .await;
    match named {
        Ok(Some(named)) => return Ok(Some(named.user_id)),
        Err(err) if !err.is_not_found() => {
            return Err(err.forward::<UserInfoError>("asking the user service for a user by name"));
        }
        _ => {}
    }
    let id = user.to_owned();
    let known = service
        .get_user_info(
            user_url,
            token,
            repository,
            std::slice::from_ref(&id),
            correlation_id,
        )
        .await;
    match known {
        Ok(known) => Ok(known.iter().any(|known| known.user_id == id).then_some(id)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err.forward::<UserInfoError>("asking the user service for a user by ID")),
    }
}

/// Resolves a display name to a user ID via the connection's `UserService`.
///
/// Requires a repository context. Asks the service with a token cleared for
/// it (see [`open_user_service`]). Falls back to returning the input display name
/// if resolution fails or the service knows no such user.
pub async fn user_id(
    repository: Arc<RepositoryContext>,
    user_name: &str,
) -> Result<String, UserInfoError> {
    let (remote, current_user_id) = caller_connection(&repository).await?;
    let service_access = open_user_service(&remote, repository.id, &current_user_id).await?;
    let correlation_id = execution_context().globals().correlation_id.to_string();

    lore_debug!(
        "Start user id request for {user_name} on repository {}",
        repository.id
    );
    let Ok(resolved) = service_access
        .service
        .get_user_id(
            &service_access.user_url,
            &service_access.token,
            repository.id,
            user_name,
            &correlation_id,
        )
        .await
        .inspect_err(|err| {
            lore_debug!("User id request returned error {err}, resolving to user name");
        })
    else {
        return Ok(user_name.to_string());
    };

    if let Some(user) = resolved {
        lore_debug!(
            "User info query successful, {} resolved to user id {}",
            user.user_name,
            user.user_id
        );
        return Ok(user.user_id);
    }

    lore_debug!("User id request for {user_name} returned nothing, resolving to user name");
    Ok(user_name.to_string())
}
