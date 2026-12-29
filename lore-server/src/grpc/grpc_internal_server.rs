// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use lore_base::lore_spawn_net;
use lore_proto::lock::forwarded_lock_service_server::ForwardedLockServiceServer;
use lore_proto::lore::repository::v1::forwarded_repository_service_server::ForwardedRepositoryServiceServer;
use lore_proto::lore::revision::v1::forwarded_revision_service_server::ForwardedRevisionServiceServer;
use lore_proto::rpc::replication_service_server::ReplicationServiceServer;
use lore_revision::lock::LockStore;
use lore_revision::notification::NotificationSender;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_telemetry::grpc_tower_layer::GrpcMetricsLayer;
use lore_telemetry::user_agent_filter::UserAgentFilter;
use tonic::transport::Certificate;
use tonic::transport::Identity;
use tonic::transport::Server;
use tonic::transport::ServerTlsConfig;
use tracing::info;

use crate::auth::jwt::JwtVerifier;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::correlation::layer::CorrelationIdLayerBuilder;
use crate::correlation::layer::TraceLayerConfig;
use crate::grpc;
use crate::grpc::forwarded_lock_service::LoreForwardedLockService;
use crate::grpc::forwarded_repository::v1::service::LoreForwardedRepositoryV1Service;
use crate::grpc::forwarded_revision::v1::service::LoreForwardedRevisionV1Service;
use crate::grpc::replication_service::LoreReplicationService;
use crate::grpc::revision::v1::branch_list::BranchListReads;
use crate::grpc::tower::grpc_response_trace::GrpcResponseTraceLayer;
use crate::grpc::tower::tracing::LoreTracingLayer;
use crate::hooks::HookDispatcher;
use crate::lock::causal::CausalStore;

// Why Tower, why?
// Just try to make this type alias match the 'router' type in GrpcServerBuilder.
// Copy and paste from the rust compiler for sanity
type GrpcRouter = tonic::transport::server::Router<
    tower::layer::util::Stack<
        grpc::tower::grpc_response_trace::GrpcResponseTraceLayer,
        tower::layer::util::Stack<
            tower::ServiceBuilder<
                tower::layer::util::Stack<
                    lore_telemetry::grpc_tower_layer::GrpcMetricsLayer,
                    tower::layer::util::Identity,
                >,
            >,
            tower::layer::util::Stack<
                grpc::tower::tracing::LoreTracingLayer,
                tower::layer::util::Stack<
                    tower::layer::util::Stack<
                        tower_http::trace::TraceLayer<
                            tower_http::classify::SharedClassifier<
                                tower_http::classify::GrpcErrorsAsFailures,
                            >,
                            crate::correlation::span::MakeCorrelationIdSpan,
                        >,
                        crate::correlation::layer::CorrelationIdLayer,
                    >,
                    tower::layer::util::Stack<
                        crate::util::core_hop::CoreHopLayer,
                        tower::layer::util::Identity,
                    >,
                >,
            >,
        >,
    >,
>;

#[derive(Debug, Default)]
pub struct GrpcInternalServerBuilder<State>(State);

pub struct WantsComponents(());

