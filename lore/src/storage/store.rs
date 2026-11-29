// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Shared runtime state for each open content-addressed storage handle.
//!
//! A [`StoreInternal`] is kept alive by the handle registry entry and by
//! every in-flight op holding an `Arc` clone; the store is torn down when
//! the last `Arc` drops. The `identity` string gives tests and logs a
//! human-readable reference for a handle.
//!
//! Concurrency protocol: every op increments `in_flight`, then checks
//! `invalid`; a true `invalid` flag triggers immediate decrement and
//! rejection. Close sets `invalid`, then awaits `in_flight -> 0` before
//! proceeding to teardown. The [`OpGuard`] RAII wrapper enforces this
//! pairing for callers. Each side stores and then reads what the other stores,
//! so the op's increment and read of `invalid`, and the close's store of
//! `invalid` and first read of `in_flight`, are `SeqCst`: with any weaker order
//! both can read the value from before the other's store, and the close returns
//! while the op runs.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use lore_base::error::InvalidArguments;
use lore_base::types::Partition;
use lore_revision::filter::Filter;
use lore_revision::instance::InstanceId;
use lore_revision::protocol::RemoteEndpoint;
use lore_revision::repository::InMemoryContext;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryContextCreationArgs;
use lore_revision::repository::RepositoryWriteToken;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::options::ReadOptions;
use lore_transport::Connection;
use lore_transport::ProtocolError;
use lore_transport::StorageSession;
use smallvec::SmallVec;
use tokio::sync::Notify;

use crate::interface::LoreGlobalArgs;
use crate::storage::handle;
use crate::storage::handle::LoreStore;

/// Bound mode set at `lore_storage_open` from `globals.{offline,local,remote}`.
///
/// `offline` and `local` both forbid the handle from reaching a remote; the storage API
/// treats them as a single "no remote" intent. `remote` flips reads to bypass the local
/// cache and forbids the upload-fallback tier in copy.
///
/// Open rejects `local && remote` — the two are contradictory in the bound state.
#[lore_macro::test_pub]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BoundFlags {
    pub offline: bool,
    pub local: bool,
    pub remote: bool,
}

impl BoundFlags {
    /// Read the bound flags from `globals` and validate the `local && remote`
    /// invariant. Returns `InvalidArguments` describing the violation when both bits are set.
    pub(crate) fn try_from_globals(globals: &LoreGlobalArgs) -> Result<Self, InvalidArguments> {
        let local = globals.local != 0;
        let remote = globals.remote != 0;
        if local && remote {
            return Err(InvalidArguments {
                reason: "open with `globals.local=1` and `globals.remote=1` is not allowed; \
                         the bound state cannot be both local-only and remote-only"
                    .into(),
            });
        }
        Ok(Self {
            offline: globals.offline != 0,
            local,
            remote,
        })
    }
}

/// Per-call snapshot of the three flag bits an op combines with the handle's `BoundFlags`.
/// Reading these three booleans up front avoids cloning the full `LoreGlobalArgs` (which
/// holds three heap-allocated `LoreString` fields) per op invocation.
#[lore_macro::test_pub]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct PerCallFlags {
    pub offline: bool,
    pub local: bool,
    pub remote: bool,
}

impl PerCallFlags {
    #[lore_macro::test_pub]
    pub(crate) fn from_globals(globals: &LoreGlobalArgs) -> Self {
        Self {
            offline: globals.offline != 0,
            local: globals.local != 0,
            remote: globals.remote != 0,
        }
    }
}

/// Combined bound + per-call flags for one op invocation. Computed via
/// [`StoreInternal::effective_flags`].
///
/// Invariants:
/// - `no_remote` = (bound or per-call) `offline` or `local` is set; remote calls are suppressed.
/// - `no_local` = (bound or per-call) `remote` is set; the local probe is bypassed.
/// - `no_remote && no_local` is impossible — the per-call combine rejects that case before
///   constructing this value.
#[lore_macro::test_pub]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveFlags {
    pub no_remote: bool,
    pub no_local: bool,
    /// Whether the handle's remote is a trusted source ([`ReadOptions::trust_remote`]). Taken from
    /// the handle at open; no per-call flag moves it.
    pub trust_remote: bool,
}

