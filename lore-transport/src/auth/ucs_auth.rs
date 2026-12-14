// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use lore_base::error::NotSupported;
use lore_base::types::RepositoryId;
use lore_proto::auth::ExchangeExternalTokenForUserTokenRequest;
use lore_proto::auth::ExchangeUserTokenForMultiresourceTokenRequest;
use lore_proto::auth::GetAuthSessionRequest;
use lore_proto::auth::GetUserIdRequest;
use lore_proto::auth::GetUserInfoRequest;
use lore_proto::auth::StartAuthSessionRequest;
use lore_proto::auth::urc_auth_api_client::UrcAuthApiClient;
use parking_lot::Mutex;
use tonic::codegen::InterceptedService;
use tonic::metadata::Ascii;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;

use crate::error::ProtocolError;
use crate::grpc::CorrelationInterceptor;
use crate::traits::Authentication;
use crate::traits::UserService;
use crate::types::*;

/// The auth URL schemes [`UcsAuthentication`] is registered under. `https` is the transition
/// fallback. `http` serves local test auth services; The implementation only
/// honours plaintext for loopback hosts and upgrades any other http URL to
/// https (see [`grpc_endpoint`]).
pub const SCHEMES: [&str; 3] = ["ucs-auth", "https", "http"];

/// The polling cadence the UCS Auth API expects. The API does not report
/// one, so the client supplies the default cadence.
pub const SESSION_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How long a UCS Auth login session is polled before the client gives up.
/// The API does not report a lifetime, so returns the default.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(150);

/// Strips the custom scheme from an auth URL and returns a URL suitable for
/// gRPC connection.
///
/// `ucs-auth://auth.example.com` -> `https://auth.example.com`
/// `https://auth.example.com` -> `https://auth.example.com` (unchanged)
/// `http://127.0.0.1:41339` -> `http://127.0.0.1:41339` (unchanged)
/// `http://auth.example.com` -> `https://auth.example.com` (upgraded)
///
/// Plaintext `http` is honoured only for loopback hosts, where the traffic
/// never leaves the machine — this lets a local test auth service run
/// without a certificate. For any other host the scheme is upgraded to
/// `https`: the auth URL arrives in the *remote server's* advertised
/// environment config, so allowing http to an arbitrary host would let a rogue
/// server downgrade the channel that carries login and exchange tokens.
pub fn grpc_endpoint(auth_url: &str) -> String {
    match auth_url.split_once("://") {
        Some(("https", _)) => auth_url.to_string(),
        Some(("http", _))
            if url::Url::parse(auth_url).is_ok_and(|url| super::is_loopback_http_url(&url)) =>
        {
            auth_url.to_string()
        }
        Some((_, rest)) => format!("https://{rest}"),
        None => format!("https://{auth_url}"),
    }
}

/// A UCS Auth `expires_at`, seconds since the UNIX epoch, in milliseconds.
fn seconds_to_ms(expires_at: i64) -> u64 {
    u64::try_from(expires_at).unwrap_or(0).saturating_mul(1000)
}

/// Formats a `RepositoryId` as a UCS Auth resource identifier.
#[lore_macro::test_pub]
fn resource_id(repository: RepositoryId) -> String {
    format!("urc-{repository}")
}

/// How long a shared channel may go unused before a call opens a new one in its place, so that no
/// call waits on a connection that died while idle.
const CHANNEL_IDLE_LIMIT: Duration = Duration::from_secs(60);

/// A channel calls share, its generation, and when a call last took it.
struct SharedChannel {
    channel: Channel,
    generation: u64,
    used: Instant,
}

/// Monotonic generation assigned to each new [`SharedChannel`].
static NEXT_CHANNEL_GENERATION: AtomicU64 = AtomicU64::new(1);

/// The channel to each service this process has reached through [`shared_channel`], by URL.
static CHANNELS: LazyLock<Mutex<HashMap<String, SharedChannel>>> = LazyLock::new(Default::default);

/// Spawns a shared channel's tasks on the net runtime, outside the context of the call that first
/// dials: they are the process's, and outlive that call and its runtime.
#[derive(Clone, Copy)]
struct NetExecutor;

