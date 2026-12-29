// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Server entry point for Lore Server.
//!
//! This module provides [`server_main()`], the public entry point that both the
//! base `loreserver` binary and derived server binaries (e.g., `lore-server-epic`)
//! call after configuring their [`ServerConfig`](crate::server_config::ServerConfig).

#[cfg(feature = "seeding")]
use std::any::Any;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use clap::Parser;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::LoreTaskLifecycleEvent;
use lore_base::runtime::LoreTaskSpawn;
use lore_base::runtime::TaskLifecycleObserver;
use lore_base::runtime::report_serving_runtime;
use lore_base::runtime::runtime;
use lore_base::runtime::serving_runtime;
use lore_base::runtime::set_task_lifecycle_observer;
use lore_base::version::LORE_LIBRARY_VERSION;
use lore_revision::cluster::topology::Topology;
use lore_revision::environment::EnvironmentConfig;
use lore_revision::lock::LockStore;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::util::store_lock_batch_size;
use lore_revision::notification::NotificationSender;
use lore_revision::runtime::execution_context;
use lore_revision::store::composite::CompositeStore;
use lore_revision::store::composite::CompositeStoreBuilder;
use lore_revision::store::composite::FreeSpace;
use lore_revision::store::remote::RemoteImmutableStore;
use lore_revision::store::remote::RemoteMutableStore;
use lore_storage::FlushOptions;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::assume_server_policies;
use lore_storage::compress::COMPRESSION_MODE;
use lore_storage::flush_stores;
use lore_storage::hash::StringHash;
use lore_storage::local::immutable_store::ImmutableStoreCreateOptions;
use lore_storage::local::store_lock::StoreHold;
use lore_telemetry::execution_state::ServerExecutionState;
use lore_telemetry::user_agent_filter::UserAgentFilter;
use lore_transport::quic::chunking::Held;
use lore_transport::quic::client;
use lore_transport::quic::client::ClientCerts;
use lore_transport::quic::client::STREAM_COUNT;
use lore_transport::quic::client::ServiceClient;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE_V4;
use lore_transport::quic::storage_service::client::StorageClient;
use lore_transport::set_fallback_user_agent_product;
use lore_transport::user_agent_with_component;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::UpDownCounter;
use opentelemetry_sdk::resource::ResourceDetector;
use rustls::server::NoClientAuth;
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tracing::Instrument;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::info_span;
use tracing::trace;
use tracing::warn;

use crate::auth::jwt::JwtVerifier;
use crate::auth::jwt::TokenVerification;
use crate::auth::oidc::advertised_oidc;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_catalog::RepositoryCatalog;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::grpc::GrpcInternalServerBuilder;
use crate::grpc::GrpcServerBuilder;
use crate::grpc::GrpcTimeouts;
use crate::grpc::forwarded_requests::ForwardedRequests;
use crate::grpc::forwarded_requests::GrpcForwardedRequests;
use crate::grpc::notification_service::NotificationService;
use crate::grpc::revision::v1::branch_list::BranchListReads;
use crate::grpc::revision::v1::service::RevisionServiceInstrumentProvider;
use crate::grpc::server::CausalLockServiceSettings;
use crate::hooks::HookDispatcher;
use crate::hooks::HookRegistrationContext;
use crate::hooks::HookRegistry;
use crate::http::LoreHttpServer;
use crate::http::security_headers::ContentTypePolicy;
use crate::http::server::LoreHttpServerSettings;
use crate::http::server::PresignSettings;
use crate::lock::LockStores;
use crate::lock::causal::CausalStore;
use crate::plugins;
use crate::plugins::PluginRegistry;
use crate::plugins::traits::NotificationPluginContext;
use crate::protocol::attribute_map::AttributeMap;
use crate::quic::StreamDataHandler;
use crate::quic::StreamHandlerFactory;
use crate::quic::quinn::QuinnConfigBuilder;
use crate::quic::quinn::QuinnServer;
use crate::quic::quinn::build_cert_verifier;
use crate::quic::quinn::service_store::ServiceStore;
use crate::quic::quinn::service_store::StreamDataHandlerBuilder;
use crate::quic::replication_store_service;
use crate::quic::replication_store_service::client::ReplicationStoreClient;
use crate::quic::replication_store_service::client_container;
use crate::quic::replication_store_service::client_container::ClientContainerConfig;
use crate::quic::replication_store_service::server::ReplicationStoreService;
use crate::quic::storage_service::StorageService;
use crate::quic::stream_handler::AdmissionLimits;
use crate::quic::stream_handler::HeldLimitTooLow;
use crate::quic::stream_handler::HeldLimits;
use crate::quic::stream_handler::StreamHandler;
use crate::server_config::ServerConfig;
use crate::settings::CompositeStoreSettings;
use crate::settings::CompositeSubStoreSettings;
use crate::settings::GrpcSettings;
use crate::settings::HttpSettings;
use crate::settings::ImmutableStoreSettings;
use crate::settings::LocalImmutableStoreSettings;
use crate::settings::LocalMutableStoreSettings;
use crate::settings::LockStoreSettings;
use crate::settings::MutableStoreSettings;
use crate::settings::NotificationSettings;
use crate::settings::QuicSettings;
use crate::settings::RemoteStoreSettings;
use crate::settings::ReplicatedStoreSettings;
use crate::settings::ReplicationMode;
use crate::settings::Settings;
use crate::settings::default_authorization_timeout_seconds;
use crate::store::replica_factory::ReplicationStoreTargetFactory;
use crate::store::replicated_store::ReplicatedResponseObserver;
use crate::store::replicated_store::ReplicatedStore;
use crate::store::resolve_plugin_config_with_fallback;
use crate::telemetry::OtelTokioRuntimeMetrics;
use crate::telemetry::ResourceDetectorProvider;
use crate::telemetry::TelemetryInitializer;
use crate::telemetry::register_io_pool_metrics;
use crate::tls::load_client_tls;
use crate::topology::configure_topology_with_registry;
use crate::util::setup_execution;

/// Store mode constants for string-based configuration of built-in store types
mod store_mode {
    pub const LOCAL: &str = "local";
    pub const REMOTE: &str = "remote";
    pub const COMPOSITE: &str = "composite";
    pub const REPLICATED: &str = "replicated";
    /// Build no store. `[lock_store]` only.
    pub const NONE: &str = "none";
}

/// Refuses a lock-store plugin's causal lock store beside a mutable store of mode `remote`: the
/// reaper reaps the repositories the mutable store lists, and a `remote` mutable store lists none,
/// so no expired lock would ever be released or announced. The in-memory causal lock store reaps
/// the repositories its own index lists, beside any mutable store.
#[lore_macro::test_pub]
fn check_reapable(causal: &CausalStore, mutable_mode: &str) -> anyhow::Result<()> {
    if matches!(causal, CausalStore::Plugin(_)) && mutable_mode == store_mode::REMOTE {
        return Err(anyhow!(
            "A lock-store plugin's causal lock store can't run beside a `remote` mutable store: \
             its reaper reaps the repositories the mutable store lists, and a `remote` mutable \
             store lists none. Use a `local` or plugin mutable store, or lock-store mode `local`"
        ));
    }
    Ok(())
}

/// Command-line options for the Lore server binary.
///
/// All configuration is optional: with no arguments the server starts from the
/// defaults baked into the binary. Both flags also fall back to their
/// corresponding environment variables.
#[derive(Debug, Parser)]
#[command(name = "loreserver", version, about = "Lore revision control server")]
pub struct Cli {
    /// Directory of TOML config files layered over the built-in defaults.
    ///
    /// When set, the server loads (if present) `default.toml`,
    /// `<environment>.toml`, `<environment>_<region>.toml`, and `local.toml`
    /// from this directory as overrides. When unset, only the built-in defaults
    /// and environment variables are used.
    #[arg(long, value_name = "DIR", env = "LORE_CONFIG_PATH")]
    pub config: Option<String>,

    /// Environment name selecting the `<environment>.toml` override to load.
    ///
    /// Defaults to `local` when neither the flag nor `LORE_ENV` is set.
    #[arg(long, value_name = "ENV", env = "LORE_ENV")]
    pub env: Option<String>,
}

/// The runtime the server runs on, sized for serving as `settings.tokio` configures it (see
/// [`serving_runtime`]). Runs before anything else in the server builds a runtime, since each is
/// sized once.
#[lore_macro::test_pub]
fn server_runtime(settings: &Settings) -> tokio::runtime::Handle {
    serving_runtime(settings.tokio.clone())
}

/// Entry point for the Lore server.
///
/// Both the base `loreserver` binary and derived server binaries call this
/// function after configuring their [`ServerConfig`] with plugins, hooks,
/// and resource detectors. A derived binary invokes
/// `lore_server::rpmalloc_enable_thp!()` at its root, as `loreserver` does, so
/// that the allocator backs its small allocations with transparent huge pages.
///
/// This function:
/// 1. Loads settings from the configuration files
/// 2. Creates and configures the tokio runtime
/// 3. Initializes telemetry with the provided resource detectors
/// 4. Registers plugins and hooks
/// 5. Configures stores, starts endpoints, and runs until shutdown
///
/// # Example
///
/// ```no_run
/// use lore_server::server_config::ServerConfig;
///
/// // Base server with no plugins
/// lore_server::server::server_main(ServerConfig::default()).unwrap();
/// ```
pub fn server_main(config: ServerConfig) -> Result<()> {
    set_fallback_user_agent_product("lore-server".to_string());
    assume_server_policies();

    let cli = Cli::parse();
    let (settings, settings_hash) = Settings::load(cli.config.as_deref(), cli.env.as_deref())?;
    let runtime_shutdown_timeout = settings.server.runtime_shutdown_timeout_seconds;

    lore_base::log::set_log_callback(Some(server_log_dispatch));

    let runtime_handle = server_runtime(&settings);
    let result = runtime_handle.block_on({
        let execution = setup_execution(module_path!(), String::default(), String::default());
        #[allow(clippy::large_futures)]
        lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
            async_main((settings, settings_hash), config).await
        })
    });

    info!("Wait up to {runtime_shutdown_timeout} seconds for runtime shutdown");
    lore_base::runtime::runtime_shutdown_timeout(Duration::from_secs(
        runtime_shutdown_timeout as u64,
    ));

    // Released only now that the runtime has dropped every request task and what it spawned:
    // until then one could still be using the store files.
    result.map(drop)
}

