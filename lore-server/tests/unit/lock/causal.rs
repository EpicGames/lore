// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use async_trait::async_trait;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::backfill_key;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::metrics::Operation;
use lore_revision::lock::causal::suite::Harness;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lock::causal::transaction::Reserved;
use lore_revision::lock::causal::transaction::reserve_all;
use lore_revision::lore::RepositoryId;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;

use crate::util::shared_read::Recorder;

/// A fresh store on a manual clock, with a short lease.
struct LocalHarness {
    store: Arc<LocalCausalLockStore>,
    clock: Clock,
    lease: Lease,
}

#[async_trait]
impl Harness for LocalHarness {
    fn store(&self) -> &dyn CausalLockStore {
        &*self.store
    }

    fn clock(&self) -> &Clock {
        &self.clock
    }

    fn lease(&self) -> Lease {
        self.lease
    }

    async fn has_item(&self, key: Hash) -> bool {
        self.store.has_item(&key)
    }
}

fn harness() -> LocalHarness {
    harness_recording_into(CausalLockMetrics::new(&CausalLockInstrumentProvider))
}

/// A fresh store on a manual clock, with a short lease, recording its operations in `metrics`.
fn harness_recording_into(metrics: CausalLockMetrics) -> LocalHarness {
    let clock = Clock::manual(1_700_000_000_000);
    let lease = Lease {
        reservation_ms: 30_000,
        lock_ms: 600_000,
    };
    LocalHarness {
        store: Arc::new(LocalCausalLockStore::new(lease, clock.clone(), metrics)),
        clock,
        lease,
    }
}

lore_revision::causal_lock_store_suite!(async { harness() });

/// The local count is the size of the map: rows with a latest entry, a pending mark or only a
/// lock, and backfill markers.
#[tokio::test]
async fn the_local_count_is_every_item_in_the_map() {
    let harness = harness();
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let [seeded, pending, locked] = std::array::from_fn(|_| {
        let file = Context::from(uuid::Uuid::new_v4());
        FileKey {
            key: entry_key(repository, scope, file),
            file,
        }
    });
    let latest = Latest {
        revision: Hash::from([1; 32]),
        content: Hash::from([2; 32]),
        deleted: None,
        off_protocol: None,
    };
    let branch = Context::from(uuid::Uuid::new_v4());
    store
        .set_if_absent(
            repository,
            scope,
            &[Seed {
                key: seeded.key,
                file: seeded.file,
                latest,
            }],
        )
        .await
        .unwrap();
    store
        .mark_pending(repository, scope, &[pending])
        .await
        .unwrap();
    let outcome = store.reserve_one(
        TransactionId::now(),
        branch,
        &"alice".into(),
        repository,
        &Reservation {
            key: locked.key,
            file: locked.file,
            granted_content: None,
            node_id: 1,
            resolved_revision: Hash::from([3; 32]),
        },
    );
    assert!(outcome.is_ok());
    store.mark_backfill_complete(repository).await.unwrap();
    assert_eq!(store.count().await.unwrap(), 4);

    store.release(branch, None, &[locked.key]).await.unwrap();
    assert_eq!(store.count().await.unwrap(), 3);
}

/// Each call records one `store.latency` sample by operation, failed only where the store
/// failed: a reservation of a key that names a backfill marker fails, and a conflict is an
/// answer.
#[tokio::test]
async fn the_local_store_records_each_operation_with_its_outcome() {
    let recorder = Recorder::new();
    let harness = harness_recording_into(CausalLockMetrics::new(&recorder));
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let file = Context::from(uuid::Uuid::new_v4());
    let key = entry_key(repository, scope, file);
    let reservation = |key| Reservation {
        key,
        file,
        granted_content: None,
        node_id: 1,
        resolved_revision: Hash::from([3; 32]),
    };
    let reserve = async |key| {
        store.reserve_one(
            TransactionId::now(),
            Context::from(uuid::Uuid::new_v4()),
            &"alice".into(),
            repository,
            &reservation(key),
        )
    };
    store.mark_backfill_complete(repository).await.unwrap();
    assert!(reserve(key).await.is_ok());
    assert!(matches!(
        reserve(key).await,
        Err(ReservationFailure::Conflict(_))
    ));
    assert!(matches!(
        reserve(backfill_key(repository)).await,
        Err(ReservationFailure::Store(_))
    ));
    store.reap(&[repository]);

    let latency = "test.store.latency";
    let by_operation = |operation| recorder.histogram_count_where(latency, "operation", operation);
    assert_eq!(by_operation("mark_backfill_complete"), 1);
    assert_eq!(by_operation("reserve"), 3);
    assert_eq!(by_operation("reap"), 1);
    assert_eq!(
        recorder.histogram_count_where(latency, "outcome", "error"),
        1
    );
    assert_eq!(recorder.histogram_count_where(latency, "outcome", "ok"), 4);
}

