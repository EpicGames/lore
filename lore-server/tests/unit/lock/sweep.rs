// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lore::RepositoryId;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;
use lore_server::lock::sweep::reap_all;
use lore_server::lock::sweep::reap_every;
use lore_server::lock::sweep::sample_every;
use lore_server::lock::sweep::sample_live_entries;
use lore_storage::MutableStore;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use tokio::sync::watch;

use crate::util::shared_read::Recorder;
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

fn random_context() -> Context {
    Context::from(uuid::Uuid::new_v4())
}

fn reservation(key: Hash) -> Reservation {
    Reservation {
        key,
        file: random_context(),
        granted_content: None,
        node_id: 1,
        resolved_revision: Hash::from([3; 32]),
    }
}

/// Reserves a fresh key of `repository`, confirms it where `confirm` is set, and returns it.
async fn lock(store: &CausalStore, repository: RepositoryId, confirm: bool) -> Hash {
    let transaction = TransactionId::now();
    let scope = random_context();
    let key = entry_key(repository, scope, random_context());
    let outcome = store
        .reserve_one(
            transaction,
            random_context(),
            &"alice".into(),
            repository,
            scope,
            &reservation(key),
        )
        .await;
    assert!(outcome.is_ok());
    if confirm {
        assert_eq!(
            store.confirm(transaction, &[(key, None)]).await.unwrap(),
            []
        );
    }
    key
}

#[tokio::test]
async fn a_reap_of_every_held_repository_counts_abandoned_and_expired_locks() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let [first, second, empty] = std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    lock(&store, first, false).await;
    lock(&store, first, true).await;
    lock(&store, second, true).await;
    clock.advance(LEASE.lock_ms + 1);
    let (immutable, mutable) = stores_holding(&[first, second, empty]).await;

    let reaped = reap_all(&store, &immutable, &mutable, &metrics)
        .await
        .unwrap();

    assert_eq!((reaped.abandoned, reaped.expired, reaped.failed), (1, 2, 0));
    assert_eq!(
        reaped.released.len(),
        3,
        "the sweep reports each released lock"
    );
    assert_eq!(recorder.counter("test.lock.abandoned"), 1);
    assert_eq!(recorder.counter("test.lock.expired"), 2);
}

/// A listing of the repositories that gives up part way still reaps the repositories it listed
/// before the failure, and the sweep then reports the listing's error.
#[tokio::test]
async fn a_sweep_whose_listing_gives_up_reaps_the_listed_repositories_and_fails() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Local(Arc::clone(&local));
    let repositories: [RepositoryId; 2] =
        std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::new_v4()));
    let mut keys = Vec::new();
    for repository in repositories {
        keys.push(lock(&store, repository, true).await);
    }
    clock.advance(LEASE.lock_ms + 1);
    let (immutable, held) = stores_holding(&repositories).await;
    let mutable: Arc<dyn MutableStore> =
        HookedStore::giving_up_listing(held, KeyType::RepositoryId);

    let swept = reap_all(&store, &immutable, &mutable, &metrics).await;

    assert_eq!(
        swept.map_err(|status| status.code()),
        Err(tonic::Code::ResourceExhausted)
    );
    assert!(keys.iter().all(|key| !local.has_item(key)));
    assert_eq!(recorder.counter("test.lock.expired"), 2);
}

#[tokio::test]
async fn a_sample_sets_the_live_entry_gauge_to_the_item_count() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let store = store(&clock, &metrics);
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    lock(&store, repository, true).await;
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
    let (immutable, mutable) = stores_holding(&[repository]).await;
    let interval = Duration::from_secs(60);
    let (shutdown, stop) = watch::channel(false);
    lock(&store, repository, false).await;
    clock.advance(LEASE.reservation_ms + 1);

    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(recorder.counter("test.lock.abandoned"), 1);
        lock(&store, repository, false).await;
        clock.advance(LEASE.reservation_ms + 1);
        tokio::time::sleep(interval).await;
        shutdown.send(true).unwrap();
    };
    tokio::join!(
        reap_every(interval, &store, &immutable, &mutable, &metrics, stop),
        drive
    );

    assert_eq!(recorder.counter("test.lock.abandoned"), 2);
}

#[tokio::test(start_paused = true)]
async fn a_sweep_whose_listing_fails_is_followed_by_one_an_interval_later() {
    let clock = Clock::manual(1_700_000_000_000);
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);
    let local = local_store(&clock, &metrics);
    let store = CausalStore::Local(Arc::clone(&local));
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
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
    let (shutdown, stop) = watch::channel(false);
    let key = lock(&store, repository, true).await;
    clock.advance(LEASE.lock_ms + 1);

    let drive = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(local.has_item(&key));
        tokio::time::sleep(interval).await;
        assert!(!local.has_item(&key));
        assert_eq!(recorder.counter("test.lock.expired"), 1);
        shutdown.send(true).unwrap();
    };
    tokio::join!(
        reap_every(interval, &store, &immutable, &mutable, &metrics, stop),
        drive
    );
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
        lock(&store, repository, true).await;
    }
    clock.advance(LEASE.lock_ms + 1);
    let (immutable, mutable) = stores_holding(&repositories).await;

    let reaped = reap_all(&store, &immutable, &mutable, &metrics)
        .await
        .unwrap();

    assert_eq!(reaped.expired, 3);
    assert_eq!(
        recorder.histogram_count_where("test.store.latency", "operation", "reap"),
        1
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

    metrics.record_reap(Instant::now(), &reaped);
    metrics.record_reap(Instant::now(), &Reaped::default());
    metrics.count_reaped(&reaped);

    let latency = "test.store.latency";
    assert_eq!(recorder.counter("test.reap.failed"), 2);
    assert_eq!(
        recorder.histogram_count_where(latency, "outcome", "error"),
        1
    );
    assert_eq!(recorder.histogram_count_where(latency, "outcome", "ok"), 1);
}