/// Waits for a shutdown signal, then drains all endpoints within the given timeout.
///
/// 1. Waits for the shutdown signal (watch channel becomes `true`) or for an
///    endpoint to exit unexpectedly (which triggers the signal).
/// 2. Records the time the signal was received.
/// 3. Joins all remaining endpoint tasks.
/// 4. If the elapsed time since the signal exceeds `connection_close_timeout`,
///    force-closes any remaining endpoints.
async fn wait_for_shutdown(
    mut endpoints: JoinSet<Result<()>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    connection_close_timeout: Duration,
) -> Result<()> {
    let mut shutdown_rx = shutdown_tx.subscribe();

    // Phase 1: wait for signal or unexpected endpoint exit
    info!("Server is up, waiting for shutdown signal");
    tokio::select! {
        _ = shutdown_rx.wait_for(|&v| v) => {}
        res = endpoints.join_next() => {
            match res {
                Some(Ok(Err(e))) => {
                    error!("Endpoint returned error: {e:?}, triggering shutdown");
                    let _ = shutdown_tx.send(true);
                }
                Some(Err(e)) => {
                    error!("Endpoint task failed: {e}, triggering shutdown");
                    let _ = shutdown_tx.send(true);
                }
                Some(Ok(Ok(()))) => {
                    info!("Endpoint exited, triggering shutdown");
                    let _ = shutdown_tx.send(true);
                }
                None => {
                    info!("All endpoints completed");
                    return Ok(());
                }
            }
        }
    }

    // Phase 2: drain remaining endpoints, timeout measured from now
    let deadline = tokio::time::Instant::now() + connection_close_timeout;
    info!("Draining remaining endpoints (timeout: {connection_close_timeout:?})");

    loop {
        tokio::select! {
            res = endpoints.join_next() => {
                match res {
                    Some(Ok(Ok(()))) => info!("Endpoint shut down successfully"),
                    Some(Ok(Err(e))) => error!("Endpoint returned error during shutdown: {e:?}"),
                    Some(Err(e)) => error!("Endpoint task failed: {e}"),
                    None => {
                        info!("All endpoints shut down gracefully");
                        return Ok(());
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                warn!(
                    "Connection close timeout ({connection_close_timeout:?}) exceeded, \
                     force-closing remaining endpoints"
                );
                endpoints.shutdown().await;
                return Ok(());
            }
        }
    }
}

async fn listen_for_termination(shutdown_tx: tokio::sync::watch::Sender<bool>) -> Result<()> {
    #[cfg(unix)]
    let (mut ctrl_c, mut sigterm) = {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };

    #[cfg(unix)]
    tokio::select! {
        _ = ctrl_c.recv() => {
            info!("Received SIGINT. Initiating graceful shutdown");
        },
        _ = sigterm.recv() => {
            info!("Received SIGTERM. Initiating graceful shutdown");
        }
    }

    #[cfg(windows)]
    match tokio::signal::ctrl_c().await {
        Ok(()) => {
            info!("Received CTRL-C. Initiating graceful shutdown");
        }
        Err(err) => {
            eprintln!("Unable to listen for shutdown signal: {err}");
        }
    }

    let _ = shutdown_tx.send(true);
    Ok(())
}

impl From<QuicSettings> for QuinnConfigBuilder {
    fn from(settings: QuicSettings) -> Self {
        let mut builder = QuinnConfigBuilder::default();

        if let Some(v) = settings.num_listeners {
            builder = builder.num_listeners(v);
        };

        if let Some(v) = settings.num_sockets {
            builder = builder.num_sockets(v);
        };

        if let Some(v) = settings.idle_timeout {
            builder = builder.idle_timeout(Duration::from_millis(v));
        };

        if let Some(v) = settings.keep_alive {
            builder = builder.keep_alive(Duration::from_millis(v));
        };

        if let Some(v) = settings.max_bidi_streams {
            builder = builder.max_bidi_streams(v);
        };

        if let Some(v) = settings.transport_bits_per_second {
            builder = builder.transport_bits_per_second(v);
        }

        if let Some(v) = settings.transport_rtt {
            builder = builder.transport_rtt(v);
        }

        if let Some(v) = settings.initial_cwnd_bytes {
            builder = builder.initial_cwnd(v);
        }

        if let Some(v) = settings.congestion_algorithm {
            builder = builder.congestion_algorithm(v);
        }

        builder
    }
}

/// The header and largest payload of one message of the public endpoint's storage protocols,
/// which share a maximum chunk size.
#[lore_macro::test_pub]
const PUBLIC_WHOLE_MESSAGE: usize =
    COMMAND_HEADER_SIZE_V4 + lore_transport::quic::storage_service::MAX_CHUNK_SIZE;

/// The stream held caps `settings` names for the public endpoint, refused as
/// [`HeldLimits::checked`] refuses them for [`PUBLIC_WHOLE_MESSAGE`].
#[lore_macro::test_pub]
fn stream_held_limits(settings: &QuicSettings) -> Result<HeldLimits, HeldLimitTooLow> {
    HeldLimits {
        unauthorized: Held {
            bytes: settings.unauthorized_stream_held_bytes_limit,
            chunks: settings.unauthorized_stream_held_chunks_limit,
        },
        authorized: Held {
            bytes: settings.authorized_stream_held_bytes_limit,
            chunks: settings.authorized_stream_held_chunks_limit,
        },
    }
    .checked(PUBLIC_WHOLE_MESSAGE as u64)
}

/// Requests a connection may hold in handling, defaulting to the capacity of its streams' pools.
fn connection_inflight_limit(settings: &QuicSettings, process_limit: usize) -> usize {
    settings.connection_inflight_limit.unwrap_or_else(|| {
        let streams = settings.max_bidi_streams.unwrap_or(STREAM_COUNT as u64);
        process_limit.saturating_mul(streams as usize)
    })
}

async fn launch_quinn_server(
    name: &'static str,
    stream_handler_factory: Box<dyn StreamHandlerFactory>,
    metrics_frequency: Duration,
    quic_settings: QuicSettings,
    generate_ephemeral_cert: bool,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let span = info_span!("QUIC server", name);

    async {
        let cert_settings = match quic_settings.certificate.clone() {
            Some(cert_settings) => cert_settings,
            None if generate_ephemeral_cert => generate_ephemeral_certificate(name)?,
            None => return Err(anyhow!("Missing QUIC certificate config")),
        };

        let client_verifier = if quic_settings.verify_client_certs {
            let ca_path = cert_settings
                .cert_chain
                .clone()
                .ok_or(anyhow!("Missing cert chain"))?;
            build_cert_verifier(ca_path)?
        } else {
            Arc::new(NoClientAuth {})
        };

        let addr = SocketAddr::from_str(
            format!("{}:{}", quic_settings.host, quic_settings.port).as_str(),
        )?;

        let mut settings_builder: QuinnConfigBuilder = quic_settings.into();

        settings_builder = settings_builder
            .server_metrics_name(name)
            .address(addr)
            .cert_chain(cert_settings.cert_chain)
            .cert_file(cert_settings.cert_file)
            .pkey_file(cert_settings.pkey_file)
            .client_cert_verifier(client_verifier)
            .stream_handler_factory(stream_handler_factory)
            .metrics_frequency(metrics_frequency);

        info!(address = %addr, "server starting");
        let server = QuinnServer::start(settings_builder.build()?)?;

        // Wait for the shutdown signal, then close the endpoint gracefully.
        // close() sends CONNECTION_CLOSE frames to all peers and causes
        // accept() loops to return None.
        let _ = shutdown_rx.wait_for(|&v| v).await;
        info!("closing endpoint");
        server.close().await;

        Ok(())
    }
    .instrument(span)
    .await
}

/// Returns the names of the optional cargo features this server binary was
/// compiled with. Reported through the `ServerInfo` RPC so clients and tests
/// can detect capabilities that are only present in some builds (for example
/// `oodle`).
pub fn compiled_features() -> Vec<String> {
    let mut features = Vec::new();
    if cfg!(feature = "oodle") {
        features.push("oodle".to_string());
    }
    if cfg!(feature = "seeding") {
        features.push("seeding".to_string());
    }
    features
}

/// Narrow a configured batch limit to what the store behind it will actually take.
///
/// Whatever configuration asked for, a store that applies a request atomically only up to some size
/// cannot be handed more than that. `0` is what the wire uses for "unset", so it reads as no
/// configured limit rather than as a limit of nothing.
fn narrow_to_store_limit(configured: &mut Option<usize>, limit: usize) {
    let previous = configured.unwrap_or_default();

    *configured = Some(if previous == 0 {
        limit
    } else {
        limit.min(previous)
    });
}

/// Narrow the batch limits `environment` advertises to what its stores take.
///
/// `query_limit`, when given, narrows the query limit. A lock store narrows the lock limit to
/// [`store_lock_batch_size`] for it, including when the store names no limit of its own.
#[lore_macro::test_pub]
fn narrow_environment_to_stores(
    environment: &mut EnvironmentConfig,
    query_limit: Option<usize>,
    lock_store: Option<&dyn LockStore>,
) {
    let lock_limit = lock_store.map(store_lock_batch_size);

    if query_limit.is_none() && lock_limit.is_none() {
        return;
    }

    let config = environment.config.get_or_insert_default();

    if let Some(limit) = query_limit {
        narrow_to_store_limit(&mut config.max_query_batch, limit);
    }
    if let Some(limit) = lock_limit {
        narrow_to_store_limit(&mut config.max_lock_batch, limit);
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_grpc_server(
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    local_tier: Option<Arc<dyn ImmutableStore>>,
    mutable_store: Arc<dyn MutableStore>,
    lock_stores: LockStores,
    token_verification: TokenVerification,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    repository_catalog: Arc<dyn RepositoryCatalog>,
    repository_registry: RepositoryRegistry,
    settings: Settings,
    notification_sender: Arc<dyn NotificationSender>,
    notification_service: Option<NotificationService>,
    hook_dispatcher: Arc<HookDispatcher>,
    user_agent_filter: Arc<UserAgentFilter>,
    forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
    branch_list_reads: Arc<BranchListReads>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let grpc_settings = settings
        .server
        .grpc
        .clone()
        .ok_or(anyhow!("Missing gRPC settings"))?;
    let service_settings = settings.server.grpc_public_services.clone();

    let addr =
        SocketAddr::from_str(format!("{}:{}", grpc_settings.host, grpc_settings.port).as_str())?;

    let locks = lock_stores.legacy.is_some() && service_settings.lock_service.enabled;

    info!(
        "Starting Lore GRPC Server: {}, Auth: {} Locks: {}",
        &addr,
        token_verification.describe(),
        if locks { "enabled" } else { "disabled" },
    );

    // The settings map has no relevant entries to surface yet, so it stays empty.
    // The features list reports the cargo features the binary was compiled with so
    // clients and tests can detect optional capabilities (for example oodle).
    let settings_map: HashMap<String, String> = HashMap::new();
    let features_list = compiled_features();

    let (cert_path, key_path, cert_chain_path) =
        if let Some(cert_settings) = grpc_settings.certificate {
            (
                Some(cert_settings.cert_file),
                Some(cert_settings.pkey_file),
                cert_settings.cert_chain,
            )
        } else {
            (None, None, None)
        };

    let mut environment = settings.environment.clone().unwrap_or_default();
    let feature = settings.feature.clone().unwrap_or_default();

    narrow_environment_to_stores(
        &mut environment,
        immutable_store.max_query_batch(),
        lock_stores.legacy.as_deref(),
    );

    GrpcServerBuilder::new()
        .with_environment(environment)
        .with_feature(feature, branch_list_reads)
        .with_immutable_store(immutable_store, local_store, local_tier)
        .with_mutable_store(mutable_store)
        .with_lock_stores(lock_stores)
        .with_notification(notification_sender, notification_service)
        .with_hook_dispatcher(hook_dispatcher)
        .with_tls_config(cert_path, key_path, cert_chain_path)?
        .with_admin_endpoints(settings_map, features_list)
        .with_http2_config(
            grpc_settings
                .http2_keepalive_interval_seconds
                .map(Duration::from_secs),
            grpc_settings
                .http2_keepalive_timeout_seconds
                .map(Duration::from_secs),
            GrpcTimeouts {
                request_handler: Duration::from_secs(grpc_settings.request_handler_timeout_seconds),
                authorization: Duration::from_secs(grpc_settings.authorization_timeout_seconds),
            },
            service_settings,
            user_agent_filter,
            forwarded_requests,
        )
        .with_token_verification(
            token_verification,
            repository_authorizer,
            repository_catalog,
            repository_registry,
        )?
        .serve(addr, async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        })
        .await
}

/// Outcome of [`validate_endpoint_security`]: either the endpoint is
/// locked down with mTLS, or it is starting unauthenticated and the
/// caller must surface a warning at startup.
#[lore_macro::test_pub]
#[derive(Debug, PartialEq, Eq)]
enum EndpointSecurity {
    Mtls,
    Untrusted,
}

/// Decide whether a server-to-server endpoint may start, and on what
/// terms. Used by the gRPC internal server and the internal QUIC
/// listener — both grant blanket access to the storage layer and rely
/// solely on mTLS for authentication. The only way to start without
/// mTLS is the explicit `verify_client_certs = false` opt-in.
///
/// `label` is the config-section path used in error messages
/// (e.g. `"[server.grpc_internal]"` or `"[server.quic_internal]"`).
///
/// Returns:
/// - `Ok(Mtls)` when `verify_client_certs = true` and `certificate`
///   carries a full triple (`cert_file` + `pkey_file` + `cert_chain`).
/// - `Ok(Untrusted)` when `verify_client_certs = false`. The caller is
///   responsible for emitting a startup warning.
/// - `Err` when `verify_client_certs = true` but the certificate is
///   missing or only partially configured.
#[lore_macro::test_pub]
fn validate_endpoint_security(
    label: &str,
    certificate: Option<&crate::tls::CertificateSettings>,
    verify_client_certs: bool,
) -> Result<EndpointSecurity> {
    if !verify_client_certs {
        return Ok(EndpointSecurity::Untrusted);
    }
    match certificate {
        Some(cert) if cert.cert_chain.is_some() => Ok(EndpointSecurity::Mtls),
        Some(_) => Err(anyhow!(
            "{label} certificate is partially configured: \
             certificate.cert_file and certificate.pkey_file are set but \
             certificate.cert_chain (the CA used to verify client certs) \
             is missing. The endpoint requires mTLS, not server-only TLS"
        )),
        None => Err(anyhow!(
            "{label} requires mTLS to start (verify_client_certs = true). \
             Configure certificate.cert_file, certificate.pkey_file, and \
             certificate.cert_chain, or set verify_client_certs = false \
             to explicitly accept the security exposure"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_grpc_internal_server(
    settings: Settings,
    user_agent_filter: Arc<UserAgentFilter>,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    lock_store: Option<Arc<dyn LockStore>>,
    causal: Option<CausalStore>,
    notification_sender: Arc<dyn NotificationSender>,
    hook_dispatcher: Arc<HookDispatcher>,
    jwt_verifier: Option<JwtVerifier>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    repository_registry: RepositoryRegistry,
    branch_list_reads: Arc<BranchListReads>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let grpc_settings = settings
        .server
        .grpc_internal
        .ok_or(anyhow!("Missing gRPC internal settings"))?;

    let addr =
        SocketAddr::from_str(format!("{}:{}", grpc_settings.host, grpc_settings.port).as_str())?;

    info!("Starting Lore gRPC internal server: {}", &addr);

    let (cert_path, key_path, cert_chain_path) =
        if let Some(cert_settings) = grpc_settings.certificate {
            (
                Some(cert_settings.cert_file),
                Some(cert_settings.pkey_file),
                cert_settings.cert_chain,
            )
        } else {
            (None, None, None)
        };

    let rpc_timeout = Duration::from_secs(grpc_settings.request_handler_timeout_seconds);

    GrpcInternalServerBuilder::new()
        .with_components(
            local_store().ok_or(anyhow!(
                "Cannot configure gRPC internal server, no local store"
            ))?,
            immutable_store,
            mutable_store,
            lock_store,
            causal,
            notification_sender,
            hook_dispatcher,
            repository_registry,
            jwt_verifier,
            repository_authorizer,
            settings.feature.as_ref().map_or(
                crate::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_CONCURRENCY,
                crate::grpc::server::FeatureSettings::branch_list_concurrency,
            ),
            branch_list_reads,
        )?
        .with_tls_config(cert_path, key_path, cert_chain_path)?
        .with_http2_config(
            grpc_settings
                .http2_keepalive_interval_seconds
                .map(Duration::from_secs),
            grpc_settings
                .http2_keepalive_timeout_seconds
                .map(Duration::from_secs),
            user_agent_filter,
            rpc_timeout,
        )?
        .serve(addr, async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        })
        .await
}

#[lore_macro::test_pub]
fn build_lore_http_settings(
    http_settings: &HttpSettings,
    user_agent_filter: Arc<UserAgentFilter>,
) -> LoreHttpServerSettings {
    LoreHttpServerSettings {
        health_only: http_settings.health_only,
        port: http_settings.port,
        host: http_settings.host.clone(),
        max_file_size: http_settings.max_file_size,
        request_timeout_seconds: http_settings.request_timeout_seconds,
        request_body_timeout_seconds: http_settings.request_body_timeout_seconds,
        available_interval_seconds: http_settings.available_interval_seconds,
        available_timeout_seconds: http_settings.available_timeout_seconds,
        store_health_check: http_settings.store_health_check,
        presign: PresignSettings {
            hmac_key: http_settings.presigned_url_hmac_key.clone(),
            min_ttl_seconds: http_settings.presigned_url_min_ttl_seconds,
            default_ttl_seconds: http_settings.presigned_url_default_ttl_seconds,
            max_ttl_seconds: http_settings.presigned_url_max_ttl_seconds,
            content_type_policy: ContentTypePolicy {
                extra: http_settings.presigned_url_extra_content_types.clone(),
                denied: http_settings.presigned_url_denied_content_types.clone(),
            },
        },
        user_agent_filter,
    }
}

async fn launch_http_server(
    settings: LoreHttpServerSettings,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    token_verification: TokenVerification,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    LoreHttpServer::serve(
        settings,
        immutable_store,
        mutable_store,
        token_verification,
        repository_authorizer,
        async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        },
    )
    .await
}

/// Start a minimal gRPC server in maintenance mode on the address described by
/// `grpc_settings`.
///
/// The server registers only the environment service, which returns
/// `UNAVAILABLE` to signal that the node is intentionally in a reduced state.
/// No storage, replication, or admin services are exposed.
///
/// Infrastructure health checks (load-balancers, service meshes, deployment controllers) may
/// probe the internal port to determine whether the node is ready to receive
/// peer traffic.  Binding the maintenance server on every exposed port ensures those
/// checks can reach it and observe `UNAVAILABLE`, rather than hitting a refused
/// connection that a probe might misinterpret as a hard failure.
async fn launch_maintenance_grpc_server(
    grpc_settings: GrpcSettings,
    environment: EnvironmentConfig,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let addr =
        SocketAddr::from_str(format!("{}:{}", grpc_settings.host, grpc_settings.port).as_str())?;

    info!("Starting Lore maintenance gRPC Server: {}", &addr);

    let (cert_path, key_path, cert_chain_path) =
        if let Some(cert_settings) = grpc_settings.certificate {
            (
                Some(cert_settings.cert_file),
                Some(cert_settings.pkey_file),
                cert_settings.cert_chain,
            )
        } else {
            (None, None, None)
        };

    crate::grpc::server::serve_maintenance(
        environment,
        addr,
        cert_path,
        key_path,
        cert_chain_path,
        async move {
            let _ = shutdown_rx.wait_for(|&v| v).await;
        },
    )
    .await
}

struct QuicPublicStreamHandler {
    service_store: ServiceStore,
}

impl QuicPublicStreamHandler {
    #[allow(clippy::too_many_arguments)]
    fn new(
        immutable_store: Arc<dyn ImmutableStore>,
        local_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        token_verification: TokenVerification,
        repository_authorizer: Arc<dyn RepositoryAuthorizer>,
        limits: AdmissionLimits,
        held_limits: HeldLimits,
        user_agent_filter: Arc<UserAgentFilter>,
        hook_dispatcher: Arc<HookDispatcher>,
    ) -> Self {
        let mut service_store = ServiceStore::default();

        let make_storage_handler =
            |immutable_store: Arc<dyn ImmutableStore>,
             local_store: Arc<dyn ImmutableStore>,
             mutable_store: Arc<dyn MutableStore>,
             token_verification: TokenVerification,
             repository_authorizer: Arc<dyn RepositoryAuthorizer>| {
                Box::new(move |context: Arc<AttributeMap>| {
                    let storage_protocol = StorageService::new(
                        Arc::new(token_verification.clone()),
                        repository_authorizer.clone(),
                        immutable_store.clone(),
                        local_store.clone(),
                        mutable_store.clone(),
                    );
                    Box::new(
                        StreamHandler::new(Arc::new(storage_protocol), context, limits)
                            .with_held_limits(held_limits),
                    ) as Box<dyn StreamDataHandler>
                }) as StreamDataHandlerBuilder
            };

        service_store.add_service(
            "urc/0.2",
            make_storage_handler(
                immutable_store.clone(),
                local_store.clone(),
                mutable_store.clone(),
                token_verification.clone(),
                repository_authorizer.clone(),
            ),
        );
        {
            let immutable_store = immutable_store.clone();
            let local_store = local_store.clone();
            let mutable_store = mutable_store.clone();
            let token_verification = token_verification.clone();
            let repository_authorizer = repository_authorizer.clone();
            let user_agent_filter = user_agent_filter.clone();
            service_store.add_service(
                StorageClient::ALPN,
                Box::new(move |context: Arc<AttributeMap>| {
                    let v4_service = crate::quic::storage_service_v4::StorageServiceV4::new(
                        Arc::new(token_verification.clone()),
                        repository_authorizer.clone(),
                        immutable_store.clone(),
                        local_store.clone(),
                        mutable_store.clone(),
                        user_agent_filter.clone(),
                        crate::protocol::storage::session::SessionMap::default(),
                        hook_dispatcher.clone(),
                    );
                    Box::new(
                        StreamHandler::new(Arc::new(v4_service), context, limits)
                            .with_held_limits(held_limits),
                    ) as Box<dyn StreamDataHandler>
                }) as StreamDataHandlerBuilder,
            );
        }

        Self { service_store }
    }
}

impl StreamHandlerFactory for QuicPublicStreamHandler {
    fn supported_protocols(&self) -> Vec<String> {
        self.service_store.get_supported_services()
    }

    fn get_stream_handler_builder(
        &self,
        protocol: &str,
    ) -> Option<(&&'static str, &StreamDataHandlerBuilder)> {
        self.service_store.get_stream_builder(protocol)
    }
    fn name(&self) -> &'static str {
        "QuicPublicStreamHandler"
    }
}

struct QuicInternalStreamHandler {
    service_store: ServiceStore,
}

impl QuicInternalStreamHandler {
    fn new(
        immutable_store: Arc<dyn ImmutableStore>,
        local_store: Arc<dyn ImmutableStore>,
        limits: AdmissionLimits,
        user_agent_filter: Arc<UserAgentFilter>,
    ) -> Self {
        let mut service_store = ServiceStore::default();
        {
            service_store.add_service(
                ReplicationStoreClient::ALPN,
                Box::new(move |context: Arc<AttributeMap>| {
                    let protocol = ReplicationStoreService::new(
                        immutable_store.clone(),
                        local_store.clone(),
                        user_agent_filter.clone(),
                    );
                    Box::new(StreamHandler::new(Arc::new(protocol), context, limits))
                }),
            );
        }

        Self { service_store }
    }
}

impl StreamHandlerFactory for QuicInternalStreamHandler {
    fn supported_protocols(&self) -> Vec<String> {
        self.service_store.get_supported_services()
    }

    fn get_stream_handler_builder(
        &self,
        protocol: &str,
    ) -> Option<(&&'static str, &StreamDataHandlerBuilder)> {
        self.service_store.get_stream_builder(protocol)
    }
    fn name(&self) -> &'static str {
        "QuicInternalStreamHandler"
    }
}

struct ConfiguredImmutableStore {
    /// The store the server reads through.
    store: Arc<dyn ImmutableStore>,
    /// The store that reads through `store` fill with what they read. `None` where they fill none.
    local_tier: Option<Arc<dyn ImmutableStore>>,
}

impl ConfiguredImmutableStore {
    fn without_local_tier(store: Arc<dyn ImmutableStore>) -> Self {
        Self {
            store,
            local_tier: None,
        }
    }
}

/// `local_free_space` is the free space read at a composite store's local tier's path.
async fn configure_immutable_store_via_plugin(
    registry: &PluginRegistry,
    settings: &Settings,
    topology: Option<Arc<dyn Topology + Send + Sync>>,
    local_free_space: &Arc<FreeSpace>,
) -> Result<ConfiguredImmutableStore> {
    let mode = &settings.immutable_store.mode;

    if mode == store_mode::COMPOSITE {
        let composite_settings = settings
            .immutable_store
            .composite
            .as_ref()
            .ok_or(anyhow!("Missing composite store settings"))?;
        let composite = configure_composite_store(
            registry,
            composite_settings,
            settings,
            topology,
            local_free_space,
        )
        .await?;
        return Ok(ConfiguredImmutableStore {
            local_tier: Some(composite.local()),
            store: composite,
        });
    }

    let store = match mode.as_str() {
        store_mode::LOCAL => {
            let local_settings = settings
                .immutable_store
                .local
                .as_ref()
                .ok_or(anyhow!("Missing local immutable store settings"))?;

            configure_local_immutable_store(local_settings).await
        }
        store_mode::REPLICATED => {
            let replicated_settings = settings
                .immutable_store
                .replicated
                .as_ref()
                .ok_or(anyhow!("Missing replicated store settings"))?;

            configure_replicated_immutable_store(replicated_settings).await
        }
        store_mode::REMOTE => {
            let remote_settings = settings
                .immutable_store
                .remote
                .as_ref()
                .ok_or(anyhow!("Missing remote immutable store settings"))?;

            configure_remote_immutable_store(remote_settings, settings.server.upstream_connections)
        }
        _ => {
            // All other modes use the plugin system
            let plugin_config =
                resolve_plugin_config_with_fallback(&settings.plugins, mode, "immutable_store")
                    .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));

            info!(mode, "Creating immutable store via plugin system");

            registry
                .create_immutable_store(mode, &plugin_config)
                .map_err(|e| anyhow!("Failed to create immutable store plugin '{mode}': {e}"))
        }
    }?;
    Ok(ConfiguredImmutableStore::without_local_tier(store))
}

async fn configure_mutable_store_via_plugin(
    registry: &PluginRegistry,
    settings: &Settings,
    immutable_store: Arc<dyn ImmutableStore>,
) -> Result<Arc<dyn MutableStore>> {
    let mode = &settings.mutable_store.mode;

    match mode.as_str() {
        store_mode::LOCAL => {
            let local_settings = settings
                .mutable_store
                .local
                .as_ref()
                .ok_or(anyhow!("Missing local mutable store settings"))?;

            configure_local_mutable_store(local_settings, immutable_store).await
        }
        store_mode::REMOTE => {
            let remote_settings = settings
                .mutable_store
                .remote
                .as_ref()
                .ok_or(anyhow!("Missing remote mutable store settings"))?;

            configure_remote_mutable_store(remote_settings, settings.server.upstream_connections)
        }
        store_mode::REPLICATED => Err(anyhow!("replicated mutable store is not implemented")),
        store_mode::COMPOSITE => Err(anyhow!(
            "Invalid settings, cannot have composite store as mutable store"
        )),
        _ => {
            // All other modes use the plugin system
            let plugin_config =
                resolve_plugin_config_with_fallback(&settings.plugins, mode, "mutable_store")
                    .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));

            info!(mode, "Creating mutable store via plugin system");

            registry
                .create_mutable_store(mode, &plugin_config, immutable_store)
                .map_err(|e| anyhow!("Failed to create mutable store plugin '{mode}': {e}"))
        }
    }
}

