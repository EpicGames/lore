// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-FileCopyrightText: 2026 wraith321
// SPDX-License-Identifier: MIT
mod admin_client;
pub mod causal_lock_client;
#[cfg(not(feature = "test-util"))]
mod environment_client;
#[cfg(feature = "test-util")]
pub mod environment_client;
#[cfg(not(feature = "test-util"))]
mod lock_client;
#[cfg(feature = "test-util")]
pub mod lock_client;
#[cfg(not(feature = "test-util"))]
mod repository_client;
#[cfg(feature = "test-util")]
pub mod repository_client;
#[cfg(not(feature = "test-util"))]
mod revision_client;
#[cfg(feature = "test-util")]
pub mod revision_client;
#[cfg(not(feature = "test-util"))]
mod storage_client;
#[cfg(feature = "test-util")]
pub mod storage_client;
#[cfg(not(feature = "test-util"))]
mod tcp;
#[cfg(feature = "test-util")]
pub mod tcp;

use std::collections::HashMap;
use std::error::Error;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use dashmap::DashMap;
use futures::future::BoxFuture;
use http::header::AUTHORIZATION;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::AddressNotFound;
use lore_base::error::Cancelled;
use lore_base::lore_debug;
use lore_base::lore_info;
use lore_base::lore_trace;
use lore_base::types::*;
use lore_error_set::prelude::*;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tonic::Status;
use tonic::body::Body;
use tonic::codegen::InterceptedService;
use tonic::metadata::MetadataValue;
use tonic::service::Interceptor;
use tonic::transport::Endpoint;
use tower::Layer;
use tower::Service;
use tower::ServiceBuilder;
use url::Url;

use crate::auth::AuthEndpoint;
use crate::auth::exchange::auth_exchange;
use crate::auth::exchange::auth_exchange_custom_resource;
use crate::auth::exchange::try_auth_exchange;
use crate::connection::Connection;
use crate::connection::RECONNECT_MAX_ATTEMPTS;
use crate::connection::RECONNECT_MAX_DELAY;
use crate::connection::RECONNECT_START_DELAY;
use crate::connection::SuppliedCredentials;
use crate::connection::authenticates_server;
use crate::error::BranchCreateError;
use crate::error::BranchPushError;
use crate::error::CausalLockError;
use crate::error::OriginalLockError;
use crate::error::ProtocolError;
use crate::error::RepositoryRenameError;
use crate::error::ScopeRequestError;
use crate::tls::grpc_client_tls_config;
use crate::traits::*;
use crate::types::*;

// gRPC request metadata key for repo/partition IDs. Note: these keys are required to have
// "-bin" at the end since they store binary data. It's a gRPC thing.
pub const PARTITION_ID_KEY: &str = "lore-partition-bin";
pub const REPOSITORY_ID_KEY: &str = "urc-repository-id-bin";

// TODO(mjansson): This needs to be configurable, URC source should not be Epic specific
pub const CORRELATION_ID_HEADER: &str = "x-epic-correlation-id";
pub const REVISION_LIST_STRATEGY_HEADER: &str = "x-lore-revision-list-strategy";

const RETRY_START_BACKOFF_MS: u64 = 50;
const RETRY_MAX_BACKOFF_MS: u64 = 10_000;
const RETRY_MAX_ATTEMPTS: usize = 60;
/// How long the transport connect of a gRPC connection may take: the TCP connect, or the connect
/// to the socket `LORE_UDS_SOCKET` names. With `LORE_TCP_ZERO_LINGER` set and no socket named, it
/// bounds the name lookup, the TCP connect and the TLS handshake together
/// ([`tcp::ZeroLingerConnector`]).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a whole gRPC connect attempt may take: the name lookup, the transport connect, the TLS
/// handshake and the HTTP/2 handshake together.
#[lore_macro::test_pub]
pub(crate) const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// The ladder a gRPC call that the remote throttles waits on between its attempts.
pub fn grpc_retry() -> crate::util::Retry {
    crate::util::retry(
        RETRY_START_BACKOFF_MS,
        RETRY_MAX_BACKOFF_MS,
        RETRY_MAX_ATTEMPTS,
    )
}

#[derive(Default)]
pub struct GRPCAuth {
    pub remote_domain: String,
    pub authentication_token: String,
    pub authorization_token: String,
    pub refresher: Option<JoinHandle<()>>,
}

impl GRPCAuth {
    fn from_tokens(
        auth_endpoint: &AuthEndpoint,
        remote_domain: String,
        (authentication_token, authorization_token, resolved_identity): (String, String, String),
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
        rotated: tokio::sync::watch::Receiver<u64>,
    ) -> Arc<parking_lot::RwLock<Self>> {
        let auth = Arc::new(parking_lot::RwLock::new(GRPCAuth {
            remote_domain: remote_domain.clone(),
            authentication_token,
            authorization_token,
            refresher: None,
        }));

        let auth_ref = Arc::downgrade(&auth);
        let refresher = Some(lore_base::runtime::outside_call(|| {
            lore_base::lore_spawn_net!(grpc_auth_refresher(
                auth_ref,
                auth_endpoint.clone(),
                remote_domain,
                resolved_identity,
                repository,
                credentials.clone(),
                rotated,
            ))
        }));

        {
            let mut auth = auth.write();
            auth.refresher = refresher;
        }

        auth
    }

