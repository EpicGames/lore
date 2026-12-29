// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::LockResource;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::REAP_BATCH;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::suite::Batches;
use lore_revision::lock::causal::suite::SlowSink;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::get_write_token;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;
use lore_server::lock::sweep::SweepStores;
use lore_server::lock::sweep::reap_all;
use lore_server::lock::sweep::reap_every;
use lore_server::lock::sweep::sample_every;
use lore_server::lock::sweep::sample_live_entries;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use tokio::sync::watch;

use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::GatedGetStore;
use crate::util::shared_read::Recorder;
use crate::util::test_support::setup_test_execution;
use crate::util::test_support::stores_holding;

const LEASE: Lease = Lease {
    reservation_ms: 30_000,
    lock_ms: 600_000,
};

fn local_store(clock: &Clock, metrics: &CausalLockMetrics) -> Arc<LocalCausalLockStore> {
    Arc::new(LocalCausalLockStore::new(
        LEASE,
        clock.clone(),
        metrics.clone(),
    ))
}

fn store(clock: &Clock, metrics: &CausalLockMetrics) -> CausalStore {
    CausalStore::Local(local_store(clock, metrics))
}

fn stores<'a>(
    immutable: &'a Arc<dyn ImmutableStore>,
    mutable: &'a Arc<dyn MutableStore>,
    notifications: &'a MockNotificationSender,
) -> SweepStores<'a> {
    SweepStores {
        immutable,
        mutable,
        notifications,
    }
}

fn random_context() -> Context {
    Context::from(uuid::Uuid::new_v4())
}

/// Reserves a fresh file of `repository` under `transaction`, for a branch and a scope of its own,
/// confirms it where `confirm` is set, and returns its key.
async fn lock(
    store: &CausalStore,
    repository: RepositoryId,
    transaction: TransactionId,
    confirm: bool,
) -> Hash {
    lock_file(
        store,
        transaction,
        Locking {
            repository,
            branch: random_context(),
            owner: "alice",
            file: random_context(),
            node_id: 1,
            resolved: Hash::from([3; 32]),
        },
        confirm,
    )
    .await
}

#[tokio::test]
async fn a_reap_of_every_held_repository_counts_abandoned_and_expired_locks() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let [first, second, empty] = std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    lock(&store, first, TransactionId::now(), false).await;
    lock(&store, first, TransactionId::now(), true).await;
    lock(&store, second, TransactionId::now(), true).await;
    clock.advance(LEASE.lock_ms + 1);
    let quiet = MockNotificationSender::new();
    let (immutable, mutable) = stores_holding(&[first, second, empty]).await;

    let reaped = reap_all(&store, &stores(&immutable, &mutable, &quiet), &metrics)
        .await
        .unwrap();

    assert_eq!((reaped.abandoned, reaped.expired, reaped.failed), (1, 2, 0));
    assert!(
        reaped.released.is_empty(),
        "the sweep keeps no lock it announced"
    );
    assert_eq!(recorder.counter("test.lock.abandoned"), 1);
    assert_eq!(recorder.counter("test.lock.expired"), 2);
}

/// The in-memory store hands the locks a reap released to its sink a batch of at most
/// [`REAP_BATCH`] at a time, and keeps none of them.
#[tokio::test]
async fn the_in_memory_store_hands_its_released_locks_over_a_batch_at_a_time() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    for _ in 0..=REAP_BATCH {
        lock(&store, repository, TransactionId::now(), true).await;
    }
    clock.advance(LEASE.lock_ms + 1);
    let mut reaped = Reaped::default();
    let mut batches = Batches::default();

    store
        .reap_into(&[repository], &mut reaped, &mut batches)
        .await;

    assert_eq!(batches.0, [REAP_BATCH, 1]);
    assert_eq!(reaped.expired, REAP_BATCH as u64 + 1);
    assert!(reaped.released.is_empty());
}

/// Locks `count` fresh files of `repository` for `branch` in `scope`, each confirmed.
async fn lock_files_of(
    store: &CausalStore,
    repository: RepositoryId,
    scope: Context,
    branch: BranchId,
    count: usize,
) {
    for _ in 0..count {
        let locking = Locking {
            repository,
            branch,
            owner: "alice",
            file: random_context(),
            node_id: 1,
            resolved: Hash::from([3; 32]),
        };
        lock_in_scope(store, TransactionId::now(), locking, scope, true).await;
    }
}