/// Fails where `environment`'s `causal_locks` setting sends clients to the causal lock service and
/// the server can't serve it: `stores` hold no causal lock store, or `service` disables the
/// service. So no server tells its clients to use a service it answers `UNIMPLEMENTED`.
#[lore_macro::test_pub]
fn require_causal_lock_store(
    environment: Option<&EnvironmentConfig>,
    stores: &LockStores,
    service: &CausalLockServiceSettings,
) -> Result<()> {
    let causal_locks = environment
        .and_then(|environment| environment.config.as_ref())
        .and_then(|config| config.causal_locks)
        .unwrap_or_default();
    if !causal_locks {
        return Ok(());
    }
    if stores.causal.is_none() {
        return Err(anyhow!(
            "[environment.config] causal_locks is on, and the [lock_store] builds no causal lock \
             store: set lock store mode `local`, or a plugin that provides a causal lock store"
        ));
    }
    if !service.enabled {
        return Err(anyhow!(
            "[environment.config] causal_locks is on, and \
             [server.grpc_public_services.causal_lock_service] is disabled: enable the service, \
             or turn causal_locks off"
        ));
    }
    Ok(())
}

/// The lock stores `lock_store` names: none for mode `none` or no settings, the in-memory stores
/// for mode `local`, and otherwise the plugin's, whose causal store is absent where the plugin
/// provides none.
#[lore_macro::test_pub]
fn configure_lock_stores(
    registry: &PluginRegistry,
    lock_store: Option<&LockStoreSettings>,
    plugins: &HashMap<String, toml::Value>,
) -> Result<LockStores> {
    let Some(lock_settings) = lock_store else {
        return Ok(LockStores::default());
    };
    let mode = &lock_settings.mode;

    // The only way to opt out of a store `default.toml` sets.
    if mode == store_mode::NONE {
        info!("No lock store configured, LockService will not register");
        return Ok(LockStores::default());
    }

    if mode == store_mode::LOCAL {
        info!("Creating local (in-memory) lock stores");
        let causal = crate::lock::causal::LocalCausalLockStore::new(
            Lease::default(),
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        );
        return Ok(LockStores {
            legacy: Some(Arc::new(crate::lock::store::LocalLockStore::default())),
            causal: Some(CausalStore::Local(Arc::new(causal))),
        });
    }

    // All other modes use the plugin system
    let plugin_config = resolve_plugin_config_with_fallback(plugins, mode, "lock_store")
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));

    info!(mode, "Creating lock store via plugin system");

    let legacy = registry
        .create_lock_store(mode, &plugin_config)
        .map_err(|e| anyhow!("Failed to create lock store plugin '{mode}': {e}"))?;
    let causal = registry
        .create_causal_lock_store(mode, &plugin_config)
        .map_err(|e| anyhow!("Failed to create causal lock store plugin '{mode}': {e}"))?;

    Ok(LockStores {
        legacy: Some(legacy),
        causal: causal.map(CausalStore::Plugin),
    })
}