    async fn new(
        auth_endpoint: &AuthEndpoint,
        remote_domain: &str,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Arc<parking_lot::RwLock<Self>> {
        let remote_domain = remote_domain.to_string();
        // Read the credentials and take the rotation signal in one step: a
        // rotation landing during the exchange below has to stay pending, or the
        // tokens derived here would stand until the next scheduled refresh.
        let ((identity_token, access_token), rotated) = credentials.tokens_and_signal();

        let tokens = auth_exchange(
            auth_endpoint,
            &remote_domain,
            identity,
            repository,
            &identity_token,
            &access_token,
        )
        .await;

        Self::from_tokens(
            auth_endpoint,
            remote_domain,
            tokens,
            repository,
            credentials,
            rotated,
        )
    }

    async fn try_new(
        auth_endpoint: &AuthEndpoint,
        remote_domain: &str,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<parking_lot::RwLock<Self>>, ProtocolError> {
        let remote_domain = remote_domain.to_string();
        let ((identity_token, access_token), rotated) = credentials.tokens_and_signal();

        let tokens = try_auth_exchange(
            auth_endpoint,
            &remote_domain,
            identity,
            repository,
            &identity_token,
            &access_token,
        )
        .await
        .forward::<ProtocolError>("exchanging repository authorization")?;

        Ok(Self::from_tokens(
            auth_endpoint,
            remote_domain,
            tokens,
            repository,
            credentials,
            rotated,
        ))
    }

    /// Builds a `GRPCAuth` whose authorization token is scoped to an arbitrary
    /// caller-supplied resource identifier. Used for endpoints whose authz
    /// model is not repository-based.
    async fn new_for_custom_resource(
        auth_endpoint: &AuthEndpoint,
        remote_domain: &str,
        identity: &str,
        resource_id: &str,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Arc<parking_lot::RwLock<Self>> {
        let remote_domain = remote_domain.to_string();
        // Read the credentials and take the rotation signal in one step: a
        // rotation landing during the exchange below has to stay pending, or the
        // tokens derived here would stand until the next scheduled refresh.
        let ((identity_token, access_token), rotated) = credentials.tokens_and_signal();

        let (authentication_token, authorization_token, resolved_identity) =
            auth_exchange_custom_resource(
                auth_endpoint,
                &remote_domain,
                identity,
                resource_id,
                &identity_token,
                &access_token,
            )
            .await;

        let auth = Arc::new(parking_lot::RwLock::new(GRPCAuth {
            remote_domain: remote_domain.clone(),
            authentication_token,
            authorization_token,
            refresher: None,
        }));

        let auth_ref = Arc::downgrade(&auth);
        let refresher = Some(lore_base::runtime::outside_call(|| {
            lore_base::lore_spawn_net!(grpc_auth_refresher_custom_resource(
                auth_ref,
                auth_endpoint.clone(),
                remote_domain,
                resolved_identity,
                resource_id.to_string(),
                credentials.clone(),
                rotated,
            ))
        }));

        {
            let mut auth = auth.write();
            auth.refresher = refresher;
        }

        auth
    }
}

type GRPCAuthRef = Arc<parking_lot::RwLock<GRPCAuth>>;

/// How long a refresher waits before re-deriving its tokens, absent a rotation.
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Waits for the next refresh: the interval, or a rotation if one lands first.
///
/// The tokens a service client presents live in its `GRPCAuth`, which only a
/// refresher writes, and the interceptor reads them at request time. Waiting out
/// the interval after a caller supplies a replacement would leave every request
/// in between carrying the credential that was just replaced -- so a rotation
/// cuts the wait short and the tokens are re-derived at once.
async fn await_refresh(rotated: &mut tokio::sync::watch::Receiver<u64>) {
    tokio::select! {
        () = tokio::time::sleep(REFRESH_INTERVAL) => {}
        result = rotated.changed() => {
            if result.is_err() {
                // Unreachable: the refresher owns an `Arc` of the credentials the
                // sender lives in, so it cannot be dropped first. Waiting out the
                // interval anyway, because returning here would turn a closed
                // channel into a busy loop if that ever stopped holding.
                tokio::time::sleep(REFRESH_INTERVAL).await;
            } else {
                lore_debug!("Credentials replaced, refreshing the authorization now");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn grpc_auth_refresher(
    auth: Weak<parking_lot::RwLock<GRPCAuth>>,
    auth_endpoint: AuthEndpoint,
    remote_domain: String,
    identity: String,
    repository: RepositoryId,
    credentials: Arc<SuppliedCredentials>,
    mut rotated: tokio::sync::watch::Receiver<u64>,
) {
    loop {
        await_refresh(&mut rotated).await;

        // Check if connection is still used
        let Some(auth) = auth.upgrade() else {
            return;
        };

        let (identity_token, access_token) = credentials.tokens();
        let (authentication_token, authorization_token, _) = auth_exchange(
            &auth_endpoint,
            &remote_domain,
            &identity,
            repository,
            &identity_token,
            &access_token,
        )
        .await;

        let mut auth = auth.write();
        auth.authentication_token = authentication_token;
        auth.authorization_token = authorization_token;
    }
}

#[allow(clippy::too_many_arguments)]
async fn grpc_auth_refresher_custom_resource(
    auth: Weak<parking_lot::RwLock<GRPCAuth>>,
    auth_endpoint: AuthEndpoint,
    remote_domain: String,
    identity: String,
    resource_id: String,
    credentials: Arc<SuppliedCredentials>,
    mut rotated: tokio::sync::watch::Receiver<u64>,
) {
    loop {
        await_refresh(&mut rotated).await;

        let Some(auth) = auth.upgrade() else {
            return;
        };

        let (identity_token, access_token) = credentials.tokens();
        let (authentication_token, authorization_token, _) = auth_exchange_custom_resource(
            &auth_endpoint,
            &remote_domain,
            &identity,
            &resource_id,
            &identity_token,
            &access_token,
        )
        .await;

        let mut auth = auth.write();
        auth.authentication_token = authentication_token;
        auth.authorization_token = authorization_token;
    }
}

pub fn inject_correlation_id(request: &mut tonic::Request<()>) -> Result<(), tonic::Status> {
    // In lore-transport, correlation_id is no longer available from ExecutionContext.
    // The correlation ID injection is now a no-op at this layer.
    // The caller (lore-core) can inject it if needed via a custom interceptor.
    let _ = request;
    Ok(())
}

pub fn inject_authorization(
    request: &mut tonic::Request<()>,
    token: &str,
) -> Result<(), tonic::Status> {
    if token.is_empty() {
        return Ok(());
    }
    let mut value = MetadataValue::from_str(&format!("Bearer {token}"))
        .map_err(|err| tonic::Status::failed_precondition(err.to_string()))?;
    value.set_sensitive(true);
    request.metadata_mut().insert(AUTHORIZATION.as_str(), value);
    Ok(())
}

pub fn inject_repository(
    request: &mut tonic::Request<()>,
    repository: RepositoryId,
) -> Result<(), tonic::Status> {
    if repository.is_zero() {
        return Ok(());
    }
    let value = MetadataValue::from_bytes(repository.data());
    request
        .metadata_mut()
        .append_bin(PARTITION_ID_KEY, value.clone());
    request.metadata_mut().append_bin(REPOSITORY_ID_KEY, value);

    Ok(())
}

#[derive(Clone)]
pub struct CorrelationInterceptor;

impl Interceptor for CorrelationInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        inject_correlation_id(&mut request)?;
        Ok(request)
    }
}

/// Sends the authentication token, or the authorization token when there is none, as when the
/// caller supplied only an access token.
#[derive(Clone)]
pub struct AuthnInterceptor {
    pub auth: Arc<parking_lot::RwLock<GRPCAuth>>,
}

impl Interceptor for AuthnInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        inject_correlation_id(&mut request)?;
        let auth = self.auth.read();
        let token = if auth.authentication_token.is_empty() {
            auth.authorization_token.as_str()
        } else {
            auth.authentication_token.as_str()
        };
        inject_authorization(&mut request, token)?;
        Ok(request)
    }
}

#[derive(Clone)]
pub struct AuthzInterceptor {
    pub repository: RepositoryId,
    pub auth: Arc<parking_lot::RwLock<GRPCAuth>>,
}

impl Interceptor for AuthzInterceptor {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        inject_correlation_id(&mut request)?;
        inject_authorization(&mut request, self.auth.read().authorization_token.as_str())?;
        inject_repository(&mut request, self.repository)?;
        Ok(request)
    }
}

#[derive(Clone, Debug)]
pub struct RequestLoggerService<S> {
    inner: S,
}

impl<S> Service<http::Request<Body>> for RequestLoggerService<S>
where
    S: Service<http::Request<Body>> + Send + Sync + Clone + 'static,
    S::Error: Error + Send + Sync + 'static,
    S::Future: Send,
    S::Response: std::fmt::Debug,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut core::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            lore_trace!("gRPC request: {req:?}");
            let start = Instant::now();
            let result = inner.call(req).await;
            let elapsed = start.elapsed().as_millis();
            match &result {
                Ok(response) => {
                    lore_debug!("gRPC response: {response:?} ({elapsed} ms)");
                }
                Err(err) => {
                    lore_debug!("gRPC failure: {err:?} ({elapsed} ms)");
                }
            }
            result
        })
    }
}

pub struct RequestLoggerLayer {}
impl<S> Layer<S> for RequestLoggerLayer
where
    S: Service<http::Request<Body>>,
{
    type Service = RequestLoggerService<S>;

    fn layer(&self, service: S) -> Self::Service {
        RequestLoggerService { inner: service }
    }
}

pub type Channel = RequestLoggerService<tonic::transport::Channel>;
pub type UnauthenticatedService = InterceptedService<Channel, CorrelationInterceptor>;
pub type AuthenticatedService = InterceptedService<Channel, AuthnInterceptor>;
pub type AuthorizedService = InterceptedService<Channel, AuthzInterceptor>;

const GRPC_PORT_DEFAULT: u16 = 41337;
const GRPCS_PORT_DEFAULT: u16 = 443;

type AuthUrl = String;
type UserIdentity = String;
type ResourceId = String;
/// Whether the authorization was obtained from credentials a caller supplied.
/// Keyed on for the same reason the connection is: a call that supplies none
/// must not be handed authorization obtained from another call's credential,
/// and vice versa. See `lore_transport::connection::FromSuppliedCredentials`.
type FromSuppliedCredentials = bool;

type AuthCacheKey = (
    AuthUrl,
    UserIdentity,
    ResourceId,
    FromSuppliedCredentials,
    crate::connection::CredentialStore,
);

#[lore_macro::test_pub]
pub struct GRPCConnection {
    connection: Weak<Connection>,
    remote_url: Url,
    channel: parking_lot::RwLock<Channel>,
    auth: DashMap<AuthCacheKey, GRPCAuthRef>,
    reconnect: AtomicU32,
    reconnector: Semaphore,
}

impl GRPCConnection {
    /// Build a connection around an already-established channel, for tests that drive a
    /// storage client against a local server without going through the connect path.
    #[cfg(feature = "test-util")]
    pub fn for_test(remote_url: Url, channel: Channel) -> Self {
        Self {
            connection: Weak::new(),
            remote_url,
            channel: parking_lot::RwLock::new(channel),
            auth: DashMap::new(),
            reconnect: AtomicU32::new(1),
            reconnector: Semaphore::new(1),
        }
    }

    #[cfg(feature = "test-util")]
    pub fn reconnect_epoch(&self) -> u32 {
        self.reconnect.load(Ordering::Relaxed)
    }

    pub fn channel(&self) -> Channel {
        self.channel.read().clone()
    }

    fn auth_cache_key(
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        resource: String,
        credentials: &SuppliedCredentials,
    ) -> AuthCacheKey {
        (
            auth_endpoint.url.clone(),
            identity.to_string(),
            resource,
            credentials.from_supplied_credentials(),
            crate::connection::credential_store(),
        )
    }