/// The in-memory store's reap copies at most [`REAP_BATCH`] keys out of its index at a time, of
/// one branch's locks and of locks across scopes alike, and reads every listed lock, though none
/// of them has expired and the sink is handed nothing.
#[tokio::test]
async fn the_in_memory_store_copies_its_held_keys_a_page_at_a_time() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Local(local.clone());
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let count = 2 * REAP_BATCH + 3;
    lock_files_of(
        &store,
        repository,
        random_context(),
        random_context(),
        count,
    )
    .await;
    for _ in 0..REAP_BATCH + 1 {
        lock(&store, repository, TransactionId::now(), true).await;
    }
    let count = count + REAP_BATCH + 1;
    let before = local.visits();
    let mut reaped = Reaped::default();
    let mut batches = Batches::default();

    store
        .reap_into(&[repository], &mut reaped, &mut batches)
        .await;

    assert_eq!(local.visits() - before, count as u64);
    assert!(
        local.largest_reap_page() <= REAP_BATCH,
        "a page copied {} keys",
        local.largest_reap_page()
    );
    assert_eq!((reaped.expired, reaped.abandoned), (0, 0));
}

/// A reap whose pages mix expired locks with live ones releases every expired lock in one sweep,
/// though each page it releases from leaves fewer keys listed before the next.
#[tokio::test]
async fn a_reap_releases_every_expired_lock_among_live_ones_across_its_pages() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let (scope, branch) = (random_context(), random_context());
    let expiring = 2 * REAP_BATCH + 1;
    lock_files_of(&store, repository, scope, branch, expiring).await;
    clock.advance(LEASE.lock_ms / 2);
    lock_files_of(&store, repository, scope, branch, REAP_BATCH).await;
    clock.advance(LEASE.lock_ms / 2 + 1);
    let mut reaped = Reaped::default();

    store
        .reap_into(&[repository], &mut reaped, &mut Batches::default())
        .await;

    assert_eq!(reaped.expired, expiring as u64);
}

/// A reap over pages that hold the locks of two branches releases every expired lock in one sweep,
/// where one branch's locks all expire, so that the index drops that branch's set part way, and the
/// other's mix expired locks with live ones.
#[tokio::test]
async fn a_reap_releases_every_expired_lock_of_two_branches_across_its_pages() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let (scope, emptied, mixed) = (random_context(), random_context(), random_context());
    let expiring = REAP_BATCH * 2 / 3;
    lock_files_of(&store, repository, scope, emptied, expiring).await;
    lock_files_of(&store, repository, scope, mixed, expiring).await;
    clock.advance(LEASE.lock_ms / 2);
    lock_files_of(&store, repository, scope, mixed, expiring).await;
    clock.advance(LEASE.lock_ms / 2 + 1);
    let mut reaped = Reaped::default();

    store
        .reap_into(&[repository], &mut reaped, &mut Batches::default())
        .await;

    assert_eq!(reaped.expired, 2 * expiring as u64);
}

/// A reap of many pages of live locks, none expired, lets another task of its current-thread
/// runtime run after each of its pages, though it releases nothing and so hands the sink nothing:
/// after each of the three pages of one repository, and after the one page of each of eight
/// repositories that each hold fewer than [`REAP_BATCH`] locks.
#[tokio::test]
async fn a_reap_of_many_pages_lets_another_task_run_after_each() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let one = RepositoryId::from(uuid::Uuid::new_v4());
    let pages = 3;
    lock_files_of(
        &store,
        one,
        random_context(),
        random_context(),
        pages * REAP_BATCH,
    )
    .await;
    let small: Vec<RepositoryId> = (0..8)
        .map(|_| RepositoryId::from(uuid::Uuid::new_v4()))
        .collect();
    for &repository in &small {
        lock_files_of(&store, repository, random_context(), random_context(), 2).await;
    }
    let polls = Arc::new(AtomicUsize::new(0));
    let counting = lore_base::lore_spawn!({
        let polls = polls.clone();
        async move {
            loop {
                polls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        }
    });
    for (repositories, yields) in [(vec![one], pages), (small.clone(), small.len())] {
        tokio::task::yield_now().await;
        let before = polls.load(Ordering::SeqCst);
        let mut reaped = Reaped::default();

        store
            .reap_into(&repositories, &mut reaped, &mut Batches::default())
            .await;

        let during = polls.load(Ordering::SeqCst) - before;
        assert!(
            during >= yields,
            "the other task ran {during} times over {} repositories",
            repositories.len()
        );
        assert_eq!((reaped.expired, reaped.abandoned), (0, 0));
    }
    counting.abort();
}