static LOCAL_STORE: OnceLock<Weak<dyn ImmutableStore>> = OnceLock::new();

fn local_store() -> Option<Arc<dyn ImmutableStore>> {
    LOCAL_STORE.get().and_then(|weak| weak.upgrade())
}

/// Directory under the system temporary directory where the server keeps
/// zero-config artifacts (local stores and ephemeral certificates) when no
/// explicit locations are configured.
///
/// `std::env::temp_dir` hands back `TMPDIR` as it stands, which an empty one
/// makes a relative directory, so the result is resolved against the process
/// working directory.
#[lore_macro::test_pub]
fn local_data_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("lore-server");

    std::path::absolute(&dir).unwrap_or(dir)
}

/// Whether the configuration names a local store path.
#[lore_macro::test_pub]
fn is_path_configured(configured: &str) -> bool {
    !configured.trim().is_empty()
}

/// Where the local store lives, falling back to a directory under the system
/// temporary directory when the configuration names none.
///
/// A relative path is resolved against the process working directory, where the
/// storage layer creates it. The `disallowed_methods` fence on
/// `std::env::current_dir` guards library calls carrying a caller's directory;
/// this is the server resolving its own configuration. Resolution is lexical,
/// so the location is classified before the directory exists.
#[lore_macro::test_pub]
fn local_store_path(configured: &str) -> PathBuf {
    if !is_path_configured(configured) {
        return local_data_dir();
    }

    let path = PathBuf::from(configured);

    std::path::absolute(&path).unwrap_or(path)
}

/// A local store the configuration asks for.
#[lore_macro::test_pub]
struct LocalStoreLocation {
    /// Names the store in the log.
    label: &'static str,
    /// Where the store lands.
    path: PathBuf,
    /// Whether the configuration named the path.
    configured: bool,
    /// Whether the server writes at this path.
    reaches_disk: bool,
}

/// Marks which immutable tiers are written at.
///
/// Every local tier is handed the store the first one creates, so a tier naming
/// another path has nothing written at the path it names, and one naming the
/// same path shares the store standing there.
fn mark_shared_immutable_tiers(tiers: &mut [LocalStoreLocation]) {
    let Some((created, shared)) = tiers.split_first_mut() else {
        return;
    };

    for tier in shared {
        tier.reaches_disk = tier.path == created.path;
    }
}

/// Adds the local store `mode` names, if it names one.
fn push_local_store(
    stores: &mut Vec<LocalStoreLocation>,
    label: &'static str,
    mode: &str,
    configured: Option<&str>,
) {
    if mode == store_mode::LOCAL
        && let Some(configured) = configured
    {
        stores.push(LocalStoreLocation {
            label,
            path: local_store_path(configured),
            configured: is_path_configured(configured),
            reaches_disk: true,
        });
    }
}

/// Every local store the configuration asks for, in the order the server builds
/// them.
///
/// The process holds one local immutable store, in `LOCAL_STORE`, which the
/// first tier configured as local creates and every later local tier is handed;
/// see [`mark_shared_immutable_tiers`]. Composite tiers are built in the order
/// local, durable, replicas. The local mutable store is separate, at its own
/// path.
///
/// A remote or replicated store writes to no local path, so a `[local]` block
/// left in its configuration is not listed.
#[lore_macro::test_pub]
fn local_store_locations(
    immutable: &ImmutableStoreSettings,
    mutable: &MutableStoreSettings,
) -> Vec<LocalStoreLocation> {
    let mut stores = Vec::new();

    push_local_store(
        &mut stores,
        "immutable",
        &immutable.mode,
        immutable.local.as_ref().map(|local| local.path.as_str()),
    );

    if immutable.mode == store_mode::COMPOSITE
        && let Some(composite) = immutable.composite.as_ref()
    {
        let tiers = std::iter::once((COMPOSITE_LOCAL_TIER_LABEL, &composite.local))
            .chain(
                composite
                    .durable
                    .as_ref()
                    .map(|tier| ("immutable composite durable", tier)),
            )
            .chain(
                composite
                    .replica
                    .iter()
                    .flatten()
                    .map(|tier| ("immutable composite replica", tier)),
            );

        for (label, tier) in tiers {
            push_local_store(
                &mut stores,
                label,
                &tier.mode,
                tier.local.as_ref().map(|local| local.path.as_str()),
            );
        }
    }

    mark_shared_immutable_tiers(&mut stores);

    push_local_store(
        &mut stores,
        "mutable",
        &mutable.mode,
        mutable.local.as_ref().map(|local| local.path.as_str()),
    );

    stores
}

/// The label of the composite immutable store's local tier.
const COMPOSITE_LOCAL_TIER_LABEL: &str = "immutable composite local";

/// Where the composite immutable store's local tier is written, if the server writes one.
#[lore_macro::test_pub]
fn composite_local_tier_path(stores: &[LocalStoreLocation]) -> Option<PathBuf> {
    stores
        .iter()
        .find(|store| store.reaches_disk && store.label == COMPOSITE_LOCAL_TIER_LABEL)
        .map(|store| store.path.clone())
}

/// The store paths the disk space monitor watches.
#[lore_macro::test_pub]
fn monitored_local_store_paths(stores: Vec<LocalStoreLocation>) -> Vec<PathBuf> {
    stores
        .into_iter()
        .filter(|store| store.reaches_disk)
        .map(|store| store.path)
        .collect()
}

/// Reports where every local store lands.
///
/// A store nothing is written at draws that alone: where the path points says
/// nothing an operator can act on. The remaining two conditions are independent,
/// since either can hold without the other: a path the configuration does not
/// name, and a path inside a system temporary directory.
fn report_local_store_locations(stores: &[LocalStoreLocation]) {
    for store in stores {
        if !store.reaches_disk {
            warn!(
                store = store.label,
                path = %store.path.display(),
                "The '{}' local store names {}, but every local immutable tier is handed the \
                 store the first one creates, so nothing is written there. Remove the path, or \
                 make this the first local tier.",
                store.label,
                store.path.display(),
            );
            continue;
        }

        if store.configured {
            info!(store = store.label, path = %store.path.display(), "Using configured local store path");
        } else {
            warn!(
                store = store.label,
                path = %store.path.display(),
                "No local store path is configured for the '{}' store, so the server generated {}. \
                 Configure an explicit path for production.",
                store.label,
                store.path.display(),
            );
        }

        if crate::util::local_store_monitor::is_temporary_path(&store.path) {
            warn!(
                store = store.label,
                path = %store.path.display(),
                "The '{}' local store is at {}, inside a system temporary directory. This data is \
                 EPHEMERAL and not persisted across reboots. Configure a persistent location for \
                 production.",
                store.label,
                store.path.display(),
            );
        }
    }
}

/// Build a [`CertificateSettings`](crate::tls::CertificateSettings) for an
/// endpoint that has no certificate configured by generating an ephemeral
/// self-signed certificate and writing it under the system temporary directory.
///
/// Used for QUIC endpoints that carry no mTLS requirement, so a stand alone
/// server binary with no external config can serve TLS out of the box. A
/// prominent warning is logged because these certificates are untrusted and
/// regenerated on every startup.
///
/// The file names carry the process id: several servers routinely share one
/// machine (and therefore one temporary directory), and a fixed name would let
/// them overwrite each other's certificate between the write here and the read
/// in the endpoint setup, pairing one server's certificate with another's key.
fn generate_ephemeral_certificate(endpoint: &str) -> Result<crate::tls::CertificateSettings> {
    let dir = local_data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| {
        anyhow!(
            "failed to create directory {} for ephemeral certificate: {e}",
            dir.display()
        )
    })?;

    let process_id = std::process::id();
    let cert_file = dir.join(format!("{endpoint}-{process_id}-cert.pem"));
    let pkey_file = dir.join(format!("{endpoint}-{process_id}-key.pem"));

    let generated = lore_transport::tls::generate_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])?;

    std::fs::write(&cert_file, generated.cert_pem).map_err(|e| {
        anyhow!(
            "failed to write ephemeral certificate {}: {e}",
            cert_file.display()
        )
    })?;
    std::fs::write(&pkey_file, generated.key_pem).map_err(|e| {
        anyhow!(
            "failed to write ephemeral private key {}: {e}",
            pkey_file.display()
        )
    })?;

    warn!(
        endpoint,
        cert = %cert_file.display(),
        key = %pkey_file.display(),
        "No TLS certificate configured for the '{endpoint}' QUIC endpoint; generated an \
         EPHEMERAL SELF-SIGNED certificate. This is untrusted, regenerated on every restart, \
         and intended for local development only. Configure a real certificate for production."
    );

    Ok(crate::tls::CertificateSettings {
        cert_chain: None,
        cert_file,
        pkey_file,
    })
}

