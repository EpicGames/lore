// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::error::Error;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use http::Uri;
use lore_base::lore_spawn_net;
use lore_proto::rpc::replication_service_client::ReplicationServiceClient;
use lore_revision::cluster::peer::Locality;
use lore_revision::cluster::peer::PeerInfo;
use lore_revision::store::composite::METRICS_REPLICA_TYPE_LABEL;
use lore_revision::store::composite::ReplicaType;
use lore_revision::store::composite::ReplicationTarget;
use lore_revision::store::composite::replica_factory::ReplicaFactory;
use lore_revision::store::composite::replica_factory::ReplicaTargets;
use lore_revision::util::time::RetryPolicy;
use lore_transport::quic::client::CertificateSettings as QuicCertificateSettings;
use lore_transport::user_agent_with_component;
use opentelemetry::KeyValue;
use serde::Deserialize;
use smallvec::SmallVec;
use tonic::transport::Channel;
use tonic::transport::ClientTlsConfig;

use crate::quic::client_monitor::default_quic_client_monitor_interval_secs;
use crate::quic::initial_cwnd::DEFAULT_PEER_INITIAL_CWND_BYTES;
use crate::quic::initial_cwnd::InitialCwndBytes;
use crate::quic::initial_cwnd::default_peer_initial_cwnd_bytes;
use crate::quic::replication_store_service::client::CommandPermitWait;
use crate::quic::replication_store_service::client::ReplicationStoreClient;
use crate::quic::replication_store_service::client_container;
use crate::quic::replication_store_service::client_container::ClientContainerConfig;
use crate::quic::replication_store_service::client_container::ClientFactory;
use crate::quic::replication_store_service::client_container::client_slot_label;
use crate::quic::replication_store_service::peer_responses::PeerResponseObserver;
use crate::store::grpc_replica::GrpcReplica;
use crate::store::grpc_replica::ReplicationClient;
use crate::store::grpc_replica::ReplicationClientImpl;
use crate::store::replica::Replica;
use crate::tls::CertificateSettings;

/// The round-trip time, in milliseconds, used to size flow-control windows for connections to
/// peers in other regions. This value covers the most distant region. The windows only limit how
/// much data may be in flight, so connections to nearer regions can leave some capacity unused.
const OTHER_REGION_EXPECTED_RTT_MS: u64 = 220;

/// How long a read peer client waits for a free command permit before it refuses a request.
#[lore_macro::test_pub]
const READ_PEER_COMMAND_PERMIT_WAIT: Duration = Duration::from_millis(10);

/// The command permit wait of a peer client of `replica_type`. A read waits, since a burst of
/// reads can take every permit for a few milliseconds and a refused read goes to another read
/// replica or the durable store. A write refuses at once, since write replication runs as detached
/// tasks that hold their payloads while they wait.
#[lore_macro::test_pub]
fn peer_command_permit_wait(replica_type: ReplicaType) -> CommandPermitWait {
    match replica_type {
        ReplicaType::Read => CommandPermitWait::UpTo(READ_PEER_COMMAND_PERMIT_WAIT),
        ReplicaType::Write => CommandPermitWait::Refuse,
    }
}

/// The threshold above which a response from a peer of `locality` is logged as slow, if any.
/// Another region's round trip alone exceeds `threshold`, so only same-region peers are logged.
#[lore_macro::test_pub]
fn peer_slow_response_threshold(
    locality: Locality,
    threshold: Option<Duration>,
) -> Option<Duration> {
    match locality {
        Locality::SameRegion => threshold,
        Locality::OtherRegion => None,
    }
}

/// The component a peer client of `locality` and `replica_type` appends to its user agent. The
/// receiving server labels its per-connection statistics by user agent, so this is what keeps a
/// peer's read and write connections apart there.
#[lore_macro::test_pub]
fn peer_user_agent_component(locality: Locality, replica_type: ReplicaType) -> &'static str {
    match (locality, replica_type) {
        (Locality::SameRegion, ReplicaType::Read) => "replication-same-region-read",
        (Locality::SameRegion, ReplicaType::Write) => "replication-same-region-write",
        (Locality::OtherRegion, ReplicaType::Read) => "replication-other-region-read",
        (Locality::OtherRegion, ReplicaType::Write) => "replication-other-region-write",
    }
}

pub static METRICS_PEER_ID_LABEL: &str = "peer_id";
pub static METRICS_PEER_LOCALITY_LABEL: &str = "peer_locality";

