// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use lore_base::error::AddressNotFound;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::Maintenance;
use lore_base::error::NoRemote;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::error::NotSupported;
use lore_base::error::Oversized;
use lore_base::error::SlowDown;
use lore_base::lore_debug;
use lore_base::lore_spawn_guarded;
use lore_base::lore_trace;
use lore_base::lore_warn;
use lore_base::types::RepositoryId;
use lore_credential::get_domain_or_empty;
use lore_credential::insecure_decode_token;
use lore_credential::is_token_expired;
use lore_credential::token_store;
use lore_credential::token_store::Refreshed;
use lore_credential::token_store::StoredToken;
use lore_credential::token_store::TokenReceipt;
use lore_credential::token_store::tokens_only_for_recipient_domain;
use lore_credential::unsigned_identity_token;
use lore_credential::verify_jwt_usage_for_remote;
use lore_error_set::prelude::*;
use tokio::sync::Mutex;

use crate::auth::AuthEndpoint;
use crate::connection::CredentialStore;
use crate::connection::credential_store;

#[error_set(clone)]
pub enum ExchangeError {
    Cancelled,
    NotAuthenticated,
    NotAuthorized,
    Disconnected,
    SlowDown,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
}

type AuthEndpointUrl = String;
type Identity = String;
type CacheResourceId = String;
type RecipientDomain = String;
type CredentialFingerprint = String;
type AuthzCacheKey = (
    AuthEndpointUrl,
    Identity,
    CacheResourceId,
    RecipientDomain,
    CredentialFingerprint,
    CredentialStore,
);
type AuthzCache = Mutex<HashMap<AuthzCacheKey, Cached>>;

/// How long a refusal is remembered. A refusal only withholds access, so this bounds how long a
/// long-lived process goes on withholding an authorization granted meanwhile.
const REFUSAL_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// An authorization as the cache keeps it: a token, or the auth service's refusal until `until`.
enum Cached {
    Token(StoredToken),
    Refused {
        refusal: ExchangeError,
        until: Instant,
    },
}

impl ExchangeError {
    /// Whether the auth service refused the authorization, rather than failed to answer.
    pub(crate) fn is_refusal(&self) -> bool {
        self.is_not_authorized() || self.is_not_found()
    }
}

static AUTHZ_CACHE: std::sync::OnceLock<AuthzCache> = std::sync::OnceLock::new();

fn cache() -> &'static AuthzCache {
    AUTHZ_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The key an authorization for `resource` is cached under: the endpoint, the identity, the
/// resource, the recipient domain, the fingerprint of the identity token the caller supplied,
/// empty for credentials from the token store, and the token store the call reads.
fn authorization_cache_key(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    resource: &str,
    recipient_domain: &str,
    identity_token: &str,
) -> AuthzCacheKey {
    (
        auth_endpoint.url.clone(),
        identity.to_string(),
        resource.to_string(),
        recipient_domain.to_string(),
        lore_credential::token_fingerprint(identity_token),
        credential_store(),
    )
}

/// Ends the refusal [`exchange`] remembers for `repository`, as its lifetime ending does.
#[cfg(feature = "test-util")]
pub async fn expire_refusal(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    recipient_domain: &str,
    identity_token: &str,
) {
    let cache_key = authorization_cache_key(
        auth_endpoint,
        identity,
        &repository.to_string(),
        recipient_domain,
        identity_token,
    );
    if let Some(Cached::Refused { until, .. }) = cache().lock().await.get_mut(&cache_key) {
        *until = Instant::now();
    }
}

/// Forgets the refusals [`exchange`] remembers for `identity` at any auth service, for a login
/// after which the auth service may answer otherwise, whichever way its URL was written.
#[cfg_attr(debug_assertions, inline(never))]
pub async fn forget_refusals(identity: &str) {
    cache()
        .lock()
        .await
        .retain(|(_, refused_identity, ..), cached| {
            !matches!(cached, Cached::Refused { .. }) || refused_identity != identity
        });
}

/// The key an authorization for `resource` is stored under in the token store.
#[lore_macro::test_pub]
fn authorization_store_key(auth_endpoint: &AuthEndpoint, resource: &str) -> String {
    format!("{auth_endpoint}/{resource}")
}

