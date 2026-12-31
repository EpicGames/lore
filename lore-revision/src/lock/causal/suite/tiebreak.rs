// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The oldest-wins tiebreak of [`reserve_all`] against a store under test.

use std::sync::Arc;
use std::time::Duration;

use lore_base::retry::Retry;
use lore_base::types::Context;
use rand::SeedableRng;
use rand::seq::SliceRandom;
use tokio::sync::watch;

use super::ALICE;
use super::Harness;
use super::Scene;
use super::holder;
use super::random_context;
use super::release;
use super::reservation;
use super::reserve;
use crate::lock::LockError;
use crate::lock::causal::CausalLockStore;
use crate::lock::causal::Chain;
use crate::lock::causal::FileKey;
use crate::lock::causal::Reservation;
use crate::lock::causal::ReservationFailure;
use crate::lock::causal::TransactionId;
use crate::lock::causal::transaction::Bounds;
use crate::lock::causal::transaction::GaveUp;
use crate::lock::causal::transaction::Reserve;
use crate::lock::causal::transaction::Reserved;
use crate::lock::causal::transaction::Transaction;
use crate::lock::causal::transaction::cancel;
use crate::lock::causal::transaction::reserve_all;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;

/// How many keys the transactions of a race contend for.
const KEYS: usize = 40;

/// The most acquisitions one transaction of a race makes before the test fails.
const ACQUISITION_LIMIT: usize = 1_000;

/// How long [`FirstTo`] delays a reservation before failing the test: two of the 60 s budgets
/// the `DynamoDB` Local harness gives each client call, and less than the [`bounds`] deadline.
const FIRST_TO_LIMIT: Duration = Duration::from_secs(120);

/// A backoff of one to four milliseconds, spread across all of itself, for up to 2,000 waits.
fn backoff() -> Retry {
    lore_base::retry::retry_with_jitter(1, 4, 2_000, 1.0)
}

/// [`backoff`], and a deadline past the length of any test.
fn bounds() -> Bounds {
    bounds_with(backoff())
}

/// `backoff`, and a deadline past the length of any test.
fn bounds_with(backoff: Retry) -> Bounds {
    Bounds {
        backoff,
        deadline: Duration::from_secs(600),
    }
}

/// What a test keeps of an outcome [`reserve_all`] delivers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivered {
    /// The key was reserved, finding this chain.
    Reserved(Chain),
    /// The lock that holds the key: its transaction and branch, and whether it is confirmed.
    Held {
        transaction: TransactionId,
        branch: BranchId,
        confirmed: bool,
    },
    /// The store failed.
    Failed,
}

impl Delivered {
    fn of(outcome: &Result<Chain, ReservationFailure>) -> Self {
        match outcome {
            Ok(chain) => Self::Reserved(*chain),
            Err(ReservationFailure::Conflict(conflict)) => Self::Held {
                transaction: conflict.holder.transaction,
                branch: conflict.holder.branch,
                confirmed: conflict.holder.confirmed,
            },
            Err(ReservationFailure::Store(_)) => Self::Failed,
        }
    }
}

/// Runs [`reserve_all`] over `entries`, and returns how it ended with each delivery in order.
pub async fn reserve_and_record<S: Reserve + ?Sized>(
    store: &S,
    transaction: &mut Transaction,
    entries: &[Reservation],
) -> (Result<Reserved, LockError>, Vec<(usize, Delivered)>) {
    let mut delivered = Vec::new();
    let reserved = reserve_all(store, transaction, entries, |index, outcome| {
        delivered.push((index, Delivered::of(&outcome)));
        std::future::ready(())
    })
    .await;
    (reserved, delivered)
}

/// A transaction of `holder` for [`ALICE`] in the scene's scope, under [`bounds`].
fn transaction(scene: &Scene, id: TransactionId, holder: BranchId) -> Transaction {
    Transaction::new(
        id,
        holder,
        ALICE.into(),
        scene.repository,
        scene.scope,
        bounds(),
    )
}

/// Runs [`reserve_all`] over `entries`, and returns how it ended with the last outcome delivered
/// for each entry.
async fn reserve_entries<S: Reserve + ?Sized>(
    store: &S,
    transaction: &mut Transaction,
    entries: &[Reservation],
) -> (Reserved, Vec<Option<Delivered>>) {
    let (reserved, deliveries) = reserve_and_record(store, transaction, entries).await;
    let mut delivered = vec![None; entries.len()];
    for (index, outcome) in deliveries {
        delivered[index] = Some(outcome);
    }
    (reserved.expect("reserving succeeds"), delivered)
}

