// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use lore_base::lore_spawn_net;
use lore_proto::AdminServiceServer;
use lore_proto::LockServiceServer;
use lore_proto::lore::environment::v1::environment_service_server as environment_v1_server;
use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockServiceServer;
use lore_proto::lore::repository::v1::repository_service_server as repository_v1_server;
use lore_proto::lore::revision::v1::revision_service_server as revision_v1_server;
use lore_proto::lore::storage::v1::storage_service_server as storage_service_v1_server;
use lore_proto::lore::thin_client::v1::thin_client_service_server as thin_client_v1_server;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::environment::EnvironmentConfig;
use lore_revision::notification::NotificationSender;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_telemetry::grpc_tower_layer::GrpcMetricsLayer;
use lore_telemetry::user_agent_filter::UserAgentFilter;
use serde::Deserialize;
use tonic::service::Routes;
use tonic::transport::Certificate;
use tonic::transport::Identity;
use tonic::transport::ServerTlsConfig;
use tonic::transport::server::Server;
use tonic::transport::server::TcpIncoming;
use tower::Layer;
use tower::ServiceBuilder;
use tower::layer::util::Stack;
use tower_http::classify::GrpcCode;
use tower_http::classify::GrpcErrorsAsFailures;
use tower_http::classify::SharedClassifier;
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing::warn;

use super::causal_lock::AcquireLimits;
use super::causal_lock::CausalLockServiceParts;
use super::causal_lock::LoreCausalLockService;
use super::lock_service::LoreLockService;
use crate::auth::jwt::TokenVerification;
use crate::auth::jwt_interceptor::JWTInterceptor;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_catalog::RepositoryCatalog;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::correlation::layer::CorrelationIdLayer;
use crate::correlation::layer::CorrelationIdLayerBuilder;
use crate::correlation::layer::TraceLayerConfig;
use crate::correlation::span::MakeCorrelationIdSpan;
use crate::grpc::admin_service::LoreAdminService;
use crate::grpc::environment::LoreEnvironmentV1Service;
use crate::grpc::environment_service::LoreEnvironmentService;
use crate::grpc::forwarded_requests::ForwardedRequests;
use crate::grpc::forwarded_requests::ForwardedRequestsSettings;
use crate::grpc::notification_service::NotificationService;
use crate::grpc::repository::LoreRepositoryV1Service;
use crate::grpc::repository_service::LoreRepositoryService;
use crate::grpc::revision::LoreRevisionV1Service;
use crate::grpc::revision::v1::branch_list::BranchListReads;
use crate::grpc::revision_service::LoreRevisionService;
use crate::grpc::storage_service::LoreStorageService;
use crate::grpc::thinclient::LoreThinClientV1Service;
use crate::grpc::tower::grpc_response_trace::GrpcResponseTraceLayer;
use crate::grpc::tower::malformed_request::MalformedRequestLayer;
use crate::grpc::tower::partition_access::PartitionAccessLayer;
use crate::grpc::tower::partition_access::PartitionAccessService;
use crate::grpc::tower::tracing::LoreTracingLayer;
use crate::hooks::HookDispatcher;
use crate::legacy::rpc::environment_service_server::EnvironmentServiceServer;
use crate::legacy::rpc::repository_service_server::RepositoryServiceServer;
use crate::legacy::rpc::revision_service_server::RevisionServiceServer;
use crate::legacy::rpc::storage_service_server::StorageServiceServer;
use crate::lock::LockStores;
use crate::util::core_hop::CoreHopLayer;

// Why Tower, why?
// Just try to make this type alias match the 'router' type in GrpcServerBuilder.
// Copy and paste from the rust compiler for sanity
type GrpcRouter = tonic::transport::server::Router<
    Stack<
        MalformedRequestLayer,
        Stack<
            GrpcResponseTraceLayer,
            Stack<
                ServiceBuilder<Stack<GrpcMetricsLayer, tower::layer::util::Identity>>,
                Stack<
                    LoreTracingLayer,
                    Stack<
                        Stack<
                            TraceLayer<
                                SharedClassifier<GrpcErrorsAsFailures>,
                                MakeCorrelationIdSpan,
                            >,
                            CorrelationIdLayer,
                        >,
                        Stack<CoreHopLayer, tower::layer::util::Identity>,
                    >,
                >,
            >,
        >,
    >,
>;

/// Settings available in each public gRPC service block's `general` table.
/// Each service applies only the fields it supports.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServiceSettings {
    /// Maximum encoded response size in bytes.
    #[serde(default)]
    pub max_encoding_message_size: Option<usize>,
}

/// The `enabled` / `general` pair carried by every public gRPC service block.
/// [`GenericServiceSettings`] implements it.
pub trait GrpcServiceSettings {
    /// Whether the public gRPC router registers this service.
    fn enabled(&self) -> bool;
    /// Common settings for this service.
    fn general(&self) -> &ServiceSettings;
}

const fn enabled_by_default() -> bool {
    true
}