impl<F> hyper::rt::Executor<F> for NetExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, future: F) {
        lore_base::lore_spawn_net_nocontext!(future);
    }
}

/// A channel to the UCS Auth API endpoint at `auth_url` that dials on its first call, and again
/// whenever its connection drops.
fn lazy_channel(auth_url: &str) -> Result<Channel, ProtocolError> {
    let endpoint = crate::grpc::with_keep_alive(
        tonic::transport::Endpoint::new(crate::uds::channel_uri(grpc_endpoint(auth_url)))
            .map_err(|e| ProtocolError::internal(format!("invalid auth endpoint: {e}")))?,
    )
    .connect_timeout(crate::grpc::CONNECT_TIMEOUT)
    .executor(NetExecutor);
    Ok(match crate::uds::route() {
        Some(path) => endpoint.connect_with_connector_lazy(crate::uds::SocketConnector::new(path)),
        None => endpoint.connect_lazy(),
    })
}

/// The channel to `url` this process shares, made on first use and after [`CHANNEL_IDLE_LIMIT`]
/// unused, with its generation. Calls on it share one connection. Drops the channels idle past
/// that limit, so that it holds only the URLs in recent use.
fn shared_channel(url: &str) -> Result<(Channel, u64), ProtocolError> {
    let mut channels = CHANNELS.lock();
    channels.retain(|_, shared| shared.used.elapsed() < CHANNEL_IDLE_LIMIT);
    if let Some(shared) = channels.get_mut(url) {
        shared.used = Instant::now();
        return Ok((shared.channel.clone(), shared.generation));
    }
    let channel = lazy_channel(url)?;
    let generation = NEXT_CHANNEL_GENERATION.fetch_add(1, Ordering::Relaxed);
    channels.insert(
        url.to_string(),
        SharedChannel {
            channel: channel.clone(),
            generation,
            used: Instant::now(),
        },
    );
    Ok((channel, generation))
}

/// Whether `status` is a failure of the connection a call was given to, sent or not, rather than an
/// answer from the service or a failure to connect.
fn connection_broke(status: &tonic::Status) -> bool {
    crate::error::hyper_errors(status).next().is_some()
}

/// Runs `call` once on the channel to `url` this process shares. When the call fails with a hyper
/// error, removes the channel cached for `url` if it is still the one this call used, so that the
/// next call dials a new connection without evicting a newer channel dialed concurrently. A
/// channel hands calls to a connection until its dispatch task sees the connection close, and hyper
/// fails those calls unsent.
#[lore_macro::test_pub]
async fn once_on_shared_channel<T, Call, Fut>(
    url: &str,
    call: Call,
) -> Result<Result<T, tonic::Status>, ProtocolError>
where
    Call: FnOnce(Channel) -> Fut,
    Fut: Future<Output = Result<T, tonic::Status>>,
{
    let (channel, generation) = shared_channel(url)?;
    let answered = call(channel).await;
    if answered.as_ref().is_err_and(connection_broke) {
        let mut channels = CHANNELS.lock();
        if channels
            .get(url)
            .is_some_and(|shared| shared.generation == generation)
        {
            channels.remove(url);
        }
    }
    Ok(answered)
}

/// Runs `call` on the channel to `url` this process shares, and once more on a new connection when
/// the connection breaks while the call runs, for a call the service may receive twice.
pub(super) async fn on_shared_channel<T, Call, Fut>(
    url: &str,
    call: Call,
) -> Result<T, ProtocolError>
where
    Call: Fn(Channel) -> Fut,
    Fut: Future<Output = Result<T, tonic::Status>>,
{
    match once_on_shared_channel(url, &call).await? {
        Err(status) if connection_broke(&status) => {}
        answered => return Ok(answered?),
    }
    Ok(once_on_shared_channel(url, call).await??)
}

#[cfg(feature = "test-util")]
pub mod test_util {
    /// Whether this process caches a channel to `url`.
    pub fn caches_channel(url: &str) -> bool {
        super::CHANNELS.lock().contains_key(url)
    }
}