/// A reap records how long each confirmed lock it released was held, from the time its
/// transaction id carries until the reap, and records nothing for an abandoned reservation.
#[tokio::test]
async fn a_reap_records_how_long_each_expired_lock_was_held() {
    let start = 1_700_000_000_000;
    let clock = Clock::manual(start);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let opened_before = 5_000;
    let mut opened = [0; 16];
    opened[..6].copy_from_slice(&(start - opened_before).to_be_bytes()[2..]);
    lock(&store, repository, TransactionId::from_bytes(opened), true).await;
    lock(&store, repository, TransactionId::now(), false).await;
    clock.advance(LEASE.lock_ms + 1);

    let mut reaped = Reaped::default();
    store
        .reap_into(&[repository], &mut reaped, &mut Vec::new())
        .await;

    assert_eq!((reaped.abandoned, reaped.expired), (1, 1));
    let held = "test.lock.hold_duration";
    assert_eq!(recorder.histogram_count(held), 1);
    assert_eq!(
        recorder.histogram_sum_where(held, "ended", "expired"),
        (opened_before + LEASE.lock_ms + 1) as f64
    );
}

/// A listing of the repositories that gives up part way still reaps, in a plugin's store, the
/// repositories it listed before the failure, and the sweep then reports the listing's error.
#[tokio::test]
async fn a_sweep_whose_listing_gives_up_reaps_the_listed_repositories_and_fails() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Plugin(local.clone());
    let repositories: [RepositoryId; 2] =
        std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    let mut keys = Vec::new();
    for repository in repositories {
        keys.push(lock(&store, repository, TransactionId::now(), true).await);
    }
    clock.advance(LEASE.lock_ms + 1);
    let quiet = MockNotificationSender::new();
    let (immutable, held) = stores_holding(&repositories).await;
    let mutable: Arc<dyn MutableStore> =
        HookedStore::giving_up_listing(held, KeyType::RepositoryId);

    let swept = reap_all(&store, &stores(&immutable, &mutable, &quiet), &metrics).await;

    assert_eq!(
        swept.map_err(|status| status.code()),
        Err(tonic::Code::ResourceExhausted)
    );
    assert!(keys.iter().all(|key| !local.has_item(key)));
    assert_eq!(recorder.counter("test.lock.expired"), 2);
}

/// The in-memory store reaps the repositories its own index lists, so its sweep needs no listing
/// of the server's repositories and reaps over a mutable store that can't list them.
#[tokio::test]
async fn the_in_memory_store_is_swept_without_listing_the_repositories() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Local(local.clone());
    let repositories: [RepositoryId; 2] =
        std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    let mut keys = Vec::new();
    for repository in repositories {
        keys.push(lock(&store, repository, TransactionId::now(), true).await);
    }
    clock.advance(LEASE.lock_ms + 1);
    let quiet = MockNotificationSender::new();
    let (immutable, held) = stores_holding(&[]).await;
    let mutable: Arc<dyn MutableStore> = HookedStore::wrap(
        held,
        |call, _, _| {
            if call == StoreCall::List {
                return Err(StoreError::internal("a store that can't list"));
            }
            Ok(())
        },
        None,
    );

    let reaped = reap_all(&store, &stores(&immutable, &mutable, &quiet), &metrics)
        .await
        .unwrap();

    assert_eq!((reaped.expired, reaped.failed), (2, 0));
    assert!(keys.iter().all(|key| !local.has_item(key)));
}