fn reservation_of(key: Hash) -> Reservation {
    Reservation {
        key,
        file: Context::from(uuid::Uuid::new_v4()),
        granted_content: None,
        node_id: 1,
        resolved_revision: Hash::from([3; 32]),
    }
}

/// A key whose reservation the store fails keeps the failure as its outcome, and the transaction
/// reserves the keys after it without holding the failed one: a key that names a backfill marker
/// fails in the local store.
#[tokio::test]
async fn reserve_all_keeps_a_failed_key_as_its_outcome_and_reserves_the_rest() {
    let harness = harness();
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let [first, last] =
        std::array::from_fn(|_| entry_key(repository, scope, Context::from(uuid::Uuid::new_v4())));
    store.mark_backfill_complete(repository).await.unwrap();

    let reserved = reserve_all(
        &CausalStore::Local(Arc::clone(&harness.store)),
        TransactionId::now(),
        Context::from(uuid::Uuid::new_v4()),
        &"alice".into(),
        repository,
        &[
            reservation_of(first),
            reservation_of(backfill_key(repository)),
            reservation_of(last),
        ],
        lore_base::retry::retry(1, 1, 1),
    )
    .await
    .unwrap();

    let Reserved::Settled { outcomes, held } = reserved else {
        panic!("the transaction settles: {reserved:?}");
    };
    assert!(matches!(
        &outcomes[..],
        [Ok(_), Err(ReservationFailure::Store(_)), Ok(_)]
    ));
    assert_eq!(held, [first, last]);
}

/// A store behind the trait reserves every key through `reserve_all` and cancels them, through
/// the server's store as through the in-memory one.
#[tokio::test]
async fn reserve_all_reserves_and_cancels_through_a_plugin_store() {
    let harness = harness();
    let store = CausalStore::Plugin(harness.store.clone());
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let keys: [Hash; 2] =
        std::array::from_fn(|_| entry_key(repository, scope, Context::from(uuid::Uuid::new_v4())));
    let transaction = TransactionId::now();

    let reserved = reserve_all(
        &store,
        transaction,
        Context::from(uuid::Uuid::new_v4()),
        &"alice".into(),
        repository,
        &keys.map(reservation_of),
        lore_base::retry::retry(1, 1, 1),
    )
    .await
    .unwrap();

    let Reserved::Settled { held, .. } = reserved else {
        panic!("the transaction settles: {reserved:?}");
    };
    assert_eq!(held, keys);
    let holders = store.holders(&keys).await.unwrap();
    assert!(
        holders
            .iter()
            .all(|lock| matches!(lock, Some(lock) if lock.transaction == transaction))
    );
    store.cancel(transaction, &held).await.unwrap();
    assert!(
        store
            .holders(&keys)
            .await
            .unwrap()
            .iter()
            .all(Option::is_none)
    );
}

/// A transaction that holds no key when it yields, or when it gives up, makes no cancel call.
#[tokio::test]
async fn reserve_all_cancels_nothing_while_it_holds_nothing() {
    let recorder = Recorder::new();
    let harness = harness_recording_into(CausalLockMetrics::new(&recorder));
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let key = entry_key(
        repository,
        Context::from(uuid::Uuid::new_v4()),
        Context::from(uuid::Uuid::new_v4()),
    );
    let older = TransactionId::now();
    let newer = TransactionId::now();
    let outcome = store.reserve_one(
        older,
        Context::from(uuid::Uuid::new_v4()),
        &"bob".into(),
        repository,
        &reservation_of(key),
    );
    assert!(outcome.is_ok());

    let reserved = reserve_all(
        &CausalStore::Local(Arc::clone(&harness.store)),
        newer,
        Context::from(uuid::Uuid::new_v4()),
        &"alice".into(),
        repository,
        &[reservation_of(key)],
        lore_base::retry::retry(1, 1, 1),
    )
    .await
    .unwrap();

    assert!(matches!(reserved, Reserved::GaveUp), "{reserved:?}");
    assert_eq!(
        recorder.histogram_count_where("test.store.latency", "operation", "cancel"),
        0
    );
}

/// A timed operation that fails records one sample with the outcome `error`.
#[tokio::test]
async fn a_timed_operation_that_fails_records_an_error() {
    let recorder = Recorder::new();
    let metrics = CausalLockMetrics::new(&recorder);

    let result = metrics
        .timed(Operation::Confirm, async {
            Err::<(), _>(LockError::internal("refused"))
        })
        .await;

    assert!(result.is_err());
    let latency = "test.store.latency";
    assert_eq!(
        recorder.histogram_count_where(latency, "outcome", "error"),
        1
    );
    assert_eq!(
        recorder.histogram_count_where(latency, "operation", "confirm"),
        1
    );
}