    /// Obtains authorization for `repository`, returning the exchange failure rather than caching
    /// an empty token.
    ///
    /// A cached entry with an empty authorization token on an authenticated endpoint is treated as
    /// a miss and exchanged again.
    pub async fn try_repository_authz(
        &self,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Result<GRPCAuthRef, ProtocolError> {
        let key =
            Self::auth_cache_key(auth_endpoint, identity, repository.to_string(), credentials);

        if let Some(auth) = self.auth.get(&key) {
            let needs_authz = !auth_endpoint.is_none() && !repository.is_zero();
            let has_authz = !auth.read().authorization_token.is_empty();
            if !needs_authz || has_authz {
                return Ok(auth.clone());
            }
        }

        let auth = GRPCAuth::try_new(
            auth_endpoint,
            self.remote_url.host_str().unwrap_or_default(),
            identity,
            repository,
            credentials,
        )
        .await?;

        self.auth.insert(key, auth.clone());
        Ok(auth)
    }

    pub fn repository_authz(
        &self,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> impl Future<Output = GRPCAuthRef> {
        /// The body of [`GRPCConnection::repository_authz`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn repository_authz(
            this: &GRPCConnection,
            auth_endpoint: &AuthEndpoint,
            identity: &str,
            repository: RepositoryId,
            credentials: &Arc<SuppliedCredentials>,
        ) -> GRPCAuthRef {
            let key = GRPCConnection::auth_cache_key(
                auth_endpoint,
                identity,
                repository.to_string(),
                credentials,
            );

            if let Some(auth) = this.auth.get(&key) {
                return auth.clone();
            }

            let auth = GRPCAuth::new(
                auth_endpoint,
                this.remote_url.host_str().unwrap_or_default(),
                identity,
                repository,
                credentials,
            )
            .await;

            this.auth.insert(key, auth.clone());
            auth
        }
        repository_authz(self, auth_endpoint, identity, repository, credentials)
    }

    /// Obtains auth for a non-repository resource. The caller-supplied
    /// `resource` string is passed verbatim to the auth backend, scoping the
    /// resulting authorization token to that resource. The same string keys
    /// the connection-local cache.
    pub async fn custom_resource_authz(
        &self,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        resource: &str,
        credentials: &Arc<SuppliedCredentials>,
    ) -> GRPCAuthRef {
        let key = Self::auth_cache_key(auth_endpoint, identity, resource.to_string(), credentials);

        if let Some(auth) = self.auth.get(&key) {
            return auth.clone();
        }

        let auth = GRPCAuth::new_for_custom_resource(
            auth_endpoint,
            self.remote_url.host_str().unwrap_or_default(),
            identity,
            resource,
            credentials,
        )
        .await;

        self.auth.insert(key, auth.clone());
        auth
    }

    /// Replaces the channel of epoch `reconnect_id` with a new one, or answers the one another
    /// caller replaced it with, waiting for the reconnect permit and between attempts to their end.
    pub async fn reconnect(&self, reconnect_id: u32) -> Result<Channel, ProtocolError> {
        self.reconnect_waiting::<ToItsEnd>(reconnect_id).await
    }

    /// [`Self::reconnect`], with its wait for the reconnect permit and its waits between attempts
    /// made as `W` makes them.
    async fn reconnect_waiting<W: ReconnectWait>(
        &self,
        reconnect_id: u32,
    ) -> Result<Channel, ProtocolError> {
        let _permit = W::wait(self.reconnector.acquire()).await?;

        let current_reconnect_id = self.reconnect.load(Ordering::Relaxed);
        if current_reconnect_id == 0 {
            // Reconnection failed, give up
            return Err(ProtocolError::from(lore_base::error::Disconnected));
        }
        if current_reconnect_id > reconnect_id {
            // Something else completed the reconnection already
            return Ok(self.channel());
        }

        let mut retry_count = 1;
        let mut retry = crate::util::retry(
            RECONNECT_START_DELAY,
            RECONNECT_MAX_DELAY,
            RECONNECT_MAX_ATTEMPTS,
        );

        loop {
            lore_info!(
                "Reconnecting to {} attempt {} / {}",
                self.remote_url,
                retry_count,
                RECONNECT_MAX_ATTEMPTS
            );

            let start = Instant::now();

            match connect_to_endpoint(self.remote_url.as_str()).await {
                Ok(channel) => {
                    let new_reconnect_id = 1 + self.reconnect.fetch_add(1, Ordering::Relaxed);

                    lore_debug!(
                        "gRPC reconnection to {} complete in {}ms ({reconnect_id} -> {new_reconnect_id})",
                        self.remote_url,
                        start.elapsed().as_millis()
                    );

                    {
                        let mut lock = self.channel.write();
                        *lock = channel.clone();
                    }

                    lore_info!("Reconnected to {}", self.remote_url);

                    return Ok(channel);
                }
                Err(err) => {
                    lore_debug!("Reconnect attempt failed: {err}");
                    if !W::wait(retry.wait()).await? {
                        lore_debug!("Reconnect attempts exhausted, giving up");
                        // Indicate that any pending commands entering this flow should give up
                        self.reconnect.store(0, Ordering::Relaxed);
                        if let Some(connection) = self.connection.upgrade() {
                            connection.stale.store(true, Ordering::Relaxed);
                        }
                        return Err(err);
                    }
                }
            }

            retry_count += 1;
        }
    }
}

/// How [`GRPCConnection::reconnect_waiting`] waits for the reconnect permit and between attempts,
/// the waits of a reconnect that hold nothing part way.
trait ReconnectWait {
    /// `wait`, run as the reconnect waits.
    #[cfg_attr(feature = "test-util", track_caller)]
    fn wait<F: Future + Send>(wait: F)
    -> impl Future<Output = Result<F::Output, Cancelled>> + Send;
}

/// A reconnect wait that runs to its end.
struct ToItsEnd;

impl ReconnectWait for ToItsEnd {
    fn wait<F: Future + Send>(
        wait: F,
    ) -> impl Future<Output = Result<F::Output, Cancelled>> + Send {
        futures::FutureExt::map(wait, Ok)
    }
}

/// A reconnect wait that gives way to a cancel of the current call, as [`unless_cancelled`] does,
/// with `Cancelled`. A connect attempt in flight runs to its end first, up to
/// [`CONNECT_ATTEMPT_TIMEOUT`], and where it connects, the reconnect answers its channel.
struct GivingWay;

impl ReconnectWait for GivingWay {
    fn wait<F: Future + Send>(
        wait: F,
    ) -> impl Future<Output = Result<F::Output, Cancelled>> + Send {
        unless_cancelled(wait)
    }
}

#[allow(clippy::type_complexity)]
static CONNECTION_MAP: OnceLock<Mutex<Option<HashMap<String, Arc<RwLock<Weak<GRPCConnection>>>>>>> =
    OnceLock::new();

async fn lock_connection(remote_url: &Url) -> Arc<RwLock<Weak<GRPCConnection>>> {
    let remote_url = remote_url.to_string();
    let mut map = CONNECTION_MAP.get_or_init(|| Mutex::new(None)).lock().await;
    if map.is_none() {
        map.replace(HashMap::new());
    }
    let map = map.as_mut().unwrap();
    if let Some(connection) = map.get(&remote_url) {
        return connection.clone();
    }

    let connection = Arc::new(RwLock::new(Weak::new()));
    map.insert(remote_url, connection.clone());

    connection
}

const HTTP2_KEEP_ALIVE_INTERVAL: u64 = 30;
const HTTP2_KEEP_ALIVE_TIMEOUT: u64 = 20;

/// `endpoint` with HTTP/2 keep-alive pings, so a connection that has died without closing fails
/// the requests on it rather than holding them.
pub(crate) fn with_keep_alive(endpoint: Endpoint) -> Endpoint {
    let keep_alive_interval = std::env::var("LORE_HTTP2_KEEP_ALIVE_INTERVAL")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(HTTP2_KEEP_ALIVE_INTERVAL);
    let keep_alive_timeout = std::env::var("LORE_HTTP2_KEEP_ALIVE_TIMEOUT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(HTTP2_KEEP_ALIVE_TIMEOUT);
    endpoint
        .http2_keep_alive_interval(Duration::from_secs(keep_alive_interval))
        .keep_alive_timeout(Duration::from_secs(keep_alive_timeout))
}

/// Opens a channel to `remote`. The name lookup, the transport connect, the TLS handshake and the
/// HTTP/2 handshake together take at most [`CONNECT_ATTEMPT_TIMEOUT`], and the transport connect
/// at most [`CONNECT_TIMEOUT`] (see its documentation), in a net-runtime task that ends itself at
/// the whole limit and is joined; a remote not reached within it fails as `Disconnected`.
async fn connect_to_endpoint(remote: &str) -> Result<Channel, ProtocolError> {
    let mut endpoint = with_keep_alive(
        tonic::transport::Channel::from_shared(crate::uds::channel_uri(remote.to_string()))
            .internal_with(|| format!("connect: {remote}"))?,
    );

    if endpoint.uri().scheme_str() == Some("https") {
        endpoint = endpoint
            .tls_config(grpc_client_tls_config())
            .internal_with(|| format!("configuring TLS for {remote}"))?;
    }
    let user_agent = crate::user_agent();
    endpoint = endpoint
        .user_agent(user_agent)
        .internal_with(|| format!("setting user agent for {remote}"))?;

    lore_trace!("Set user agent to {user_agent}");

    endpoint = endpoint.connect_timeout(CONNECT_TIMEOUT);

    // Connect from a net-runtime task so the hyper/h2 driver tasks the
    // connection spawns are bound to the net runtime, isolated from compute and
    // file-I/O continuations on the core runtime.
    let channel = match lore_base::lore_spawn_net!(connect_channel_within_limit(endpoint))
        .await
        .internal_with(|| format!("gRPC connection task to {remote}"))?
    {
        Ok(Ok(channel)) => channel,
        Ok(Err(err)) => return Err(unreached(remote, &err)),
        Err(elapsed) => return Err(unreached(remote, &elapsed)),
    };

    let channel = ServiceBuilder::new()
        .layer(RequestLoggerLayer {})
        .service(channel);

    Ok(channel)
}

/// The channel [`connect_channel`] opens over `endpoint`, or `Elapsed` once the bound
/// [`connect_attempt_timeout`] gives has passed. The timer is made at the first poll, on the runtime that
/// polls it, and `endpoint` is held only until then.
fn connect_channel_within_limit(
    endpoint: tonic::transport::Endpoint,
) -> impl Future<
    Output = Result<
        Result<tonic::transport::Channel, tonic::transport::Error>,
        tokio::time::error::Elapsed,
    >,
> + Send
+ 'static {
    let bound = connect_attempt_timeout(&endpoint);
    futures::FutureExt::flatten(futures::future::lazy(move |_| {
        tokio::time::timeout(bound, connect_channel(endpoint))
    }))
}

/// How long a connect attempt to `endpoint` may take: [`CONNECT_ATTEMPT_TIMEOUT`], or the bound a
/// test set for its port.
fn connect_attempt_timeout(endpoint: &Endpoint) -> Duration {
    #[cfg(feature = "test-util")]
    if let Some(bound) = test_util::connect_attempt_timeout(endpoint.uri().port_u16()) {
        return bound;
    }
    let _ = endpoint;
    CONNECT_ATTEMPT_TIMEOUT
}

/// Connects `endpoint` through the socket the process names, or over the network where it names
/// none, with [`tcp::ZeroLingerConnector`] where the process asks for it ([`tcp::zero_linger`]).
#[lore_macro::test_pub]
async fn connect_channel(
    endpoint: tonic::transport::Endpoint,
) -> Result<tonic::transport::Channel, tonic::transport::Error> {
    match crate::uds::route() {
        Some(path) => {
            endpoint
                .connect_with_connector(crate::uds::SocketConnector::new(path))
                .await
        }
        None if tcp::zero_linger() => {
            endpoint
                .connect_with_connector(tcp::ZeroLingerConnector::new(&endpoint))
                .await
        }
        None => endpoint.connect().await,
    }
}

/// A channel to `endpoint` that connects at its first call, and again whenever its connection
/// drops, as [`connect_channel`] connects.
#[lore_macro::test_pub]
pub(crate) fn connect_channel_lazy(
    endpoint: tonic::transport::Endpoint,
) -> tonic::transport::Channel {
    match crate::uds::route() {
        Some(path) => endpoint.connect_with_connector_lazy(crate::uds::SocketConnector::new(path)),
        None if tcp::zero_linger() => {
            endpoint.connect_with_connector_lazy(tcp::ZeroLingerConnector::new(&endpoint))
        }
        None => endpoint.connect_lazy(),
    }
}

/// `Disconnected`, so the reconnect paths engage, for `remote` not reached for `reason`, which the
/// trace keeps.
fn unreached(remote: &str, reason: &dyn std::fmt::Display) -> ProtocolError {
    let mut disconnected = ProtocolError::from(lore_base::error::Disconnected);
    disconnected.push_context(format!("gRPC connection to {remote} failed: {reason}"));
    disconnected
}

#[cfg_attr(debug_assertions, inline(never))]
pub async fn connect(
    connection: Weak<Connection>,
    remote_url: &str,
    reuse: bool,
) -> Result<Arc<GRPCConnection>, ProtocolError> {
    let parsed_url =
        Url::parse(remote_url).internal_with(|| format!("remote {remote_url} is invalid"))?;

    let host = parsed_url
        .host_str()
        .ok_or_else(|| ProtocolError::internal(format!("remote {remote_url} is invalid")))?;

    let (scheme, default_port) = if authenticates_server(&parsed_url) {
        ("https", GRPCS_PORT_DEFAULT)
    } else {
        ("http", GRPC_PORT_DEFAULT)
    };

    // Use the LORE_GRPC_PORT env var as a temporary way to support
    // TLS-terminated LBs listening on a separate port in deployments
    let port = std::env::var("LORE_GRPC_PORT")
        .unwrap_or(parsed_url.port().unwrap_or(default_port).to_string());

    let remote = Url::parse(&format!("{scheme}://{host}:{port}"))
        .internal_with(|| format!("remote {remote_url} is invalid"))?;

    let map_lock = lock_connection(&remote).await;
    let connection_lock = if reuse {
        let lock = map_lock.write().await;
        if let Some(connection) = lock.upgrade()
            && connection.reconnect.load(Ordering::Relaxed) > 0
        {
            lore_trace!("gRPC reusing previous connection: {remote}");
            return Ok(connection);
        }
        lore_trace!("gRPC found no previous valid connection: {remote}");
        Some(lock)
    } else {
        lore_trace!("gRPC unique connection: {remote}");
        None
    };

    lore_debug!("gRPC connecting: {remote}");

    let start = Instant::now();
    let channel = connect_to_endpoint(remote.as_str()).await?;

    lore_debug!(
        "gRPC connected in {}ms: {remote}",
        start.elapsed().as_millis()
    );

    let connection = Arc::new(GRPCConnection {
        connection,
        remote_url: remote,
        channel: parking_lot::RwLock::new(channel),
        auth: DashMap::new(),
        reconnect: AtomicU32::new(1),
        reconnector: Semaphore::new(1),
    });

    if let Some(mut lock) = connection_lock {
        *lock = Arc::downgrade(&connection);
        lore_trace!("Stored established gRPC connection");
    }

    Ok(connection)
}

/// Encode a missing address as `FAILED_PRECONDITION` carrying it in the status
/// details.
///
/// The code states that the request cannot be served in the peer's current
/// state, leaving `NOT_FOUND` to name an absent object alone. The details carry
/// the address, which [`address_not_found_details`] reads back.
pub fn address_not_found_status(error: &AddressNotFound, message: impl Into<String>) -> Status {
    Status::with_details(
        tonic::Code::FailedPrecondition,
        message,
        Bytes::copy_from_slice(&error.address),
    )
}

/// Recover the address a peer attached with [`address_not_found_status`].
///
/// Details of any other length read as absent, so an address is reconstructed
/// only from one this side can name in full.
pub(crate) fn address_not_found_details(status: &Status) -> Option<AddressNotFound> {
    Some(AddressNotFound {
        address: status.details().try_into().ok()?,
    })
}

/// Encode a refusal of a branch push onto `latest`, the branch latest that refuses it, as
/// `FAILED_PRECONDITION` carrying `latest` in the status details: a push that isn't a fast-forward
/// of `latest`, or a fast-forward merge onto it that conflicts.
///
/// The details mark the refusal apart from any other `FAILED_PRECONDITION`, such as a hook's, which
/// carries none. They are 32 bytes, so they never read as the address of
/// [`address_not_found_status`], which is 48.
pub fn branch_advanced_status(latest: Hash, message: impl Into<String>) -> Status {
    Status::with_details(
        tonic::Code::FailedPrecondition,
        message,
        Bytes::copy_from_slice(latest.as_ref()),
    )
}

/// Whether `status` carries the details [`branch_advanced_status`] attaches, a 32-byte branch
/// latest.
pub(crate) fn carries_branch_advanced(status: &Status) -> bool {
    status.details().len() == size_of::<Hash>()
}

/// Waits out the throttled answer `status`, a `RESOURCE_EXHAUSTED` that isn't a cap's refusal,
/// while `retry` allows another attempt, and otherwise fails with the error `status` maps to. A
/// cap's refusal, `RESOURCE_EXHAUSTED` with `ERROR_REASON_ENTRY_CAP`, doesn't pass with time, so it
/// fails at once as `Oversized`, naming the cap, or as [`entry_cap`](crate::error::entry_cap) maps
/// one whose cap is missing or doesn't parse. The wait gives way to a cancel of the current call,
/// with `Cancelled`.
#[lore_macro::test_pub]
async fn handle_error(retry: &mut crate::util::Retry, status: Status) -> Result<(), ProtocolError> {
    if let Some(refused) = crate::error::entry_cap(&status) {
        return Err(match refused {
            Ok(cap) => ProtocolError::from(crate::error::entry_cap_exceeded(cap)),
            Err(err) => err,
        });
    }
    if status.code() == tonic::Code::ResourceExhausted && unless_cancelled(retry.wait()).await? {
        Ok(())
    } else {
        Err(ProtocolError::from(status))
    }
}

/// [`handle_error`] for a call whose other statuses `map` maps, such as
/// [`branch_push_error`](crate::error::branch_push_error) for a branch push. A throttle is retried,
/// and once the retries run out maps as for any call; a cap's refusal fails as [`handle_error`]
/// fails it.
pub(crate) async fn handle_error_as<E: From<ProtocolError>>(
    retry: &mut crate::util::Retry,
    status: Status,
    map: impl FnOnce(Status) -> E,
) -> Result<(), E> {
    if status.code() == tonic::Code::ResourceExhausted {
        return Ok(handle_error(retry, status).await?);
    }
    Err(map(status))
}

#[allow(clippy::unused_async)]
pub async fn storage_client(
    connection: Arc<GRPCConnection>,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    _partition: Partition,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Storage>, ProtocolError> {
    lore_trace!("Connecting gRPC storage client");

    let storage_client = storage_client::StorageService::new(connection.clone());

    let storage = GRPCStorage {
        connection,
        client: storage_client,
        auth_endpoint: auth_endpoint.clone(),
        identity: identity.to_string(),
        credentials: credentials.clone(),
        session_counter: std::sync::atomic::AtomicU32::new(1),
        sessions: DashMap::new(),
    };

    lore_trace!("Connecting gRPC storage client complete");

    Ok(Arc::new(storage))
}

pub async fn revision_client(
    connection: Arc<GRPCConnection>,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Revision>, ProtocolError> {
    lore_trace!("Creating gRPC revision client");

    let revision_client = revision_client::RevisionService::new(
        connection.channel(),
        repository,
        connection
            .repository_authz(auth_endpoint, identity, repository, credentials)
            .await,
    );

    let revision = GRPCRevision {
        connection,
        client: RwLock::new(revision_client),
        auth_endpoint: auth_endpoint.clone(),
        identity: identity.to_string(),
        credentials: credentials.clone(),
        repository,
    };

    lore_trace!("Connecting gRPC revision client complete");

    Ok(Arc::new(revision))
}

pub async fn admin_client(
    connection: Arc<GRPCConnection>,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Admin>, ProtocolError> {
    lore_trace!("Creating gRPC admin client");

    let admin_client = admin_client::AdminService::new(
        connection.channel(),
        repository,
        connection
            .repository_authz(auth_endpoint, identity, repository, credentials)
            .await,
    );

    let admin = GRPCAdmin {
        connection,
        client: RwLock::new(admin_client),
        auth_endpoint: auth_endpoint.clone(),
        identity: identity.to_string(),
        credentials: credentials.clone(),
        repository,
    };

    lore_trace!("Connecting gRPC admin client complete");

    Ok(Arc::new(admin))
}

pub async fn repository_client(
    connection: Arc<GRPCConnection>,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Repository>, ProtocolError> {
    lore_trace!("Connecting gRPC repository client");

    let repository_client = repository_client::RepositoryService::new(
        connection.channel(),
        connection
            .repository_authz(
                auth_endpoint,
                identity,
                RepositoryId::default(),
                credentials,
            )
            .await,
    );

    let repository = GRPCRepository {
        connection,
        client: RwLock::new(repository_client),
        auth_endpoint: auth_endpoint.clone(),
        identity: identity.to_string(),
        credentials: credentials.clone(),
    };

    lore_trace!("Connecting gRPC repository client complete");

    Ok(Arc::new(repository))
}

pub async fn lock_client(
    connection: Arc<GRPCConnection>,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Lock>, ProtocolError> {
    lore_trace!("Connecting gRPC lock client");

    let lock_client = lock_client::LockService::new(
        connection.channel(),
        repository,
        connection
            .repository_authz(auth_endpoint, identity, repository, credentials)
            .await,
    );

    let lock = GRPCLock {
        connection,
        repository,
        client: RwLock::new(lock_client),
        auth_endpoint: auth_endpoint.clone(),
        identity: identity.to_string(),
        credentials: credentials.clone(),
    };

    lore_trace!("Connecting gRPC lock client complete");

    Ok(Arc::new(lock))
}

pub fn environment_client(
    connection: Arc<GRPCConnection>,
) -> Result<Arc<dyn Environment>, ProtocolError> {
    lore_trace!("Connecting gRPC environment client");

    let environment_client = environment_client::EnvironmentService::new(connection.channel());

    let environment = GRPCEnvironment {
        connection,
        client: RwLock::new(environment_client),
    };

    lore_trace!("Connecting gRPC environment client complete");

    Ok(Arc::new(environment))
}

#[allow(clippy::too_many_arguments)]
pub async fn storage(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    partition: Partition,
    index: usize,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Storage>, ProtocolError> {
    // We open multiple storage connections, only reuse previous connections for the first
    let reuse = index == 0;
    let connection = connect(connection, remote_url, reuse).await?;
    storage_client(connection, auth_endpoint, identity, partition, credentials).await
}

pub async fn revision(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Revision>, ProtocolError> {
    let connection = connect(connection, remote_url, true).await?;
    revision_client(connection, auth_endpoint, identity, repository, credentials).await
}

/// [`revision`]'s future, boxed.
pub(crate) fn revision_boxed<'a>(
    connection: Weak<Connection>,
    remote_url: &'a str,
    auth_endpoint: &'a AuthEndpoint,
    identity: &'a str,
    repository: RepositoryId,
    credentials: &'a Arc<SuppliedCredentials>,
) -> BoxFuture<'a, Result<Arc<dyn Revision>, ProtocolError>> {
    Box::pin(revision(
        connection,
        remote_url,
        auth_endpoint,
        identity,
        repository,
        credentials,
    ))
}

pub async fn repository(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Repository>, ProtocolError> {
    let connection = connect(connection, remote_url, true).await?;
    repository_client(connection, auth_endpoint, identity, credentials).await
}

pub async fn lock(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Lock>, ProtocolError> {
    let connection = connect(connection, remote_url, true).await?;
    lock_client(connection, auth_endpoint, identity, repository, credentials).await
}

pub async fn admin(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    repository: RepositoryId,
    credentials: &Arc<SuppliedCredentials>,
) -> Result<Arc<dyn Admin>, ProtocolError> {
    let connection = connect(connection, remote_url, true).await?;
    admin_client(connection, auth_endpoint, identity, repository, credentials).await
}

pub async fn environment(
    connection: Weak<Connection>,
    remote_url: &str,
) -> Result<Arc<dyn Environment>, ProtocolError> {
    let connection = connect(connection, remote_url, true).await?;
    environment_client(connection)
}

/// [`environment`]'s future, boxed.
pub(crate) fn environment_boxed(
    connection: Weak<Connection>,
    remote_url: &str,
) -> BoxFuture<'_, Result<Arc<dyn Environment>, ProtocolError>> {
    Box::pin(environment(connection, remote_url))
}

struct RequestScopedCounter {
    counter: Arc<AtomicU64>,
}

impl RequestScopedCounter {
    pub fn new(counter: Arc<AtomicU64>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::Release);
        RequestScopedCounter { counter }
    }
}

impl Drop for RequestScopedCounter {
    fn drop(&mut self) {
        self.counter
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

struct GRPCAdmin {
    connection: Arc<GRPCConnection>,
    client: RwLock<admin_client::AdminService>,
    auth_endpoint: AuthEndpoint,
    identity: String,
    credentials: Arc<SuppliedCredentials>,
    repository: RepositoryId,
}

impl GRPCAdmin {
    /// Rebuilds the client as [`rebuild_client`] does, with a reconnect that runs to its end: the
    /// request that lost the channel changes the remote, which may have applied it.
    fn reconnect(
        &self,
        reconnect_id: u32,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send + '_ {
        rebuild_client::<ToItsEnd, _, _>(
            &self.connection,
            reconnect_id,
            &self.client,
            move || {
                self.connection.repository_authz(
                    &self.auth_endpoint,
                    self.identity.as_str(),
                    self.repository,
                    &self.credentials,
                )
            },
            move |channel, auth| admin_client::AdminService::new(channel, self.repository, auth),
        )
    }
}

#[lore_macro::async_trait_impl]
impl Admin for GRPCAdmin {
    async fn obliterate(&self, address: Address) -> Result<(), ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.obliterate(address).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }
}

/// Storage protocol implementation over gRPC
struct GRPCStorage {
    connection: Arc<GRPCConnection>,
    client: storage_client::StorageService,
    /// Auth URL for token exchange.
    auth_endpoint: AuthEndpoint,
    /// Identity for token exchange.
    identity: String,
    /// The credentials supplied for the call in progress, shared so a reconnect
    /// re-authorizes with what the newest call supplied.
    credentials: Arc<SuppliedCredentials>,
    /// Client-local session counter for monotonic session IDs.
    session_counter: std::sync::atomic::AtomicU32,
    /// Client-local session map: `session_id` -> context for metadata injection.
    /// Built at `session_start` time with the auth token, reused without lock reads.
    sessions: DashMap<u32, Arc<storage_client::GrpcSessionContext>>,
}

/// Bound on connection-level reconnect attempts for one operation.
///
/// `GRPCConnection::reconnect` gives up permanently once its own connect retries are exhausted,
/// but that only covers a remote it cannot reach. One that accepts connections while every RPC
/// on them fails reconnects successfully every time, so the driving loop needs its own bound.
/// A `u8`, since every request's future holds the loop's count.
#[lore_macro::test_pub]
const MAX_RECONNECTS_PER_OP: u8 = 3;

/// Run an operation, reconnecting and reissuing if it fails with an error that
/// [`Reconnects::reconnects`] names.
///
/// The counterpart of the QUIC client's `send_with_reconnect`. Only an error that
/// [`Reconnects::reconnects`] names provokes a reconnect: anything else the remote answers is its
/// verdict on this request, and the stream layer has already reissued whatever was recoverable
/// there. A rebuild that fails ends the operation with its error, as cancelled where a cancel ended
/// it. Once the attempts run out, the operation fails with the last one's error. The rebuild after
/// that attempt readies the connection for the next operation. Where it fails, and not at a cancel,
/// after an attempt the remote answered ([`Reconnects::answered`]), the attempt's error still ends
/// the operation, and the rebuild's is logged at debug.
///
/// The epoch is read per attempt, not once. `GRPCConnection::reconnect` treats an epoch older
/// than the current one as "somebody else already reconnected" and returns without doing
/// anything — correct for a concurrent caller, but for a *later attempt by the same caller* it
/// means no reconnect, no backoff, and no route to the permanent give-up that only the connect
/// loop sets. Bounding the attempts covers the remaining case: a remote that accepts
/// connections while failing every RPC on them reconnects successfully every round.
///
/// The rebuild is boxed. It runs only after such a failure, and inline it would make every
/// request's future as large as a reconnect. It runs after the match ends, so of an attempt the
/// future holds only its error across it, in the place of the attempt's future.
#[lore_macro::test_pub]
async fn with_reconnect<T, E, Op, OpFut, Rebuild, RebuildFut>(
    connection: &GRPCConnection,
    op: Op,
    rebuild: Rebuild,
) -> Result<T, E>
where
    E: Reconnects,
    Op: Fn() -> OpFut,
    OpFut: Future<Output = Result<T, E>>,
    Rebuild: Fn(u32) -> RebuildFut,
    RebuildFut: Future<Output = Result<(), ProtocolError>>,
{
    let mut attempts = 0;
    loop {
        let reconnect_id = connection.reconnect.load(Ordering::Relaxed);
        let err = match op().await {
            Err(err) if err.reconnects() => err,
            result => return result,
        };
        let rebuilt = Box::pin(rebuild(reconnect_id)).await;
        attempts += 1;
        let last = attempts == MAX_RECONNECTS_PER_OP;
        match rebuilt {
            Ok(()) if last => return Err(err),
            Ok(()) => {}
            Err(failure) if last && err.answered() && !failure.is_cancelled() => {
                lore_debug!("The reconnect after the last attempt failed: {failure:?}");
                return Err(err);
            }
            Err(failure) => return Err(E::from(failure)),
        }
    }
}

/// Reconnects `connection` from epoch `reconnect_id` with its waits made as `W` makes them, then,
/// holding the write lock on `client`, stores `build` of the new channel and the authorization
/// `authorize` makes. Once the reconnect answers, the rebuild runs to its end.
async fn rebuild_client<W: ReconnectWait, C, A: Future<Output = GRPCAuthRef>>(
    connection: &GRPCConnection,
    reconnect_id: u32,
    client: &RwLock<C>,
    authorize: impl FnOnce() -> A,
    build: impl FnOnce(Channel, GRPCAuthRef) -> C,
) -> Result<(), ProtocolError> {
    let channel = connection.reconnect_waiting::<W>(reconnect_id).await?;
    let mut lock = client.write().await;
    *lock = build(channel, authorize().await);
    Ok(())
}

/// An error that says whether another attempt over a new connection may clear it.
#[lore_macro::test_pub]
trait Reconnects: From<ProtocolError> {
    /// Whether another attempt may clear the failure: a dropped connection or, for a lock call, the
    /// remote's unavailable lock store.
    fn reconnects(&self) -> bool;

    /// Whether the remote itself answered with the failure, rather than its connection dropping.
    fn answered(&self) -> bool {
        false
    }
}

impl Reconnects for ProtocolError {
    fn reconnects(&self) -> bool {
        self.is_disconnected()
    }
}

impl Reconnects for causal_lock_client::AcquireFailure {
    fn reconnects(&self) -> bool {
        matches!(self, Self::Failed(err) if err.reconnects())
    }

    fn answered(&self) -> bool {
        matches!(self, Self::Failed(err) if err.answered())
    }
}

impl Reconnects for ScopeRequestError {
    fn reconnects(&self) -> bool {
        self.is_disconnected()
    }
}

impl Reconnects for BranchCreateError {
    fn reconnects(&self) -> bool {
        self.is_disconnected()
    }
}

impl Reconnects for CausalLockError {
    fn reconnects(&self) -> bool {
        self.is_disconnected() || self.is_unavailable()
    }

    fn answered(&self) -> bool {
        self.is_unavailable()
    }
}

impl Reconnects for OriginalLockError {
    fn reconnects(&self) -> bool {
        self.is_disconnected() || self.is_unavailable()
    }

    fn answered(&self) -> bool {
        self.is_unavailable()
    }
}

impl Reconnects for BranchPushError {
    fn reconnects(&self) -> bool {
        self.is_disconnected()
    }
}

impl Reconnects for RepositoryRenameError {
    fn reconnects(&self) -> bool {
        self.is_disconnected()
    }
}

impl GRPCStorage {
    /// Look up the cached session context.
    ///
    /// Shared rather than cloned: the context carries the session's auth token, and every
    /// consumer only borrows it, so cloning per operation would copy the token for each fragment
    /// on a bulk path like clone or sync.
    fn session_context(
        &self,
        session_id: u32,
    ) -> Result<Arc<storage_client::GrpcSessionContext>, ProtocolError> {
        self.sessions
            .get(&session_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| ProtocolError::internal("gRPC session not found"))
    }

    /// Storage needs no client rebuild: `StorageService` resolves the channel when it opens a
    /// stream, so a reconnected channel is picked up by the next rotation on its own.
    async fn with_reconnect<T, Op, Fut>(&self, op: Op) -> Result<T, ProtocolError>
    where
        Op: Fn() -> Fut,
        Fut: Future<Output = Result<T, ProtocolError>>,
    {
        with_reconnect(&self.connection, op, |reconnect_id| async move {
            self.connection.reconnect(reconnect_id).await.map(|_| ())
        })
        .await
    }
}

#[lore_macro::async_trait_impl]
impl Storage for GRPCStorage {
    async fn session_start(
        &self,
        partition: Partition,
        correlation_id: &str,
    ) -> Result<u32, ProtocolError> {
        let auth = self
            .connection
            .repository_authz(
                &self.auth_endpoint,
                &self.identity,
                partition,
                &self.credentials,
            )
            .await;
        let token = auth.read().authorization_token.clone();

        let session_id = self
            .session_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.sessions.insert(
            session_id,
            Arc::new(storage_client::GrpcSessionContext::new(
                partition,
                correlation_id.to_string(),
                token,
            )),
        );
        Ok(session_id)
    }

    async fn session_stop(&self, session_id: u32) -> Result<(), ProtocolError> {
        if let Some((_, ctx)) = self.sessions.remove(&session_id) {
            self.client.remove_session_streams(session_id, &ctx);
        }
        Ok(())
    }

    async fn get(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.get(session_id, &ctx, address))
            .await
    }

    async fn get_metadata(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<Fragment, ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.get_metadata(session_id, &ctx, address))
            .await
    }

    async fn get_resolved(
        &self,
        session_id: u32,
        key: &Hash,
        context: &Context,
        flags: u32,
    ) -> Result<(Hash, Fragment, Bytes), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.client
            .get_resolved(session_id, &ctx, key, context, flags)
            .await
    }

    async fn put_resolved(
        &self,
        session_id: u32,
        key: &Hash,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.client
            .put_resolved(session_id, &ctx, key, address, fragment, payload)
            .await
    }

    async fn put(
        &self,
        session_id: u32,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| {
            self.client
                .put(session_id, &ctx, address, fragment, payload.clone())
        })
        .await
    }

    async fn query(&self, session_id: u32, address: &[Address]) -> Result<Bytes, ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.query(&ctx, address))
            .await
    }

    async fn verify(
        &self,
        session_id: u32,
        address: &Address,
        heal: bool,
    ) -> Result<VerifyResult, ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.verify(&ctx, address, heal))
            .await
    }

    async fn copy(
        &self,
        session_id: u32,
        source_partition: Partition,
        source_address: Address,
        target_context: Context,
    ) -> Result<(), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| {
            self.client.copy(
                session_id,
                &ctx,
                source_partition,
                source_address,
                target_context,
            )
        })
        .await
    }

    async fn mutable_load(
        &self,
        session_id: u32,
        key: &Hash,
        key_type: KeyType,
    ) -> Result<Hash, ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.mutable_load(&ctx, key, key_type))
            .await
    }

    async fn mutable_store(
        &self,
        session_id: u32,
        key: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<(), ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| self.client.mutable_store(&ctx, key, value, key_type))
            .await
    }

    async fn mutable_compare_and_swap(
        &self,
        session_id: u32,
        key: Hash,
        expected: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<Hash, ProtocolError> {
        let ctx = self.session_context(session_id)?;
        self.with_reconnect(|| {
            self.client
                .mutable_compare_and_swap(&ctx, key, expected, value, key_type)
        })
        .await
    }
}