#[tokio::test]
async fn a_sample_sets_the_live_entry_gauge_to_the_item_count() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    lock(&store, repository, TransactionId::now(), true).await;
    store.mark_backfill_complete(repository).await.unwrap();

    assert_eq!(sample_live_entries(&store, &metrics).await.unwrap(), 2);
    assert_eq!(recorder.gauge("test.latest.live_entries"), 2);
}

#[tokio::test(start_paused = true)]
async fn the_reaper_sweeps_at_once_and_each_interval_until_shut_down() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let quiet = MockNotificationSender::new();
    let (immutable, mutable) = stores_holding(&[repository]).await;
    let interval = Duration::from_secs(60);
    let sweep = stores(&immutable, &mutable, &quiet);
    let (shutdown, stop) = watch::channel(false);
    lock(&store, repository, TransactionId::now(), false).await;
    clock.advance(LEASE.reservation_ms + 1);

    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(recorder.counter("test.lock.abandoned"), 1);
        lock(&store, repository, TransactionId::now(), false).await;
        clock.advance(LEASE.reservation_ms + 1);
        tokio::time::sleep(interval).await;
        shutdown.send(true).unwrap();
    };
    tokio::join!(reap_every(interval, &store, &sweep, &metrics, stop), drive);

    assert_eq!(recorder.counter("test.lock.abandoned"), 2);
}

/// A plugin's store whose listing of the repositories fails is swept again an interval later.
#[tokio::test(start_paused = true)]
async fn a_sweep_whose_listing_fails_is_followed_by_one_an_interval_later() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Plugin(local.clone());
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let quiet = MockNotificationSender::new();
    let (immutable, held) = stores_holding(&[repository]).await;
    let failed = AtomicBool::new(false);
    let mutable: Arc<dyn MutableStore> = HookedStore::wrap(
        held,
        move |call, _, _| {
            if call == StoreCall::List && !failed.swap(true, Ordering::Relaxed) {
                return Err(StoreError::internal("refusing the first listing"));
            }
            Ok(())
        },
        None,
    );
    let interval = Duration::from_secs(60);
    let sweep = stores(&immutable, &mutable, &quiet);
    let (shutdown, stop) = watch::channel(false);
    let key = lock(&store, repository, TransactionId::now(), true).await;
    clock.advance(LEASE.lock_ms + 1);

    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(local.has_item(&key));
        tokio::time::sleep(interval).await;
        assert!(!local.has_item(&key));
        assert_eq!(recorder.counter("test.lock.expired"), 1);
        shutdown.send(true).unwrap();
    };
    tokio::join!(reap_every(interval, &store, &sweep, &metrics, stop), drive);
}

#[tokio::test(start_paused = true)]
async fn the_sampler_samples_at_once_and_stops_when_its_sender_is_dropped() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    store
        .mark_backfill_complete(RepositoryId::from(uuid::Uuid::new_v4()))
        .await
        .unwrap();
    let (shutdown, stop) = watch::channel(false);

    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(shutdown);
    };
    tokio::join!(
        sample_every(Duration::from_secs(60), &store, &metrics, stop),
        drive
    );

    assert_eq!(recorder.gauge("test.latest.live_entries"), 1);
}

#[tokio::test]
async fn a_sweep_reaps_every_held_repository_in_one_call_to_the_store() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repositories: [RepositoryId; 3] =
        std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    for repository in repositories {
        lock(&store, repository, TransactionId::now(), true).await;
    }
    clock.advance(LEASE.lock_ms + 1);
    let quiet = MockNotificationSender::new();
    let (immutable, mutable) = stores_holding(&repositories).await;

    let reaped = reap_all(&store, &stores(&immutable, &mutable, &quiet), &metrics)
        .await
        .unwrap();

    assert_eq!(reaped.expired, 3);
    assert_eq!(
        recorder.histogram_count_where("test.store.latency", "operation", "reap"),
        1
    );
}

/// How long [`SlowSink`] holds each hand-over: far longer than a reap of a few locks in memory takes.
const SINK_HOLD: Duration = Duration::from_millis(200);