/// A UCS Auth API client on `channel`, with the correlation ID interceptor.
fn client(
    channel: Channel,
) -> UrcAuthApiClient<InterceptedService<Channel, CorrelationInterceptor>> {
    UrcAuthApiClient::with_interceptor(channel, CorrelationInterceptor)
}

/// The authorization header presenting `token`.
pub(super) fn bearer(token: &str) -> Result<MetadataValue<Ascii>, ProtocolError> {
    let mut header: MetadataValue<Ascii> = format!("Bearer {token}")
        .parse()
        .map_err(|e| ProtocolError::internal(format!("invalid metadata value: {e}")))?;
    header.set_sensitive(true);
    Ok(header)
}

/// A gRPC request for `message`, presenting `bearer`.
pub(super) fn authorized<T>(message: T, bearer: &MetadataValue<Ascii>) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .append("authorization", bearer.clone());
    request
}

/// Authentication and user service over the UCS Auth API gRPC service.
///
/// All `lore_proto::auth` imports are confined to this module.
///
/// The `correlation_id` parameter on trait methods is not used directly --
/// correlation IDs are injected into gRPC requests by `CorrelationInterceptor`,
/// which reads from the ambient context. Non-gRPC implementations
/// would use the parameter instead.
#[derive(Default)]
pub struct UcsAuthentication;

#[async_trait]
impl Authentication for UcsAuthentication {
    async fn start_auth_session(
        &self,
        auth_url: &str,
        client_state: &str,
        _correlation_id: &str,
    ) -> Result<AuthSession, ProtocolError> {
        let request = StartAuthSessionRequest {
            client_state: client_state.to_string(),
        };
        // Sent once, so that a broken connection does not start two sessions.
        let session = once_on_shared_channel(auth_url, |channel| async move {
            client(channel).start_auth_session(request).await
        })
        .await??
        .into_inner();
        Ok(AuthSession {
            session_code: session.session_code,
            login_url: session.login_url,
            user_code: String::new(),
            interval: SESSION_POLL_INTERVAL,
            expires_in: SESSION_LIFETIME,
        })
    }

    async fn poll_auth_session(
        &self,
        auth_url: &str,
        client_state: &str,
        session_code: &str,
        _correlation_id: &str,
    ) -> Result<AuthSessionPoll, ProtocolError> {
        let session = on_shared_channel(auth_url, |channel| async move {
            let request = GetAuthSessionRequest {
                client_state: client_state.to_string(),
                session_code: session_code.to_string(),
            };
            Ok(client(channel)
                .get_auth_session(request)
                .await?
                .into_inner())
        })
        .await?;

        match session.user_token {
            Some(token) => Ok(AuthSessionPoll::Complete(AuthenticationToken {
                token: token.user_token,
                user_id: token.user_id,
                user_name: token.user_name,
                expires_ms: seconds_to_ms(token.expires_at),
                lifetime_ms: None,
                // Populated by orchestration layer via JWT decode, not the proto response
                acceptable_root_domains: Vec::new(),
                refresh_token: None,
                refresh_expires_ms: 0,
                scope: None,
            })),
            None => Ok(AuthSessionPoll::Pending),
        }
    }

    async fn exchange_external_token(
        &self,
        auth_url: &str,
        token: &str,
        token_type: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        let request = ExchangeExternalTokenForUserTokenRequest {
            external_token: token.to_string(),
            token_type: token_type.to_string(),
        };
        // Sent once, as a credential exchange the service may act on.
        let exchanged = once_on_shared_channel(auth_url, |channel| async move {
            client(channel)
                .exchange_external_token_for_user_token(request)
                .await
        })
        .await??
        .into_inner();

        let user_token = exchanged
            .user_token
            .ok_or_else(|| ProtocolError::internal("empty user token in exchange response"))?;

        Ok(AuthenticationToken {
            token: user_token.user_token,
            user_id: user_token.user_id,
            user_name: user_token.user_name,
            expires_ms: seconds_to_ms(user_token.expires_at),
            lifetime_ms: None,
            // Populated by orchestration layer via JWT decode, not the proto response
            acceptable_root_domains: Vec::new(),
            refresh_token: None,
            refresh_expires_ms: 0,
            scope: None,
        })
    }