/// A service settings block with no fields beyond the shared `enabled` /
/// `general` pair.
#[derive(Clone, Debug, Deserialize)]
pub struct GenericServiceSettings {
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default)]
    pub general: ServiceSettings,
}

/// Hand-written rather than derived: `#[derive(Default)]` on a `bool` field
/// yields `false`, which would disable every service a configuration omits.
impl Default for GenericServiceSettings {
    fn default() -> Self {
        Self {
            enabled: enabled_by_default(),
            general: ServiceSettings::default(),
        }
    }
}

impl GrpcServiceSettings for GenericServiceSettings {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn general(&self) -> &ServiceSettings {
        &self.general
    }
}

/// One settings block per public gRPC service. Unknown keys are ignored, so a
/// misspelled block or key leaves the service registered.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GrpcPublicServicesSettings {
    #[serde(default)]
    pub admin_service: GenericServiceSettings,
    #[serde(default)]
    pub storage_service: GenericServiceSettings,
    #[serde(default)]
    pub revision_service: GenericServiceSettings,
    #[serde(default)]
    pub repository_service: GenericServiceSettings,
    #[serde(default)]
    pub environment_service: GenericServiceSettings,
    #[serde(default)]
    pub thin_client_service: GenericServiceSettings,
    #[serde(default)]
    pub lock_service: GenericServiceSettings,
    #[serde(default)]
    pub causal_lock_service: CausalLockServiceSettings,
    #[serde(default)]
    pub notification_service: GenericServiceSettings,

    /// Not a service. Configures forwarding for services that already register.
    pub forwarded_requests: Option<ForwardedRequestsSettings>,
}

/// The `causal_lock_service` block: the shared `enabled` / `general` pair, and the bounds of
/// its `Acquire` streams.
#[derive(Clone, Debug, Deserialize)]
pub struct CausalLockServiceSettings {
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default)]
    pub general: ServiceSettings,
    /// The most entries one `Acquire` stream takes. Defaults to
    /// [`DEFAULT_MAX_ACQUIRE_ENTRIES`](crate::grpc::causal_lock::DEFAULT_MAX_ACQUIRE_ENTRIES).
    pub max_acquire_entries: Option<NonZeroU32>,
    /// The most `Acquire` streams the service runs at once. Defaults to
    /// [`DEFAULT_MAX_ACQUIRE_STREAMS`](crate::grpc::causal_lock::DEFAULT_MAX_ACQUIRE_STREAMS).
    /// At most [`tokio::sync::Semaphore::MAX_PERMITS`], since the service holds one of a
    /// semaphore's permits for each stream.
    pub max_acquire_streams: Option<NonZeroUsize>,
    /// Seconds an `Acquire` stream waits for a message before it fails. Defaults to
    /// [`DEFAULT_ACQUIRE_IDLE_TIMEOUT`](crate::grpc::causal_lock::DEFAULT_ACQUIRE_IDLE_TIMEOUT).
    /// At most [`MAX_ACQUIRE_IDLE_TIMEOUT`](crate::grpc::causal_lock::MAX_ACQUIRE_IDLE_TIMEOUT).
    pub acquire_idle_timeout_seconds: Option<NonZeroU64>,
}

/// Hand-written for the same reason as [`GenericServiceSettings`]'s.
impl Default for CausalLockServiceSettings {
    fn default() -> Self {
        Self {
            enabled: enabled_by_default(),
            general: ServiceSettings::default(),
            max_acquire_entries: None,
            max_acquire_streams: None,
            acquire_idle_timeout_seconds: None,
        }
    }
}

impl GrpcServiceSettings for CausalLockServiceSettings {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn general(&self) -> &ServiceSettings {
        &self.general
    }
}

impl CausalLockServiceSettings {
    /// The bounds of each `Acquire` stream, each setting left unset at its default.
    pub fn acquire_limits(&self) -> AcquireLimits {
        let defaults = AcquireLimits::default();
        AcquireLimits {
            max_entries: self.max_acquire_entries.unwrap_or(defaults.max_entries),
            idle_timeout: self
                .acquire_idle_timeout_seconds
                .map_or(defaults.idle_timeout, |seconds| {
                    Duration::from_secs(seconds.get())
                }),
            bounds: defaults.bounds,
        }
    }