/// A reap's one `store.latency` sample leaves out the time its sink takes: with a sink that holds
/// the hand-over of the locks it released for [`SINK_HOLD`], the `reap` sample is below it.
#[tokio::test]
async fn a_reap_s_store_latency_leaves_out_the_time_its_sink_takes() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    lock(
        &CausalStore::Local(local.clone()),
        repository,
        TransactionId::now(),
        true,
    )
    .await;
    clock.advance(LEASE.lock_ms + 1);
    let mut reaped = Reaped::default();

    local
        .reap_into(&[repository], &mut reaped, &mut SlowSink(SINK_HOLD))
        .await;

    assert_eq!(reaped.expired, 1);
    let latency = "test.store.latency";
    assert_eq!(
        recorder.histogram_count_where(latency, "operation", "reap"),
        1
    );
    let reap_ms = recorder.histogram_sum_where(latency, "operation", "reap");
    assert!(
        reap_ms < SINK_HOLD.as_secs_f64() * 1_000.0,
        "the reap recorded {reap_ms} ms"
    );
}

#[tokio::test]
async fn a_reap_that_skipped_a_repository_counts_it_and_records_an_error() {
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let reaped = Reaped {
        abandoned: 1,
        expired: 0,
        failed: 2,
        released: Vec::new(),
    };

    metrics.record_reap(Instant::now(), Duration::ZERO, &reaped);
    metrics.record_reap(Instant::now(), Duration::ZERO, &Reaped::default());
    metrics.count_reaped(&reaped);

    let latency = "test.store.latency";
    assert_eq!(recorder.counter("test.reap.failed"), 2);
    assert_eq!(
        recorder.histogram_count_where(latency, "outcome", "error"),
        1
    );
    assert_eq!(recorder.histogram_count_where(latency, "outcome", "ok"), 1);
}

/// A lock [`lock_file`] takes: `file` of `repository` for `owner` on `branch`, resolved to
/// `node_id` at `resolved`.
struct Locking<'a> {
    repository: RepositoryId,
    branch: BranchId,
    owner: &'a str,
    file: Context,
    node_id: NodeID,
    resolved: Hash,
}

/// Reserves `locking` under `transaction`, in a scope of its own, confirms it where `confirm` is
/// set, and returns its key.
async fn lock_file(
    store: &CausalStore,
    transaction: TransactionId,
    locking: Locking<'_>,
    confirm: bool,
) -> Hash {
    lock_in_scope(store, transaction, locking, random_context(), confirm).await
}

/// Reserves `locking` under `transaction` in `scope`, confirms it where `confirm` is set, and
/// returns its key.
async fn lock_in_scope(
    store: &CausalStore,
    transaction: TransactionId,
    locking: Locking<'_>,
    scope: Context,
    confirm: bool,
) -> Hash {
    let Locking {
        repository,
        branch,
        owner,
        file,
        node_id,
        resolved,
    } = locking;
    let key = entry_key(repository, scope, file);
    let reservation = Reservation {
        key,
        file,
        granted_content: None,
        node_id,
        resolved_revision: resolved,
    };
    let reserved = store
        .reserve_one(
            transaction,
            branch,
            &owner.into(),
            repository,
            scope,
            &reservation,
        )
        .await;
    assert!(reserved.is_ok());
    if confirm {
        assert_eq!(
            store.confirm(transaction, &[(key, None)]).await.unwrap(),
            []
        );
    }
    key
}

/// A revision of `repository` holding at its root each of `files`, a name and the file it holds,
/// with their node ids in order.
async fn revision_holding(
    repository: &Arc<RepositoryContext>,
    files: &[(&str, Context)],
) -> (Hash, Vec<NodeID>) {
    let state = State::new();
    let mut nodes = Vec::new();
    for (name, file) in files {
        let address = lore_revision::immutable::write(
            repository.clone(),
            *file,
            bytes::Bytes::copy_from_slice(name.as_bytes()),
            lore_storage::WriteOptions::default(),
        )
        .await
        .unwrap();
        let node = Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: name.len() as u64,
            address,
            name_hash: lore_storage::hash::hash_string(name),
            ..Default::default()
        };
        nodes.push(
            state
                .node_add(repository.clone(), ROOT_NODE, node, name)
                .await
                .unwrap(),
        );
    }
    let revision = state
        .serialize(repository.clone(), &get_write_token())
        .await
        .unwrap();
    (revision, nodes)
}