/// Forgets `refused`, an authorization for `repository` that [`exchange`] handed out and the
/// server has since refused, so the next exchange does not serve `refused` until it expires.
///
/// It is forgotten from the cache and, unless the caller supplied the identity token, from the
/// token store, which the exchange reads on a cache miss. The cache stays locked until both are
/// done, so no exchange reads `refused` back from the store meanwhile. An entry holding another
/// token is left alone, as another caller has replaced it already. The store's entry is compared
/// as [`token_store::remove_user_token_if`] compares it, so one another process has stored is
/// left alone too.
#[lore_macro::test_pub]
pub(crate) async fn forget_refused_authorization(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    recipient_domain: &str,
    identity_token: &str,
    refused: &str,
) {
    let repository = repository.to_string();
    let cache_key = authorization_cache_key(
        auth_endpoint,
        identity,
        &repository,
        recipient_domain,
        identity_token,
    );
    let mut cache = cache().lock().await;
    if matches!(cache.get(&cache_key), Some(Cached::Token(entry)) if entry.token == refused) {
        cache.remove(&cache_key);
    }
    if identity_token.is_empty() {
        let token_store_key = authorization_store_key(auth_endpoint, &repository);
        let _ = token_store::remove_user_token_if(&token_store_key, identity, refused)
            .await
            .inspect_err(|err| lore_warn!("Failed to remove a refused authorization: {err}"));
    }
}

fn has_expired(token: &str, receipt: TokenReceipt) -> bool {
    lore_credential::user_info_from_token(token.to_owned()).is_some_and(|info| {
        is_token_expired(
            info.issued_at,
            info.expires,
            receipt.received_at,
            receipt.lifetime_ms,
        )
    })
}

/// Receipt metadata for an exchanged authorization token. On OIDC Tier 1 the exchange returns the
/// login token itself, so inheriting its original receipt keeps its lifetime from resetting.
fn exchanged_receipt(
    authz_token: &str,
    authz_lifetime_ms: Option<u64>,
    authn: &StoredToken,
) -> TokenReceipt {
    if authz_token == authn.token {
        authn.receipt
    } else {
        TokenReceipt::now(authz_lifetime_ms)
    }
}

/// `stored`, `identity`'s authentication token from the store, or the token that replaces it
/// when it has expired: one obtained with the stored refresh token, or one another caller has
/// stored meanwhile.
///
/// Fails with `NotAuthenticated` when it has expired and nothing replaces it, with
/// `Disconnected` when the refresh grant could not be sent, which keeps the refresh token, and
/// with `Internal` when the token store fails during the refresh.
///
/// The replacement is read back from the store for `remote_domain`, so it is sent only where
/// the issuer named in it allows.
async fn refresh_if_expired(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    stored: StoredToken,
    remote_domain: &str,
) -> Result<StoredToken, ExchangeError> {
    if !has_expired(&stored.token, stored.receipt) {
        return Ok(stored);
    }
    let token = stored.token;
    // The refresh runs in a guarded task, so neither a caller that gives up, such as a
    // connection being cancelled, nor the process shutting down stops it part way, which
    // would lose the refresh token the issuer has consumed.
    let (answer, refreshed) = tokio::sync::oneshot::channel();
    let endpoint = auth_endpoint.clone();
    let user = identity.to_owned();
    lore_spawn_guarded!(async move {
        let refreshed =
            token_store::refresh_user_token(&endpoint.url, &user, &token, |refresh_token| {
                let endpoint = &endpoint;
                async move {
                    // As for the exchange, no correlation ID is available at this layer.
                    match endpoint
                        .auth
                        .refresh_authentication(&endpoint.url, &refresh_token, "")
                        .await
                    {
                        Ok(authn) => Refreshed::Token {
                            token: authn.token,
                            lifetime_ms: authn.lifetime_ms,
                            refresh_token: authn.refresh_token,
                            refresh_expires: authn.refresh_expires_ms,
                            scope: authn.scope,
                        },
                        Err(err) if err.is_not_authenticated() => Refreshed::Refused(err),
                        Err(err) if err.is_disconnected() => Refreshed::Unsent(err),
                        Err(err) => Refreshed::Failed(err),
                    }
                }
            })
            .await;
        let _ = answer.send(refreshed);
    });
    let refreshed = refreshed.await.unwrap_or_else(|_| {
        Err(token_store::RefreshError::internal(
            "The token refresh task ended without an answer",
        ))
    });
    if let Err(err) = refreshed {
        if err.is_token_not_found() {
            lore_debug!(
                "Skipping identity {identity}, authn token is expired and there is no refresh token"
            );
            return Err(ExchangeError::NotAuthenticated(
                NotAuthenticated.chain_err_from(
                    err,
                    "the login token has expired and there is no refresh token",
                ),
            ));
        }
        lore_debug!("Skipping identity {identity}, authn token is expired: {err}");
        return Err(err).forward_any("refreshing the login token");
    }
    let stored = token_store::load_stored_token_from_store(
        &auth_endpoint.url,
        identity,
        tokens_only_for_recipient_domain(remote_domain.to_string()),
    )
    .await
    .ok()
    .filter(|stored| !has_expired(&stored.token, stored.receipt));
    stored.ok_or_else(|| {
        lore_debug!("Skipping identity {identity}, no unexpired authn token for {remote_domain}");
        NotAuthenticated.into()
    })
}

