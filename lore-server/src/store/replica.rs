// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::TryFutureExt;
use futures::future::join_all;
use futures::future::try_join_all;
use lore_base::lore_spawn;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Partition;
use lore_revision::runtime::execution_context;
use lore_storage::FlushOptions;
use lore_storage::ImmutableStore;
use lore_storage::StoreError;
use lore_storage::StoreGetData;
use lore_storage::StoreMatchResult;
use lore_storage::StoreObliterateStats;
use lore_storage::immutable_store::CopyBehavior;
use lore_telemetry::InstrumentProvider;
use lore_telemetry::LabelArray;
use lore_telemetry::METRICS_OPERATION_LATENCY_METRIC_NAME;
use lore_telemetry::observe::Observe;
use lore_transport::ProtocolError;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Histogram;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::MissedTickBehavior;
use tokio_util::task::AbortOnDropHandle;
use tracing::instrument;
use tracing::warn;

use crate::protocol::replication_store::get::Get;
use crate::protocol::replication_store::get_metadata::GetMetadata;
use crate::protocol::replication_store::header::ReplicationHeader;
use crate::protocol::replication_store::query;
use crate::protocol::replication_store::query::Query;
use crate::protocol::replication_store::query::QueryResponse;
use crate::quic::client_monitor::ClientMetrics;
use crate::quic::replication_store_service::client::ReplicationStoreClientError;
use crate::quic::replication_store_service::client::ServiceRequestMeta;
use crate::quic::replication_store_service::client::StoreClient;
use crate::quic::replication_store_service::client::make_put_message;
use crate::quic::replication_store_service::client::map_client_error_to_store_error;
use crate::quic::replication_store_service::client::observe_client_interaction;
use crate::quic::replication_store_service::client_container::ClientContainer;
use crate::quic::replication_store_service::client_container::ClientContainerConfig;
use crate::quic::replication_store_service::client_container::ClientFactory;
use crate::quic::replication_store_service::client_container::GenerateClientReason;
use crate::quic::replication_store_service::client_container::RequestKind;
use crate::quic::replication_store_service::client_container::SlotLease;
use crate::quic::replication_store_service::client_container::client_slot_label;
use crate::quic::replication_store_service::client_container::lease_least_loaded;
use crate::quic::replication_store_service::client_container::observe_regenerate;
use crate::quic::replication_store_service::client_container::observe_slot_stats;
use crate::quic::replication_store_service::client_container::record_slot_inflight;

/// The kinds of request a replica sends to its peer.
const REPLICA_REQUEST_KINDS: [RequestKind; 4] = [
    RequestKind::Query,
    RequestKind::Get,
    RequestKind::GetMetadata,
    RequestKind::Put,
];

#[derive(Clone)]
struct ReplicaProvider {
    labels: LabelArray,
}

impl InstrumentProvider for ReplicaProvider {
    fn namespace(&self) -> &'static str {
        "urc.replication.client"
    }

    fn labels(&self) -> &[KeyValue] {
        &self.labels
    }
}

#[allow(dead_code)]
struct ReplicaInstruments {
    operation_latency: Histogram<f64>,
    regenerate_latency_histogram: Histogram<f64>,
    /// Sampled per slot and request kind, counting only requests on each slot's current client.
    inflight_requests_gauge: Gauge<u64>,
    provider: ReplicaProvider,
}

impl ReplicaInstruments {
    fn new(instrument_provider: ReplicaProvider) -> Self {
        Self {
            operation_latency: instrument_provider
                .latency_histogram_ms(METRICS_OPERATION_LATENCY_METRIC_NAME),
            regenerate_latency_histogram: instrument_provider
                .latency_histogram_ms("client.regenerate.duration"),
            inflight_requests_gauge: instrument_provider.gauge("client.inflight_requests"),
            provider: instrument_provider,
        }
    }
}

#[lore_macro::test_pub]
pub struct Replica<ClientType: StoreClient> {
    /// One client per slot, each with its own connection to the peer. A request goes to the slot
    /// [`lease_least_loaded`] picks.
    client_containers: Box<[Arc<ClientContainer<ClientType>>]>,
    /// Where the next slot search starts. It advances on every request so that slots with equal
    /// counts take turns.
    next_slot: AtomicUsize,
    /// Wakes each slot's supervisor when a request reports that the slot's connection failed.
    connection_failures: Box<[Arc<Notify>]>,
    client_monitor_task: Mutex<Option<AbortOnDropHandle<()>>>,
    instruments: ReplicaInstruments,
    _supervisor_tasks: Box<[AbortOnDropHandle<()>]>,
}