    /// The most `Acquire` streams the service runs at once.
    pub fn max_acquire_streams(&self) -> NonZeroUsize {
        self.max_acquire_streams
            .unwrap_or(crate::grpc::causal_lock::DEFAULT_MAX_ACQUIRE_STREAMS)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct FeatureSettings {
    /// Size of revision history step blocks for accelerated lookups.
    /// Defaults to 100 if not specified.
    pub history_step_size: Option<u64>,
    /// Enables the persistent skip pointer (`revision_step_key`) that
    /// short-circuits `RevisionList` identifier resolution. Defaults to
    /// `true`. When disabled, identifier lookups fall through to a full
    /// `parent_self` walk and the push hook stops writing skip pointers.
    pub revision_step_keys: Option<bool>,
    /// Enables the persistent per-segment cache of pre-built
    /// `RevisionItem`s. Defaults to `true`. When disabled, the v1
    /// handler skips the cache fast path and its backfill rebuild;
    /// pushes stop populating cache entries.
    pub revision_list_cache: Option<bool>,
    /// Maximum source-side change count the v1 `RevisionDiff` 3-way
    /// handler accepts before aborting with
    /// `Status::resource_exhausted`. Bounds peak memory on the
    /// streaming 3-way path. Defaults to
    /// `DEFAULT_REVISION_DIFF_SOURCE_CAP` (100k items, ≈ 50 MB
    /// worst-case for the source `Vec` at ~500 B per `NodeChange`).
    /// SDK callers (`lore-capi`, `lore` CLI) bypass this cap.
    pub revision_diff_source_cap: Option<usize>,
    /// Permit count for the semaphore gating parallel
    /// `is_last_change_merged` history walks inside
    /// `revision::diff3`, and for the revision comparisons the walks
    /// of the history lines for deleted paths keep in flight between
    /// them. Defaults to
    /// `lore_revision::revision::DEFAULT_HISTORY_WALK_CONCURRENCY`
    /// (24, set empirically — see comments in `revision::diff3`).
    /// Higher values cost RSS per concurrent walk because each
    /// holds an `Arc<State>` over a deserialised revision blob, and
    /// each comparison two; the wall-clock benefit saturates well
    /// below 64. Each comparison keeps up to 64 path lookups in
    /// flight, so the comparisons keep up to 64 times this many.
    pub revision_diff_history_walk_concurrency: Option<usize>,
    /// Number of branches the v1 `BranchList` handler loads at once.
    /// Defaults to 100.
    pub branch_list_concurrency: Option<NonZeroUsize>,
    /// Milliseconds after it starts that a read of a repository's branch entries serves other v1
    /// `BranchList` calls of the process. A running read always serves them. Defaults to 1,000.
    pub branch_list_share_window_millis: Option<u64>,
    /// Fragment lookups one branch push's verification keeps in flight at once. Each push has a
    /// limit of its own. Defaults to 4,096.
    pub branch_push_max_fragment_lookups_in_flight: Option<NonZeroUsize>,
}

impl FeatureSettings {
    /// The configured `branch_list_concurrency`, or its default when unset.
    pub fn branch_list_concurrency(&self) -> NonZeroUsize {
        self.branch_list_concurrency
            .unwrap_or(crate::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_CONCURRENCY)
    }

    /// The configured `branch_push_max_fragment_lookups_in_flight`, or its default when unset.
    pub fn branch_push_max_fragment_lookups_in_flight(&self) -> NonZeroUsize {
        self.branch_push_max_fragment_lookups_in_flight
            .unwrap_or(crate::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT)
    }

    /// The configured `branch_list_share_window_millis`, or its default when unset.
    pub fn branch_list_share_window(&self) -> Duration {
        self.branch_list_share_window_millis.map_or(
            crate::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_SHARE_WINDOW,
            Duration::from_millis,
        )
    }
}

/// Toggles for `RevisionList` acceleration features. Resolved once at
/// server start from [`FeatureSettings`], then propagated through the
/// revision services to the read and write handlers.
#[derive(Clone, Copy, Debug)]
pub struct RevisionListAcceleration {
    /// Use the `revision_step_key` skip pointer (read + write).
    pub step_keys: bool,
    /// Use the per-segment cached page (read + backfill + write).
    pub list_cache: bool,
}

impl RevisionListAcceleration {
    pub fn from_feature(feature: &FeatureSettings) -> Self {
        let step_keys = feature.revision_step_keys.unwrap_or(true);

        let wants_list_cache = feature.revision_list_cache.unwrap_or(true);
        let list_cache = if !step_keys && wants_list_cache {
            warn!(
                ?feature,
                "List Cache acceleration feature does not function without Step Keys feature"
            );
            false
        } else {
            wants_list_cache
        };

        Self {
            step_keys,
            list_cache,
        }
    }
}

impl Default for RevisionListAcceleration {
    fn default() -> Self {
        Self {
            step_keys: true,
            list_cache: true,
        }
    }
}

/// Builds a [`ServerTlsConfig`] for a gRPC server endpoint.
///
/// `cert_path` and `key_path` are the server's own certificate and private key.
/// `cert_chain_path`, when supplied, is the CA certificate used to verify client
/// certificates; client certificates are accepted but not required. Without it
/// no client verification is configured.
#[lore_macro::test_pub]
fn build_server_tls_config(
    cert_path: PathBuf,
    key_path: PathBuf,
    cert_chain_path: Option<PathBuf>,
) -> Result<ServerTlsConfig> {
    info!("Loading TLS certs - cert: {cert_path:?} key: {key_path:?}");
    let identity = Identity::from_pem(std::fs::read(&cert_path)?, std::fs::read(&key_path)?);
    let mut tls = ServerTlsConfig::new()
        .identity(identity)
        .client_auth_optional(true);
    if let Some(chain_path) = cert_chain_path {
        info!("Loading CA cert for client verification: {chain_path:?}");
        tls = tls.client_ca_root(Certificate::from_pem(std::fs::read(chain_path)?));
    }
    Ok(tls)
}

#[derive(Debug, Default)]
pub struct GrpcServerBuilder<State>(State);

pub struct WantsEnvironment(());
impl GrpcServerBuilder<WantsEnvironment> {
    pub fn new() -> Self {
        Self(WantsEnvironment(()))
    }
    pub fn with_environment(
        self,
        environment: EnvironmentConfig,
    ) -> GrpcServerBuilder<WantsFeature> {
        GrpcServerBuilder(WantsFeature { environment })
    }
}

pub struct WantsFeature {
    environment: EnvironmentConfig,
}

impl GrpcServerBuilder<WantsFeature> {
    /// `branch_list_reads` serves the `BranchList` calls of this server, and of every other server
    /// of the process given the same reads.
    pub fn with_feature(
        self,
        feature: FeatureSettings,
        branch_list_reads: Arc<BranchListReads>,
    ) -> GrpcServerBuilder<WantsImmutableStore> {
        GrpcServerBuilder(WantsImmutableStore {
            environment: self.0.environment,
            feature,
            branch_list_reads,
        })
    }
}

pub struct WantsImmutableStore {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
}

impl GrpcServerBuilder<WantsImmutableStore> {
    /// `local_store` is the store this node holds its own copy of content in, or `immutable_store`
    /// itself where it holds none. `local_tier` is the store that reads through `immutable_store`
    /// fill with what they read, and `None` where they fill none.
    pub fn with_immutable_store(
        self,
        immutable_store: Arc<dyn ImmutableStore>,
        local_store: Arc<dyn ImmutableStore>,
        local_tier: Option<Arc<dyn ImmutableStore>>,
    ) -> GrpcServerBuilder<WantsMutableStore> {
        GrpcServerBuilder(WantsMutableStore {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store,
            local_store,
            local_tier,
        })
    }
}

pub struct WantsMutableStore {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
}

impl GrpcServerBuilder<WantsMutableStore> {
    pub fn with_mutable_store(
        self,
        mutable_store: Arc<dyn MutableStore>,
    ) -> GrpcServerBuilder<MaybeLockStore> {
        GrpcServerBuilder(MaybeLockStore {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store,
        })
    }
}

pub struct MaybeLockStore {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
}

impl GrpcServerBuilder<MaybeLockStore> {
    pub fn with_lock_stores(self, lock_stores: LockStores) -> GrpcServerBuilder<WantsNotification> {
        GrpcServerBuilder(WantsNotification {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores,
        })
    }
}

pub struct WantsNotification {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
}

impl GrpcServerBuilder<WantsNotification> {
    pub fn with_notification(
        self,
        sender: Arc<dyn NotificationSender>,
        service: Option<NotificationService>,
    ) -> GrpcServerBuilder<MaybeHookDispatcher> {
        GrpcServerBuilder(MaybeHookDispatcher {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores: self.0.lock_stores,
            notification_sender: sender,
            notification_service: service,
        })
    }
}

pub struct MaybeHookDispatcher {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
}

impl GrpcServerBuilder<MaybeHookDispatcher> {
    pub fn with_hook_dispatcher(
        self,
        hook_dispatcher: Arc<HookDispatcher>,
    ) -> GrpcServerBuilder<WantsTlsConfig> {
        GrpcServerBuilder(WantsTlsConfig {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores: self.0.lock_stores,
            notification_sender: self.0.notification_sender,
            notification_service: self.0.notification_service,
            hook_dispatcher,
        })
    }
}

pub struct WantsTlsConfig {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
    hook_dispatcher: Arc<HookDispatcher>,
}

impl GrpcServerBuilder<WantsTlsConfig> {
    pub fn with_tls_config(
        self,
        cert_path: Option<PathBuf>,
        key_path: Option<PathBuf>,
        cert_chain_path: Option<PathBuf>,
    ) -> Result<GrpcServerBuilder<WantsAdminEndpoints>> {
        let tls_config = match (cert_path, key_path) {
            (Some(cert_path), Some(key_path)) => Some(build_server_tls_config(
                cert_path,
                key_path,
                cert_chain_path,
            )?),
            (None, None) => None,
            _ => {
                return Err(anyhow!(
                    "TLS is partially configured: cert_file and pkey_file must both be set or both be absent"
                ));
            }
        };

        Ok(GrpcServerBuilder(WantsAdminEndpoints {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores: self.0.lock_stores,
            hook_dispatcher: self.0.hook_dispatcher,
            notification_sender: self.0.notification_sender,
            notification_service: self.0.notification_service,
            tls_config,
        }))
    }
}

pub struct WantsAdminEndpoints {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    hook_dispatcher: Arc<HookDispatcher>,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
    tls_config: Option<ServerTlsConfig>,
}

impl GrpcServerBuilder<WantsAdminEndpoints> {
    pub fn with_admin_endpoints(
        self,
        settings: HashMap<String, String>,
        features: Vec<String>,
    ) -> GrpcServerBuilder<WantsHttp2Config> {
        let admin_svc = LoreAdminService::new(
            settings,
            features,
            self.0.immutable_store.clone(),
            self.0.mutable_store.clone(),
            self.0.notification_sender.clone(),
            self.0.hook_dispatcher.clone(),
        );
        GrpcServerBuilder(WantsHttp2Config {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores: self.0.lock_stores,
            notification_sender: self.0.notification_sender,
            notification_service: self.0.notification_service,
            hook_dispatcher: self.0.hook_dispatcher,
            tls_config: self.0.tls_config,
            admin_svc,
        })
    }
}

pub struct WantsHttp2Config {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
    hook_dispatcher: Arc<HookDispatcher>,
    tls_config: Option<ServerTlsConfig>,
    admin_svc: LoreAdminService,
}

/// The two server-side bounds a partition-scoped RPC answers to. They stay
/// separate because neither can stand in for the other: the authorization
/// bound covers one online call this server makes and nothing else, while
/// stretching it over the handler would also span tonic's decode of the
/// request body and so expire on a client that is slow to finish sending.
#[derive(Clone, Copy, Debug)]
pub struct GrpcTimeouts {
    /// What a handler allows itself for the work it owns. Kept below the load
    /// balancer's timeout so a stuck request is observed here rather than as
    /// a 504 at the balancer.
    pub request_handler: Duration,
    /// What the partition-access check ahead of a handler allows for reaching
    /// the authorizer.
    pub authorization: Duration,
}

impl GrpcServerBuilder<WantsHttp2Config> {
    pub fn with_http2_config(
        self,
        http2_keep_alive_interval: Option<Duration>,
        http2_keep_alive_timeout: Option<Duration>,
        timeouts: GrpcTimeouts,
        service_settings: GrpcPublicServicesSettings,
        user_agent_filter: Arc<UserAgentFilter>,
        forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
    ) -> GrpcServerBuilder<MaybeJwtVerifier> {
        GrpcServerBuilder(MaybeJwtVerifier {
            environment: self.0.environment,
            feature: self.0.feature,
            branch_list_reads: self.0.branch_list_reads,
            immutable_store: self.0.immutable_store,
            local_store: self.0.local_store,
            local_tier: self.0.local_tier,
            mutable_store: self.0.mutable_store,
            lock_stores: self.0.lock_stores,
            notification_sender: self.0.notification_sender,
            notification_service: self.0.notification_service,
            hook_dispatcher: self.0.hook_dispatcher,
            tls_config: self.0.tls_config,
            admin_svc: self.0.admin_svc,
            http2_keep_alive_interval,
            http2_keep_alive_timeout,
            request_handler_timeout: timeouts.request_handler,
            authorization_timeout: timeouts.authorization,
            service_settings,
            user_agent_filter,
            forwarded_requests,
        })
    }
}

pub struct MaybeJwtVerifier {
    environment: EnvironmentConfig,
    feature: FeatureSettings,
    branch_list_reads: Arc<BranchListReads>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
    hook_dispatcher: Arc<HookDispatcher>,
    tls_config: Option<ServerTlsConfig>,
    admin_svc: LoreAdminService,
    http2_keep_alive_interval: Option<Duration>,
    http2_keep_alive_timeout: Option<Duration>,
    request_handler_timeout: Duration,
    authorization_timeout: Duration,
    service_settings: GrpcPublicServicesSettings,
    user_agent_filter: Arc<UserAgentFilter>,
    forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
}

impl GrpcServerBuilder<MaybeJwtVerifier> {
    fn make_lock_service(
        settings: &ServiceSettings,
        inner: LoreLockService,
    ) -> LockServiceServer<LoreLockService> {
        let mut lock_service = LockServiceServer::new(inner);

        if let Some(max_encoding_message_size) = settings.max_encoding_message_size {
            lock_service = lock_service.max_encoding_message_size(max_encoding_message_size);
        }

        lock_service
    }

    /// The one registration path for a partition-scoped service: the JWT
    /// interceptor verifies the token, and the [`PartitionAccessLayer`]
    /// inside it asks the configured authorizer whether that caller may
    /// reach the partition the request names. Per-operation permissions are
    /// checked in the handlers, answered from the `PartitionGrants`
    /// extension the layer exposes (or the authorizer, when the grants are
    /// not enumerable).
    ///
    /// This layer checks access only from the request metadata headers,
    /// which covers most of the operations. If the authorization decision
    /// needs to be done based on a request body value, needs custom authz
    /// check inside the handler (e.g. notification subscribe, lock action
    /// checks). The middleware sees the request body only as a binary stream,
    /// so we cannot easily action on any body values.
    ///
    /// `authorization_timeout` bounds that access check alone, not the
    /// service behind it: the body is decoded inside the wrapped service, so
    /// a bound reaching that far would charge a client's send time to the
    /// server. Handlers time out their own work.
    fn partition_scoped<S>(
        service: S,
        jwt_interceptor: &JWTInterceptor,
        authorizer: &Arc<dyn RepositoryAuthorizer>,
        authorization_timeout: Duration,
    ) -> tonic::service::interceptor::InterceptedService<PartitionAccessService<S>, JWTInterceptor>
    {
        tonic::service::interceptor::InterceptedService::new(
            PartitionAccessLayer::new(authorizer.clone(), authorization_timeout).layer(service),
            jwt_interceptor.clone(),
        )
    }

    pub fn with_token_verification(
        self,
        token_verification: TokenVerification,
        repository_authorizer: Arc<dyn RepositoryAuthorizer>,
        repository_catalog: Arc<dyn RepositoryCatalog>,
        repository_registry: RepositoryRegistry,
    ) -> Result<GrpcServerBuilder<WantsAddress>> {
        let rpc_timeout = self.0.request_handler_timeout;
        let authorization_timeout = self.0.authorization_timeout;
        let services = &self.0.service_settings;
        let mut registered = Vec::new();
        let mut check_enabled = |settings: &dyn GrpcServiceSettings, name: &'static str| {
            let enabled = settings.enabled();
            info!(service = name, enabled, "Public gRPC service enabled");
            if enabled {
                registered.push(name);
            }
            enabled
        };

        let metrics_layer = tower::ServiceBuilder::new()
            .layer(GrpcMetricsLayer::new(self.0.user_agent_filter.clone()));
        let mut server = Server::builder()
            .http2_keepalive_interval(self.0.http2_keep_alive_interval)
            .http2_keepalive_timeout(self.0.http2_keep_alive_timeout);
        if let Some(tls_config) = self.0.tls_config {
            server = server.tls_config(tls_config)?;
        }
        let trace_layer_config = {
            let mut config = TraceLayerConfig::default();
            config.grpc_codes_as_success.push(GrpcCode::Unauthenticated);
            config
        };
        let mut router = server
            // Outermost, so everything inward runs on core: this stack is served
            // from net.
            .layer(CoreHopLayer)
            .layer(
                CorrelationIdLayerBuilder::new()
                    .with_grpc_tracer(trace_layer_config)
                    .build(),
            )
            .layer(LoreTracingLayer {})
            .layer(metrics_layer)
            .layer(GrpcResponseTraceLayer {})
            // Innermost: the layers above must observe the reclassified status.
            .layer(MalformedRequestLayer::new(self.0.user_agent_filter))
            // Empty routes turn the `Server` into a `Router` without mounting
            // anything; unmatched paths answer UNIMPLEMENTED.
            .add_routes(Routes::default());

        let revision_diff_config = crate::grpc::thinclient::v1::revision_diff::RevisionDiffConfig {
            source_cap: self.0.feature.revision_diff_source_cap.unwrap_or(
                crate::grpc::thinclient::v1::revision_diff::DEFAULT_REVISION_DIFF_SOURCE_CAP,
            ),
            history_walk_concurrency: self.0.feature.revision_diff_history_walk_concurrency,
        };
        let history_step_size = self
            .0
            .feature
            .history_step_size
            .unwrap_or(DEFAULT_HISTORY_STEP_SIZE);
        let acceleration = RevisionListAcceleration::from_feature(&self.0.feature);
        let thin_client_v1_svc = LoreThinClientV1Service::new(
            self.0.immutable_store.clone(),
            self.0.mutable_store.clone(),
            repository_authorizer.clone(),
            rpc_timeout,
            revision_diff_config,
            history_step_size,
            acceleration,
        );

        let mut admin_svc = self.0.admin_svc;
        admin_svc.set_auth(
            token_verification.verifier().cloned(),
            repository_authorizer.clone(),
        );
        admin_svc.set_rpc_timeout(rpc_timeout);

        let storage_svc = LoreStorageService::new(
            self.0.immutable_store.clone(),
            self.0.local_store.clone(),
            self.0.mutable_store.clone(),
            repository_authorizer.clone(),
        )
        .with_hook_dispatcher(self.0.hook_dispatcher.clone());
        let revision_svc = ServiceBuilder::new().service(LoreRevisionService::new(
            self.0.immutable_store.clone(),
            self.0.local_tier.clone(),
            self.0.mutable_store.clone(),
            self.0.notification_sender.clone(),
            self.0.hook_dispatcher.clone(),
            repository_authorizer.clone(),
            history_step_size,
            acceleration,
            rpc_timeout,
            self.0.feature.branch_push_max_fragment_lookups_in_flight(),
            self.0.lock_stores.causal.clone(),
        ));
        let revision_v1_svc = LoreRevisionV1Service::new(
            self.0.immutable_store.clone(),
            self.0.local_tier.clone(),
            self.0.mutable_store.clone(),
            self.0.notification_sender.clone(),
            self.0.hook_dispatcher.clone(),
            repository_authorizer.clone(),
            history_step_size,
            acceleration,
            self.0.forwarded_requests.clone(),
            rpc_timeout,
            self.0.feature.branch_list_concurrency(),
            self.0.branch_list_reads,
            self.0.feature.branch_push_max_fragment_lookups_in_flight(),
            self.0.lock_stores.causal.clone(),
        );
        let repository_svc = LoreRepositoryService::new(
            repository_registry.clone(),
            repository_authorizer.clone(),
            repository_catalog.clone(),
            self.0.immutable_store.clone(),
            self.0.mutable_store.clone(),
            self.0.hook_dispatcher.clone(),
            rpc_timeout,
        );
        let repository_v1_svc = LoreRepositoryV1Service::new(
            repository_registry,
            repository_authorizer.clone(),
            repository_catalog,
            self.0.notification_sender.clone(),
            self.0.immutable_store.clone(),
            self.0.mutable_store.clone(),
            self.0.hook_dispatcher.clone(),
            self.0.forwarded_requests.clone(),
            rpc_timeout,
            self.0.lock_stores.causal.clone(),
        );

        let environment_svc = LoreEnvironmentService::new(self.0.environment.clone());
        let environment_v1_svc = LoreEnvironmentV1Service::new(self.0.environment);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let causal_lock_svc = self.0.lock_stores.causal.clone().map(|causal| {
            LoreCausalLockService::new(
                CausalLockServiceParts {
                    immutable_store: self.0.immutable_store.clone(),
                    mutable_store: self.0.mutable_store.clone(),
                    causal,
                    legacy: self.0.lock_stores.legacy.clone(),
                    notification: self.0.notification_sender.clone(),
                    hook_dispatcher: self.0.hook_dispatcher.clone(),
                    authorizer: repository_authorizer.clone(),
                    shutdown: shutdown.clone(),
                },
                services.causal_lock_service.max_acquire_streams(),
                services.causal_lock_service.acquire_limits(),
            )
        });
        let lock_svc = self.0.lock_stores.legacy.map(|lock_store| {
            LoreLockService::new(
                lock_store,
                self.0.notification_sender.clone(),
                repository_authorizer.clone(),
                self.0.forwarded_requests.clone(),
                rpc_timeout,
            )
            .with_hook_dispatcher(self.0.hook_dispatcher.clone())
        });

        let notification_service = self.0.notification_service;

        let authenticated = token_verification.verifier().is_some();
        let jwt_interceptor = JWTInterceptor::new(token_verification);

        if check_enabled(&services.admin_service, "admin_service") {
            router = router.add_service(AdminServiceServer::new(admin_svc));
        }
        if check_enabled(&services.storage_service, "storage_service") {
            router = router
                .add_service(Self::partition_scoped(
                    StorageServiceServer::new(storage_svc.clone()),
                    &jwt_interceptor,
                    &repository_authorizer,
                    authorization_timeout,
                ))
                .add_service(Self::partition_scoped(
                    storage_service_v1_server::StorageServiceServer::new(storage_svc),
                    &jwt_interceptor,
                    &repository_authorizer,
                    authorization_timeout,
                ));
        }
        if check_enabled(&services.revision_service, "revision_service") {
            router = router
                .add_service(Self::partition_scoped(
                    RevisionServiceServer::new(revision_svc),
                    &jwt_interceptor,
                    &repository_authorizer,
                    authorization_timeout,
                ))
                .add_service(Self::partition_scoped(
                    revision_v1_server::RevisionServiceServer::new(revision_v1_svc),
                    &jwt_interceptor,
                    &repository_authorizer,
                    authorization_timeout,
                ));
        }
        if check_enabled(&services.thin_client_service, "thin_client_service") {
            router = router.add_service(Self::partition_scoped(
                thin_client_v1_server::ThinClientServiceServer::new(thin_client_v1_svc),
                &jwt_interceptor,
                &repository_authorizer,
                authorization_timeout,
            ));
        }
        if check_enabled(&services.repository_service, "repository_service") {
            router = router
                .add_service(RepositoryServiceServer::with_interceptor(
                    repository_svc,
                    jwt_interceptor.clone(),
                ))
                .add_service(
                    repository_v1_server::RepositoryServiceServer::with_interceptor(
                        repository_v1_svc,
                        jwt_interceptor.clone(),
                    ),
                );
        }
        if check_enabled(&services.environment_service, "environment_service") {
            router = router
                .add_service(EnvironmentServiceServer::new(environment_svc))
                .add_service(environment_v1_server::EnvironmentServiceServer::new(
                    environment_v1_svc,
                ));
        }
        if let Some(lock_svc) = lock_svc
            && check_enabled(&services.lock_service, "lock_service")
        {
            let lock_service = Self::make_lock_service(services.lock_service.general(), lock_svc);
            router = router.add_service(Self::partition_scoped(
                lock_service,
                &jwt_interceptor,
                &repository_authorizer,
                authorization_timeout,
            ));
        }
        if let Some(causal_lock_svc) = causal_lock_svc
            && check_enabled(&services.causal_lock_service, "causal_lock_service")
        {
            let mut causal_lock_service = CausalLockServiceServer::new(causal_lock_svc);
            if let Some(size) = services
                .causal_lock_service
                .general
                .max_encoding_message_size
            {
                causal_lock_service = causal_lock_service.max_encoding_message_size(size);
            }
            router = router.add_service(Self::partition_scoped(
                causal_lock_service,
                &jwt_interceptor,
                &repository_authorizer,
                authorization_timeout,
            ));
        }
        if let Some(notification_service) = notification_service
            && check_enabled(&services.notification_service, "notification_service")
        {
            router = router.add_service(
                lore_notification::NotificationServiceServer::with_interceptor(
                    notification_service,
                    jwt_interceptor.clone(),
                ),
            );
        }

        info!(
            services = registered.join(", "),
            authenticated, "Registered public gRPC services"
        );
        if registered.is_empty() {
            warn!(
                "No public gRPC services registered; every RPC on this listener \
                 will answer UNIMPLEMENTED"
            );
        }

        Ok(GrpcServerBuilder(WantsAddress {
            router,
            stop: shutdown,
        }))
    }
}

pub struct WantsAddress {
    router: GrpcRouter,
    /// The shutdown signal at which `Acquire` streams end.
    stop: tokio_util::sync::CancellationToken,
}

/// `signal`, after which `stop` is cancelled, as the server starts to drain its connections.
async fn and_stop(
    stop: tokio_util::sync::CancellationToken,
    signal: impl Future<Output = ()> + Send + 'static,
) {
    signal.await;
    stop.cancel();
}

impl GrpcServerBuilder<WantsAddress> {
    /// Serves on the net runtime. Handler bodies are hopped back to core by the
    /// [`CoreHopLayer`] at the outside of the stack, so only the transport and
    /// h2 driver stay here.
    pub async fn serve(
        self,
        addr: SocketAddr,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let signal = and_stop(self.0.stop, signal);
        lore_spawn_net!(async move { self.0.router.serve_with_shutdown(addr, signal).await })
            .await??;
        Ok(())
    }