    async fn authenticate_client(
        &self,
        _auth_url: &str,
        _client_id: &str,
        _client_secret: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        Err(ProtocolError::from(NotSupported {
            operation: "client credentials login against the gRPC auth service".to_string(),
        }))
    }

    async fn refresh_authentication(
        &self,
        _auth_url: &str,
        _refresh_token: &str,
        _correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError> {
        Err(ProtocolError::from(NotSupported {
            operation: "refresh_authentication".to_string(),
        }))
    }

    async fn revoke_refresh_token(
        &self,
        _auth_url: &str,
        _refresh_token: &str,
        _correlation_id: &str,
    ) -> Result<(), ProtocolError> {
        Err(ProtocolError::from(NotSupported {
            operation: "token revocation at the gRPC auth service".to_string(),
        }))
    }

    async fn exchange_for_repository(
        &self,
        auth_url: &str,
        authn_token: &str,
        repository: RepositoryId,
        correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError> {
        self.exchange_for_custom_resources(
            auth_url,
            authn_token,
            &[&resource_id(repository)],
            correlation_id,
        )
        .await
    }

    async fn exchange_for_custom_resources(
        &self,
        auth_url: &str,
        authn_token: &str,
        resource_ids: &[&str],
        _correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError> {
        super::require_custom_resources(resource_ids)?;
        let bearer = bearer(authn_token)?;
        let exchanged = on_shared_channel(auth_url, |channel| async {
            let request = authorized(
                ExchangeUserTokenForMultiresourceTokenRequest {
                    resource_id: resource_ids.iter().map(|id| id.to_string()).collect(),
                    // Match the OIDC exchange contract: return a token for the authorized
                    // subset of requested resources and fail only if none are permitted.
                    allow_partial_resources: true,
                },
                &bearer,
            );
            Ok(client(channel)
                .exchange_user_token_for_multiresource_token(request)
                .await?
                .into_inner())
        })
        .await?;

        let token = exchanged
            .token
            .ok_or_else(|| ProtocolError::internal("empty token in exchange response"))?;

        Ok(AuthorizationToken {
            token: token.user_token,
            expires_ms: seconds_to_ms(token.expires_at),
            lifetime_ms: None,
            // Populated by orchestration layer via JWT decode, not the proto response
            acceptable_root_domains: Vec::new(),
        })
    }
}

#[async_trait]
impl UserService for UcsAuthentication {
    async fn get_user_info(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        user_ids: &[String],
        _correlation_id: &str,
    ) -> Result<Vec<ResolvedUser>, ProtocolError> {
        let bearer = bearer(authz_token)?;
        let info = on_shared_channel(user_url, |channel| async {
            let request = authorized(
                GetUserInfoRequest {
                    resource_id: resource_id(repository),
                    user_id: user_ids.to_vec(),
                },
                &bearer,
            );
            Ok(client(channel).get_user_info(request).await?.into_inner())
        })
        .await?;

        Ok(info
            .user_info
            .into_iter()
            .map(|u| ResolvedUser {
                user_id: u.user_id,
                user_name: u.display_name,
            })
            .collect())
    }

    async fn get_user_id(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        display_name: &str,
        _correlation_id: &str,
    ) -> Result<Option<ResolvedUser>, ProtocolError> {
        let bearer = bearer(authz_token)?;
        let found = on_shared_channel(user_url, |channel| async {
            let request = authorized(
                GetUserIdRequest {
                    resource_id: resource_id(repository),
                    user_display_name: display_name.to_string(),
                },
                &bearer,
            );
            Ok(client(channel).get_user_id(request).await?.into_inner())
        })
        .await?;

        Ok(found.user_info.map(|u| ResolvedUser {
            user_id: u.user_id,
            user_name: u.display_name,
        }))
    }
}
