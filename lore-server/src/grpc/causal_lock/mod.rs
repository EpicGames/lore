// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore.lock.v1.CausalLockService`, the causal lock service: its `Acquire` stream, which runs
//! one lock transaction against the causal lock store, and the RPCs that renew, release, report,
//! list and force-release the store's locks. A call inside the server acquires locks through
//! [`acquire::call`].

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use lore_proto::lore::lock::v1 as lock_v1;
use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockService;
use lore_revision::lock::LockStore;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::transaction::Bounds;
use lore_revision::notification::NotificationSender;
use tokio::sync::Semaphore;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::hooks::HookDispatcher;
use crate::lock::causal::CausalStore;

pub mod acquire;
pub(crate) mod archive;
mod fields;
mod force_release;
pub mod metrics;
pub mod paths;
mod query;
mod release;
mod renew;
mod status;
pub mod trees;
#[cfg(not(feature = "test-util"))]
pub(crate) mod unlocked;
#[cfg(feature = "test-util")]
pub mod unlocked;

#[cfg(feature = "test-util")]
pub use fields::BATCH;
pub use fields::ResponseStream;

/// The most entries one `Acquire` stream takes by default: a stream that declares more at `Open`,
/// or sends an entry past it, fails with `RESOURCE_EXHAUSTED` and `ERROR_REASON_ENTRY_CAP`,
/// naming the cap.
///
/// A stream keeps about 180 bytes for each entry, and up to twice that while its lists grow, so
/// a stream at the cap keeps about 6 MB to 12 MB. Reservations run 32 in flight, about 1,900 a
/// second at a round trip of about 17 milliseconds on a real table, and a transaction stops
/// reserving 20 seconds after its first reservation, 10 seconds inside the default reservation
/// lease, so at that rate about 38,000 entries reserve in time: a stream at the cap fits.
pub const DEFAULT_MAX_ACQUIRE_ENTRIES: NonZeroU32 = NonZeroU32::new(32_000).unwrap();

/// The most `Acquire` streams the service runs at once by default, each counted from its `Open`.
/// A stream whose `Open` arrives past it fails with `RESOURCE_EXHAUSTED` and no reason, a
/// throttle, before it reserves anything, rather than wait. A stream holds about 180 bytes for
/// each of its entries, at most [`DEFAULT_MAX_ACQUIRE_ENTRIES`], and the blocks of one walk, so
/// the cap bounds what the streams hold together.
pub const DEFAULT_MAX_ACQUIRE_STREAMS: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// How long an `Acquire` stream waits by default for the client's next message, from the later
/// of the client's last message and the server's last result or the end of its work on the
/// client's last message, before it fails with `DEADLINE_EXCEEDED` and cancels its reservations.
pub const DEFAULT_ACQUIRE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest idle timeout an `Acquire` stream can be configured with, one hour, which the
/// server's configuration refuses past: far longer than any client waits between messages, so that
/// a stalled client holds one of the `max_acquire_streams` streams for at most an hour.
pub const MAX_ACQUIRE_IDLE_TIMEOUT: Duration = Duration::from_secs(3_600);

/// What bounds one `Acquire` stream.
#[derive(Clone)]
pub struct AcquireLimits {
    /// The most entries the stream takes.
    pub max_entries: NonZeroU32,
    /// How long the stream waits for a message, or for the client to take a result.
    pub idle_timeout: Duration,
    /// How long the transaction's reservations go on before it gives up: by default within the
    /// default lease, the lease the server builds its causal lock stores with. The deadline is also
    /// that of a call inside the server, counted from when it asks for its place.
    pub bounds: Bounds,
}

impl Default for AcquireLimits {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ACQUIRE_ENTRIES,
            idle_timeout: DEFAULT_ACQUIRE_IDLE_TIMEOUT,
            bounds: Bounds::within(&Lease::default()),
        }
    }
}

/// What every stream of the service, and every call inside the server, shares.
pub(crate) struct Shared {
    pub(crate) immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    pub(crate) mutable_store: Arc<dyn lore_storage::MutableStore>,
    pub(crate) causal: CausalStore,
    /// The original lock service's store, whose locks deny an acquisition for contention.
    pub(crate) legacy: Option<Arc<dyn LockStore>>,
    pub(crate) notification: Arc<dyn NotificationSender>,
    /// Dispatches the `Lock` hooks of the locks that acquisitions newly grant.
    pub(crate) hook_dispatcher: Arc<HookDispatcher>,
    pub(crate) authorizer: Arc<dyn RepositoryAuthorizer>,
    /// One permit per `Acquire` stream that runs.
    pub(crate) streams: Arc<Semaphore>,
    /// The places of the calls inside the server that work on locks.
    pub(crate) calls: acquire::call::CallPlaces,
    pub(crate) limits: AcquireLimits,
    /// The server's shutdown signal, which each `Acquire` stream checks as it waits for its client
    /// and before it confirms, and a call inside the server before it confirms.
    pub(crate) shutdown: CancellationToken,
    pub(crate) metrics: metrics::AcquireMetrics,
    /// `lock.force_released`: the locks `ForceRelease` released.
    pub(crate) force_released: opentelemetry::metrics::Counter<u64>,
    /// `lock.renewed`: the locks `Renew` renewed, with the `source` `renew`.
    pub(crate) renewed: opentelemetry::metrics::Counter<u64>,
    #[cfg(feature = "test-util")]
    pub(crate) probe: test_util::AcquireProbe,
}