/// The notifications `sender` records, each the repository, branch, user and resources it names,
/// with the resources sorted.
type Sent = Arc<Mutex<Vec<(RepositoryId, BranchId, String, Vec<LockResource>)>>>;

fn recording(sent: &Sent) -> MockNotificationSender {
    let mut sender = MockNotificationSender::new();
    let sent = sent.clone();
    sender
        .expect_resource_unlocked()
        .returning(move |repository, branch, user, resources| {
            let mut resources = resources.to_vec();
            resources.sort_by(|left, right| left.description.cmp(&right.description));
            sent.lock()
                .unwrap()
                .push((repository, branch, user.to_string(), resources));
        });
    sender
}

/// What an announcement test sweeps: its clock, the metrics and the store the sweep reaps, and one
/// repository over stores holding it.
struct Announcing {
    clock: Clock,
    metrics: CausalLockMetrics,
    store: CausalStore,
    repository_id: RepositoryId,
    immutable: Arc<dyn ImmutableStore>,
    mutable: Arc<dyn MutableStore>,
    repository: Arc<RepositoryContext>,
}

/// A fresh [`Announcing`], its clock at a fixed time.
async fn announcing() -> Announcing {
    let clock = Clock::manual(1_700_000_000_000);
    let metrics = CausalLockMetrics::new(&Recorder::new());
    let store = store(&clock, &metrics);
    let repository_id = RepositoryId::from(uuid::Uuid::new_v4());
    let (immutable, mutable) = stores_holding(&[repository_id]).await;
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable.clone(),
        mutable.clone(),
        repository_id,
        allow_all_repositories(),
    ));
    Announcing {
        clock,
        metrics,
        store,
        repository_id,
        immutable,
        mutable,
        repository,
    }
}

/// A sweep announces the confirmed locks it reaped once per holder branch and user, each with
/// every one of its files, at the path its node has at the branch's latest revision where that
/// node still holds the file, and at the revision the lock was resolved against otherwise. The
/// abandoned reservation it reaps is announced as nothing, and so is a lock whose path neither
/// revision gives: it is left out of its branch's notification, and a branch with no other lock
/// gets none.
#[tokio::test]
async fn a_sweep_announces_the_confirmed_locks_it_reaped_once_per_branch_and_user() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let Announcing {
                clock,
                metrics,
                store,
                repository_id,
                immutable,
                mutable,
                repository,
            } = announcing().await;
            let [renamed, replaced, beyond, other] = std::array::from_fn(|_| random_context());
            let (resolved, resolved_nodes) = revision_holding(
                &repository,
                &[
                    ("old-a.bin", renamed),
                    ("old-b.bin", replaced),
                    ("c.bin", beyond),
                ],
            )
            .await;
            let (latest, latest_nodes) =
                revision_holding(&repository, &[("new-a.bin", renamed), ("other.bin", other)])
                    .await;
            assert_eq!(latest_nodes, resolved_nodes[..2]);
            let [moved_on, unpushed, abandoning, unreadable] =
                std::array::from_fn(|_| random_context());
            branch::store_latest(
                repository.clone(),
                moved_on,
                Hash::default(),
                latest,
                BranchLatestStatus::Convergent,
            )
            .await
            .unwrap();
            for (file, node) in [(renamed, 0), (replaced, 1)] {
                lock_file(
                    &store,
                    TransactionId::now(),
                    Locking {
                        repository: repository_id,
                        branch: moved_on,
                        owner: "alice",
                        file,
                        node_id: resolved_nodes[node],
                        resolved,
                    },
                    true,
                )
                .await;
            }
            lock_file(
                &store,
                TransactionId::now(),
                Locking {
                    repository: repository_id,
                    branch: moved_on,
                    owner: "bob",
                    file: beyond,
                    node_id: resolved_nodes[2],
                    resolved,
                },
                true,
            )
            .await;
            lock_file(
                &store,
                TransactionId::now(),
                Locking {
                    repository: repository_id,
                    branch: unpushed,
                    owner: "alice",
                    file: renamed,
                    node_id: resolved_nodes[0],
                    resolved,
                },
                true,
            )
            .await;
            lock_file(
                &store,
                TransactionId::now(),
                Locking {
                    repository: repository_id,
                    branch: abandoning,
                    owner: "carol",
                    file: other,
                    node_id: latest_nodes[1],
                    resolved: latest,
                },
                false,
            )
            .await;
            let unstored = Hash::from([7; 32]);
            for branch in [moved_on, unreadable] {
                lock_file(
                    &store,
                    TransactionId::now(),
                    Locking {
                        repository: repository_id,
                        branch,
                        owner: "alice",
                        file: random_context(),
                        node_id: resolved_nodes[2],
                        resolved: unstored,
                    },
                    true,
                )
                .await;
            }
            clock.advance(LEASE.lock_ms + 1);
            let sent = Sent::default();
            let sender = recording(&sent);

            let reaped = reap_all(&store, &stores(&immutable, &mutable, &sender), &metrics)
                .await
                .unwrap();

            assert_eq!((reaped.abandoned, reaped.expired), (1, 6));
            let mut sent = std::mem::take(&mut *sent.lock().unwrap());
            sent.sort_by(|left, right| (left.1, &left.2).cmp(&(right.1, &right.2)));
            let mut expected = vec![
                (
                    repository_id,
                    moved_on,
                    "alice".to_string(),
                    vec![
                        assemble_resource_for_path("new-a.bin", moved_on),
                        assemble_resource_for_path("old-b.bin", moved_on),
                    ],
                ),
                (
                    repository_id,
                    moved_on,
                    "bob".to_string(),
                    vec![assemble_resource_for_path("c.bin", moved_on)],
                ),
                (
                    repository_id,
                    unpushed,
                    "alice".to_string(),
                    vec![assemble_resource_for_path("old-a.bin", unpushed)],
                ),
            ];
            expected.sort_by(|left, right| (left.1, &left.2).cmp(&(right.1, &right.2)));
            assert_eq!(sent, expected);
        })
        .await;
}