    /// Serve on a socket the caller already bound, so the port is held from the moment it is
    /// chosen.
    ///
    /// [`GrpcServerBuilder::serve`] binds the address itself, which leaves the caller no way to
    /// reserve a port and hand it over: between learning a free port and this binding it, anything
    /// on the machine can take it. A caller that cannot tolerate that window binds first and passes
    /// the socket.
    ///
    /// The socket arrives as [`std::net::TcpListener`] rather than tokio's, because a tokio
    /// listener belongs to the runtime that created it and this serves on the net runtime; the
    /// conversion happens there. Each connection it accepts has `TCP_NODELAY` set, as on the
    /// address [`Self::serve`] binds.
    pub async fn serve_with_listener(
        self,
        listener: std::net::TcpListener,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let signal = and_stop(self.0.stop, signal);
        lore_spawn_net!(async move {
            self.0
                .router
                .serve_with_incoming_shutdown(accepted_connections(listener)?, signal)
                .await
                .map_err(anyhow::Error::from)
        })
        .await??;
        Ok(())
    }
}

/// The connections `listener` accepts, each with `TCP_NODELAY` set, as on the address
/// [`GrpcServerBuilder::serve`] binds: without it, a small write the server makes while an earlier
/// segment is unacknowledged waits for the peer's delayed acknowledgement. Call it on the runtime
/// that serves the connections: the listener registers with the runtime it is converted on.
pub(super) fn accepted_connections(
    listener: std::net::TcpListener,
) -> std::io::Result<TcpIncoming> {
    listener.set_nonblocking(true)?;
    Ok(TcpIncoming::from(tokio::net::TcpListener::from_std(listener)?).with_nodelay(Some(true)))
}

/// Serves a minimal gRPC server with only the environment endpoint in maintenance mode.
/// The environment endpoint returns UNAVAILABLE status to signal that the server is in
/// maintenance.
pub async fn serve_maintenance(
    environment: EnvironmentConfig,
    addr: SocketAddr,
    cert_path: Option<PathBuf>,
    key_path: Option<PathBuf>,
    cert_chain_path: Option<PathBuf>,
    signal: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let environment_svc = LoreEnvironmentService::maintenance(environment.clone());
    let environment_v1_svc = LoreEnvironmentV1Service::maintenance(environment);

    let mut server = Server::builder();
    match (cert_path, key_path) {
        (Some(cert_path), Some(key_path)) => {
            info!("Loading maintenance TLS certs - cert: {cert_path:?} key: {key_path:?}");
            let tls_config = build_server_tls_config(cert_path, key_path, cert_chain_path)?;
            server = server.tls_config(tls_config)?;
        }
        (None, None) => {}
        _ => {
            return Err(anyhow!(
                "Maintenance TLS is partially configured: cert_file and pkey_file must both be set or both be absent"
            ));
        }
    }

    // Served from net like the other listeners. No `CoreHopLayer`: both handlers
    // only return UNAVAILABLE, so there is nothing to keep off net.
    let router = server
        .add_service(EnvironmentServiceServer::new(environment_svc))
        .add_service(environment_v1_server::EnvironmentServiceServer::new(
            environment_v1_svc,
        ));
    lore_spawn_net!(async move { router.serve_with_shutdown(addr, signal).await }).await??;

    Ok(())
}