/// `lore.lock.v1.CausalLockService` over the server's causal lock store.
#[derive(Clone)]
pub struct LoreCausalLockService {
    shared: Arc<Shared>,
}

/// The stores and services a [`LoreCausalLockService`] works with.
pub struct CausalLockServiceParts {
    pub immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    pub mutable_store: Arc<dyn lore_storage::MutableStore>,
    pub causal: CausalStore,
    pub legacy: Option<Arc<dyn LockStore>>,
    pub notification: Arc<dyn NotificationSender>,
    /// Dispatches the `Lock` hooks of the locks that acquisitions newly grant.
    pub hook_dispatcher: Arc<HookDispatcher>,
    pub authorizer: Arc<dyn RepositoryAuthorizer>,
    /// The server's shutdown signal: once it is cancelled, an `Acquire` stream ends with
    /// `UNAVAILABLE` where it waits for its client, next does or next confirms, as does a call inside
    /// the server that confirms, and cancels the reservations it hasn't confirmed.
    pub shutdown: CancellationToken,
}

impl LoreCausalLockService {
    /// The service over `parts`, running at most `max_streams` `Acquire` streams at once, each
    /// bounded by `limits`, recording in the `lore.causal_lock` namespace.
    ///
    /// `limits.idle_timeout` must be at most [`MAX_ACQUIRE_IDLE_TIMEOUT`], which the server's
    /// configuration enforces.
    ///
    /// # Panics
    ///
    /// Where `max_streams` is above [`Semaphore::MAX_PERMITS`], which the server's configuration
    /// refuses.
    pub fn new(
        parts: CausalLockServiceParts,
        max_streams: NonZeroUsize,
        limits: AcquireLimits,
    ) -> Self {
        Self::with_instruments(parts, max_streams, limits, &CausalLockInstrumentProvider)
    }

    /// [`Self::new`], recording in the instruments of `provider`.
    pub fn with_instruments(
        parts: CausalLockServiceParts,
        max_streams: NonZeroUsize,
        limits: AcquireLimits,
        provider: &impl lore_telemetry::InstrumentProvider,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                immutable_store: parts.immutable_store,
                mutable_store: parts.mutable_store,
                causal: parts.causal,
                legacy: parts.legacy,
                notification: parts.notification,
                hook_dispatcher: parts.hook_dispatcher,
                authorizer: parts.authorizer,
                streams: Arc::new(Semaphore::new(max_streams.get())),
                calls: acquire::call::CallPlaces::default(),
                limits,
                shutdown: parts.shutdown,
                metrics: metrics::AcquireMetrics::new(provider),
                force_released: provider.counter("lock.force_released"),
                renewed: provider.counter("lock.renewed"),
                #[cfg(feature = "test-util")]
                probe: test_util::AcquireProbe::default(),
            }),
        }
    }

    /// [`CausalLockService::acquire`] over any stream of requests.
    #[lore_macro::test_pub]
    async fn acquire_from<S>(
        &self,
        request: Request<S>,
    ) -> Result<Response<acquire::AcquireStream>, Status>
    where
        S: Stream<Item = Result<lock_v1::AcquireRequest, Status>> + Send + Unpin + 'static,
    {
        let request = acquire::with_lock_hook(request, &self.shared.hook_dispatcher);
        acquire::handler(self.shared.clone(), request).await
    }

    /// [`CausalLockService::renew`] over any stream of requests, as a test drives it.
    #[lore_macro::test_pub]
    pub(crate) async fn renew_from<S>(
        &self,
        request: Request<S>,
    ) -> Result<Response<ResponseStream<lock_v1::RenewResponse>>, Status>
    where
        S: Stream<Item = Result<lock_v1::RenewRequest, Status>> + Send + 'static,
    {
        renew::handler(self.shared.clone(), request).await
    }

    /// [`CausalLockService::release`] over any stream of requests, as a test drives it.
    #[lore_macro::test_pub]
    pub(crate) async fn release_from<S>(
        &self,
        request: Request<S>,
    ) -> Result<Response<ResponseStream<lock_v1::ReleaseResponse>>, Status>
    where
        S: Stream<Item = Result<lock_v1::ReleaseRequest, Status>> + Send + 'static,
    {
        release::handler(self.shared.clone(), request).await
    }

    /// [`CausalLockService::status`] over any stream of requests, as a test drives it.
    #[lore_macro::test_pub]
    pub(crate) async fn status_from<S>(
        &self,
        request: Request<S>,
    ) -> Result<Response<ResponseStream<lock_v1::StatusResponse>>, Status>
    where
        S: Stream<Item = Result<lock_v1::StatusRequest, Status>> + Send + 'static,
    {
        status::handler(self.shared.clone(), request).await
    }
}