#[derive(Clone, Debug, Deserialize)]
pub struct ReplicaFactoryTlsSettings {
    pub client_certs: CertificateSettings,
    /// Server SNI (typically injected via environment variables at deployment time)
    pub server_sni: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReplicaFactorySettings {
    pub tls: Option<ReplicaFactoryTlsSettings>,
    pub client_message_buffer: usize,
    /// Enable QUIC-backed read replicas alongside write replicas.
    #[serde(default = "default_read_replicas_enabled")]
    pub read_replicas_enabled: bool,
    /// Use gRPC for write replication instead of QUIC. Defaults to true.
    #[serde(default = "default_use_grpc_write_replication")]
    pub use_grpc_write_replication: bool,
    #[serde(default = "default_quic_client_monitor_interval_secs")]
    pub quic_client_monitor_interval_seconds: u64,
    /// Flag to dictate whether write replication should be enabled
    /// for peers with the `SameRegion` locality.
    #[serde(default = "default_enable_same_region_write")]
    pub enable_same_region_write: bool,
    /// Initial congestion window, in bytes, for a new QUIC replica connection, and the floor for
    /// the window a periodically refreshed connection carries over.
    #[serde(default = "default_peer_initial_cwnd_bytes")]
    pub initial_cwnd_bytes: InitialCwndBytes,
    /// How long a QUIC peer's response may take to start arriving after its request, which
    /// includes the peer's handling and the round trip, or to arrive once started, before the
    /// response is logged as slow. Same-region peers only, since another region's round trip
    /// alone exceeds any useful threshold. Unset, no response is logged. The log is rate limited;
    /// the response metrics record every response either way.
    pub slow_response_threshold_ms: Option<u64>,
    /// QUIC clients each peer replica holds, read and write, same region and other region alike,
    /// each with its own connection and its own `client_message_buffer` permits. A request goes to the healthy client with the
    /// fewest requests of its kind in flight.
    #[serde(default = "default_num_clients")]
    pub num_clients: NonZeroUsize,
}

fn default_num_clients() -> NonZeroUsize {
    NonZeroUsize::MIN
}

fn default_read_replicas_enabled() -> bool {
    true
}

fn default_use_grpc_write_replication() -> bool {
    false
}

fn default_enable_same_region_write() -> bool {
    true
}

#[derive(Debug)]
pub struct ReplicationStoreTargetFactory {
    grpc_tls: Option<ClientTlsConfig>,
    quic_certs: QuicCertificateSettings,
    sni_override: Option<String>,
    client_message_buffer: usize,
    read_replicas_enabled: bool,
    use_grpc_write_replication: bool,
    pub quic_monitor_interval: Duration,
    pub enable_same_region_write: bool,
    pub initial_cwnd_bytes: InitialCwndBytes,
    pub slow_response_threshold: Option<Duration>,
    pub num_clients: NonZeroUsize,
}

impl ReplicationStoreTargetFactory {
    pub fn new(
        grpc_tls: Option<ClientTlsConfig>,
        quic_certs: QuicCertificateSettings,
        sni_override: Option<String>,
        client_message_buffer: usize,
        read_replicas_enabled: bool,
        use_grpc_write_replication: bool,
    ) -> Self {
        Self {
            grpc_tls,
            quic_certs,
            sni_override,
            client_message_buffer,
            read_replicas_enabled,
            use_grpc_write_replication,
            quic_monitor_interval: Duration::from_secs(default_quic_client_monitor_interval_secs()),
            enable_same_region_write: true,
            initial_cwnd_bytes: DEFAULT_PEER_INITIAL_CWND_BYTES,
            slow_response_threshold: None,
            num_clients: NonZeroUsize::MIN,
        }
    }

    async fn make_grpc_write_target(
        &self,
        peer_info: &PeerInfo,
    ) -> Result<ReplicationTarget, Box<dyn Error + Send + Sync>> {
        let scheme = if self.grpc_tls.is_some() {
            "https"
        } else {
            "http"
        };
        let authority = format!("{scheme}://{}:{}", peer_info.address, peer_info.port);
        let url = Uri::from_str(&authority)?;
        let mut endpoint = Channel::builder(url);
        if let Some(tls) = &self.grpc_tls {
            endpoint = endpoint.tls_config(tls.clone())?;
        }
        // Connect from net so the hyper/h2 driver tasks this spawns bind there
        // rather than to the core runtime the caller runs on.
        let channel = lore_spawn_net!(async move { endpoint.connect().await }).await??;
        let grpc_client = ReplicationServiceClient::new(channel);

        let replication_client = ReplicationClient::Service(ReplicationClientImpl::new(
            grpc_client,
            self.client_message_buffer,
            RetryPolicy::builder()
                .with_initial_backoff_millis(50)
                .with_max_backoff_millis(1000)
                // do not retry
                .with_limit(0)
                .build(),
        ));
        let store = GrpcReplica::new(replication_client);
        Ok(ReplicationTarget::new(peer_info.clone(), Arc::new(store)))
    }