/// Whether the server runs in maintenance mode, serving no store.
fn maintenance_mode() -> bool {
    std::env::var("LORE_SERVER_MAINTENANCE").is_ok_and(|v| v == "1")
}

async fn create_local_store(
    settings: &LocalImmutableStoreSettings,
    flush_background: bool,
) -> Result<Arc<dyn ImmutableStore>> {
    let default_settings = lore_storage::local::immutable_store::ImmutableStoreSettings::default();
    let store_path = local_store_path(&settings.path);

    let options = ImmutableStoreCreateOptions {
        max_capacity: settings.max_capacity,
        eviction_delay: settings
            .eviction_delay
            .map(|ms| std::time::Duration::from_millis(ms as u64)),
        max_size: settings.max_size,
        compaction_delay: settings
            .compaction_delay
            .map(|ms| std::time::Duration::from_millis(ms as u64)),
    };

    let store = lore_storage::local::immutable_store::create(
        Some(store_path.as_path()),
        options,
        true,  /* Server mode, deserialize all buckets immediately */
        lore_storage::local::immutable_store::ImmutableStoreSettings {
            protect_local_fragment: false, /* Server mode, no need to try protect local fragments from eviction */
            implicit_durable_stored: true, /* Server mode, consider all fragments as durably stored */
            isolate_partitions: true, /* Server mode, one process holds content for every tenant */
            flush_background,
            flush_delay_seconds: settings.flush_delay_seconds as u64,
            defer_eviction_flush: !maintenance_mode(), /* Server mode, no other process uses the server's stores, so unwritten buckets holding a store's flock block nobody; in maintenance mode the stores are left free for the maintenance */
            target_capacity_percentage: settings.target_capacity_percentage.unwrap_or(default_settings.target_capacity_percentage),
            target_size_percentage: settings.target_size_percentage.unwrap_or(default_settings.target_size_percentage),
            compaction_parallel_groups: settings.compaction_parallel_groups.unwrap_or(default_settings.compaction_parallel_groups),
            max_parallel_background_flushes: std::num::NonZeroUsize::new(settings.max_parallel_background_flushes.unwrap_or(crate::settings::DEFAULT_MAX_PARALLEL_BACKGROUND_FLUSHES)),
            verify_write: false,
            atime: true,
            initial_fan_out_level: lore_storage::local::fan_out::FAN_OUT_LEVEL_MAX, /* Server mode, full 256-bucket layout from the start */
            fan_out_threshold: lore_storage::local::fan_out::FAN_OUT_THRESHOLD_DEFAULT,
            reuse_state_across_holds: true, /* Server mode, claimed for its life once configured: keeps what it loaded before the claim */
        },
    )
    .await
    .map_err(anyhow::Error::from)?;

    lore_storage::maintenance::spawn_gc(&store, &options);

    Ok(store)
}

async fn configure_local_immutable_store(
    settings: &LocalImmutableStoreSettings,
) -> Result<Arc<dyn ImmutableStore>> {
    if let Some(local_store) = local_store() {
        return Ok(local_store.clone());
    }

    info!("Wiring up local immutable store");

    let store = create_local_store(settings, true /* flush background */).await?;

    let weak_store = Arc::downgrade(&store);

    // Only time this returns an error is if the value is already set.
    let _ = LOCAL_STORE.set(weak_store.clone());

    Ok(store)
}

async fn configure_local_mutable_store(
    settings: &LocalMutableStoreSettings,
    immutable_store: Arc<dyn ImmutableStore>,
) -> Result<Arc<dyn MutableStore>> {
    info!("Wiring up local mutable store");

    let store_path = local_store_path(&settings.path);

    Ok(lore_storage::local::mutable_store::create(
        Some(store_path.as_path()),
        lore_storage::MutableStoreSettings {
            flush_delay_seconds: settings.flush_delay_seconds as u64,
            initial_fan_out_level: lore_storage::local::fan_out::FAN_OUT_LEVEL_MAX, /* Server mode, full 256-bucket layout from the start */
            fan_out_threshold: lore_storage::local::fan_out::FAN_OUT_THRESHOLD_DEFAULT,
            authoritative: true, /* Server local store is the source of truth, not a cache */
            reuse_state_across_holds: true, /* Server mode, claimed for its life once configured: keeps what it loaded before the claim */
            max_parallel_background_flushes: std::num::NonZeroUsize::new(settings.max_parallel_background_flushes.unwrap_or(crate::settings::DEFAULT_MAX_PARALLEL_BACKGROUND_FLUSHES)),
        },
        immutable_store,
    )
    .await?)
}

#[lore_macro::test_pub]
fn configure_remote_immutable_store(
    settings: &RemoteStoreSettings,
    upstream_connections: u32,
) -> Result<Arc<dyn ImmutableStore>> {
    info!(
        "Wiring up remote immutable store to {}",
        settings.remote_url
    );

    Ok(Arc::new(
        RemoteImmutableStore::new(settings.remote_url.as_str(), settings.auth_url.as_deref())
            .verifying(settings.verify)
            .connecting_over(upstream_connections as usize)
            .congestion_algorithm(settings.congestion_algorithm),
    ))
}

/// The factory of a replicated store's clients in `slot`, each connecting to the remote as
/// `settings` configure it.
#[lore_macro::test_pub]
fn replicated_client_factory(
    settings: &ReplicatedStoreSettings,
    slot: usize,
) -> client_container::QuicClientFactory {
    let certs = if let Some(setting_certs) = &settings.certs {
        let setting_certs = setting_certs.clone();
        client::CertificateSettings {
            custom_ca: setting_certs.cert_chain,
            client: Some(ClientCerts {
                cert_file: setting_certs.cert_file,
                pkey_file: setting_certs.pkey_file,
            }),
        }
    } else {
        client::CertificateSettings {
            custom_ca: None,
            client: None,
        }
    };

    let mut factory = client_container::QuicClientFactory::new(settings.remote_url.clone(), certs);
    if let Some(client_max_reconnects) = settings.client_max_reconnects {
        factory.quic_max_reconnects = Some(client_max_reconnects);
    } else {
        factory.quic_max_reconnects = Some(5);
    }
    if let Some(client_message_limit) = settings.client_message_limit {
        factory.command_behavior.message_limit = client_message_limit;
    }
    if let Some(max_bandwidth_bytes_per_second) = settings.max_bandwidth_bytes_per_second {
        factory.transport_config.max_bytes_bandwidth_per_second = max_bandwidth_bytes_per_second;
    }
    if let Some(expected_rtt_ms) = settings.expected_rtt_ms {
        factory.transport_config.expected_rtt_ms = expected_rtt_ms;
    }
    factory.transport_config.initial_cwnd = Some(settings.initial_cwnd_bytes.get());
    factory.transport_config.congestion_algorithm = settings.congestion_algorithm;
    factory.user_agent = Some(user_agent_with_component("replicated-immutable-store"));
    factory.response_observer = Some(Arc::new(ReplicatedResponseObserver::new(
        slot,
        settings
            .slow_response_threshold_ms
            .map(Duration::from_millis),
    )));
    factory
}

async fn configure_replicated_immutable_store(
    settings: &ReplicatedStoreSettings,
) -> Result<Arc<dyn ImmutableStore>> {
    info!(
        remote_url = %settings.remote_url,
        num_clients = settings.num_clients,
        "Wiring up replicated immutable store"
    );

    let container_config = ClientContainerConfig {
        regenerate_retry_policy: (&settings.regenerate_retry).into(),
        connection_lost_sleep: Duration::from_secs(1),
    };

    let store = ReplicatedStore::new(
        |slot| Arc::new(replicated_client_factory(settings, slot)),
        container_config,
        settings.num_clients,
        Duration::from_secs(settings.periodic_client_refresh_secs.get()),
        Duration::from_secs(settings.client_metrics_interval_seconds),
    )
    .await?;
    Ok(store)
}

fn configure_remote_mutable_store(
    settings: &RemoteStoreSettings,
    upstream_connections: u32,
) -> Result<Arc<dyn MutableStore>> {
    info!("Wiring up remote mutable store to {}", settings.remote_url);

    // TODO(mjansson): Identity handling
    let identity = None::<&str>;

    Ok(Arc::new(
        RemoteMutableStore::new(settings.remote_url.as_str(), identity)
            .connecting_over(upstream_connections as usize)
            .congestion_algorithm(settings.congestion_algorithm),
    ))
}

async fn configure_composite_store(
    registry: &PluginRegistry,
    settings: &CompositeStoreSettings,
    global_settings: &Settings,
    topology: Option<Arc<dyn Topology + Send + Sync>>,
    local_free_space: &Arc<FreeSpace>,
) -> Result<Arc<CompositeStore>> {
    info!("Wiring up Composite store");

    let mut composite_store_builder = CompositeStoreBuilder::default();
    if let Some(min_free_bytes) = settings.local_cache_min_free_bytes {
        if global_settings
            .server
            .local_store_monitor
            .check_interval_seconds
            == 0
        {
            warn!(
                min_free_bytes,
                "The composite store's local_cache_min_free_bytes is set, but the local store \
                 monitor is off, so free space is never read and the local tier is written \
                 whatever its free space. Set server.local_store_monitor.check_interval_seconds \
                 above 0."
            );
        }
        composite_store_builder = composite_store_builder
            .with_local_cache_floor(local_free_space.clone(), min_free_bytes);
    }
    composite_store_builder = composite_store_builder
        .with_cache_metadata(
            settings.cache_metadata.unwrap_or_default(),
            settings.cache_metadata_semaphore_size,
        )
        .with_record_copy_out_of_band(settings.record_copy_out_of_band)
        .with_read_replica_selection(settings.read_replica_selection.unwrap_or_default())
        .with_round_robin_tries(
            settings.round_robin_max_tries,
            settings
                .round_robin_try_limit_ms
                .map(|limit| Duration::from_millis(limit.get())),
        );

    let store = Box::pin(configure_composite_substore(
        registry,
        &settings.local.mode,
        global_settings,
        &settings.local,
    ))
    .await?;
    composite_store_builder =
        composite_store_builder.with_local(settings.local.mode.clone(), store)?;

    if let Some(durable_settings) = settings.durable.as_ref() {
        let store = Box::pin(configure_composite_substore(
            registry,
            &durable_settings.mode,
            global_settings,
            durable_settings,
        ))
        .await?;
        composite_store_builder =
            composite_store_builder.with_durable(durable_settings.mode.clone(), store)?;
        if let Some(delay) = settings.durable_store_delay_ms {
            composite_store_builder =
                composite_store_builder.with_durable_delay(Duration::from_millis(delay));
        }
    }

    if let Some(replicas) = settings.replica.as_ref() {
        for store_settings in replicas.as_slice() {
            let store = Box::pin(configure_composite_substore(
                registry,
                &store_settings.mode,
                global_settings,
                store_settings,
            ))
            .await?;

            let read =
                store_settings.replication_mode.unwrap_or_default() != ReplicationMode::Write;
            let write =
                store_settings.replication_mode.unwrap_or_default() != ReplicationMode::Read;

            composite_store_builder = composite_store_builder.with_replica(
                store_settings.mode.clone(),
                store,
                read,
                write,
            );
        }
    }

    if let Some(factory_settings) = &settings.replica_factory {
        let (sni_override, quic_certs, grpc_tls) = if let Some(tls_settings) = &factory_settings.tls
        {
            info!(?tls_settings, "Loading Replica Client TLS certs");
            let quic_certs = client::CertificateSettings {
                custom_ca: tls_settings.client_certs.cert_chain.clone(),
                client: Some(ClientCerts {
                    cert_file: tls_settings.client_certs.cert_file.clone(),
                    pkey_file: tls_settings.client_certs.pkey_file.clone(),
                }),
            };
            let mut grpc_tls = load_client_tls(tls_settings.client_certs.clone())?;
            if let Some(server_sni) = &tls_settings.server_sni {
                grpc_tls = grpc_tls.domain_name(server_sni.clone());
            }
            (tls_settings.server_sni.clone(), quic_certs, Some(grpc_tls))
        } else {
            info!("No Replica client TLS defined");
            let quic_certs = client::CertificateSettings {
                custom_ca: None,
                client: None,
            };
            (None, quic_certs, None)
        };
        let mut factory = ReplicationStoreTargetFactory::new(
            grpc_tls,
            quic_certs,
            sni_override,
            factory_settings.client_message_buffer,
            factory_settings.read_replicas_enabled,
            factory_settings.use_grpc_write_replication,
        );
        factory.quic_monitor_interval =
            Duration::from_secs(factory_settings.quic_client_monitor_interval_seconds);
        factory.enable_same_region_write = factory_settings.enable_same_region_write;
        factory.initial_cwnd_bytes = factory_settings.initial_cwnd_bytes;
        factory.slow_response_threshold = factory_settings
            .slow_response_threshold_ms
            .map(Duration::from_millis);
        factory.num_clients = factory_settings.num_clients;

        composite_store_builder = composite_store_builder.with_replica_builder(Arc::new(factory));
    }

    let store = Arc::new(composite_store_builder.build()?);
    info!(
        read_replica_selection = ?store.read_replica_selection(),
        round_robin_max_tries = store.round_robin_max_tries(),
        round_robin_try_limit = ?store.round_robin_try_limit(),
        "Composite store read replicas"
    );

    if let Some(topology) = &topology {
        store
            .clone()
            .set_topology_subscription(topology.clone())
            .await;
    }

    Ok(store)
}