impl EffectiveFlags {
    /// Build the base `ReadOptions` for a get-style op given whether a remote session is
    /// available. The per-item `local_cache=1` opt-in is layered by the caller on top of the
    /// returned options.
    #[lore_macro::test_pub]
    pub(crate) fn read_options(&self, has_remote_session: bool) -> ReadOptions {
        let opts = ReadOptions {
            trust_remote: self.trust_remote,
            ..ReadOptions::default()
        };
        if self.no_remote || !has_remote_session {
            return opts.no_remote();
        }
        if self.no_local {
            return opts.no_local();
        }
        opts
    }
}

/// Runtime state for one open storage handle.
#[lore_macro::test_pub]
pub(crate) struct StoreInternal {
    /// The identity the handle was opened with, `globals.identity` at open.
    pub identity: String,
    pub immutable: Arc<dyn ImmutableStore>,
    pub mutable: Arc<dyn MutableStore>,
    /// Remote endpoint bound at open time when `has_remote_config != 0`. `None` for local-only
    /// handles. Ops that need a remote consult this; absence flips them to local-only behavior.
    pub remote: Option<Arc<RemoteEndpoint>>,
    /// Bound `globals.{offline,local,remote}` from the open call. Each op combines these with
    /// its per-call globals via [`Self::effective_flags`] to decide whether to consult the
    /// remote or bypass the local cache.
    pub bound_flags: BoundFlags,
    /// Whether the handle's remote is a trusted source: `globals.trust_remote` or `skip_verify` at
    /// open.
    pub trust_remote: bool,
    /// The filter of every context built over this handle ([`Self::repository_context`]), empty,
    /// built with the first, so a handle that builds none allocates none. One serves them all:
    /// behind the shared `Arc` it stays empty, and a query of an empty filter never reads or writes
    /// its memo.
    empty_filter: OnceLock<Arc<Filter>>,
    /// Optional service-mode connection that owns this handle, set by `with_connection_id`, so
    /// that [`crate::storage::close_for_connection`] reclaims the handle, and the revision trees
    /// loaded against it, once that connection has dropped without closing them. `None` for
    /// client-mode opens — those remain on explicit-close.
    pub connection_id: Option<u64>,
    pub in_flight: AtomicU64,
    pub invalid: AtomicBool,
    pub drained: Notify,
    /// This process's claim on the stores, held for as long as the handle is open.
    ///
    /// An open store is a store this process is using, and the flock is what says so
    /// to other processes. Taking the claim here rather than per operation is what
    /// makes it mean that: the alternative counts operations, which says nothing
    /// about whether anyone has the store, and pays a lock acquisition and an epoch
    /// read on every call.
    ///
    /// Dropped with the last reference to the handle's state: at close, or when the
    /// last revision tree loaded against the handle closes, if that is later. Close
    /// joins it first for the flush it starts, so the stores stay claimed until that
    /// flush is done. A process that retains stores keeps the store objects for the
    /// keep-alive window afterwards — retained memory, not an open store, and the epoch
    /// decides whether it is still usable when one is opened again.
    _hold: lore_storage::local::store_lock::StoreHold,
    /// The hold on the immutable store's background index writes, for a handle opened with
    /// `globals.no_background_flush`. Dropped with the last reference to the handle's state, as
    /// [`Self::_hold`] is, or once a flush the handle's close or its last revision tree's close
    /// started has ended, if that is later.
    pub background_flush: Option<Arc<lore_storage::local::immutable_store::BackgroundFlushHold>>,
}

impl StoreInternal {
    #[lore_macro::test_pub]
    pub(crate) fn new(
        identity: impl Into<String>,
        immutable: Arc<dyn ImmutableStore>,
        mutable: Arc<dyn MutableStore>,
        remote: Option<Arc<RemoteEndpoint>>,
        bound_flags: BoundFlags,
        trust_remote: bool,
        hold: lore_storage::local::store_lock::StoreHold,
    ) -> Self {
        Self {
            identity: identity.into(),
            immutable,
            mutable,
            remote,
            bound_flags,
            trust_remote,
            empty_filter: OnceLock::new(),
            connection_id: None,
            in_flight: AtomicU64::new(0),
            invalid: AtomicBool::new(false),
            drained: Notify::new(),
            _hold: hold,
            background_flush: None,
        }
    }