    async fn make_quic_target(
        &self,
        peer_info: &PeerInfo,
        replica_type: ReplicaType,
    ) -> Result<ReplicationTarget, Box<dyn Error + Send + Sync>> {
        let scheme = if self.quic_certs.client.is_some() {
            "quics"
        } else {
            "quic"
        };
        let remote_url = format!("{scheme}://{}:{}", peer_info.address, peer_info.port);

        let sni_override = if peer_info.address.parse::<IpAddr>().is_ok() {
            self.sni_override.clone()
        } else {
            None
        };

        let rtt_ms = match peer_info.locality {
            Locality::SameRegion => 10,
            Locality::OtherRegion => OTHER_REGION_EXPECTED_RTT_MS,
        };
        let user_agent_component = peer_user_agent_component(peer_info.locality, replica_type);

        let peer_labels = [
            KeyValue::new(METRICS_PEER_ID_LABEL, peer_info.metric_id.clone()),
            KeyValue::new(METRICS_PEER_LOCALITY_LABEL, peer_info.locality.as_str()),
            // A peer serving both roles is two targets, each holding its own connections.
            // Without this the two targets record under one series and their statistics merge.
            KeyValue::new(METRICS_REPLICA_TYPE_LABEL, replica_type.as_str()),
        ];
        let slow_response_threshold =
            peer_slow_response_threshold(peer_info.locality, self.slow_response_threshold);
        // One factory per slot, so that each slot's responses record under its own slot label.
        let client_factory =
            |slot: usize| -> Arc<dyn ClientFactory<Output = ReplicationStoreClient>> {
                let mut factory = client_container::QuicClientFactory::new(
                    remote_url.clone(),
                    self.quic_certs.clone(),
                );
                factory.command_behavior.message_limit = self.client_message_buffer;
                factory.command_behavior.permit_wait = peer_command_permit_wait(replica_type);
                factory.quic_max_reconnects = Some(5);
                factory.sni_override = sni_override.clone();
                factory.transport_config.expected_rtt_ms = rtt_ms;
                factory.transport_config.initial_cwnd = Some(self.initial_cwnd_bytes.get());
                factory.user_agent = Some(user_agent_with_component(user_agent_component));
                let [peer_id, locality, role] = peer_labels.clone();
                factory.response_observer = Some(Arc::new(PeerResponseObserver::new(
                    [peer_id, locality, role, client_slot_label(slot)],
                    slow_response_threshold,
                )));
                Arc::new(factory)
            };

        let container_config = ClientContainerConfig {
            regenerate_retry_policy: RetryPolicy::builder()
                .with_initial_backoff_millis(100)
                .with_max_backoff_millis(1000)
                .with_limit(10)
                .build(),
            connection_lost_sleep: Duration::from_secs(1),
        };

        let replica = Replica::new(
            self.num_clients,
            client_factory,
            container_config,
            SmallVec::from_iter(peer_labels.clone()),
        )
        .await?;
        let replica = Arc::new(replica);
        replica.setup_client_stats_monitor(self.quic_monitor_interval);

        Ok(ReplicationTarget::new(peer_info.clone(), replica))
    }
}

#[lore_macro::async_trait_impl]
impl ReplicaFactory for ReplicationStoreTargetFactory {
    async fn make_replica_target(
        &self,
        peer_info: &PeerInfo,
    ) -> Result<ReplicaTargets, Box<dyn Error + Send + Sync>> {
        let appropriate_for_read: bool;
        let appropriate_for_write: bool;
        match peer_info.locality {
            Locality::SameRegion => {
                appropriate_for_read = true;
                appropriate_for_write = self.enable_same_region_write;
            }
            Locality::OtherRegion => {
                appropriate_for_read = false;
                appropriate_for_write = true;
            }
        }

        let write = if appropriate_for_write {
            // todo(plockhart) remove GRPC write replication after we gain confidence in QUIC
            // we only have the infrastructure setup for cross-region communication via UDP
            // so only use write replication where we can, if that is our preference
            if self.use_grpc_write_replication && peer_info.locality == Locality::SameRegion {
                Some(self.make_grpc_write_target(peer_info).await?)
            } else {
                Some(self.make_quic_target(peer_info, ReplicaType::Write).await?)
            }
        } else {
            None
        };

        let read = if appropriate_for_read && self.read_replicas_enabled {
            Some(self.make_quic_target(peer_info, ReplicaType::Read).await?)
        } else {
            None
        };

        Ok(ReplicaTargets { read, write })
    }
}