/// A sweep that announces the locks of several branches and users, resolved against one revision
/// that none of the branches holds as its latest, reads that revision once: a second read would
/// wait at the gate.
#[tokio::test]
async fn a_sweep_reads_a_revision_the_locks_of_several_branches_resolved_against_once() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let Announcing {
                clock,
                metrics,
                store,
                repository_id,
                immutable,
                mutable,
                repository,
            } = announcing().await;
            let [first, second] = std::array::from_fn(|_| random_context());
            let (resolved, nodes) =
                revision_holding(&repository, &[("a.bin", first), ("b.bin", second)]).await;
            let holders = [
                (random_context(), "alice", first, nodes[0]),
                (random_context(), "bob", second, nodes[1]),
            ];
            for (branch, owner, file, node) in holders {
                lock_file(
                    &store,
                    TransactionId::now(),
                    Locking {
                        repository: repository_id,
                        branch,
                        owner,
                        file,
                        node_id: node,
                        resolved,
                    },
                    true,
                )
                .await;
            }
            clock.advance(LEASE.lock_ms + 1);
            let sent = Sent::default();
            let sender = recording(&sent);
            let gate = GatedGetStore::passing_first(immutable.clone(), [resolved], 1);
            let gated: Arc<dyn ImmutableStore> = gate.clone();

            let sweep_stores = stores(&gated, &mutable, &sender);
            let reaped = tokio::select! {
                reaped = reap_all(&store, &sweep_stores, &metrics) => reaped,
                () = gate.wait_for_in_flight(|held| *held > 0) => {
                    panic!("the resolved revision was read again")
                }
            };

            assert_eq!(reaped.unwrap().expired, 2);
            let mut sent = std::mem::take(&mut *sent.lock().unwrap());
            sent.sort_by(|left, right| left.2.cmp(&right.2));
            assert_eq!(
                sent.iter()
                    .map(|(_, _, user, resources)| (
                        user.as_str(),
                        resources[0].description.as_str()
                    ))
                    .collect::<Vec<_>>(),
                [("alice", "a.bin"), ("bob", "b.bin")]
            );
        })
        .await;
}