    /// This handle holding back its immutable store's background index writes where `hold` is
    /// set, see [`Self::background_flush`].
    #[must_use]
    pub(crate) fn holding_background_flush(mut self, hold: bool) -> Self {
        if hold {
            self.background_flush = self.immutable.clone().hold_background_flush().map(Arc::new);
        }
        self
    }

    /// Builder variant: tag the handle with the IPC connection it was opened on. The IPC
    /// dispatcher invokes this in server mode so connection teardown can find and close every
    /// handle the connection owned. Client-mode opens never set this; their handles survive
    /// until an explicit close or `lore::shutdown`.
    ///
    /// Currently only tests exercise this — the IPC dispatcher hookup is the next piece of
    /// infrastructure to land. The `test-util` gate keeps the helper out of the public surface
    /// until then; remove the gate once a production caller exists.
    #[cfg(feature = "test-util")]
    pub fn with_connection_id(mut self, id: u64) -> Self {
        self.connection_id = Some(id);
        self
    }

    /// Combine the handle's bound flags with `per_call` to produce the effective flags for
    /// one op invocation. Per-call flags can tighten but not loosen the bound state; per-call
    /// `local && remote` is rejected; a bound `remote` paired with a per-call `local` (or
    /// vice-versa) is also rejected — the request is contradictory after combine.
    pub(crate) fn effective_flags(
        &self,
        per_call: PerCallFlags,
    ) -> Result<EffectiveFlags, InvalidArguments> {
        if per_call.local && per_call.remote {
            return Err(InvalidArguments {
                reason: "per-call `globals.local=1` with `globals.remote=1` is not allowed; \
                         the call cannot be both local-only and remote-only"
                    .into(),
            });
        }
        let any_local = self.bound_flags.offline
            || self.bound_flags.local
            || per_call.offline
            || per_call.local;
        let any_remote = self.bound_flags.remote || per_call.remote;
        if any_local && any_remote {
            return Err(InvalidArguments {
                reason: "combined bound + per-call flags require both local-only and \
                         remote-only behavior; tighten the per-call flags so they do not \
                         contradict the handle's bound state"
                    .into(),
            });
        }
        Ok(EffectiveFlags {
            no_remote: any_local,
            no_local: any_remote,
            trust_remote: self.trust_remote,
        })
    }

    /// A path-less context over this handle's stores for `repository`, with a zero instance id, no
    /// write token and the handle's empty filter, trusting the remote as the handle does, and
    /// holding its session pools itself so that none stays pinned on the process-wide connection.
    /// `remote` is its connection, or why it has none: `NoRemote` makes it offline, and any other
    /// error is what [`RepositoryContext::remote`] answers.
    pub(crate) fn repository_context(
        &self,
        repository: Partition,
        remote: Result<Arc<Connection>, ProtocolError>,
    ) -> RepositoryContext {
        RepositoryContext::new(RepositoryContextCreationArgs {
            paths: None,
            immutable_store: self.immutable.clone(),
            mutable_store: self.mutable.clone(),
            id: repository,
            instance_id: InstanceId::default(),
            remote,
            filter: self.empty_filter.get_or_init(Arc::default).clone(),
            filesystem_provider: None,
        })
        .with_remote_trust(self.trust_remote)
        .holding_its_sessions()
    }

    /// The write token of a path-less context over a storage handle's stores
    /// ([`Self::repository_context`]). Such a context has no per-path write mutex to take.
    pub(crate) fn in_memory_write_token() -> RepositoryWriteToken {
        RepositoryWriteToken::in_memory(&InMemoryMarker)
    }

    /// Ensure the server's `authorized_repos` for the underlying connection contains
    /// `partition`, so subsequent admin / copy / cross-session calls referencing it
    /// pass the connection-scoped authz check. Fast-paths via the connector's
    /// `authorized_partitions` cache — partitions that have already been registered on
    /// this connection skip the wire round-trip entirely. No-op on local-only handles.
    pub(crate) async fn ensure_partition_authorized(&self, partition: Partition) {
        if let Some(remote) = self.remote.clone() {
            let _ = remote.ensure_authorized(partition).await;
        }
    }