impl<ClientType> Replica<ClientType>
where
    ClientType: StoreClient,
{
    /// Connects `num_clients` clients, slot `n` through the factory `client_factory(n)` returns,
    /// and fails if any of them cannot connect.
    pub async fn new(
        num_clients: NonZeroUsize,
        client_factory: impl Fn(usize) -> Arc<dyn ClientFactory<Output = ClientType>>,
        container_config: ClientContainerConfig,
        metric_labels: LabelArray,
    ) -> Result<Self, ProtocolError> {
        let client_containers: Box<[_]> = try_join_all((0..num_clients.get()).map(|slot| {
            ClientContainer::new(client_factory(slot), container_config.clone()).map_ok(Arc::new)
        }))
        .await?
        .into();
        let instruments = ReplicaInstruments::new(ReplicaProvider {
            labels: metric_labels,
        });
        let connection_failures: Box<[_]> = client_containers
            .iter()
            .map(|_| Arc::new(Notify::new()))
            .collect();
        let supervisor_tasks = client_containers
            .iter()
            .zip(&connection_failures)
            .enumerate()
            .map(|(slot, (container, connection_failed))| {
                let mut labels: LabelArray =
                    instruments.provider.labels().iter().cloned().collect();
                labels.push(client_slot_label(slot));
                AbortOnDropHandle::new(lore_spawn!(supervise_slot(
                    slot,
                    container.clone(),
                    connection_failed.clone(),
                    instruments.regenerate_latency_histogram.clone(),
                    labels,
                )))
            })
            .collect();

        Ok(Self {
            client_containers,
            next_slot: AtomicUsize::new(0),
            connection_failures,
            instruments,
            client_monitor_task: None.into(),
            _supervisor_tasks: supervisor_tasks,
        })
    }

    pub fn setup_client_stats_monitor(self: &Arc<Self>, monitor_interval: Duration) {
        let slot_metrics: Vec<ClientMetrics> = (0..self.client_containers.len())
            .map(|slot| {
                let mut labels = self.instruments.provider.labels().to_vec();
                labels.push(client_slot_label(slot));
                ClientMetrics::new("store_replica", labels)
            })
            .collect();

        let weak = Arc::downgrade(self);
        let task = lore_spawn!({
            async move {
                let mut interval = tokio::time::interval(monitor_interval);
                interval.set_missed_tick_behavior(MissedTickBehavior::Burst);
                interval.tick().await; // skip immediate first tick
                loop {
                    interval.tick().await;
                    let Some(store) = weak.upgrade() else {
                        break;
                    };
                    record_slot_inflight(
                        &store.client_containers,
                        &REPLICA_REQUEST_KINDS,
                        &store.instruments.inflight_requests_gauge,
                        |kind, slot| store.operation_labels(kind, slot),
                    );
                    observe_slot_stats(&store.client_containers, &slot_metrics, monitor_interval)
                        .await;
                }
            }
        });
        let mut write = self.client_monitor_task.lock();
        *write = Some(AbortOnDropHandle::new(task));
    }

    /// Leases a client for a request of `kind` from the slot [`lease_least_loaded`] picks. Fails
    /// when that slot is reconnecting, which it normally is only when every slot is.
    fn lease(
        &self,
        kind: RequestKind,
        address: Option<Address>,
    ) -> Result<SlotLease<ClientType>, StoreError> {
        let lease = lease_least_loaded(&self.client_containers, &self.next_slot, kind, address);
        if !self.client_containers[lease.slot].is_healthy() {
            return Err(StoreError::internal("client is unhealthy"));
        }
        Ok(lease)
    }

    /// The labels an operation of `kind` on `slot` is recorded under.
    fn operation_labels(&self, kind: RequestKind, slot: usize) -> LabelArray {
        let mut labels = self
            .instruments
            .provider
            .get_labels_for_operation_context(kind.as_str());
        labels.push(client_slot_label(slot));
        labels
    }

    async fn do_query(
        self: Arc<Self>,
        repository: Partition,
        addresses: Vec<Address>,
    ) -> Result<QueryResponse, StoreError> {
        let lease = self.lease(RequestKind::Query, None)?;
        let client = lease.client;

        let service_result = async move {
            let context = execution_context();
            let request = Query {
                header: ReplicationHeader {
                    correlation_id: uuid::Uuid::try_parse(
                        context.globals().correlation_id.as_str(),
                    )
                    .unwrap_or_default(),
                    repository: repository.into(),
                },
                addresses,
            };
            client.local_query(request).await
        }
        .observe(
            self.instruments.operation_latency.clone(),
            self.operation_labels(RequestKind::Query, lease.slot),
            observe_client_interaction(),
        )
        .await
        .output;

        handle_service_response(service_result, &self, lease.slot, lease.meta)
    }
}