impl GrpcInternalServerBuilder<WantsComponents> {
    pub fn new() -> Self {
        Self(WantsComponents(()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_components(
        self,
        local_immutable_store: Arc<dyn ImmutableStore>,
        immutable_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        lock_store: Option<Arc<dyn LockStore>>,
        causal: Option<CausalStore>,
        notification_sender: Arc<dyn NotificationSender>,
        hook_dispatcher: Arc<HookDispatcher>,
        registry: RepositoryRegistry,
        jwt_verifier: Option<JwtVerifier>,
        repository_authorizer: Arc<dyn RepositoryAuthorizer>,
        branch_list_concurrency: NonZeroUsize,
        branch_list_reads: Arc<BranchListReads>,
    ) -> anyhow::Result<GrpcInternalServerBuilder<WantsTlsConfig>> {
        if !local_immutable_store.is_local() {
            return Err(anyhow!("Immutable store must be a local store"));
        }

        Ok(GrpcInternalServerBuilder(WantsTlsConfig {
            local_immutable_store,
            immutable_store,
            mutable_store,
            lock_store,
            causal,
            notification_sender,
            hook_dispatcher,
            registry,
            jwt_verifier,
            repository_authorizer,
            branch_list_concurrency,
            branch_list_reads,
        }))
    }
}

pub struct WantsTlsConfig {
    local_immutable_store: Arc<dyn ImmutableStore>,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    lock_store: Option<Arc<dyn LockStore>>,
    causal: Option<CausalStore>,
    notification_sender: Arc<dyn NotificationSender>,
    hook_dispatcher: Arc<HookDispatcher>,
    registry: RepositoryRegistry,
    jwt_verifier: Option<JwtVerifier>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    branch_list_concurrency: NonZeroUsize,
    branch_list_reads: Arc<BranchListReads>,
}

impl GrpcInternalServerBuilder<WantsTlsConfig> {
    /// Configure TLS. The gRPC internal endpoint only supports two modes:
    /// either all three of `cert_path`, `key_path`, `cert_chain_path` are
    /// supplied (mTLS) or all three are `None` (untrusted; the caller is
    /// responsible for having validated that this is acceptable, e.g. via
    /// `verify_client_certs = false`). Anything in between is rejected
    /// rather than silently downgrading to server-only TLS.
    pub fn with_tls_config(
        self,
        cert_path: Option<PathBuf>,
        key_path: Option<PathBuf>,
        cert_chain_path: Option<PathBuf>,
    ) -> anyhow::Result<GrpcInternalServerBuilder<WantsHttp2Config>> {
        let tls_config = match (cert_path, key_path, cert_chain_path) {
            (Some(cert_path), Some(key_path), Some(cert_chain_path)) => {
                info!("Loading TLS certs - cert: {cert_path:?} key: {key_path:?}");
                let identity =
                    Identity::from_pem(std::fs::read(cert_path)?, std::fs::read(key_path)?);

                info!("Using CA cert: {cert_chain_path:?}");
                let ca_cert = std::fs::read(cert_chain_path)?;

                Some(
                    ServerTlsConfig::new()
                        .identity(identity)
                        .client_ca_root(Certificate::from_pem(ca_cert)),
                )
            }
            (None, None, None) => None,
            (cert, key, chain) => {
                return Err(anyhow!(
                    "gRPC internal TLS is partially configured: cert={}, key={}, cert_chain={}. \
                     Provide all three or none",
                    cert.is_some(),
                    key.is_some(),
                    chain.is_some(),
                ));
            }
        };

        Ok(GrpcInternalServerBuilder(WantsHttp2Config {
            local_immutable_store: self.0.local_immutable_store,
            immutable_store: self.0.immutable_store,
            mutable_store: self.0.mutable_store,
            lock_store: self.0.lock_store,
            causal: self.0.causal,
            notification_sender: self.0.notification_sender,
            hook_dispatcher: self.0.hook_dispatcher,
            registry: self.0.registry,
            jwt_verifier: self.0.jwt_verifier,
            repository_authorizer: self.0.repository_authorizer,
            branch_list_concurrency: self.0.branch_list_concurrency,
            branch_list_reads: self.0.branch_list_reads,
            tls_config,
        }))
    }
}

pub struct WantsHttp2Config {
    local_immutable_store: Arc<dyn ImmutableStore>,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    lock_store: Option<Arc<dyn LockStore>>,
    causal: Option<CausalStore>,
    notification_sender: Arc<dyn NotificationSender>,
    hook_dispatcher: Arc<HookDispatcher>,
    registry: RepositoryRegistry,
    jwt_verifier: Option<JwtVerifier>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    branch_list_concurrency: NonZeroUsize,
    branch_list_reads: Arc<BranchListReads>,
    tls_config: Option<ServerTlsConfig>,
}

impl GrpcInternalServerBuilder<WantsHttp2Config> {
    pub fn with_http2_config(
        self,
        http2_keep_alive_interval: Option<Duration>,
        http2_keep_alive_timeout: Option<Duration>,
        user_agent_filter: Arc<UserAgentFilter>,
        rpc_timeout: Duration,
    ) -> anyhow::Result<GrpcInternalServerBuilder<WantsAddress>> {
        let metrics_layer =
            tower::ServiceBuilder::new().layer(GrpcMetricsLayer::new(user_agent_filter));
        let mut server = Server::builder()
            .http2_keepalive_interval(http2_keep_alive_interval)
            .http2_keepalive_timeout(http2_keep_alive_timeout);

        if let Some(tls_config) = self.0.tls_config {
            server = server.tls_config(tls_config)?;
        }
        let tracing_levels = TraceLayerConfig::default();
        let mut router = server
            // Outermost, so everything inward runs on core: this stack is served
            // from net.
            .layer(crate::util::core_hop::CoreHopLayer)
            .layer(
                CorrelationIdLayerBuilder::new()
                    .with_grpc_tracer(tracing_levels)
                    .build(),
            )
            .layer(LoreTracingLayer {})
            .layer(metrics_layer)
            .layer(GrpcResponseTraceLayer {})
            .add_service(ReplicationServiceServer::new(LoreReplicationService::new(
                self.0.local_immutable_store,
            )?));

        router = router.add_service(ForwardedRevisionServiceServer::new(
            LoreForwardedRevisionV1Service::new(
                self.0.immutable_store.clone(),
                self.0.mutable_store.clone(),
                self.0.notification_sender.clone(),
                self.0.hook_dispatcher.clone(),
                rpc_timeout,
                self.0.branch_list_concurrency,
                self.0.branch_list_reads,
                self.0.causal,
            ),
        ));

        router = router.add_service(ForwardedRepositoryServiceServer::new(
            LoreForwardedRepositoryV1Service::new(
                self.0.registry,
                self.0.jwt_verifier,
                self.0.repository_authorizer,
                self.0.immutable_store,
                self.0.mutable_store,
                self.0.hook_dispatcher.clone(),
                rpc_timeout,
            ),
        ));

        if let Some(lock_store) = self.0.lock_store {
            router = router.add_service(ForwardedLockServiceServer::new(
                LoreForwardedLockService::new(lock_store, self.0.notification_sender, rpc_timeout)
                    .with_hook_dispatcher(self.0.hook_dispatcher),
            ));
        }

        Ok(GrpcInternalServerBuilder(WantsAddress { router }))
    }
}

pub struct WantsAddress {
    router: GrpcRouter,
}

impl GrpcInternalServerBuilder<WantsAddress> {
    /// Serves on the net runtime; see [`super::server::GrpcServerBuilder::serve`].
    pub async fn serve(
        self,
        addr: SocketAddr,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        lore_spawn_net!(async move { self.0.router.serve_with_shutdown(addr, signal).await })
            .await??;
        Ok(())
    }

    /// Serve on a socket the caller already bound; see
    /// [`super::server::GrpcServerBuilder::serve_with_listener`], which this mirrors.
    pub async fn serve_with_listener(
        self,
        listener: std::net::TcpListener,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        lore_spawn_net!(async move {
            self.0
                .router
                .serve_with_incoming_shutdown(grpc::server::accepted_connections(listener)?, signal)
                .await?;
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