/// Revision protocol implementation over gRPC
struct GRPCRevision {
    connection: Arc<GRPCConnection>,
    client: RwLock<revision_client::RevisionService>,
    auth_endpoint: AuthEndpoint,
    identity: String,
    credentials: Arc<SuppliedCredentials>,
    repository: RepositoryId,
}

impl GRPCRevision {
    /// Rebuilds the client as [`rebuild_client`] does, with a reconnect whose waits give way to a
    /// cancel of the current call.
    fn reconnect(
        &self,
        reconnect_id: u32,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send + '_ {
        rebuild_client::<GivingWay, _, _>(
            &self.connection,
            reconnect_id,
            &self.client,
            move || {
                self.connection.repository_authz(
                    &self.auth_endpoint,
                    self.identity.as_str(),
                    self.repository,
                    &self.credentials,
                )
            },
            move |channel, auth| {
                revision_client::RevisionService::new(channel, self.repository, auth)
            },
        )
    }
}

#[lore_macro::async_trait_impl]
impl Revision for GRPCRevision {
    async fn branch_create(
        &self,
        branch: BranchId,
        name: &str,
        category: &str,
        creator: &str,
        stack: &[BranchPoint],
        scope: Option<ScopeId>,
    ) -> Result<BranchRecord, BranchCreateError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .branch_create(branch, name, category, creator, stack, scope)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_delete(&self, branch: BranchId) -> Result<(), ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.branch_delete(branch).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_query(
        &self,
        branch: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.branch_query(branch, name).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_push(
        &self,
        branch: BranchId,
        latest: Hash,
        force: bool,
        fast_forward_merge: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .branch_push(branch, latest, force, fast_forward_merge)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_list(
        &self,
        creator: Option<&str>,
        include_deleted: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .branch_list(creator, include_deleted)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_list_bounded(
        &self,
        limit: usize,
    ) -> Result<Option<BranchListResponse>, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.branch_list_bounded(limit).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn revision_list(
        &self,
        signature: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .revision_list(signature.clone())
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.branch_metadata_get(branch).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn branch_metadata_set(
        &self,
        branch: BranchId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .branch_metadata_set(branch, expected, new)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }
}

/// Repository protocol implementation over gRPC
struct GRPCRepository {
    connection: Arc<GRPCConnection>,
    client: RwLock<repository_client::RepositoryService>,
    auth_endpoint: AuthEndpoint,
    identity: String,
    credentials: Arc<SuppliedCredentials>,
}

impl GRPCRepository {
    /// Rebuilds the client as [`rebuild_client`] does, with a reconnect whose waits give way to a
    /// cancel of the current call.
    fn reconnect(
        &self,
        reconnect_id: u32,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send + '_ {
        rebuild_client::<GivingWay, _, _>(
            &self.connection,
            reconnect_id,
            &self.client,
            move || {
                self.connection.repository_authz(
                    &self.auth_endpoint,
                    self.identity.as_str(),
                    RepositoryId::default(),
                    &self.credentials,
                )
            },
            repository_client::RepositoryService::new,
        )
    }

    /// The partition's authorization for calls about `repository` on the OIDC path: they carry it,
    /// as the partition services do, since a Tier 2 server authorizes them from its partition grant.
    /// `None` on the gRPC path, where the login token is checked online and these calls keep it.
    async fn partition_authz(
        &self,
        repository: RepositoryId,
    ) -> Result<Option<GRPCAuthRef>, ProtocolError> {
        if !self
            .auth_endpoint
            .url
            .starts_with(crate::auth::oidc::SCHEME_PREFIX)
        {
            return Ok(None);
        }
        Ok(Some(self.repository_authz(repository).await?))
    }

    async fn repository_authz(
        &self,
        repository: RepositoryId,
    ) -> Result<GRPCAuthRef, ProtocolError> {
        self.connection
            .try_repository_authz(
                &self.auth_endpoint,
                self.identity.as_str(),
                repository,
                &self.credentials,
            )
            .await
    }

    fn authorized_client(
        &self,
        repository: RepositoryId,
        auth: &GRPCAuthRef,
    ) -> repository_client::RepositoryService<AuthzInterceptor> {
        repository_client::RepositoryService::for_partition(
            self.connection.channel(),
            repository,
            auth.clone(),
        )
    }
}

#[lore_macro::async_trait_impl]
impl Repository for GRPCRepository {
    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        id: RepositoryId,
        name: &str,
        description: &str,
        default_branch_id: Context,
        default_branch_name: &str,
        creator: &str,
        created: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .create(
                        id,
                        name,
                        description,
                        default_branch_id,
                        default_branch_name,
                        creator,
                        created,
                    )
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn delete(&self, id: RepositoryId) -> Result<(), ProtocolError> {
        let auth = self.partition_authz(id).await?;
        with_reconnect(
            &self.connection,
            || async {
                match &auth {
                    Some(auth) => self.authorized_client(id, auth).delete(id).await,
                    None => self.client.read().await.delete(id).await,
                }
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn rename(&self, id: RepositoryId, name: &str) -> Result<(), RepositoryRenameError> {
        let auth = self.partition_authz(id).await?;
        with_reconnect(
            &self.connection,
            || async {
                match &auth {
                    Some(auth) => self.authorized_client(id, auth).rename(id, name).await,
                    None => self.client.read().await.rename(id, name).await,
                }
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn query(
        &self,
        id: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.query(id, name).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.list().await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn metadata_get(&self, id: RepositoryId) -> Result<Hash, ProtocolError> {
        let auth = self.partition_authz(id).await?;
        with_reconnect(
            &self.connection,
            || async {
                match &auth {
                    Some(auth) => self.authorized_client(id, auth).metadata_get(id).await,
                    None => self.client.read().await.metadata_get(id).await,
                }
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn metadata_set(
        &self,
        id: RepositoryId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        let auth = self.partition_authz(id).await?;
        with_reconnect(
            &self.connection,
            || async {
                match &auth {
                    Some(auth) => {
                        self.authorized_client(id, auth)
                            .metadata_set(id, expected, new)
                            .await
                    }
                    None => {
                        self.client
                            .read()
                            .await
                            .metadata_set(id, expected, new)
                            .await
                    }
                }
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_create(
        &self,
        repository: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_create(id, name)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_get(
        &self,
        repository: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_get(query)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_get_counted(
        &self,
        repository: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_get_counted(query)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_rename(
        &self,
        repository: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_rename(id, name)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_archive(
        &self,
        repository: RepositoryId,
        id: ScopeId,
    ) -> Result<Scope, ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_archive(id)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn scope_purge(
        &self,
        repository: RepositoryId,
        id: ScopeId,
    ) -> Result<(), ScopeRequestError> {
        let auth = self.repository_authz(repository).await?;
        with_reconnect(
            &self.connection,
            || async {
                self.authorized_client(repository, &auth)
                    .scope_purge(id)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }
}

/// Lock protocol implementation over gRPC
struct GRPCLock {
    connection: Arc<GRPCConnection>,
    client: RwLock<lock_client::LockService>,
    auth_endpoint: AuthEndpoint,
    identity: String,
    credentials: Arc<SuppliedCredentials>,
    repository: RepositoryId,
}

impl GRPCLock {
    /// Rebuilds the client as [`rebuild_client`] does, with a reconnect whose waits give way to a
    /// cancel of the current call.
    fn reconnect(
        &self,
        reconnect_id: u32,
    ) -> impl Future<Output = Result<(), ProtocolError>> + Send + '_ {
        rebuild_client::<GivingWay, _, _>(
            &self.connection,
            reconnect_id,
            &self.client,
            move || {
                self.connection.repository_authz(
                    &self.auth_endpoint,
                    self.identity.as_str(),
                    self.repository,
                    &self.credentials,
                )
            },
            move |channel, auth| lock_client::LockService::new(channel, self.repository, auth),
        )
    }
}

#[lore_macro::async_trait_impl]
impl Lock for GRPCLock {
    async fn lock(
        &self,
        resources: &[LockResource],
        owner: Option<&str>,
    ) -> Result<Vec<LockData>, OriginalLockError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.lock(resources, owner).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn query(
        &self,
        branch: Option<BranchId>,
        owner: Option<&str>,
        description: Option<&str>,
    ) -> Result<Vec<LockData>, OriginalLockError> {
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .query(branch, owner, description)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn status(&self, resources: &[LockResource]) -> Result<Vec<LockData>, OriginalLockError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.status(resources).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    /// Keeps the error of an attempt that may have released the locks, since the answer of a later one
    /// that finds no lock can't say whether there was one.
    async fn unlock(
        &self,
        resources: &[LockResource],
    ) -> Result<Vec<LockResource>, OriginalLockError> {
        let unknown = parking_lot::Mutex::new(None);
        let released = with_reconnect(
            &self.connection,
            || async { self.client.read().await.unlock(resources, &unknown).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await?;
        match unknown.into_inner() {
            Some(err) if released.is_empty() => Err(err),
            _ => Ok(released),
        }
    }

    async fn acquire(
        &self,
        open: lore_proto::lore::lock::v1::Open,
    ) -> Result<causal_lock_client::AcquireStream, causal_lock_client::AcquireFailure> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.acquire(open.clone()).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn renew(
        &self,
        branch: BranchId,
        file_ids: &[Context],
    ) -> Result<Vec<lore_proto::lore::lock::v1::RenewResponse>, CausalLockError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.renew(branch, file_ids).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn release(
        &self,
        branch: BranchId,
        entries: &[lore_proto::lore::lock::v1::Entry],
        answered: &std::sync::Mutex<Vec<lore_proto::lore::lock::v1::ReleaseResponse>>,
    ) -> Result<(), CausalLockError> {
        let own = std::sync::Mutex::new(Vec::new());
        let mut copy = Vec::new();
        let entries = once_each(entries, &mut copy, |entry| &entry.file_id);
        with_reconnect(
            &self.connection,
            || async {
                self.client
                    .read()
                    .await
                    .release(branch, entries, answered, &own)
                    .await
            },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn causal_status(
        &self,
        files: &[lore_proto::lore::lock::v1::StatusRequest],
    ) -> Result<Vec<lore_proto::lore::lock::v1::StatusResponse>, CausalLockError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.causal_status(files).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn causal_query(
        &self,
        request: &lore_proto::lore::lock::v1::QueryRequest,
    ) -> Result<Vec<lore_proto::lore::lock::v1::QueryResponse>, CausalLockError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.causal_query(request).await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }

    async fn force_release(
        &self,
        request: &lore_proto::lore::lock::v1::ForceReleaseRequest,
        released: &std::sync::Mutex<Vec<Bytes>>,
    ) -> Result<(), CausalLockError> {
        let force_release = async |file_ids: &[Bytes]| {
            let own = std::sync::Mutex::new(Vec::new());
            with_reconnect(
                &self.connection,
                || async {
                    self.client
                        .read()
                        .await
                        .force_release(request, file_ids, released, &own)
                        .await
                },
                |reconnect_id| self.reconnect(reconnect_id),
            )
            .await
        };
        if request.file_ids.is_empty() {
            return force_release(&request.file_ids).await;
        }
        let mut copy = Vec::new();
        let file_ids = once_each(&request.file_ids, &mut copy, |file_id| file_id);
        for file_ids in file_ids.chunks(causal_lock_client::REQUEST_FILES) {
            force_release(file_ids).await?;
        }
        Ok(())
    }
}

/// `items`, each file id `file_id` reads from an item once: `items` itself where its file ids are
/// in strictly ascending order of their bytes, at one comparison per item, and otherwise a copy
/// in `copy`, sorted by file id with the first of each file id kept, one allocation of a place per
/// item and a sort.
fn once_each<'a, T: Clone>(
    items: &'a [T],
    copy: &'a mut Vec<T>,
    file_id: impl Fn(&T) -> &Bytes,
) -> &'a [T] {
    if items.is_sorted_by(|a, b| file_id(a) < file_id(b)) {
        return items;
    }
    copy.extend_from_slice(items);
    copy.sort_by(|a, b| file_id(a).cmp(file_id(b)));
    copy.dedup_by(|later, earlier| file_id(later) == file_id(earlier));
    copy
}

/// Environment protocol implementation over gRPC
struct GRPCEnvironment {
    connection: Arc<GRPCConnection>,
    client: RwLock<environment_client::EnvironmentService>,
}

impl GRPCEnvironment {
    async fn reconnect(&self, reconnect_id: u32) -> Result<(), ProtocolError> {
        let channel = self.connection.reconnect(reconnect_id).await?;

        let mut lock = self.client.write().await;
        *lock = environment_client::EnvironmentService::new(channel);

        Ok(())
    }
}

#[lore_macro::async_trait_impl]
impl Environment for GRPCEnvironment {
    async fn get(&self) -> Result<EnvironmentConfig, ProtocolError> {
        with_reconnect(
            &self.connection,
            || async { self.client.read().await.get().await },
            |reconnect_id| self.reconnect(reconnect_id),
        )
        .await
    }
}

/// A test point of the connect: the bound on a connect attempt, for each port a test set one.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// The bounds tests set, each a port in the high 32 bits and milliseconds in the low, or 0
    /// where a slot holds none.
    static BOUNDS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

    /// How many slots of [`BOUNDS`] hold a bound.
    static SET: AtomicUsize = AtomicUsize::new(0);

    /// The bound a test set on the connect attempts to a port, which it clears when dropped.
    #[must_use = "the bound is cleared when dropped"]
    pub struct ConnectAttemptTimeout {
        slot: usize,
    }

    impl Drop for ConnectAttemptTimeout {
        fn drop(&mut self) {
            BOUNDS[self.slot].store(0, Ordering::Release);
            SET.fetch_sub(1, Ordering::Release);
        }
    }

    /// Bounds each connect attempt to `port` by `bound`, at least a millisecond and at most
    /// `u32::MAX` milliseconds, in place of [`super::CONNECT_ATTEMPT_TIMEOUT`], until the returned
    /// guard is dropped. Panics where every slot holds a bound.
    pub fn set_connect_attempt_timeout(port: u16, bound: Duration) -> ConnectAttemptTimeout {
        let millis = u64::try_from(bound.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1, u64::from(u32::MAX));
        let packed = (u64::from(port) << 32) | millis;
        let slot = BOUNDS
            .iter()
            .position(|slot| {
                slot.compare_exchange(0, packed, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            })
            .expect("a free slot for a connect attempt bound");
        SET.fetch_add(1, Ordering::Release);
        ConnectAttemptTimeout { slot }
    }

    /// The bound a test set on the connect attempts to `port`; `None` at once where no test set
    /// one.
    pub(crate) fn connect_attempt_timeout(port: Option<u16>) -> Option<Duration> {
        if SET.load(Ordering::Acquire) == 0 {
            return None;
        }
        let port = u64::from(port?);
        BOUNDS.iter().find_map(|slot| {
            let packed = slot.load(Ordering::Acquire);
            (packed != 0 && packed >> 32 == port)
                .then(|| Duration::from_millis(packed & u64::from(u32::MAX)))
        })
    }
}