/// The login token to trade at `auth_endpoint` for `identity`: `identity_token` when supplied,
/// else the stored one, refreshed if it has expired. Fails with `NotAuthenticated` when there is
/// no login token, and as [`refresh_if_expired`] does otherwise.
async fn login_token_for_auth_service(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    identity_token: &str,
) -> Result<StoredToken, ExchangeError> {
    if !identity_token.is_empty() {
        return lore_credential::user_info_from_token(identity_token.to_owned())
            .map(|info| StoredToken {
                token: info.token,
                receipt: TokenReceipt::default(),
            })
            .ok_or_else(|| NotAuthenticated.into());
    }
    let auth_domain = get_domain_or_empty(&auth_endpoint.url);
    let stored = token_store::load_stored_token_from_store(
        &auth_endpoint.url,
        identity,
        tokens_only_for_recipient_domain(auth_domain.clone()),
    )
    .await
    .map_err(|err| {
        if err.is_token_not_found() {
            ExchangeError::NotAuthenticated(
                NotAuthenticated.chain_err_from(err, "loading the login token"),
            )
        } else {
            ExchangeError::internal_with_context(err, "loading the login token")
        }
    })?;
    refresh_if_expired(auth_endpoint, identity, stored, &auth_domain).await
}

/// Exchanges an authentication token for a repository-scoped authorization
/// token via the registered `Authentication` implementation.
///
/// Checks the in-memory cache and on-disk token store first. On miss,
/// loads the authn token and delegates to the implementation's
/// `exchange_for_repository`. The returned authz token is cached in memory
/// and persisted to the token store. If the caller supplies external
/// `identity_token` or `access_token`, the exchanged token is not persisted
/// to on-disk store to keep tokens related to external identities out of
/// the store. Also the on-disk store is not read in this case to not mix the
/// external tokens with cached login tokens. The in-memory cache keeps them
/// apart too: an entry is keyed by the credential that earned it, so a supplied
/// token is never served an authorization that another credential produced, and
/// by the token store the call reads, so a call is never served an authorization
/// another caller's store produced.
///
/// Token store keys use `"{auth_endpoint.url}/{repository_id}"` (no implementation-
/// specific prefix). The `Authentication` implementation handles resource ID
/// formatting internally.
///
/// A non-empty `identity_token` replaces the authentication token.
///
/// A non-empty `access_token` the authorization token.
///
/// The auth service's refusal is remembered in memory under the same key for
/// [`REFUSAL_LIFETIME`], or until a login forgets it with [`forget_refusals`], and given again
/// without asking it. Asking the auth service drops the refusals past their lifetime. Other
/// failures are not remembered.
#[cfg_attr(debug_assertions, inline(never))]
pub async fn exchange(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    recipient_domain: String,
    identity_token: &str,
    access_token: &str,
) -> Result<String, ExchangeError> {
    if !access_token.is_empty() {
        lore_debug!("Using the supplied access token for repository {repository}");
        return Ok(access_token.to_string());
    }
    if auth_endpoint.is_none() {
        lore_debug!("No auth url, unable to perform authz exchange");
        return Err(NotSupported {
            operation: "No authentication configured on server".to_string(),
        }
        .into());
    }
    if identity.is_empty() {
        lore_debug!("No identity, unable to perform authz exchange");
        return Err(NotAuthenticated.into());
    }

    let auth_url = auth_endpoint.url.clone();
    let repo_id_str = repository.to_string();
    // A supplied access token returned above, so the identity token is the only
    // credential that reaches the cache or the store from here.
    let supplied_credentials = !identity_token.is_empty();
    let cache_key = authorization_cache_key(
        auth_endpoint,
        identity,
        &repo_id_str,
        &recipient_domain,
        identity_token,
    );
    let mut cache = cache().lock().await;

    lore_trace!(
        "Check for cached authz token for {cache_key:?} in cache with {} tokens",
        cache.len()
    );

    let mut cached = match cache.get(&cache_key) {
        Some(Cached::Refused { refusal, until }) if Instant::now() < *until => {
            lore_debug!("Authorization for repository {repository} was refused earlier: {refusal}");
            return Err(refusal.clone());
        }
        Some(Cached::Token(entry)) => Some(entry.clone()),
        _ => None,
    };

    let token_store_key = authorization_store_key(auth_endpoint, &repo_id_str);

    if cached.is_some() {
        lore_trace!("Found cached authz token for {cache_key:?}");
    } else if !supplied_credentials {
        lore_trace!("Check for token store authz token for {token_store_key:?}");
        if let Ok(stored) = token_store::load_stored_token_from_store(
            &token_store_key,
            identity,
            tokens_only_for_recipient_domain(recipient_domain.clone()),
        )
        .await
        {
            cached = Some(stored);
        }
    }

    if let Some(entry) = cached {
        lore_trace!("Validating token expiry");
        if let Some(user_info) = lore_credential::user_info_from_token(entry.token.clone()) {
            if !is_token_expired(
                user_info.issued_at,
                user_info.expires,
                entry.receipt.received_at,
                entry.receipt.lifetime_ms,
            ) {
                lore_trace!("Using authz token for {cache_key:?}");
                cache.insert(cache_key, Cached::Token(entry.clone()));
                return Ok(entry.token);
            } else {
                lore_debug!("Authz token for {cache_key:?} has expired");
            }
        } else {
            lore_warn!("Invalid authz token found for {cache_key:?}");
        }
    } else {
        lore_trace!("No stored authz token found for {cache_key:?}");
    }

    // Load authn token for the auth service domain
    lore_trace!("Authorizing using authn identity: {identity}");
    let auth_service_only = login_token_for_auth_service(auth_endpoint, identity, identity_token)
        .await
        .inspect_err(|err| lore_debug!("Unable to perform authz exchange: {err}"))?;
    lore_trace!("Authorizing using endpoint: {auth_endpoint}");

    let time_start = Instant::now();

    // Delegate to the Authentication implementation
    let auth_impl = &auth_endpoint.auth;
    // The correlation_id is no longer available from ExecutionContext in lore-transport.
    // Pass an empty string -- the gRPC interceptor may inject it from ambient state.
    let correlation_id = String::new();

    cache.retain(
        |_, cached| !matches!(cached, Cached::Refused { until, .. } if *until <= Instant::now()),
    );
    lore_trace!("Send auth exchange request");
    let authz = auth_impl
        .exchange_for_repository(
            &auth_url,
            &auth_service_only.token,
            repository,
            &correlation_id,
        )
        .await
        .forward::<ExchangeError>("exchanging the login token")
        .inspect_err(|err| {
            if err.is_refusal() {
                cache.insert(
                    cache_key.clone(),
                    Cached::Refused {
                        refusal: err.clone(),
                        until: Instant::now() + REFUSAL_LIFETIME,
                    },
                );
            }
        })?;

    let token = authz.token;
    if token.is_empty() {
        return Err(ExchangeError::internal("Empty token response"));
    }
    let decoded_token = insecure_decode_token(&token)
        .internal("Could not decode token")
        .map_err(ExchangeError::from)?;
    verify_jwt_usage_for_remote(&decoded_token.claims, &recipient_domain).map_err(|err| {
        lore_warn!("{err}");
        ExchangeError::internal_with_context(
            err,
            "The token is not suitable for what you intend to do",
        )
    })?;

    lore_trace!(
        "Authorization with user token successful in {} ms",
        time_start.elapsed().as_millis()
    );

    let receipt = exchanged_receipt(&token, authz.lifetime_ms, &auth_service_only);

    lore_trace!("Cached authz token for {cache_key:?}");

    cache.insert(
        cache_key,
        Cached::Token(StoredToken {
            token: token.clone(),
            receipt,
        }),
    );

    if !supplied_credentials {
        let _ = token_store::store_user_token_with_receipt(
            &token_store_key,
            identity,
            &token,
            decoded_token.claims.acceptable_root_domains(),
            receipt,
        )
        .await
        .map_err(|err| {
            lore_warn!("Failed to store token: {err}");
        });
    }

    Ok(token)
}