    /// Build a lazily-resolved [`StorageSession`] bound to this handle's remote endpoint and
    /// the supplied partition. Returns `None` when the handle has no `remote_config`. The
    /// returned session does not open a connection until first use — passing it to
    /// `write_content` makes the upload happen, while ops that ultimately bypass the remote
    /// (e.g. address dedup hits) leave the connection idle.
    pub(crate) fn remote_session_for(&self, partition: Partition) -> Option<Arc<StorageSession>> {
        let remote = self.remote.clone()?;
        let session = StorageSession::pending(move || {
            let remote = remote.clone();
            async move { remote.session(partition).await }
        });
        Some(Arc::new(session))
    }

    /// Close sequence: mark the store invalid so no new ops enter, then
    /// block until every in-flight op has paired its decrement, then drop the
    /// session pools the handle holds. Ops that race in between
    /// increment-and-check self-abort because they see `invalid=true` before
    /// proceeding.
    #[lore_macro::test_pub]
    pub(crate) async fn mark_invalid_and_await(&self) {
        self.invalid.store(true, Ordering::SeqCst);
        loop {
            if self.in_flight.load(Ordering::SeqCst) == 0 {
                break;
            }
            let mut notified = std::pin::pin!(self.drained.notified());
            // Register before the re-check — `notified()` alone is unregistered until
            // first poll, which would miss a decrement that fires between the check and the
            // await.
            notified.as_mut().enable();
            if self.in_flight.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
        if let Some(remote) = &self.remote {
            remote.clear_pools();
        }
    }
}

/// Gates [`RepositoryWriteToken::in_memory`] for the path-less contexts over a storage handle's
/// stores ([`StoreInternal::in_memory_write_token`]).
struct InMemoryMarker;
impl InMemoryContext for InMemoryMarker {}

/// Reuses one remote [`StorageSession`] per partition across a batched call's items, so a
/// `SessionReuse` threaded through the item loop resolves each partition's session once for the
/// whole call. It is scoped to one call so the lazily-resolved sessions bind to that call's
/// correlation id. Batched storage ops almost always target a single partition, whose session is
/// held inline.
#[derive(Default)]
#[lore_macro::test_pub]
pub(crate) struct SessionReuse {
    sessions: SmallVec<[(Partition, Arc<StorageSession>); 1]>,
}

impl SessionReuse {
    /// The remote session for `partition`, reusing the one resolved for it earlier in the call.
    /// Returns `None` without resolving when `want_remote` is false (the local path) or the
    /// handle has no remote endpoint.
    #[lore_macro::test_pub]
    pub(crate) fn session_for(
        &mut self,
        store: &StoreInternal,
        partition: Partition,
        want_remote: bool,
    ) -> Option<Arc<StorageSession>> {
        if !want_remote {
            return None;
        }
        if let Some((_, session)) = self.sessions.iter().find(|(held, _)| *held == partition) {
            return Some(session.clone());
        }
        let session = store.remote_session_for(partition)?;
        self.sessions.push((partition, session.clone()));
        Some(session)
    }
}

/// RAII guard protecting an in-flight op. Obtained via [`OpGuard::enter`];
/// dropping it pairs the in-flight increment with the matching decrement
/// and, when the count reaches zero, wakes any [`mark_invalid_and_await`]
/// waiter.
#[lore_macro::test_pub]
pub(crate) struct OpGuard {
    store: Arc<StoreInternal>,
}

impl OpGuard {
    /// Enter an op on the store behind `store_handle`. Returns `None` when
    /// the handle is unknown or the store has been marked invalid.
    #[lore_macro::test_pub]
    pub(crate) fn enter(store_handle: LoreStore) -> Option<Self> {
        let store = handle::lookup(store_handle)?;
        store.in_flight.fetch_add(1, Ordering::SeqCst);
        if store.invalid.load(Ordering::SeqCst) {
            Self::release(&store);
            return None;
        }
        Some(Self { store })
    }

    #[allow(dead_code)] // Ops that spawn parallel work use `store_clone`; this is the deref path for ops that don't need an owned Arc.
    pub(crate) fn store(&self) -> &StoreInternal {
        &self.store
    }