/// A store that hands the runtime back before each reservation, so that transactions run
/// together on one thread take their keys in turn, and counts the reservations it starts.
struct Interleaved<'a>(&'a dyn CausalLockStore, watch::Sender<usize>);

impl<'a> Interleaved<'a> {
    fn new(store: &'a dyn CausalLockStore) -> Self {
        Self(store, watch::Sender::new(0))
    }

    /// Waits until the store has started `count` reservations.
    async fn started(&self, count: usize) {
        let mut started = self.1.subscribe();
        started
            .wait_for(|started| *started >= count)
            .await
            .expect("the store outlives its waiters");
    }
}

impl Reserve for Interleaved<'_> {
    async fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &'a Reservation,
    ) -> Result<Chain, ReservationFailure> {
        self.1.send_modify(|started| *started += 1);
        tokio::task::yield_now().await;
        self.0
            .reserve_one(transaction, holder, owner, repository, scope, entry)
            .await
    }

    async fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> Result<(), LockError> {
        self.0.cancel(transaction, entries).await
    }
}

/// A store behind the trait, whose every call is a boxed future.
impl Reserve for dyn CausalLockStore + '_ {
    fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &'a Reservation,
    ) -> impl Future<Output = Result<Chain, ReservationFailure>> + Send + 'a {
        CausalLockStore::reserve_one(self, transaction, holder, owner, repository, scope, entry)
    }

    fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        CausalLockStore::cancel(self, transaction, entries)
    }
}

/// A store that delays every other transaction's reservation of `key` until `first`'s
/// reservation of `key` returns, so those reservations reach the store after `first`'s. A
/// reservation it delays for [`FIRST_TO_LIMIT`] fails the test.
struct FirstTo<'a> {
    store: &'a Interleaved<'a>,
    first: TransactionId,
    key: Hash,
    returned: watch::Sender<bool>,
}

impl<'a> FirstTo<'a> {
    fn new(store: &'a Interleaved<'a>, first: TransactionId, key: Hash) -> Self {
        Self {
            store,
            first,
            key,
            returned: watch::Sender::new(false),
        }
    }
}

impl Reserve for FirstTo<'_> {
    async fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &'a Reservation,
    ) -> Result<Chain, ReservationFailure> {
        if entry.key == self.key && transaction != self.first {
            let mut returned = self.returned.subscribe();
            tokio::time::timeout(FIRST_TO_LIMIT, returned.wait_for(|returned| *returned))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "the older transaction's reservation of its first key did not return \
                         within {FIRST_TO_LIMIT:?}"
                    )
                })
                .expect("the store outlives its waiters");
        }
        let outcome = self
            .store
            .reserve_one(transaction, holder, owner, repository, scope, entry)
            .await;
        if entry.key == self.key && transaction == self.first {
            self.returned.send_replace(true);
        }
        outcome
    }

    async fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> Result<(), LockError> {
        self.store.cancel(transaction, entries).await
    }
}

/// [`KEYS`] reservations of the scene's scope, in ascending key order.
fn ascending(scene: &Scene) -> Vec<Reservation> {
    let mut entries: Vec<Reservation> = scene.files(KEYS).iter().map(reservation).collect();
    entries.sort_by_key(|entry| entry.key);
    entries
}

/// Fails the test unless every entry has an outcome that is a grant or a confirmed lock: an
/// unconfirmed reservation is for the tiebreak to settle.
fn assert_settled_by_tiebreak(delivered: &[Option<Delivered>]) {
    for outcome in delivered {
        match outcome {
            Some(Delivered::Reserved(_)) => {}
            Some(Delivered::Held { confirmed, .. }) => assert!(
                *confirmed,
                "a conflict with an unconfirmed reservation was left to the caller"
            ),
            Some(Delivered::Failed) => panic!("the store failed"),
            None => panic!("an entry has no outcome"),
        }
    }
}