/// Exchanges an authentication token for an authorization token scoped to an
/// arbitrary resource identifier (non-repository). Mirrors `exchange` but
/// delegates to the implementation's `exchange_for_custom_resources`, letting
/// callers authorize against resources the `RepositoryId` model cannot express.
///
/// The `resource_id` is used verbatim as the cache/token-store key and is
/// passed unmodified to the auth backend.
///
/// `identity_token` and `access_token` are the caller-supplied credentials.
pub async fn exchange_custom_resource(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    resource_id: &str,
    recipient_domain: String,
    identity_token: &str,
    access_token: &str,
) -> Result<String, ExchangeError> {
    if !access_token.is_empty() {
        lore_debug!("Using the supplied access token for resource {resource_id}");
        return Ok(access_token.to_string());
    }
    if auth_endpoint.is_none() {
        lore_debug!("No auth url, unable to perform authz exchange");
        return Err(NotSupported {
            operation: "No authentication configured on server".to_string(),
        }
        .into());
    }
    if identity.is_empty() {
        lore_debug!("No identity, unable to perform authz exchange");
        return Err(NotAuthenticated.into());
    }
    if resource_id.is_empty() {
        lore_debug!("No resource_id, unable to perform authz exchange");
        return Err(ExchangeError::internal(
            "Failed to exchange token: empty resource_id",
        ));
    }

    let auth_url = auth_endpoint.url.clone();
    // A supplied access token returned above, so the identity token is the only
    // credential that reaches the cache or the store from here.
    let supplied_credentials = !identity_token.is_empty();
    let cache_key = authorization_cache_key(
        auth_endpoint,
        identity,
        resource_id,
        &recipient_domain,
        identity_token,
    );
    let mut cache = cache().lock().await;

    lore_trace!(
        "Check for cached authz token for {cache_key:?} in cache with {} tokens",
        cache.len()
    );

    let mut cached = match cache.get(&cache_key) {
        Some(Cached::Token(entry)) => Some(entry.clone()),
        _ => None,
    };

    let token_store_key = authorization_store_key(auth_endpoint, resource_id);

    if cached.is_some() {
        lore_trace!("Found cached authz token for {cache_key:?}");
    } else if !supplied_credentials {
        lore_trace!("Check for token store authz token for {token_store_key:?}");
        if let Ok(stored) = token_store::load_stored_token_from_store(
            &token_store_key,
            identity,
            tokens_only_for_recipient_domain(recipient_domain.clone()),
        )
        .await
        {
            cached = Some(stored);
        }
    }

    if let Some(entry) = cached {
        lore_trace!("Validating token expiry");
        if let Some(user_info) = lore_credential::user_info_from_token(entry.token.clone()) {
            if !is_token_expired(
                user_info.issued_at,
                user_info.expires,
                entry.receipt.received_at,
                entry.receipt.lifetime_ms,
            ) {
                lore_trace!("Using authz token for {cache_key:?}");
                cache.insert(cache_key, Cached::Token(entry.clone()));
                return Ok(entry.token);
            } else {
                lore_debug!("Authz token for {cache_key:?} has expired");
            }
        } else {
            lore_warn!("Invalid authz token found for {cache_key:?}");
        }
    } else {
        lore_trace!("No stored authz token found for {cache_key:?}");
    }

    lore_trace!("Authorizing using authn identity: {identity}");
    let auth_service_only = login_token_for_auth_service(auth_endpoint, identity, identity_token)
        .await
        .inspect_err(|err| lore_debug!("Unable to perform authz exchange: {err}"))?;
    lore_trace!("Authorizing using endpoint: {auth_endpoint}");

    let time_start = Instant::now();

    let auth_impl = &auth_endpoint.auth;
    // The correlation_id is no longer available from ExecutionContext in lore-transport.
    // Pass an empty string -- the gRPC interceptor may inject it from ambient state.
    let correlation_id = String::new();

    lore_trace!("Send auth exchange request");
    let authz = auth_impl
        .exchange_for_custom_resources(
            &auth_url,
            &auth_service_only.token,
            &[resource_id],
            &correlation_id,
        )
        .await
        .forward::<ExchangeError>("exchanging the login token")?;

    let token = authz.token;
    if token.is_empty() {
        return Err(ExchangeError::internal("Empty token response"));
    }
    let decoded_token = insecure_decode_token(&token)
        .internal("Could not decode token")
        .map_err(ExchangeError::from)?;
    verify_jwt_usage_for_remote(&decoded_token.claims, &recipient_domain).map_err(|err| {
        lore_warn!("{err}");
        ExchangeError::internal_with_context(
            err,
            "The token is not suitable for what you intend to do",
        )
    })?;

    lore_trace!(
        "Authorization with user token successful in {} ms",
        time_start.elapsed().as_millis()
    );

    let receipt = exchanged_receipt(&token, authz.lifetime_ms, &auth_service_only);

    lore_trace!("Cached authz token for {cache_key:?}");

    cache.insert(
        cache_key,
        Cached::Token(StoredToken {
            token: token.clone(),
            receipt,
        }),
    );

    if !supplied_credentials {
        let _ = token_store::store_user_token_with_receipt(
            &token_store_key,
            identity,
            &token,
            decoded_token.claims.acceptable_root_domains(),
            receipt,
        )
        .await
        .map_err(|err| {
            lore_warn!("Failed to store token: {err}");
        });
    }

    Ok(token)
}