    /// Clone the underlying `Arc<StoreInternal>` for handing to a spawned task. The caller is
    /// responsible for making sure the spawned work completes before this guard drops; cloning
    /// the Arc only extends the store's teardown past the guard, not the op's in-flight
    /// counter.
    pub(crate) fn store_clone(&self) -> Arc<StoreInternal> {
        self.store.clone()
    }

    fn release(store: &StoreInternal) {
        // `fetch_sub` returns the previous value; previous == 1 means we just brought it to
        // zero — wake the closer.
        if store.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            store.drained.notify_waiters();
        }
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        Self::release(&self.store);
    }
}

// Path-keyed sharing of backend Arcs between opens of the same path is provided by
// `lore_revision::repository`'s IMMUTABLE_STORE_CACHE / MUTABLE_STORE_CACHE (and in-memory
// counterparts). Each `StoreInternal` is per-handle and wraps those shared Arcs; open-time
// construction goes through `create_immutable_store_at_path` / `create_client_mutable_store` so
// two handles targeting the same path receive the same underlying backend Arcs while retaining
// their own counters, invalid flags, and bound global flags.

/// Construct a `StoreInternal` backed by in-memory `LocalImmutableStore` / `LocalMutableStore`.
/// Used by tests that need a real `StoreInternal` to exercise the in-flight counter protocol,
/// the dispatch helper, etc., without having to drive a full `open` op.
#[cfg(feature = "test-util")]
pub async fn in_memory_for_tests(identity: impl Into<String>) -> Arc<StoreInternal> {
    use lore_storage::local::immutable_store::ImmutableStoreCreateOptions;
    use lore_storage::local::immutable_store::ImmutableStoreSettings;
    use lore_storage::local::immutable_store::create as create_immutable;
    use lore_storage::local::mutable_store::LocalMutableStore;
    use lore_storage::local::mutable_store::MutableStoreSettings;

    let immutable = create_immutable(
        Option::<std::path::PathBuf>::None,
        ImmutableStoreCreateOptions::none(),
        false,
        ImmutableStoreSettings::default(),
    )
    .await
    .expect("in-memory immutable store init");
    let mutable: Arc<dyn MutableStore> = Arc::new(
        LocalMutableStore::new(
            Option::<&std::path::Path>::None,
            MutableStoreSettings::default(),
            immutable.clone(),
        )
        .await
        .expect("in-memory mutable store init"),
    );
    // In-memory stores have no directory and so no flock to claim; an empty hold is
    // what `hold_for_command` returns for them anyway.
    Arc::new(StoreInternal::new(
        identity,
        immutable,
        mutable,
        None,
        BoundFlags::default(),
        false,
        lore_storage::local::store_lock::StoreHold::default(),
    ))
}

/// Construct a `StoreInternal` backed by disk stores under `root`, holding the claims an open
/// handle holds. For tests of what those claims do, which in-memory stores have none of.
#[cfg(feature = "test-util")]
pub async fn disk_backed_for_tests(
    identity: impl Into<String>,
    root: &std::path::Path,
) -> Arc<StoreInternal> {
    use lore_storage::local::immutable_store::ImmutableStoreCreateOptions;
    use lore_storage::local::immutable_store::ImmutableStoreSettings;
    use lore_storage::local::immutable_store::create as create_immutable;
    use lore_storage::local::mutable_store::LocalMutableStore;
    use lore_storage::local::mutable_store::MutableStoreSettings;

    let immutable = create_immutable(
        Some(root),
        ImmutableStoreCreateOptions::none(),
        false,
        ImmutableStoreSettings::default(),
    )
    .await
    .expect("disk-backed immutable store init");
    let mutable: Arc<dyn MutableStore> = Arc::new(
        LocalMutableStore::new(
            Some(root),
            MutableStoreSettings::default(),
            immutable.clone(),
        )
        .await
        .expect("disk-backed mutable store init"),
    );
    let mut guards = Vec::new();
    guards.extend(
        immutable
            .clone()
            .hold_for_command()
            .await
            .expect("claims the immutable store"),
    );
    guards.extend(
        mutable
            .clone()
            .hold_for_command()
            .await
            .expect("claims the mutable store"),
    );
    Arc::new(StoreInternal::new(
        identity,
        immutable,
        mutable,
        None,
        BoundFlags::default(),
        false,
        lore_storage::local::store_lock::StoreHold::new(guards),
    ))
}