async fn configure_composite_substore(
    registry: &PluginRegistry,
    mode: &str,
    global_settings: &Settings,
    settings: &CompositeSubStoreSettings,
) -> Result<Arc<dyn ImmutableStore>> {
    match mode {
        store_mode::LOCAL => {
            let local_settings = settings
                .local
                .as_ref()
                .ok_or(anyhow!("Missing composite local store settings"))?;

            configure_local_immutable_store(local_settings).await
        }
        store_mode::REMOTE => {
            let remote_settings = settings
                .remote
                .as_ref()
                .ok_or(anyhow!("Missing composite remote store settings"))?;

            configure_remote_immutable_store(
                remote_settings,
                global_settings.server.upstream_connections,
            )
        }
        store_mode::COMPOSITE => Err(anyhow!(
            "Composite store not supported as a composite substore"
        )),
        store_mode::REPLICATED => {
            let replicated_settings = settings
                .replicated
                .as_ref()
                .ok_or(anyhow!("Missing composite replicated store settings"))?;

            configure_replicated_immutable_store(replicated_settings).await
        }
        _ => {
            // All other modes use the plugin system
            let plugin_config = resolve_plugin_config_with_fallback(
                &global_settings.plugins,
                mode,
                "immutable_store",
            )
            .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));

            info!(mode, "Creating composite substore via plugin system");

            let store = registry
                .create_immutable_store(mode, &plugin_config)
                .map_err(|e| anyhow!("Failed to create {mode} immutable store: {e}"))?;

            Ok(store)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn configure_notification(
    endpoints: &mut JoinSet<Result<()>>,
    registry: &PluginRegistry,
    environment: &Option<EnvironmentConfig>,
    notification_settings: &Option<NotificationSettings>,
    immutable_store: Option<&Arc<dyn ImmutableStore>>,
    plugins: &HashMap<String, toml::Value>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    authorization_timeout: Duration,
) -> Result<(Arc<dyn NotificationSender>, Option<NotificationService>)> {
    let mode = notification_settings
        .as_ref()
        .map_or("local", |ns| ns.mode.as_ref());
    match mode {
        "local" => {
            info!("Starting local notification service");
            let sender = Arc::new(crate::notification::local::NotificationSender::default());
            Ok((
                sender.clone(),
                Some(NotificationService::new(
                    sender,
                    repository_authorizer,
                    authorization_timeout,
                )),
            ))
        }
        plugin_name => {
            info!(plugin_name = plugin_name, "Creating notification plugin");

            // Get the plugin config from the plugins section
            let plugin_config = plugins
                .get(plugin_name)
                .cloned()
                .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));

            let context = NotificationPluginContext {
                environment: environment.clone(),
                immutable_store: immutable_store.cloned(),
            };

            let output = registry
                .create_notification(plugin_name, &plugin_config, &context)
                .await
                .map_err(|e| {
                    anyhow::anyhow!("Failed to create notification plugin '{plugin_name}': {e}")
                })?;

            // Spawn background tasks for the receiver tasks from the plugin
            for task in output.receivers {
                lore_spawn!(endpoints, async move {
                    task.await.map_err(|e| {
                        anyhow::anyhow!("Notification plugin receiver background task failed: {e}")
                    })
                });
            }

            Ok((output.sender, None))
        }
    }
}

#[cfg(target_os = "linux")]
async fn log_base_address() {
    use tracing::warn;

    let executable =
        match std::env::current_exe().map(|executable| executable.to_str().map(|s| s.to_owned())) {
            Ok(executable) => executable,
            Err(e) => {
                warn!("Could not get path to current executable: {e:?}");
                return;
            }
        };

    if let Some(executable) = executable {
        match tokio::fs::read_to_string("/proc/self/maps").await {
            Ok(maps) => {
                let mut found: bool = false;
                // The format of the maps file is documented here: https://man7.org/linux/man-pages/man5/proc_pid_maps.5.html
                for line in maps.lines() {
                    // We're looking for the virtual address segments for our process that are
                    // readable, executable, and private.
                    if line.contains(executable.as_str()) && line.contains("r-xp") {
                        info!("Virtual address space mapping for {executable}: {}", line);
                        found = true;
                        break;
                    }
                }

                if !found {
                    warn!("Could not find mapping for {executable} in /proc/self/maps.");
                }
            }
            Err(e) => {
                warn!("Failed to read from /proc/self/maps: {e:?}");
            }
        }
    } else {
        warn!("Could not get executable path while logging base address.");
    }
}

#[cfg(feature = "seeding")]
async fn seed_local_store(settings: &LocalImmutableStoreSettings) -> Result<(), anyhow::Error> {
    const DEFAULT_BUFFER_SIZE: usize = 16_834;

    if std::env::var("LORE_SEEDING").is_ok() {
        let mut settings = settings.clone();
        // Delay flushing as long as possible during seeding to avoid unnecessary fsync's. This will
        // give us ~18 hours before we flush, so hopefully enough time for seeding to complete ;).
        settings.flush_delay_seconds = u16::MAX;
        let max_size = settings.max_size;
        let store = create_local_store(&settings, false /* flush background */).await?;

        if let Some(max_size) = max_size {
            info!("Seeding local store");
            let local_store = (store.clone() as Arc<dyn Any + Send + Sync>)
                .clone()
                .downcast::<lore_storage::local::immutable_store::LocalImmutableStore>()
                .expect("Could not downcast store");

            let margin = std::env::var("LORE_SEEDING_MARGIN")
                .map_or_default(|v| v.parse::<usize>().unwrap_or_default());

            let buffer = std::env::var("LORE_SEEDING_BUFFER").map_or(DEFAULT_BUFFER_SIZE, |v| {
                v.parse::<usize>().unwrap_or(DEFAULT_BUFFER_SIZE)
            });

            let result = lore_revision::store::seeder::seed_local_store(
                local_store,
                max_size,
                margin,
                buffer,
            )
            .await
            .map_err(anyhow::Error::from);

            info!("Done seeding local store, flushing store to disk.");
            // Since we effectively disabled background flushing, we force a flush once seeding is
            // complete
            store
                .flush(FlushOptions::SYNC_DATA)
                .await
                .map_err(anyhow::Error::from)?;
            info!("Done flushing store to disk.");

            result
        } else {
            warn!("Seeding was requested, but no max size was found.");
            Err(anyhow!("Missing max size on local store settings"))
        }
    } else {
        info!("Not seeding local store");
        Ok(())
    }
}

/// Counts spawned and in-flight tasks, attributed to where each task was spawned.
struct TaskLifecycleMetrics {
    spawned_tasks: Counter<u64>,
    inflight_tasks: UpDownCounter<i64>,
}

impl TaskLifecycleObserver for TaskLifecycleMetrics {
    fn context_label(&self) -> &'static str {
        let Some(context) = lore_revision::runtime::try_execution_context() else {
            return "<no context>";
        };

        context
            .caller_state()
            .cloned()
            .and_then(|any| Arc::downcast::<ServerExecutionState>(any).ok())
            .map_or("<no server state>", |state| state.context_label)
    }

    fn on_event(&self, event: LoreTaskLifecycleEvent, spawn: &LoreTaskSpawn) {
        let labels = [
            KeyValue::new("context_label", spawn.context_label),
            KeyValue::new("spawn_file", spawn.file),
            KeyValue::new("spawn_line_number", spawn.line as i64),
        ];

        match event {
            LoreTaskLifecycleEvent::Started => {
                self.spawned_tasks.add(1, &labels);
                self.inflight_tasks.add(1, &labels);
            }
            LoreTaskLifecycleEvent::Completed | LoreTaskLifecycleEvent::Dropped => {
                self.inflight_tasks.add(-1, &labels);
            }
        }
    }
}

fn observe_task_lifecycles() {
    let meter = lore_telemetry::meter("lore.runtime");
    let observer = TaskLifecycleMetrics {
        spawned_tasks: meter
            .u64_counter("lore.runtime.tasks.spawned.total")
            .build(),
        inflight_tasks: meter
            .i64_up_down_counter("lore.runtime.tasks.running.total")
            .build(),
    };

    if !set_task_lifecycle_observer(Box::new(observer)) {
        error!("Failed to set task events callback");
    }
}

/// [`ResourceDetectorProvider`] that augments an optional caller-supplied
/// provider with the resource detectors contributed by every compiled-in plugin.
///
/// The base server has no caller-supplied provider (`inner` is `None`); derived
/// binaries may set [`ServerConfig::resource_detector_provider`] to add detectors
/// on top of the plugin-contributed ones.
struct PluginResourceDetectorProvider<'a> {
    inner: Option<&'a dyn ResourceDetectorProvider>,
    registry: &'a PluginRegistry,
}

impl ResourceDetectorProvider for PluginResourceDetectorProvider<'_> {
    fn detectors(&self, runtime_handle: Handle) -> Vec<Box<dyn ResourceDetector>> {
        let mut detectors = self
            .inner
            .map_or_default(|provider| provider.detectors(runtime_handle.clone()));
        detectors.extend(self.registry.resource_detectors(runtime_handle));
        detectors
    }
}