/// The authentication and authorization tokens, and the identity, for a server that
/// advertises no authentication: one unsigned token naming `identity` in both slots. A server
/// with `server.trust_unsigned_identity` records the caller under that identity, and any
/// other server without authentication ignores it. `None` when there is an auth endpoint, no
/// identity, or a supplied credential, which then takes the usual path.
pub(crate) fn unsigned_identity_tokens(
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    identity_token: &str,
    access_token: &str,
) -> Option<(String, String, String)> {
    if !auth_endpoint.is_none()
        || identity.is_empty()
        || !identity_token.is_empty()
        || !access_token.is_empty()
    {
        return None;
    }
    let token = unsigned_identity_token(identity)
        .inspect_err(|err| lore_warn!("Could not encode an unsigned identity token: {err}"))
        .ok()?;
    Some((token.clone(), token, identity.to_string()))
}

/// Shared core of [`auth_exchange`] and [`try_auth_exchange`]: returns the resolved tokens together
/// with any failure that prevented an authorization exchange.
///
/// When `auth_endpoint.is_none()` there is no issuer to trade tokens with, so supplied credentials
/// pass through as given (and an identity without supplied credentials receives an unsigned
/// identity token). When `access_token` is supplied without an `identity`, it authorizes directly
/// without scanning the token store.
async fn resolve_auth_exchange(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    repository: RepositoryId,
    identity_token: &str,
    access_token: &str,
) -> ((String, String, String), Option<ExchangeError>) {
    if let Some(tokens) =
        unsigned_identity_tokens(auth_endpoint, identity, identity_token, access_token)
    {
        return (tokens, None);
    }

    if auth_endpoint.is_none() {
        return (
            (
                identity_token.to_string(),
                access_token.to_string(),
                identity.to_string(),
            ),
            None,
        );
    }

    if !identity.is_empty() || !access_token.is_empty() {
        return auth_exchange_for_identity(
            auth_endpoint,
            remote_domain,
            identity,
            repository,
            identity_token,
            access_token,
        )
        .await;
    }

    match auth_exchange_for_stored_identity(auth_endpoint, remote_domain, "", repository).await {
        Ok(tokens) => (tokens, None),
        Err(err) => ((String::new(), String::new(), String::new()), Some(err)),
    }
}