#[tonic::async_trait]
impl CausalLockService for LoreCausalLockService {
    type AcquireStream = acquire::AcquireStream;
    type RenewStream = ResponseStream<lock_v1::RenewResponse>;
    type ReleaseStream = ResponseStream<lock_v1::ReleaseResponse>;
    type StatusStream = ResponseStream<lock_v1::StatusResponse>;
    type QueryStream = ResponseStream<lock_v1::QueryResponse>;
    type ForceReleaseStream = ResponseStream<lock_v1::ForceReleaseResponse>;

    #[tracing::instrument(name = "CausalLockService::acquire", skip_all)]
    async fn acquire(
        &self,
        request: Request<Streaming<lock_v1::AcquireRequest>>,
    ) -> Result<Response<Self::AcquireStream>, Status> {
        self.acquire_from(request).await
    }

    #[tracing::instrument(name = "CausalLockService::renew", skip_all)]
    async fn renew(
        &self,
        request: Request<Streaming<lock_v1::RenewRequest>>,
    ) -> Result<Response<Self::RenewStream>, Status> {
        self.renew_from(request).await
    }

    #[tracing::instrument(name = "CausalLockService::release", skip_all)]
    async fn release(
        &self,
        request: Request<Streaming<lock_v1::ReleaseRequest>>,
    ) -> Result<Response<Self::ReleaseStream>, Status> {
        self.release_from(request).await
    }

    #[tracing::instrument(name = "CausalLockService::status", skip_all)]
    async fn status(
        &self,
        request: Request<Streaming<lock_v1::StatusRequest>>,
    ) -> Result<Response<Self::StatusStream>, Status> {
        self.status_from(request).await
    }

    #[tracing::instrument(name = "CausalLockService::query", skip_all)]
    async fn query(
        &self,
        request: Request<lock_v1::QueryRequest>,
    ) -> Result<Response<Self::QueryStream>, Status> {
        query::handler(self.shared.clone(), request).await
    }

    #[tracing::instrument(name = "CausalLockService::force_release", skip_all)]
    async fn force_release(
        &self,
        request: Request<lock_v1::ForceReleaseRequest>,
    ) -> Result<Response<Self::ForceReleaseStream>, Status> {
        force_release::handler(self.shared.clone(), request).await
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::LoreCausalLockService;

    /// What the service's streams report to a test once each ends.
    #[derive(Default)]
    pub struct AcquireProbe {
        peak_walk_blocks: AtomicUsize,
        peak_walk_group: AtomicUsize,
        peak_walk_path_bytes: AtomicUsize,
        entries: AtomicUsize,
        entry_bytes: AtomicUsize,
        peak_legacy_locks: AtomicUsize,
    }

    impl AcquireProbe {
        /// Records that a stream's walk held `blocks` blocks at most.
        pub(crate) fn walk_held(&self, blocks: usize) {
            self.peak_walk_blocks.fetch_max(blocks, Ordering::Relaxed);
        }

        /// Records that a stream walked a group of `entries` entries, whose paths took
        /// `path_bytes` bytes.
        pub(crate) fn walk_group(&self, entries: usize, path_bytes: usize) {
            self.peak_walk_group.fetch_max(entries, Ordering::Relaxed);
            self.peak_walk_path_bytes
                .fetch_max(path_bytes, Ordering::Relaxed);
        }

        /// Records that a round held `locks` locks of the original lock service at once.
        pub(crate) fn legacy_locks(&self, locks: usize) {
            self.peak_legacy_locks.fetch_max(locks, Ordering::Relaxed);
        }

        /// Records that the last stream to end took `entries` entries and kept `bytes` heap
        /// bytes for them.
        pub(crate) fn kept(&self, entries: usize, bytes: usize) {
            self.entries.store(entries, Ordering::Relaxed);
            self.entry_bytes.store(bytes, Ordering::Relaxed);
        }
    }

    impl LoreCausalLockService {
        /// The most blocks the walk of any ended stream held at once.
        pub fn peak_walk_blocks(&self) -> usize {
            self.shared.probe.peak_walk_blocks.load(Ordering::Relaxed)
        }

        /// The most locks of the original lock service any round held at once.
        pub fn peak_legacy_locks(&self) -> usize {
            self.shared.probe.peak_legacy_locks.load(Ordering::Relaxed)
        }

        /// The most entries any stream walked in one group.
        pub fn peak_walk_group(&self) -> usize {
            self.shared.probe.peak_walk_group.load(Ordering::Relaxed)
        }

        /// The most bytes of paths any stream's walk group held.
        pub fn peak_walk_path_bytes(&self) -> usize {
            self.shared
                .probe
                .peak_walk_path_bytes
                .load(Ordering::Relaxed)
        }

        /// The entries the last stream to end took, and the heap bytes it kept for them at its end,
        /// the capacities of its per-entry lists and its transaction's.
        pub fn kept_for_entries(&self) -> (usize, usize) {
            (
                self.shared.probe.entries.load(Ordering::Relaxed),
                self.shared.probe.entry_bytes.load(Ordering::Relaxed),
            )
        }
    }
}