/// Serves until shutdown, and returns the hold on the stores it served, for the caller to release
/// once the runtime has shut down. Request work runs in tasks of its own that closing the
/// endpoints does not stop, so the stores stay claimed until the runtime has dropped them.
async fn async_main(settings: (Settings, StringHash), config: ServerConfig) -> Result<StoreHold> {
    // Initialize metrics and tracing telemetry, returns a guard that will cleanup when it falls out
    // of scope
    let (mut settings, settings_hash) = settings;
    crate::uds::refuse_socket_route(lore_transport::uds::route())?;
    let runtime = runtime();
    let telemetry = settings.telemetry.clone().unwrap_or_default();
    let metrics_config = telemetry.metrics.clone().unwrap_or_default();
    let ua = &settings.server.user_agent;
    let user_agent_filter = Arc::new(
        UserAgentFilter::new(&ua.user_agent_patterns)
            .map_err(|e| anyhow::anyhow!("Invalid user_agent_patterns: {e}"))?
            .with_unknown_sample_rate(ua.unknown_user_agent_sample_rate),
    );

    // Initialize the plugin registry before telemetry: start with the
    // pre-populated registry from config, then register any build.rs-discovered
    // plugins. This must happen first so that every compiled-in plugin can
    // contribute OpenTelemetry resource detectors describing the deployment
    // environment it implies (e.g. AWS region, Nomad allocation).
    let mut plugin_registry = config.plugin_registry;
    plugins::register_all_plugins(&mut plugin_registry);

    let _guard = {
        let resource_detector_provider = PluginResourceDetectorProvider {
            inner: config.resource_detector_provider.as_deref(),
            registry: &plugin_registry,
        };
        TelemetryInitializer::from_config(
            &telemetry,
            runtime.clone(),
            Some(&resource_detector_provider),
        )?
        .init()?
    };

    report_serving_runtime();
    observe_task_lifecycles();

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::telemetry::observe_file_descriptors(&lore_telemetry::meter("lore.server"));

    let up_gauge = lore_telemetry::meter("urc.server")
        .u64_gauge("urc.server.up")
        .build();
    let up_attributes = [
        KeyValue::new("version", LORE_LIBRARY_VERSION.to_string()),
        KeyValue::new("settings_hash", settings_hash.to_string()),
    ];
    up_gauge.record(0, &up_attributes);

    // We use /procfs to read the virtual address space of the process to ensure we're able to
    // calculate the correct offsets when symbolicating crashes. /procfs does not exist outside of
    // Linux.
    #[cfg(target_os = "linux")]
    log_base_address().await;

    let execution = execution_context();
    let frequency = Duration::from_millis(metrics_config.export_interval_millis);
    let meter = lore_telemetry::meter("tokio_runtime");

    // Both recorders run on core so monitoring never competes with net's
    // transport work; each bridge holds its own handle, so that does not skew
    // what it reports.
    for (label, handle) in [
        ("core", lore_base::runtime::core_runtime()),
        ("net", lore_base::runtime::net_runtime()),
    ] {
        let runtime_monitor = tokio_metrics::RuntimeMonitor::new(&handle);
        let metrics_bridge =
            OtelTokioRuntimeMetrics::new(&meter, handle, vec![KeyValue::new("runtime", label)]);
        lore_spawn!(lore_base::task_local::scope(
            &LORE_CONTEXT,
            execution.clone(),
            async move {
                for metrics in runtime_monitor.intervals() {
                    metrics_bridge.record(metrics);
                    tokio::time::sleep(frequency).await;
                }
            }
        ));
    }

    register_io_pool_metrics(&lore_telemetry::meter("lore.io.pool"));

    if let Some(mode) = settings
        .environment
        .as_ref()
        .and_then(|env| env.config.as_ref())
        .and_then(|cfg| cfg.compression_mode.as_ref())
    {
        COMPRESSION_MODE.store(*mode as u32, std::sync::atomic::Ordering::Release);
    }

    info!(
        "Registered plugins - immutable stores: {:?}, mutable stores: {:?}, lock stores: {:?}, topology: {:?}, notification: {:?}",
        plugin_registry.list_immutable_store_plugins(),
        plugin_registry.list_mutable_store_plugins(),
        plugin_registry.list_lock_store_plugins(),
        plugin_registry.list_topology_plugins(),
        plugin_registry.list_notification_plugins(),
    );

    let local_stores = local_store_locations(&settings.immutable_store, &settings.mutable_store);
    report_local_store_locations(&local_stores);
    let local_free_space = Arc::new(FreeSpace::default());
    let composite_local_tier = composite_local_tier_path(&local_stores);
    if composite_local_tier.is_none()
        && settings.immutable_store.mode == store_mode::COMPOSITE
        && let Some(min_free_bytes) = settings
            .immutable_store
            .composite
            .as_ref()
            .and_then(|composite| composite.local_cache_min_free_bytes)
    {
        warn!(
            min_free_bytes,
            "The composite store's local_cache_min_free_bytes is set, but its local tier is not a \
             local store with a path in [immutable_store.composite.local.local], so its free \
             space is never read and the local tier is written whatever its free space."
        );
    }
    let published_free_space = composite_local_tier
        .map(|path| (path, local_free_space.clone()))
        .into_iter()
        .collect();

    #[cfg(feature = "seeding")]
    {
        let mode = &settings.immutable_store.mode;

        // We're ok assuming that local store settings are present when seeding is enabled, if it's
        // not let it panic, and we can fix the configuration.
        let local_store_settings = match mode.as_str() {
            store_mode::LOCAL => settings
                .immutable_store
                .local
                .clone()
                .ok_or(anyhow!("Missing local immutable store settings")),
            store_mode::COMPOSITE => settings
                .immutable_store
                .composite
                .as_ref()
                .and_then(|s| s.local.local.clone())
                .ok_or(anyhow!("Missing composite store settings")),
            _ => {
                // If store mode is not local or composite, there's no local store settings to be
                // had.
                Err(anyhow!("No local store settings found"))
            }
        }?;

        seed_local_store(&local_store_settings).await?;
    }

    // Configure topology using plugin registry
    let topology_provider = settings
        .topology
        .as_ref()
        .and_then(|t| t.provider.plugin_name());

    let topology = configure_topology_with_registry(
        &plugin_registry,
        settings.topology.as_ref(),
        &settings.plugins,
    )?;

    if let Some(ref topo) = topology {
        info!(
            "Using topology plugin: {}",
            topology_provider.unwrap_or("none")
        );
        info!(
            "Topology supports refresh loop: {}",
            topo.supports_refresh_loop()
        );
    } else {
        info!("Running in single-node mode (no topology configured)");
    }

    let ConfiguredImmutableStore {
        store: immutable_store,
        local_tier,
    } = configure_immutable_store_via_plugin(
        &plugin_registry,
        &settings,
        topology.clone(),
        &local_free_space,
    )
    .await?;

    let mutable_store =
        configure_mutable_store_via_plugin(&plugin_registry, &settings, immutable_store.clone())
            .await?;

    let _local_store_monitor = crate::util::local_store_monitor::start_local_store_monitor(
        monitored_local_store_paths(local_stores),
        published_free_space,
        &settings.server.local_store_monitor,
    );

    let lock_stores = configure_lock_stores(
        &plugin_registry,
        settings.lock_store.as_ref(),
        &settings.plugins,
    )?;
    require_causal_lock_store(
        settings.environment.as_ref(),
        &lock_stores,
        &settings.server.grpc_public_services.causal_lock_service,
    )?;

    let connection_close_timeout =
        Duration::from_secs(settings.server.connection_close_timeout_seconds as u64);

    let is_maintenance = if maintenance_mode() {
        info!(
            "Server is running in maintenance mode - only environment and health endpoints will be served"
        );
        true
    } else {
        false
    };

    // **Claimed for as long as the server serves them.** The claim says which process is
    // using a store, and a server uses its stores for its whole life; without one, every
    // request that finds no other in flight would take and release the flock and read
    // the epoch file on its own. Taken before anything serves, and released once the
    // runtime has shut down, see `server_main`. A server in maintenance mode serves no
    // store, so it claims none, and leaves the stores free for the maintenance it is
    // running for.
    let hold = if is_maintenance {
        StoreHold::default()
    } else {
        let immutable_span = immutable_store
            .clone()
            .hold_for_command()
            .await
            .map_err(anyhow::Error::from)?;
        let mutable_span = mutable_store
            .clone()
            .hold_for_command()
            .await
            .map_err(anyhow::Error::from)?;
        StoreHold::new(immutable_span.into_iter().chain(mutable_span).collect())
    };

    let jwt_verifier = match settings.server.auth.as_ref() {
        Some(auth) => Some(JwtVerifier::from_settings(auth).await?),
        None => None,
    };
    let token_verification = TokenVerification::new(
        jwt_verifier.clone(),
        settings.server.trust_unsigned_identity,
    )?;

    if let Some(auth) = settings.server.auth.as_ref() {
        let auth_url = settings
            .environment
            .as_ref()
            .and_then(|environment| environment.endpoint.as_ref())
            .and_then(|endpoint| endpoint.auth_url.as_deref());
        let oidc = advertised_oidc(auth, auth_url).await?;
        settings.environment.get_or_insert_default().oidc = oidc;
    }

    // One shared authorizer, selected by the configuration (D8's four-way
    // flowchart), threaded into the gRPC, QUIC and HTTP servers.
    let auth_url = settings
        .environment
        .as_ref()
        .and_then(|environment| environment.endpoint.as_ref())
        .and_then(|endpoint| endpoint.auth_url.clone());
    let repository_authorizer = crate::authnz::repository_authorizer::repository_authorizer(
        settings.server.auth.as_ref(),
        auth_url.clone(),
        &settings.server.auth_service_client,
    )?;
    let user_url = settings
        .environment
        .as_ref()
        .and_then(|environment| environment.endpoint.as_ref())
        .and_then(|endpoint| endpoint.user_url.as_deref());
    let repository_catalog = crate::authnz::repository_catalog::repository_catalog(
        settings.server.auth.as_ref(),
        auth_url.as_deref(),
        user_url,
        &settings.server.auth_service_client,
        immutable_store.clone(),
        mutable_store.clone(),
    )?;
    let repository_registry = crate::authnz::repository_registry::repository_registry(
        auth_url.as_deref(),
        user_url,
        &settings.server.auth_service_client,
    )?;

    let forwarded_requests: Option<Arc<dyn ForwardedRequests>> =
        if let Some(forwarded_requests_settings) =
            &settings.server.grpc_public_services.forwarded_requests
        {
            let factory = GrpcForwardedRequests::new(forwarded_requests_settings).await?;
            Some(Arc::new(factory))
        } else {
            None
        };

    // The machine server's container sockets, claimed and bound before any endpoint serves. A
    // socket serves cached content to whoever holds a token for it, so it verifies every token
    // and runs only under an authorizer that tells partitions apart.
    let uds_sockets = match settings.server.uds.clone() {
        Some(uds_settings) if uds_settings.enabled && !is_maintenance => {
            let Some(jwt_verifier) = jwt_verifier.clone() else {
                anyhow::bail!(
                    "[server.uds] requires [server.auth]: the sockets verify every token"
                );
            };
            crate::uds::check_settings(
                &uds_settings,
                settings.server.auth.as_ref(),
                auth_url.as_deref(),
            )?;
            let bound = crate::uds::bind_sockets(&uds_settings).await?;
            Some((uds_settings, bound, jwt_verifier))
        }
        _ => None,
    };

    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let mut endpoints = JoinSet::new();

    // Spawn signal listener outside the endpoint JoinSet so the drain
    // timeout only starts after the signal fires.
    lore_spawn!({
        let shutdown_tx = shutdown_tx.clone();
        listen_for_termination(shutdown_tx)
    });

    // The storage endpoints below dispatch the `StorageUsage` hooks, so they share the dispatcher
    // the gRPC endpoints use. A maintenance server registers no hooks.
    let hook_dispatcher = if !is_maintenance {
        if let Some(auth) = settings.server.auth.as_ref()
            && let Some(jwt_verifier) = jwt_verifier.clone()
        {
            let max_age = auth.jwk.clone().unwrap_or_default().max_age();
            lore_spawn!(
                endpoints,
                jwt_verifier.refresh_keys(max_age, _shutdown_rx.clone())
            );
        }

        // Subscribe authorizes from the request body, so its check is made in
        // the handler rather than by the partition-access layer. It is the
        // same kind of check either way, so it answers to the same
        // authorization budget as that layer rather than to the longer
        // request-handler budget. Without a gRPC endpoint the service is
        // unreachable and the fallback is moot.
        let notification_authorization_timeout = Duration::from_secs(
            settings
                .server
                .grpc
                .as_ref()
                .map_or_else(default_authorization_timeout_seconds, |grpc| {
                    grpc.authorization_timeout_seconds
                }),
        );
        let (notification, notification_service) = configure_notification(
            &mut endpoints,
            &plugin_registry,
            &settings.environment,
            &settings.notification,
            local_store().as_ref(),
            &settings.plugins,
            repository_authorizer.clone(),
            notification_authorization_timeout,
        )
        .await?;

        // Build hook dispatcher: register build.rs-discovered hooks then config-provided hooks
        let hook_ctx = HookRegistrationContext {
            notification_sender: notification.clone(),
        };
        let mut hook_registry = HookRegistry::new();
        crate::hooks::register_all_hooks(&mut hook_registry, &hook_ctx);
        for callback in config.hook_registration_callbacks {
            callback(&mut hook_registry, &hook_ctx);
        }

        let enabled_hooks = hook_registry
            .create_enabled_hooks(&settings.hooks)
            .expect("Failed to create hooks from configuration");

        let hook_dispatcher = Arc::new(
            HookDispatcher::from_hooks_default(enabled_hooks).with_storage_usage_report_interval(
                settings.server.storage_usage_report_interval(),
            ),
        );

        if let Some(causal) = lock_stores.causal.clone() {
            check_reapable(&causal, &settings.mutable_store.mode)?;
            let intervals = settings.lock_store.clone().unwrap_or_default();
            info!(
                reap_interval_ms = intervals.reap_interval_ms.get(),
                sample_interval_ms = intervals.sample_interval_ms.get(),
                "Starting the causal lock store's reaper and item count sampler"
            );
            lore_spawn!(
                endpoints,
                crate::lock::sweep::sweep_until_shutdown(
                    causal,
                    immutable_store.clone(),
                    mutable_store.clone(),
                    notification.clone(),
                    Duration::from_millis(intervals.reap_interval_ms.get()),
                    Duration::from_millis(intervals.sample_interval_ms.get()),
                    _shutdown_rx.clone(),
                )
            );
        }
        // One for the process, so that direct and forwarded calls share reads.
        let branch_list_reads = BranchListReads::new(
            settings.feature.as_ref().map_or(
                crate::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_SHARE_WINDOW,
                crate::grpc::server::FeatureSettings::branch_list_share_window,
            ),
            &RevisionServiceInstrumentProvider,
        )?;

        lore_spawn!(endpoints, {
            let immutable_store = immutable_store.clone();
            let mutable_store = mutable_store.clone();
            let lock_stores = lock_stores.clone();
            let token_verification = token_verification.clone();
            let repository_authorizer = repository_authorizer.clone();
            let repository_catalog = repository_catalog.clone();
            let repository_registry = repository_registry.clone();
            let settings = settings.clone();
            let notification = notification.clone();
            let user_agent_filter = user_agent_filter.clone();
            let forwarded_requests = forwarded_requests.clone();
            let branch_list_reads = branch_list_reads.clone();
            let shutdown_rx = _shutdown_rx.clone();

            let local_immutable_store = local_store().unwrap_or_else(|| {
                warn!("No local store available for gRPC server, operations requiring local store will route to the main store");
                immutable_store.clone()
            });

            launch_grpc_server(
                immutable_store,
                local_immutable_store,
                local_tier,
                mutable_store,
                lock_stores,
                token_verification,
                repository_authorizer,
                repository_catalog,
                repository_registry,
                settings,
                notification,
                notification_service,
                hook_dispatcher.clone(),
                user_agent_filter,
                forwarded_requests,
                branch_list_reads,
                shutdown_rx,
            )
        });

        if let Some(grpc_internal) = &settings.server.grpc_internal
            && grpc_internal.enabled
        {
            let security = validate_endpoint_security(
                "[server.grpc_internal]",
                grpc_internal.certificate.as_ref(),
                grpc_internal.verify_client_certs,
            )?;
            if security == EndpointSecurity::Untrusted {
                warn!(
                    "[server.grpc_internal] starting WITHOUT mTLS because verify_client_certs=false. \
                     The gRPC internal endpoint grants blanket access to every storage partition; \
                     only safe on isolated networks with no untrusted clients"
                );
            }
            lore_spawn!(endpoints, {
                let settings = settings.clone();
                let user_agent_filter = user_agent_filter.clone();
                let immutable_store = immutable_store.clone();
                let mutable_store = mutable_store.clone();
                let lock_store = lock_stores.legacy.clone();
                let causal = lock_stores.causal.clone();
                let notification_sender = notification.clone();
                let hook_dispatcher = hook_dispatcher.clone();
                let jwt_verifier = jwt_verifier.clone();
                let repository_authorizer = repository_authorizer.clone();
                let repository_registry = repository_registry.clone();
                let branch_list_reads = branch_list_reads.clone();
                let shutdown_rx = _shutdown_rx.clone();
                launch_grpc_internal_server(
                    settings,
                    user_agent_filter,
                    immutable_store,
                    mutable_store,
                    lock_store,
                    causal,
                    notification_sender,
                    hook_dispatcher,
                    jwt_verifier,
                    repository_authorizer,
                    repository_registry,
                    branch_list_reads,
                    shutdown_rx,
                )
            });
        }
        hook_dispatcher
    } else {
        let grpc_settings = settings
            .server
            .grpc
            .clone()
            .ok_or(anyhow!("Missing gRPC settings"))?;
        let environment = settings.environment.clone().unwrap_or_default();

        lore_spawn!(endpoints, {
            let shutdown_rx = _shutdown_rx.clone();
            launch_maintenance_grpc_server(grpc_settings, environment.clone(), shutdown_rx)
        });

        if let Some(grpc_internal) = &settings.server.grpc_internal
            && grpc_internal.enabled
        {
            lore_spawn!(endpoints, {
                let grpc_settings = grpc_internal.clone();
                let shutdown_rx = _shutdown_rx.clone();
                launch_maintenance_grpc_server(grpc_settings, environment, shutdown_rx)
            });
        }
        Arc::new(HookDispatcher::empty())
    };

    // the public facing QUIC server. Authentication is via JWT, so the
    // verify_client_certs flag is intentionally false in every shipped
    // config and is not validated here.
    if !is_maintenance
        && let Some(quic_settings) = settings.server.quic.as_ref()
        && quic_settings.enabled
    {
        let held_limits = stream_held_limits(quic_settings).context("[server.quic]")?;
        lore_spawn!(endpoints, {
            let hook_dispatcher = hook_dispatcher.clone();
            let immutable_store = immutable_store.clone();
            let mutable_store = mutable_store.clone();
            let settings = settings.clone();
            let token_verification = token_verification.clone();
            let repository_authorizer = repository_authorizer.clone();
            let user_agent_filter = user_agent_filter.clone();
            let shutdown_rx = _shutdown_rx.clone();

            let quic_settings = settings
                .server
                .quic
                .ok_or(anyhow!("Missing Public QUIC config"))?;
            let request_handler_timeout = quic_settings
                .handler_timeout_seconds
                .map(Duration::from_secs);

            /// With the 8 streams a connection opens this amounts to 4000 commands being
            /// processed in parallel per connection.
            const DEFAULT_STREAM_MESSAGE_LIMIT: usize = 500;
            let process_limit = quic_settings
                .stream_message_limit
                .unwrap_or(DEFAULT_STREAM_MESSAGE_LIMIT);
            let limits = AdmissionLimits {
                process_limit,
                inflight_limit: connection_inflight_limit(&quic_settings, process_limit),
                handler_timeout: request_handler_timeout,
                permit_timeout: quic_settings.permit_timeout_ms.map(Duration::from_millis),
                slow_send_threshold: quic_settings
                    .slow_send_threshold_ms
                    .map(Duration::from_millis),
            };

            let local_immutable_store = local_store().unwrap_or_else(|| {
                warn!("No local store available for public QUIC server, operations requiring local store will route to the main store");
                immutable_store.clone()
            });

            info!(
                "Lore Public QUIC Server: Auth: {}",
                token_verification.describe()
            );

            launch_quinn_server(
                "public",
                Box::new(QuicPublicStreamHandler::new(
                    immutable_store,
                    local_immutable_store,
                    mutable_store,
                    token_verification,
                    repository_authorizer,
                    limits,
                    held_limits,
                    user_agent_filter,
                    hook_dispatcher,
                )),
                frequency,
                quic_settings,
                // User-facing endpoint: generate an ephemeral certificate when
                // none is configured so the server runs with zero config.
                true,
                shutdown_rx,
            )
        });
    }

    if let Some((uds_settings, bound, jwt_verifier)) = uds_sockets {
        let immutable_store = immutable_store.clone();
        let local_immutable_store = local_store().unwrap_or_else(|| immutable_store.clone());
        let mutable_store = mutable_store.clone();
        let repository_authorizer = repository_authorizer.clone();
        let user_agent_filter = user_agent_filter.clone();
        let hook_dispatcher = hook_dispatcher.clone();
        let shutdown_rx = _shutdown_rx.clone();
        lore_spawn!(
            endpoints,
            crate::uds::launch_uds_server(
                uds_settings,
                bound,
                immutable_store,
                local_immutable_store,
                mutable_store,
                jwt_verifier,
                repository_authorizer,
                user_agent_filter,
                hook_dispatcher,
                shutdown_rx,
            )
        );
    }

    // the internal-only QUIC server. Hosts the ReplicationStoreService —
    // blanket storage access with no JWT layer — so the startup-time
    // validator demands mTLS unless verify_client_certs is explicitly
    // disabled.
    if !is_maintenance
        && let Some(quic_internal_settings) = settings.server.quic_internal.as_ref()
        && quic_internal_settings.enabled
    {
        let security = validate_endpoint_security(
            "[server.quic_internal]",
            quic_internal_settings.certificate.as_ref(),
            quic_internal_settings.verify_client_certs,
        )?;
        if security == EndpointSecurity::Untrusted {
            warn!(
                "[server.quic_internal] starting WITHOUT mTLS because verify_client_certs=false. \
                 The internal QUIC endpoint serves the replication store with blanket access \
                 to every storage partition; only safe on isolated networks with no untrusted \
                 clients"
            );
        }
        // Without mTLS the certificate is only there to satisfy the TLS
        // handshake — peers connect over `quic://` and do not validate it — so
        // an ephemeral one keeps the endpoint zero-config. Under mTLS the
        // certificate is the authentication, and a generated one would be
        // worthless, so that path keeps demanding a configured triple.
        let generate_ephemeral_cert = security == EndpointSecurity::Untrusted;
        lore_spawn!(endpoints, {
            let immutable_store = immutable_store.clone();
            let settings = settings.clone();
            let shutdown_rx = _shutdown_rx.clone();
            let user_agent_filter = user_agent_filter.clone();

            let quic_settings = settings
                .server
                .quic_internal
                .ok_or(anyhow!("Missing Internal QUIC config"))?;
            let request_handler_timeout = quic_settings
                .handler_timeout_seconds
                .map(Duration::from_secs);

            let local_immutable_store = local_store().unwrap_or_else(|| {
                warn!("No local store available for internal QUIC server, ImmutableLocal* opcodes will route to the main store");
                immutable_store.clone()
            });

            let process_limit = quic_settings
                .stream_message_limit
                .unwrap_or(replication_store_service::DEFAULT_CLIENT_MESSAGE_LIMIT);
            let limits = AdmissionLimits {
                process_limit,
                inflight_limit: connection_inflight_limit(&quic_settings, process_limit),
                handler_timeout: request_handler_timeout,
                permit_timeout: quic_settings.permit_timeout_ms.map(Duration::from_millis),
                slow_send_threshold: quic_settings
                    .slow_send_threshold_ms
                    .map(Duration::from_millis),
            };

            launch_quinn_server(
                "internal",
                Box::new(QuicInternalStreamHandler::new(
                    immutable_store,
                    local_immutable_store,
                    limits,
                    user_agent_filter,
                )),
                frequency,
                quic_settings,
                generate_ephemeral_cert,
                shutdown_rx,
            )
        });
    }

    if !is_maintenance {
        if let Some(http_settings) = settings.server.http.as_ref()
            && http_settings.enabled
        {
            let lore_http_settings =
                build_lore_http_settings(http_settings, user_agent_filter.clone());
            let immutable_store = immutable_store.clone();
            let mutable_store = mutable_store.clone();
            let shutdown_rx = _shutdown_rx.clone();

            lore_spawn!(
                endpoints,
                launch_http_server(
                    lore_http_settings,
                    immutable_store,
                    mutable_store,
                    token_verification,
                    repository_authorizer,
                    shutdown_rx,
                )
            );
        }
    } else if let Some(http_settings) = settings.server.http.as_ref()
        && http_settings.enabled
    {
        lore_spawn!(endpoints, {
            let host = http_settings.host.clone();
            let port = http_settings.port;
            let user_agent_filter = user_agent_filter.clone();
            let shutdown_rx = _shutdown_rx.clone();
            LoreHttpServer::serve_maintenance(host, port, user_agent_filter, async move {
                let _ = shutdown_rx.clone().wait_for(|&v| v).await;
            })
        });
    }

    if let Some(topology) = &topology
        && topology.supports_refresh_loop()
    {
        let topology = topology.clone();
        lore_spawn!(endpoints, async move {
            topology.refresh_loop().await.map_err(anyhow::Error::from)
        });
    }

    // Not in maintenance mode, which claims no store: each count would claim it, and reload
    // what the maintenance changed.
    if !is_maintenance {
        lore_spawn!(async move {
            if let Some(store) = local_store() {
                crate::store::memory_stats_reporter(
                    Arc::downgrade(&store),
                    telemetry
                        .metrics
                        .map(|m| Duration::from_millis(m.sample_interval_millis)),
                )
                .await;
            }
        });
    }

    up_gauge.record(1, &up_attributes);
    wait_for_shutdown(endpoints, shutdown_tx, connection_close_timeout).await?;
    up_gauge.record(0, &up_attributes);

    info!("Flushing stores");
    if let Err(error) = flush_stores(
        immutable_store,
        Some(mutable_store),
        FlushOptions::SYNC_DATA,
    )
    .await
    {
        warn!(%error, "Failed to flush the stores at shutdown");
    }

    Ok(hold)
}

fn server_log_dispatch(level: lore_base::log::LoreLogLevel, location: &str, message: &str) {
    let correlation_id = lore_revision::lore::try_execution_context()
        .map_or_default(|e| e.dispatcher.correlation_id.clone());

    match level {
        lore_base::log::LoreLogLevel::None | lore_base::log::LoreLogLevel::Trace => {
            trace!(correlation_id, target = location, "{}", message);
        }
        lore_base::log::LoreLogLevel::Debug => {
            debug!(correlation_id, target = location, "{}", message);
        }
        lore_base::log::LoreLogLevel::Info => {
            info!(correlation_id, target = location, "{}", message);
        }
        lore_base::log::LoreLogLevel::Warn => {
            warn!(correlation_id, target = location, "{}", message);
        }
        lore_base::log::LoreLogLevel::Error => {
            error!(correlation_id, target = location, "{}", message);
        }
    }
}