/// Resolves an identity and obtains authentication/authorization tokens, returning empty tokens for
/// any slot whose exchange failed.
///
/// Returned tuple: (`authentication_token`, `authorization_token`, `resolved_identity`).
///
/// If `identity` and `access_token` are empty, iterates over available stored identities for
/// `auth_endpoint` and uses the first one that authenticates (and, with a repository, authorizes).
#[cfg_attr(debug_assertions, inline(never))]
pub async fn auth_exchange(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    repository: RepositoryId,
    identity_token: &str,
    access_token: &str,
) -> (String, String, String) {
    resolve_auth_exchange(
        auth_endpoint,
        remote_domain,
        identity,
        repository,
        identity_token,
        access_token,
    )
    .await
    .0
}

/// Resolves an identity and obtains authentication/authorization tokens, surfacing any exchange
/// failure instead of returning an empty token. See [`resolve_auth_exchange`] for unauthenticated
/// server and supplied-token handling.
pub async fn try_auth_exchange(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    repository: RepositoryId,
    identity_token: &str,
    access_token: &str,
) -> Result<(String, String, String), ExchangeError> {
    let (tokens, failure) = resolve_auth_exchange(
        auth_endpoint,
        remote_domain,
        identity,
        repository,
        identity_token,
        access_token,
    )
    .await;
    match failure {
        Some(err) => Err(err),
        None => Ok(tokens),
    }
}

/// The tokens and identity of the first identity stored for `auth_endpoint` that authenticates
/// for `remote_domain` and, with a repository, is authorized for it. Only `identity` is tried
/// when it is not empty. An expired token is refreshed.
///
/// Fails with the first error that is not `NotAuthenticated`, such as the exchange's
/// `NotAuthorized` or a refresh grant that could not be sent. Otherwise fails with
/// `NotAuthenticated`: no identity is stored, or none has a token for `remote_domain` that is
/// unexpired or could be refreshed, or the exchange refused every login token.
#[cfg_attr(debug_assertions, inline(never))]
pub async fn auth_exchange_for_stored_identity(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    repository: RepositoryId,
) -> Result<(String, String, String), ExchangeError> {
    let identities = if identity.is_empty() {
        token_store::load_identities(&auth_endpoint.url)
            .await
            .unwrap_or_default()
    } else {
        vec![identity.to_string()]
    };
    if identities.is_empty() {
        lore_debug!("No identities found for {auth_endpoint}");
        return Err(NotAuthenticated.into());
    }

    let mut failure: Option<ExchangeError> = None;
    for entry in &identities {
        match auth_exchange_for_identity(auth_endpoint, remote_domain, entry, repository, "", "")
            .await
        {
            (tokens, None) => return Ok(tokens),
            (_, Some(err)) => {
                if failure
                    .as_ref()
                    .is_none_or(|first| first.is_not_authenticated())
                {
                    failure = Some(err);
                }
            }
        }
    }

    lore_debug!("No identity could be authorized for {remote_domain} at {auth_endpoint}");
    Err(failure.unwrap_or_else(|| NotAuthenticated.into()))
}