/// Runs `transaction` over `entries` until it holds them all, then confirms and releases them.
/// Between attempts it cancels what it holds, keeping its id.
async fn complete(
    store: &Interleaved<'_>,
    scene: &Scene,
    id: TransactionId,
    holder: BranchId,
    entries: &[Reservation],
) {
    for _ in 0..ACQUISITION_LIMIT {
        let mut transaction = transaction(scene, id, holder);
        let (reserved, delivered) = reserve_entries(store, &mut transaction, entries).await;
        assert_eq!(reserved, Reserved::Settled, "a transaction gave up");
        assert_settled_by_tiebreak(&delivered);
        let held: Vec<(Hash, bool)> = transaction.held(entries).map(|(_, held)| held).collect();
        if held.len() == entries.len() {
            let files: Vec<FileKey> = entries
                .iter()
                .map(|entry| FileKey {
                    key: entry.key,
                    file: entry.file,
                })
                .collect();
            let entries: Vec<(Hash, Option<Hash>)> =
                held.iter().map(|(key, _)| (*key, None)).collect();
            store.0.confirm(id, &entries).await.unwrap();
            release(store.0, holder, Some(ALICE), &files).await;
            return;
        }
        cancel(store, &mut transaction, entries).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("a transaction never held every key");
}

/// Two transactions over the same keys in opposite orders, round after round with either one
/// first, meet on each other's reservations; the older takes every key each round and the newer
/// ends with the older's confirmed locks. The newer's reservation of the older's first key waits
/// until the older's reservation of that key has returned, so the two meet whichever starts first.
pub async fn tiebreak_two_overlapping_transactions_converge_oldest_winning(harness: &dyn Harness) {
    let interleaved = Interleaved::new(harness.store());
    for round in 0..8 {
        let scene = Scene::new();
        let older_entries = ascending(&scene);
        let mut newer_entries = older_entries.clone();
        newer_entries.reverse();
        let older = TransactionId::now();
        let newer = TransactionId::now();
        let mut older_transaction = transaction(&scene, older, scene.a);
        let mut newer_transaction = transaction(&scene, newer, scene.b);
        let store = FirstTo::new(&interleaved, older, older_entries[0].key);

        let run_older = async {
            let reserved = reserve_entries(&store, &mut older_transaction, &older_entries).await;
            if reserved.0 == Reserved::Settled {
                let entries: Vec<(Hash, Option<Hash>)> = older_transaction
                    .held(&older_entries)
                    .map(|(_, (key, _))| (key, None))
                    .collect();
                interleaved.0.confirm(older, &entries).await.unwrap();
            }
            reserved
        };
        let run_newer = reserve_entries(&store, &mut newer_transaction, &newer_entries);
        let (older_reserved, newer_reserved) = if round % 2 == 0 {
            futures::join!(run_older, run_newer)
        } else {
            let (newer_reserved, older_reserved) = futures::join!(run_newer, run_older);
            (older_reserved, newer_reserved)
        };

        let (reserved, delivered) = older_reserved;
        assert_eq!(reserved, Reserved::Settled, "round {round}");
        assert!(
            delivered
                .iter()
                .all(|outcome| matches!(outcome, Some(Delivered::Reserved(_)))),
            "round {round}"
        );
        assert_eq!(older_transaction.held(&older_entries).count(), KEYS);
        let (reserved, delivered) = newer_reserved;
        assert_eq!(reserved, Reserved::Settled, "round {round}");
        assert_eq!(
            newer_transaction.held(&newer_entries).count(),
            0,
            "round {round}"
        );
        assert!(delivered.iter().all(|outcome| matches!(
            outcome,
            Some(Delivered::Held { transaction, confirmed: true, .. }) if *transaction == older
        )));
    }
}

/// Transactions keep arriving over the same keys while earlier ones still run, each newer than
/// every one before it, and arriving once the store has started a quarter of [`KEYS`] reservations
/// for each arrival before it, so every transaction overlaps others for most of its run; each still
/// holds every key in time.
pub async fn tiebreak_sustained_overlap_starves_no_transaction(harness: &dyn Harness) {
    let store = Interleaved::new(harness.store());
    let scene = Scene::new();
    let entries = ascending(&scene);
    let arrivals = (0..16).map(|arrival| {
        let (store, scene, entries) = (&store, &scene, &entries);
        async move {
            store.started(arrival * KEYS / 4).await;
            complete(
                store,
                scene,
                TransactionId::now(),
                random_context(),
                entries,
            )
            .await;
        }
    });
    futures::future::join_all(arrivals).await;

    let held = store
        .0
        .holders(&entries.iter().map(|entry| entry.key).collect::<Vec<_>>())
        .await;
    assert!(held.unwrap().iter().all(Option::is_none));
}

/// The store answers the id of a transaction that brought a held lock as it was given: its time is
/// when the lock was taken, and it is told from an acquisition's, reserved and confirmed.
pub async fn the_id_of_a_held_lock_s_transaction_is_kept_with_its_time_and_kind(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let file = scene.file();
    let taken_at = 1_600_000_000_123;
    let id = TransactionId::for_held_lock(taken_at);
    assert_ne!(id, TransactionId::for_held_lock(taken_at));

    reserve(harness, &scene, id, scene.a, ALICE, &[file]).await;
    let reserved = holder(harness, &file).await.expect("the file is reserved");
    let not_confirmed = harness.store().confirm(id, &[(file.key, None)]).await;
    assert_eq!(not_confirmed.unwrap(), []);
    let held = holder(harness, &file).await.expect("the file is locked");

    for lock in [&reserved, &held] {
        assert_eq!(lock.transaction, id);
        assert_eq!(lock.transaction.millis(), taken_at);
        assert!(lock.transaction.is_for_held_lock());
    }
    assert!(held.confirmed);
    assert!(!TransactionId::now().is_for_held_lock());
}

/// A reservation that ran out is read as gone, and another transaction then reserves its file: the
/// first can neither confirm it nor cancel the second's.
pub async fn a_reservation_that_ran_out_reads_as_gone_and_goes_to_another_transaction(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let [lost, kept] = [scene.file(), scene.file()];
    let store = harness.store();
    let first = TransactionId::now();
    reserve(harness, &scene, first, scene.a, ALICE, &[lost]).await;
    harness.clock().advance(harness.lease().reservation_ms + 1);
    reserve(harness, &scene, first, scene.a, ALICE, &[kept]).await;
    let holders = store.holders(&[lost.key, kept.key]).await.unwrap();
    assert!(holders[0].is_none());
    assert!(matches!(&holders[1], Some(lock) if lock.transaction == first));

    let second = TransactionId::now();
    let mut again = transaction(&scene, second, scene.a);
    let (reserved, _) = reserve_entries(store, &mut again, &[reservation(&lost)]).await;
    assert_eq!(reserved, Reserved::Settled);
    let not_confirmed = store.confirm(first, &[(lost.key, None)]).await;
    assert_eq!(not_confirmed.unwrap(), [lost.key]);
    store.cancel(first, &[(lost.key, false)]).await.unwrap();
    assert!(matches!(
        holder(harness, &lost).await,
        Some(lock) if lock.transaction == second && !lock.confirmed
    ));
}

/// Runs a transaction over [`KEYS`] files whose last one `met`, opened before it, has reserved for
/// another branch until the transaction has met it, and answers whether the transaction gave up
/// what it held on the way to holding them all.
async fn yields_to(harness: &dyn Harness, met: TransactionId) -> bool {
    let store = Interleaved::new(harness.store());
    let scene = Scene::new();
    let entries = ascending(&scene);
    let last = entries[KEYS - 1];
    let file = FileKey {
        key: last.key,
        file: last.file,
    };
    reserve(harness, &scene, met, scene.b, ALICE, &[file]).await;
    let mut transaction = transaction(&scene, TransactionId::now(), scene.a);
    let end_met = async {
        store.started(KEYS + 1).await;
        store.0.cancel(met, &[(last.key, false)]).await.unwrap();
    };
    let reserving = reserve_entries(&store, &mut transaction, &entries);
    let ((reserved, _), ()) = futures::join!(reserving, end_met);
    assert_eq!(reserved, Reserved::Settled);
    assert_eq!(transaction.held(&entries).count(), KEYS);
    transaction.take_dropped()
}

/// A transaction that meets the reservation of one that brings a held lock into the store waits for
/// it, though its id is older, and keeps what it holds.
pub async fn reserve_all_waits_for_a_transaction_that_brings_a_held_lock(harness: &dyn Harness) {
    let brings = TransactionId::for_held_lock(1_600_000_000_000);
    assert!(brings < TransactionId::now());
    assert!(!yields_to(harness, brings).await);
}

/// A transaction yields to an older acquisition's reservation however long that has been open: an
/// acquisition can reserve files long after it opened, so its age doesn't tell it from a transaction
/// that brings a held lock.
pub async fn reserve_all_yields_to_an_acquisition_open_for_longer_than_a_reservation_lasts(
    harness: &dyn Harness,
) {
    let mut bytes = *TransactionId::now().as_bytes();
    let opened_at = TransactionId::now().millis() - 10 * harness.lease().reservation_ms;
    bytes[..6].copy_from_slice(&opened_at.to_be_bytes()[2..]);
    let acquisition = TransactionId::from_bytes(bytes);
    assert_eq!(acquisition.millis(), opened_at);
    assert!(yields_to(harness, acquisition).await);
}

/// A transaction whose entries list one key twice reserves it both times, and holds it under one
/// unconfirmed reservation.
pub async fn reserve_all_reserves_a_key_listed_twice(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    let entry = reservation(&file);
    let id = TransactionId::now();
    let mut transaction = transaction(&scene, id, scene.a);

    let (reserved, delivered) =
        reserve_entries(harness.store(), &mut transaction, &[entry, entry]).await;

    assert_eq!(reserved, Reserved::Settled);
    assert_eq!(
        delivered,
        [
            Some(Delivered::Reserved(Chain::None)),
            Some(Delivered::Reserved(Chain::None))
        ],
        "both entries are reserved"
    );
    let holders = harness.store().holders(&[file.key]).await.unwrap();
    assert!(matches!(&holders[..], [Some(lock)] if lock.transaction == id && !lock.confirmed));
}

/// A transaction holds each key it reserved with whether the reservation found a chain or a
/// pending mark, as a cancel takes it.
pub async fn reserve_all_holds_each_key_with_whether_it_found_a_chain(harness: &dyn Harness) {
    let scene = Scene::new();
    let [chained, pending, fresh] = [scene.file(), scene.file(), scene.file()];
    let store = harness.store();
    let latest = crate::lock::causal::Latest {
        revision: Hash::from([1; 32]),
        content: Hash::from([2; 32]),
        deleted: None,
        off_protocol: None,
        kept: crate::lock::causal::Kept::No,
    };
    store
        .set_if_absent(
            scene.repository,
            scene.scope,
            &[crate::lock::causal::Seed {
                key: chained.key,
                file: chained.file,
                latest,
            }],
        )
        .await
        .unwrap();
    store
        .mark_pending(scene.repository, scene.scope, &[pending])
        .await
        .unwrap();

    let entries = [
        reservation(&chained),
        reservation(&pending),
        reservation(&fresh),
    ];
    let mut transaction = transaction(&scene, TransactionId::now(), scene.a);

    let (reserved, _) = reserve_entries(store, &mut transaction, &entries).await;

    assert_eq!(reserved, Reserved::Settled);
    assert_eq!(
        transaction
            .held(&entries)
            .map(|(_, held)| held)
            .collect::<Vec<_>>(),
        [(chained.key, true), (pending.key, true), (fresh.key, false)]
    );
}

/// A transaction that meets a newer transaction's reservation and runs out of backoff while it
/// waits cancels what it holds and gives up, leaving the newer reservation in place, and reports
/// the key it waited on as held by the newer transaction.
pub async fn reserve_all_gives_up_holding_nothing_once_its_backoff_runs_out(harness: &dyn Harness) {
    let scene = Scene::new();
    let [k1, k2] = [scene.file(), scene.file()];
    let older = TransactionId::now();
    let newer = TransactionId::now();
    reserve(harness, &scene, newer, scene.b, ALICE, &[k2]).await;
    let mut transaction = Transaction::new(
        older,
        scene.a,
        ALICE.into(),
        scene.repository,
        scene.scope,
        bounds_with(lore_base::retry::retry(1, 1, 1)),
    );

    let (reserved, delivered) = reserve_entries(
        harness.store(),
        &mut transaction,
        &[reservation(&k1), reservation(&k2)],
    )
    .await;

    assert_eq!(reserved, Reserved::GaveUp(GaveUp::Backoff));
    assert!(matches!(
        &delivered[1],
        Some(Delivered::Held { transaction, branch, confirmed: false })
            if *transaction == newer && *branch == scene.b
    ));
    assert_eq!(holder(harness, &k1).await, None);
    assert!(!harness.has_item(k1.key).await);
    assert!(matches!(
        holder(harness, &k2).await,
        Some(lock) if lock.transaction == newer && !lock.confirmed
    ));
}

/// Eight transactions race for the same keys, each until it has held them all, the newest
/// started first.
async fn eight_transactions_complete(harness: &dyn Harness, shuffled: bool) {
    let store = Interleaved::new(harness.store());
    let scene = Scene::new();
    let sorted = ascending(&scene);
    let racers: Vec<(TransactionId, BranchId, Vec<Reservation>)> = (0..8u64)
        .map(|seed| {
            let mut entries = sorted.clone();
            if shuffled {
                entries.shuffle(&mut rand::rngs::StdRng::seed_from_u64(seed));
            }
            (TransactionId::now(), random_context(), entries)
        })
        .collect();

    futures::future::join_all(
        racers
            .iter()
            .rev()
            .map(|(id, holder, entries)| complete(&store, &scene, *id, *holder, entries)),
    )
    .await;

    let held = store
        .0
        .holders(&sorted.iter().map(|entry| entry.key).collect::<Vec<_>>())
        .await;
    assert!(held.unwrap().iter().all(Option::is_none));
}

/// Eight transactions in ascending key order all complete.
pub async fn tiebreak_eight_transactions_complete_in_ascending_order(harness: &dyn Harness) {
    eight_transactions_complete(harness, false).await;
}

/// Eight transactions in random key orders all complete.
pub async fn tiebreak_eight_transactions_complete_in_random_order(harness: &dyn Harness) {
    eight_transactions_complete(harness, true).await;
}