#[async_trait]
impl<ClientType> ImmutableStore for Replica<ClientType>
where
    ClientType: StoreClient,
{
    /// Nothing on disk to claim.
    async fn hold_for_command(
        self: std::sync::Arc<Self>,
    ) -> std::result::Result<
        Option<lore_storage::local::store_lock::StoreGuard>,
        lore_storage::StoreError,
    > {
        Ok(None)
    }

    /// The peer answers exact addresses only, so nothing it returns can have come from another
    /// partition.
    fn isolates_partitions(&self) -> bool {
        true
    }

    #[lore_macro::lore_instrument]
    #[instrument(name = "QuicReplica::Query", skip_all)]
    async fn query(
        self: Arc<Self>,
        repository: Partition,
        addresses: &[Address],
        results: &mut [StoreMatchResult],
    ) -> Result<(), StoreError> {
        debug_assert_eq!(addresses.len(), results.len());

        let batch_futures = addresses
            .chunks(query::MAX_ADDRESSES)
            .map(|chunk| self.clone().do_query(repository, chunk.to_vec()));

        let responses = join_all(batch_futures).await;

        let mut offset = 0;
        for (chunk, response) in addresses.chunks(query::MAX_ADDRESSES).zip(responses) {
            let response = response?;
            if response.results.len() != chunk.len() {
                return Err(StoreError::internal(
                    "read replica resolve response mismatch",
                ));
            }

            for (result_from_peer, result) in response
                .results
                .into_iter()
                .zip(results[offset..].iter_mut())
            {
                *result = result_from_peer;
            }
            offset += chunk.len();
        }

        Ok(())
    }

    /// Answered by this store's own `query`, so it reports whether the payload is durable rather
    /// than what representation is stored. Wiring the remote's metadata operation through is
    /// outstanding; until then a caller wanting a representation must ask the store holding it.
    #[lore_macro::lore_instrument]
    #[instrument(name = "QuicReplica::GetMetadata", skip_all)]
    async fn get_metadata(
        self: Arc<Self>,
        repository: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        let lease = self.lease(RequestKind::GetMetadata, Some(address))?;
        let client = lease.client;

        let service_result = async move {
            let context = execution_context();
            let request = GetMetadata {
                header: ReplicationHeader {
                    correlation_id: uuid::Uuid::try_parse(
                        context.globals().correlation_id.as_str(),
                    )
                    .unwrap_or_default(),
                    repository: repository.into(),
                },
                address,
            };
            client.local_get_metadata(request).await
        }
        .observe(
            self.instruments.operation_latency.clone(),
            self.operation_labels(RequestKind::GetMetadata, lease.slot),
            observe_client_interaction(),
        )
        .await
        .output;

        handle_service_response(service_result, &self, lease.slot, lease.meta)
    }

    #[lore_macro::lore_instrument]
    #[instrument(name = "QuicReplica::Get", skip_all)]
    async fn get(
        self: Arc<Self>,
        repository: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        let lease = self.lease(RequestKind::Get, Some(address))?;
        let client = lease.client;

        let service_result = async move {
            let context = execution_context();
            let request = Get {
                header: ReplicationHeader {
                    correlation_id: uuid::Uuid::try_parse(
                        context.globals().correlation_id.as_str(),
                    )
                    .unwrap_or_default(),
                    repository: repository.into(),
                },
                address,
            };
            client.local_get(request).await
        }
        .observe(
            self.instruments.operation_latency.clone(),
            self.operation_labels(RequestKind::Get, lease.slot),
            observe_client_interaction(),
        )
        .await
        .output;

        handle_service_response(service_result, &self, lease.slot, lease.meta)
    }

    #[lore_macro::lore_instrument]
    #[instrument(name = "QuicReplica::Put", skip_all)]
    async fn put(
        self: Arc<Self>,
        repository: Partition,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
        force: bool,
    ) -> Result<(), StoreError> {
        let lease = self.lease(RequestKind::Put, Some(address))?;
        let client = lease.client;

        let service_result = async move {
            let request = make_put_message(repository, address, fragment, payload, force)?;
            client.local_put(request).await?;
            Ok(())
        }
        .observe(
            self.instruments.operation_latency.clone(),
            self.operation_labels(RequestKind::Put, lease.slot),
            observe_client_interaction(),
        )
        .await
        .output;

        handle_service_response(service_result, &self, lease.slot, lease.meta)
    }

    async fn obliterate(
        self: Arc<Self>,
        _repository: Partition,
        _address: Address,
        _stats: Arc<StoreObliterateStats>,
    ) -> Result<(), StoreError> {
        Err(StoreError::internal(
            "write operations not supported on read replica",
        ))
    }

    async fn evict(
        self: Arc<Self>,
        _max_capacity: usize,
        _sync_data: bool,
        _sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<usize, StoreError> {
        Ok(0)
    }

    async fn compact(
        self: Arc<Self>,
        _max_size: usize,
        _at: Option<usize>,
        _sync_data: bool,
        _sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<Option<usize>, StoreError> {
        Ok(None)
    }

    async fn compact_resume_at(self: Arc<Self>) -> Option<usize> {
        None
    }

    fn max_query_batch(&self) -> Option<usize> {
        None
    }

    async fn flush(self: Arc<Self>, _options: FlushOptions) -> Result<(), StoreError> {
        Ok(())
    }

    async fn verify(self: Arc<Self>, _heal: bool) -> Result<(), StoreError> {
        Ok(())
    }

    async fn copy(
        self: Arc<Self>,
        _source_partition: Partition,
        _source_address: Address,
        _destination_partition: Partition,
        _destination_context: Context,
        _behavior: CopyBehavior,
    ) -> Result<(), StoreError> {
        Err(StoreError::internal("copy not supported on read replica"))
    }
}

#[lore_macro::test_pub]
fn handle_service_response<ResponseType, ClientType>(
    result: Result<ResponseType, ReplicationStoreClientError>,
    replica: &Replica<ClientType>,
    slot: usize,
    meta: ServiceRequestMeta,
) -> Result<ResponseType, StoreError>
where
    ClientType: StoreClient,
{
    match result {
        Ok(output) => Ok(output),
        Err(ReplicationStoreClientError::ConnectionFailed) => {
            if replica.client_containers[slot].report_connection_failed(meta.client_epoch) {
                replica.connection_failures[slot].notify_one();
            }
            Err(StoreError::internal("connection failed"))
        }
        Err(error) => Err(map_client_error_to_store_error(error, &meta)),
    }
}

/// Owns every reconnect of one slot: after a request reports the slot's connection failed, it
/// reconnects until the slot is healthy again.
async fn supervise_slot<ClientType: StoreClient>(
    slot: usize,
    container: Arc<ClientContainer<ClientType>>,
    connection_failed: Arc<Notify>,
    regenerate_latency: Histogram<f64>,
    labels: LabelArray,
) {
    loop {
        connection_failed.notified().await;
        // Requests skip an unhealthy slot, so no later failure would prompt another attempt. Each
        // attempt starts by waiting out the container's connection-lost sleep, which paces these
        // retries.
        while !container.is_healthy() {
            let result = container
                .regenerate_client(container.epoch(), GenerateClientReason::ConnectionFailed)
                .observe(
                    regenerate_latency.clone(),
                    labels.clone(),
                    observe_regenerate(),
                )
                .await
                .output;
            match result {
                Ok(true) => {}
                // Something else holds the slot's regeneration. Retrying straight away would spin
                // on it, so wait for the next failure report instead.
                Ok(false) => break,
                Err(err) => warn!(
                    ?err,
                    client_slot = slot,
                    "Failed to regenerate replica client after a connection failure"
                ),
            }
        }
    }
}
