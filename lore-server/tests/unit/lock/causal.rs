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
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Released;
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
use lore_revision::lock::causal::transaction::Bounds;
use lore_revision::lock::causal::transaction::GaveUp;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lock::causal::transaction::Reserved;
use lore_revision::lock::causal::transaction::Transaction;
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
        kept: Kept::No,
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
        scope,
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

    store
        .release(None, &[(branch, locked)], &mut Released::default())
        .await
        .unwrap();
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
            scope,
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
    store
        .reap_into(&[repository], &mut Reaped::default(), &mut Vec::new())
        .await;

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

/// A transaction `id` of a fresh branch for alice in `scope` of `repository`, with one backoff.
fn transaction_in(repository: RepositoryId, scope: Context, id: TransactionId) -> Transaction {
    Transaction::new(
        id,
        Context::from(uuid::Uuid::new_v4()),
        "alice".into(),
        repository,
        scope,
        Bounds {
            backoff: lore_base::retry::retry(1, 1, 1),
            ..Bounds::default()
        },
    )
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

    let entries = [
        reservation_of(first),
        reservation_of(backfill_key(repository)),
        reservation_of(last),
    ];
    let mut transaction = transaction_in(repository, scope, TransactionId::now());
    let mut failed = [None; 3];

    let reserved = reserve_all(
        &CausalStore::Local(Arc::clone(&harness.store)),
        &mut transaction,
        &entries,
        |index, outcome| {
            failed[index] = Some(matches!(outcome, Err(ReservationFailure::Store(_))));
            std::future::ready(())
        },
    )
    .await
    .unwrap();

    assert_eq!(reserved, Reserved::Settled);
    assert_eq!(failed, [Some(false), Some(true), Some(false)]);
    assert_eq!(
        transaction
            .held(&entries)
            .map(|(_, held)| held)
            .collect::<Vec<_>>(),
        [(first, false), (last, false)]
    );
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
    let id = TransactionId::now();
    let entries = keys.map(reservation_of);
    let mut transaction = transaction_in(repository, scope, id);

    let reserved = reserve_all(&store, &mut transaction, &entries, |_, _| {
        std::future::ready(())
    })
    .await
    .unwrap();

    assert_eq!(reserved, Reserved::Settled);
    let held: Vec<(Hash, bool)> = transaction.held(&entries).map(|(_, held)| held).collect();
    assert_eq!(held, keys.map(|key| (key, false)));
    let holders = store.holders(&keys).await.unwrap();
    assert!(
        holders
            .iter()
            .all(|lock| matches!(lock, Some(lock) if lock.transaction == id))
    );
    store.cancel(id, &held).await.unwrap();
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
    let scope = Context::from(uuid::Uuid::new_v4());
    let key = entry_key(repository, scope, Context::from(uuid::Uuid::new_v4()));
    let older = TransactionId::now();
    let newer = TransactionId::now();
    let outcome = store.reserve_one(
        older,
        Context::from(uuid::Uuid::new_v4()),
        &"bob".into(),
        repository,
        scope,
        &reservation_of(key),
    );
    assert!(outcome.is_ok());

    let mut transaction = transaction_in(repository, scope, newer);

    let reserved = reserve_all(
        &CausalStore::Local(Arc::clone(&harness.store)),
        &mut transaction,
        &[reservation_of(key)],
        |_, _| std::future::ready(()),
    )
    .await
    .unwrap();

    assert_eq!(reserved, Reserved::GaveUp(GaveUp::Backoff));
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

/// Reserves a lock on a fresh file of `scope` in `repository` for `branch`, and returns its key.
fn lock_one(
    store: &LocalCausalLockStore,
    repository: RepositoryId,
    scope: Context,
    branch: Context,
) -> Hash {
    let file = Context::from(uuid::Uuid::new_v4());
    let key = entry_key(repository, scope, file);
    let outcome = store.reserve_one(
        TransactionId::now(),
        branch,
        &"alice".into(),
        repository,
        scope,
        &Reservation {
            file,
            ..reservation_of(key)
        },
    );
    assert!(outcome.is_ok());
    key
}

/// A lock that moves to another branch after a branch listing has copied its key out of the index
/// is left out of that listing, which judges each key by the holder branch its item carries.
#[tokio::test]
async fn a_branch_listing_leaves_out_a_lock_moved_after_it_copied_its_keys() {
    use futures::TryStreamExt;
    use lore_revision::lock::causal::HeldFilter;
    use lore_revision::lock::causal::HeldRange;
    use lore_revision::lock::causal::Move;

    let harness = harness();
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let [a, b] = std::array::from_fn(|_| Context::from(uuid::Uuid::new_v4()));
    let file = Context::from(uuid::Uuid::new_v4());
    let key = entry_key(repository, scope, file);
    let session = TransactionId::now();
    let reserved = store.reserve_one(
        session,
        a,
        &"alice".into(),
        repository,
        scope,
        &Reservation {
            file,
            ..reservation_of(key)
        },
    );
    assert!(reserved.is_ok());
    assert_eq!(store.confirm(session, &[(key, None)]).await.unwrap(), []);
    store.after_held_keys(move |store| {
        let moved = futures::executor::block_on(store.confirm_moves(
            TransactionId::now(),
            b,
            "alice",
            scope,
            &[Move {
                key,
                file,
                from: a,
                from_transaction: session,
                granted_content: None,
                node_id: 1,
                resolved_revision: Hash::from([3; 32]),
            }],
        ));
        assert_eq!(moved.unwrap(), [], "the lock moves");
    });

    let listed: Vec<_> = store
        .held(
            repository,
            HeldFilter::of(HeldRange::Branch { scope, branch: a }),
        )
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();

    assert!(listed.is_empty(), "listed {listed:?}");
}

/// Seeds a latest entry on `count` fresh files of `scope` in `repository`.
async fn seed_chains(
    store: &LocalCausalLockStore,
    repository: RepositoryId,
    scope: Context,
    count: usize,
) {
    let seeds: Vec<Seed> = (0..count)
        .map(|_| {
            let file = Context::from(uuid::Uuid::new_v4());
            Seed {
                key: entry_key(repository, scope, file),
                file,
                latest: Latest {
                    revision: Hash::from([1; 32]),
                    content: Hash::from([2; 32]),
                    deleted: None,
                    off_protocol: None,
                    kept: Kept::No,
                },
            }
        })
        .collect();
    store
        .set_if_absent(repository, scope, &seeds)
        .await
        .unwrap();
}

/// The held listings, a scope's entries and a reap read only the keys they list, however many
/// other items the store holds: chains of the same scope and of other scopes, and the locks of
/// other branches, scopes and repositories.
#[tokio::test]
async fn listings_and_reaps_read_only_the_keys_they_list() {
    use futures::TryStreamExt;
    use lore_revision::lock::causal::HeldFilter;
    use lore_revision::lock::causal::HeldRange;

    let harness = harness();
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let elsewhere = RepositoryId::from(uuid::Uuid::new_v4());
    let [scope, other_scope] = std::array::from_fn(|_| Context::from(uuid::Uuid::new_v4()));
    let [a, b] = std::array::from_fn(|_| Context::from(uuid::Uuid::new_v4()));
    seed_chains(store, repository, scope, 4).await;
    seed_chains(store, repository, other_scope, 1_000).await;
    seed_chains(store, elsewhere, scope, 1_000).await;
    for _ in 0..1_000 {
        lock_one(store, elsewhere, scope, a);
    }
    for _ in 0..3 {
        lock_one(store, repository, scope, a);
    }
    for _ in 0..2 {
        lock_one(store, repository, scope, b);
        lock_one(store, repository, other_scope, a);
    }
    let held = async |range: HeldRange| {
        let before = store.visits();
        let listed: Vec<_> = store
            .held(repository, HeldFilter::of(range))
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        (listed.len(), store.visits() - before)
    };

    assert_eq!(held(HeldRange::Branch { scope, branch: a }).await, (3, 3));
    assert_eq!(held(HeldRange::Scope(scope)).await, (5, 5));
    assert_eq!(held(HeldRange::Repository).await, (7, 7));

    let before = store.visits();
    let entries: Vec<Hash> = store
        .scope_entries(repository, scope)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!((entries.len() as u64, store.visits() - before), (4, 4));

    harness.clock.advance(harness.lease.reservation_ms + 1);
    let before = store.visits();
    let mut released = Vec::new();
    store
        .reap_into(&[repository], &mut Reaped::default(), &mut released)
        .await;
    assert_eq!((released.len() as u64, store.visits() - before), (7, 7));
}

/// A write that creates an item lists it in the index under the item's lock, so a clear racing
/// the seed that creates the item never leaves the index listing a key whose item is gone.
#[test]
fn a_clear_racing_the_seed_that_creates_an_item_leaves_no_key_listed() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use futures::TryStreamExt;
    use futures::executor::block_on;

    const ROUNDS: usize = 20_000;
    let harness = harness();
    let store = &harness.store;
    let repository = RepositoryId::from(uuid::Uuid::new_v4());
    let scope = Context::from(uuid::Uuid::new_v4());
    let seeds: Vec<Seed> = (0..ROUNDS)
        .map(|_| {
            let file = Context::from(uuid::Uuid::new_v4());
            Seed {
                key: entry_key(repository, scope, file),
                file,
                latest: Latest {
                    revision: Hash::from([1; 32]),
                    content: Hash::from([2; 32]),
                    deleted: None,
                    off_protocol: None,
                    kept: Kept::No,
                },
            }
        })
        .collect();
    let seeded = AtomicUsize::new(0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let before_deadline = |waiting_for: &str, round: usize| {
        assert!(
            std::time::Instant::now() < deadline,
            "round {round} still waits for {waiting_for} at the deadline"
        );
    };

    std::thread::scope(|threads| {
        threads.spawn(|| {
            for (round, seed) in seeds.iter().enumerate() {
                while seeded.load(Ordering::Acquire) < round {
                    before_deadline("the previous seed", round);
                    std::hint::spin_loop();
                }
                block_on(store.set_if_absent(repository, scope, std::slice::from_ref(seed)))
                    .unwrap();
                seeded.store(round + 1, Ordering::Release);
            }
        });
        threads.spawn(|| {
            for (round, seed) in seeds.iter().enumerate() {
                while seeded.load(Ordering::Acquire) <= round {
                    before_deadline("its seed", round);
                    block_on(store.clear_latest(repository, scope, &[seed.key])).unwrap();
                }
            }
        });
    });
    let keys: Vec<Hash> = seeds.iter().map(|seed| seed.key).collect();
    block_on(store.clear_latest(repository, scope, &keys)).unwrap();

    let listed: Vec<Hash> = block_on(async {
        store
            .scope_entries(repository, scope)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap()
    });
    assert_eq!(listed, []);
}