async fn auth_exchange_for_identity(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    repository: RepositoryId,
    identity_token: &str,
    access_token: &str,
) -> ((String, String, String), Option<ExchangeError>) {
    let unresolved =
        |err: ExchangeError| ((String::new(), String::new(), String::new()), Some(err));
    let stored_authentication = match token_store::load_stored_token(
        &auth_endpoint.url,
        identity,
        tokens_only_for_recipient_domain(remote_domain.to_string()),
        identity_token,
        access_token,
    )
    .await
    {
        Ok(stored) => stored,
        // A supplied access token authorizes on its own, so carry on without an
        // authentication token: the repository service is sent the access token
        // instead, any other service that needs an authentication token fails
        // where it uses it, and the ones that only need authorization still work.
        Err(_) if !access_token.is_empty() => StoredToken {
            token: String::new(),
            receipt: TokenReceipt::default(),
        },
        Err(err) if err.is_token_not_found() => {
            lore_debug!(
                "Auth exchange failed, no authentication token stored for {identity} that may be sent to {remote_domain}"
            );
            return unresolved(ExchangeError::NotAuthenticated(
                NotAuthenticated.chain_err_from(err, "loading the authentication token"),
            ));
        }
        Err(err) => {
            return unresolved(ExchangeError::internal_with_context(
                err,
                "loading the authentication token",
            ));
        }
    };

    // Refresh an expired authn token, or else reject it, but only one resolved
    // from the store. That check is there to skip a stale stored identity while
    // picking one; a credential the caller supplied is not a candidate to skip,
    // it is an instruction. An expired supplied token is handed over for the
    // server to reject, so the caller sees an authentication failure rather
    // than requests going out carrying no credential at all.
    let authentication_token = if identity_token.is_empty() && access_token.is_empty() {
        match refresh_if_expired(
            auth_endpoint,
            identity,
            stored_authentication,
            remote_domain,
        )
        .await
        {
            Ok(stored) => stored.token,
            Err(err) => return unresolved(err),
        }
    } else {
        stored_authentication.token
    };

    // This will return the cached authz token if it is still valid,
    // or perform an authz exchange if needed. A supplied access token is the
    // authorization token with or without a repository.
    let mut failure = None;
    let authorization_token = if !repository.is_zero() || !access_token.is_empty() {
        exchange(
            auth_endpoint,
            identity,
            repository,
            remote_domain.to_string(),
            identity_token,
            access_token,
        )
        .await
        .unwrap_or_else(|err| {
            lore_debug!("Auth exchange failed for repository {repository}: {err}");
            failure = Some(err);
            String::new()
        })
    } else {
        String::new()
    };

    // Dedupe these debug lines: the same identity getting reselected for the
    // same repository/domain pair on every authz refresh is the steady-state
    // and just spams the log. Re-emit only when the inputs change. The lock
    // is dropped before we log so the dispatch (file write, event channel)
    // cannot block other callers.
    if !authorization_token.is_empty() && !repository.is_zero() {
        static LAST_AUTHORIZED: parking_lot::Mutex<Option<(String, RepositoryId, String)>> =
            parking_lot::Mutex::new(None);
        let key = (identity.to_string(), repository, remote_domain.to_string());
        let changed = {
            let mut last = LAST_AUTHORIZED.lock();
            if last.as_ref() != Some(&key) {
                *last = Some(key);
                true
            } else {
                false
            }
        };
        if changed {
            lore_debug!(
                "Selected identity {identity}, authorized for repository {repository} on {remote_domain}"
            );
        }
    } else if repository.is_zero() {
        static LAST_AUTHENTICATED: parking_lot::Mutex<Option<(String, String)>> =
            parking_lot::Mutex::new(None);
        let key = (identity.to_string(), remote_domain.to_string());
        let changed = {
            let mut last = LAST_AUTHENTICATED.lock();
            if last.as_ref() != Some(&key) {
                *last = Some(key);
                true
            } else {
                false
            }
        };
        if changed {
            lore_debug!("Selected identity {identity}, authenticated for {remote_domain}");
        }
    }

    (
        (
            authentication_token,
            authorization_token,
            identity.to_string(),
        ),
        failure,
    )
}

/// Resolves an identity and obtains authentication/authorization tokens for an
/// arbitrary resource identifier.
///
/// Returned tuple: (`authentication_token`, `authorization_token`, `resolved_identity`)
///
/// Mirrors `auth_exchange`, but authorizes against a caller-supplied resource
/// identifier rather than a repository.
pub async fn auth_exchange_custom_resource(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    resource_id: &str,
    identity_token: &str,
    access_token: &str,
) -> (String, String, String) {
    if let Some(tokens) =
        unsigned_identity_tokens(auth_endpoint, identity, identity_token, access_token)
    {
        return tokens;
    }

    if !identity.is_empty() {
        return auth_exchange_custom_resource_for_identity(
            auth_endpoint,
            remote_domain,
            identity,
            resource_id,
            identity_token,
            access_token,
        )
        .await;
    }

    let Ok(identities) = token_store::load_identities(&auth_endpoint.url).await else {
        lore_debug!("No identities found for {auth_endpoint}");
        return (String::new(), String::new(), String::new());
    };

    // Store-resolved identities use store credentials, pass empty tokens.
    for entry in &identities {
        let result = auth_exchange_custom_resource_for_identity(
            auth_endpoint,
            remote_domain,
            entry,
            resource_id,
            "",
            "",
        )
        .await;
        if !result.1.is_empty() {
            return result;
        }
    }

    lore_debug!("No identity could be authorized for resource {resource_id}");
    (String::new(), String::new(), String::new())
}

async fn auth_exchange_custom_resource_for_identity(
    auth_endpoint: &AuthEndpoint,
    remote_domain: &str,
    identity: &str,
    resource_id: &str,
    identity_token: &str,
    access_token: &str,
) -> (String, String, String) {
    let stored_authentication = token_store::load_stored_token(
        &auth_endpoint.url,
        identity,
        tokens_only_for_recipient_domain(remote_domain.to_string()),
        identity_token,
        access_token,
    )
    .await
    .unwrap_or(StoredToken {
        token: String::new(),
        receipt: TokenReceipt::default(),
    });

    // A supplied access token authorizes on its own, so carry on without an
    // authentication token: the services that need one fail where they use it,
    // and the ones that only need authorization still work.
    if stored_authentication.token.is_empty() && access_token.is_empty() {
        lore_debug!(
            "Auth exchange failed, no authentication token stored for {identity} that may be sent to {remote_domain}"
        );
        return (String::new(), String::new(), String::new());
    }

    // As in `auth_exchange_for_identity`: only a store-resolved identity is
    // refreshed or skipped for expiry. A supplied credential is handed over
    // regardless.
    let authentication_token = if identity_token.is_empty() && access_token.is_empty() {
        match refresh_if_expired(
            auth_endpoint,
            identity,
            stored_authentication,
            remote_domain,
        )
        .await
        {
            Ok(stored) => stored.token,
            Err(_) => return (String::new(), String::new(), String::new()),
        }
    } else {
        stored_authentication.token
    };

    let authorization_token = exchange_custom_resource(
        auth_endpoint,
        identity,
        resource_id,
        remote_domain.to_string(),
        identity_token,
        access_token,
    )
    .await
    .inspect_err(|err| {
        lore_debug!("Auth exchange failed for resource {resource_id}: {err}");
    })
    .unwrap_or_default();

    // Dedupe: same identity reselected for the same resource/domain on every
    // refresh is the steady-state — re-emit only when the inputs change.
    // Drop the lock before logging so dispatch can't block other callers.
    if !authorization_token.is_empty() {
        static LAST_RESOURCE_AUTHORIZED: parking_lot::Mutex<Option<(String, String, String)>> =
            parking_lot::Mutex::new(None);
        let key = (
            identity.to_string(),
            resource_id.to_string(),
            remote_domain.to_string(),
        );
        let changed = {
            let mut last = LAST_RESOURCE_AUTHORIZED.lock();
            if last.as_ref() != Some(&key) {
                *last = Some(key);
                true
            } else {
                false
            }
        };
        if changed {
            lore_debug!(
                "Selected identity {identity}, authorized for resource {resource_id} on {remote_domain}"
            );
        }
    }

    (
        authentication_token,
        authorization_token,
        identity.to_string(),
    )
}
