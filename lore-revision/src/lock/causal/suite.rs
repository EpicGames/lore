// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The behaviour every [`CausalLockStore`] shares, as test functions over a [`Harness`].
//!
//! [`causal_lock_store_suite!`](crate::causal_lock_store_suite) declares one test per function
//! for a store's harness, so each store runs the whole suite.

use std::sync::Arc;

use async_trait::async_trait;
use futures::TryStreamExt;
use lore_base::types::Context;

use super::BackfillState;
use super::CausalLockStore;
use super::Chain;
use super::Clock;
use super::Conclusion;
use super::FileKey;
use super::HeldFilter;
use super::Latest;
use super::Lease;
use super::LockHolder;
use super::Move;
use super::OffProtocol;
use super::Reaped;
use super::Reservation;
use super::ReservationConflict;
use super::ReservationFailure;
use super::Seed;
use super::TransactionId;
use super::entry_key;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;

mod tiebreak;

pub use tiebreak::*;

/// A store under test, with the clock it judges expiry by and a view of its raw items.
#[async_trait]
pub trait Harness: Send + Sync {
    /// The store, empty when the harness is made.
    fn store(&self) -> &dyn CausalLockStore;

    /// The manual clock the store reads.
    fn clock(&self) -> &Clock;

    /// The lease the store grants.
    fn lease(&self) -> Lease;

    /// Whether the store holds an item under `key`, whatever it carries.
    async fn has_item(&self, key: Hash) -> bool;
}

/// Declares a `#[tokio::test]` for each function of [`suite`](self), each run against a fresh
/// harness that `$harness`, an expression of a future, yields.
#[macro_export]
macro_rules! causal_lock_store_suite {
    ($harness:expr) => {
        $crate::causal_lock_store_suite!(
            @tests $harness;
            reserve_returns_the_chain_with_the_grant,
            reserve_contention_returns_the_holder_and_the_chain,
            reserve_again_under_its_transaction_rewrites_its_unconfirmed_reservation,
            expiry_takeover_keeps_the_chain,
            confirm_holds_only_the_transactions_unexpired_reservations,
            confirm_moves_moves_a_held_lock_keeping_owner_and_observed_latest,
            confirm_moves_leaves_a_key_concluded_released_or_retaken_in_between,
            confirm_moves_first_of_two_moves_takes_the_key,
            confirm_moves_counts_a_key_listed_twice_each_time,
            confirm_moves_refuses_another_user_an_unconfirmed_lock_and_an_expired_one,
            release_and_cancel_leave_no_item_for_a_file_with_no_chain,
            release_is_conditional_on_holder_and_owner,
            release_removes_a_reservation_and_an_expired_lock,
            pending_mark_reads_as_pending_and_seeding_clears_it,
            cancel_drops_only_its_transactions_reservations_at_ten_keys,
            cancel_drops_only_its_transactions_reservations_at_ten_thousand_keys,
            an_abandoned_reservation_is_never_pushable_and_is_reaped,
            an_expired_lock_is_reaped_and_a_renewed_one_is_not,
            renew_is_conditional_on_holder_owner_and_a_held_lock,
            conclude_writes_the_latest_and_releases_the_lock_in_one_write,
            conclude_refuses_a_lock_retaken_by_another_transaction,
            conclude_refuses_no_key_listed_twice,
            conclude_writes_its_latest_entry_whole,
            scope_entries_lists_only_the_scopes_keys,
            the_same_scope_and_file_in_two_repositories_stay_apart,
            force_release_releases_without_a_holder_check,
            held_lists_unexpired_locks_by_branch_and_owner,
            clear_latest_removes_the_chain_and_keeps_the_lock,
            backfill_marker_records_completion_and_pending_extensions,
            adding_a_listed_pending_extension_keeps_it_listed_once,
            reserve_all_reserves_a_key_listed_twice,
            reserve_all_gives_up_holding_nothing_once_its_backoff_runs_out,
            tiebreak_two_overlapping_transactions_converge_oldest_winning,
            tiebreak_eight_transactions_complete_in_ascending_order,
            tiebreak_eight_transactions_complete_in_random_order,
        );
    };
    (@tests $harness:expr; $($name:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                $crate::lock::causal::suite::$name(&$harness.await).await;
            }
        )*
    };
}

const ALICE: &str = "alice";
const BOB: &str = "bob";

/// A repository, a scope and three branches, with random ids so that scenes sharing a store
/// don't meet.
struct Scene {
    repository: RepositoryId,
    scope: Context,
    a: BranchId,
    b: BranchId,
    c: BranchId,
}

impl Scene {
    fn new() -> Self {
        Self {
            repository: RepositoryId::from(uuid::Uuid::new_v4()),
            scope: random_context(),
            a: random_context(),
            b: random_context(),
            c: random_context(),
        }
    }

    /// A fresh file in the scene's scope.
    fn file(&self) -> FileKey {
        let file = random_context();
        FileKey {
            key: entry_key(self.repository, self.scope, file),
            file,
        }
    }

    fn files(&self, count: usize) -> Vec<FileKey> {
        (0..count).map(|_| self.file()).collect()
    }
}

fn random_context() -> Context {
    Context::from(uuid::Uuid::new_v4())
}

fn hash(byte: u8) -> Hash {
    Hash::from([byte; 32])
}

fn latest(byte: u8) -> Latest {
    Latest {
        revision: hash(byte),
        content: hash(byte.wrapping_add(100)),
        deleted: None,
        off_protocol: None,
    }
}

fn reservation(file: &FileKey) -> Reservation {
    Reservation {
        key: file.key,
        file: file.file,
        granted_content: Some(hash(7)),
        node_id: 3,
        resolved_revision: hash(9),
    }
}

fn keys(files: &[FileKey]) -> Vec<Hash> {
    files.iter().map(|file| file.key).collect()
}

fn move_from(file: &FileKey, from: BranchId, from_transaction: TransactionId) -> Move {
    Move {
        key: file.key,
        file: file.file,
        from,
        from_transaction,
        granted_content: Some(hash(20)),
        node_id: 5,
        resolved_revision: hash(21),
    }
}

fn conclusion(file: &FileKey, transaction: TransactionId, latest: Latest) -> Conclusion {
    Conclusion {
        key: file.key,
        file: file.file,
        transaction,
        latest,
    }
}

/// Reserves `files`, failing the test unless every key is reserved, and returns their chains.
async fn reserve(
    harness: &dyn Harness,
    scene: &Scene,
    transaction: TransactionId,
    holder: BranchId,
    owner: &str,
    files: &[FileKey],
) -> Vec<Chain> {
    let owner: Arc<str> = owner.into();
    let mut chains = Vec::with_capacity(files.len());
    for file in files {
        let outcome = harness
            .store()
            .reserve_one(
                transaction,
                holder,
                &owner,
                scene.repository,
                &reservation(file),
            )
            .await;
        chains.push(outcome.expect("the key is free to reserve"));
    }
    chains
}

/// Reserves and confirms `files` under a fresh transaction, and returns it.
async fn acquire(
    harness: &dyn Harness,
    scene: &Scene,
    holder: BranchId,
    owner: &str,
    files: &[FileKey],
) -> TransactionId {
    let transaction = TransactionId::now();
    reserve(harness, scene, transaction, holder, owner, files).await;
    let entries: Vec<(Hash, Option<Hash>)> = files.iter().map(|file| (file.key, None)).collect();
    let confirmed = harness
        .store()
        .confirm(transaction, &entries)
        .await
        .expect("confirming succeeds");
    assert_eq!(
        confirmed as usize,
        files.len(),
        "every reservation is confirmed"
    );
    transaction
}

async fn seed(harness: &dyn Harness, scene: &Scene, files: &[FileKey], latest: Latest) {
    let seeds: Vec<Seed> = files
        .iter()
        .map(|file| Seed {
            key: file.key,
            file: file.file,
            latest,
        })
        .collect();
    harness
        .store()
        .set_if_absent(scene.repository, scene.scope, &seeds)
        .await
        .expect("seeding succeeds");
}

async fn holder(harness: &dyn Harness, file: &FileKey) -> Option<LockHolder> {
    harness
        .store()
        .holders(&[file.key])
        .await
        .expect("reading the holders succeeds")
        .pop()
        .flatten()
}

async fn chain(harness: &dyn Harness, scene: &Scene, file: &FileKey) -> Chain {
    harness
        .store()
        .latest(scene.repository, &[file.key])
        .await
        .expect("reading the chain succeeds")
        .pop()
        .expect("one chain per key")
}

async fn conflict(
    harness: &dyn Harness,
    scene: &Scene,
    transaction: TransactionId,
    holder: BranchId,
    owner: &str,
    file: &FileKey,
) -> ReservationConflict {
    let outcome = harness
        .store()
        .reserve_one(
            transaction,
            holder,
            &owner.into(),
            scene.repository,
            &reservation(file),
        )
        .await;
    match outcome {
        Err(ReservationFailure::Conflict(conflict)) => *conflict,
        other => panic!("expected a conflict, found {other:?}"),
    }
}

async fn scope_entries(harness: &dyn Harness, scene: &Scene) -> Vec<Hash> {
    let mut keys: Vec<Hash> = harness
        .store()
        .scope_entries(scene.repository, scene.scope)
        .await
        .expect("listing the scope succeeds")
        .try_collect()
        .await
        .expect("every key is read");
    keys.sort();
    keys
}

/// A reservation returns each key's chain, and records the grant unconfirmed for a reservation
/// lease. A key with only a pending mark returns pending.
pub async fn reserve_returns_the_chain_with_the_grant(harness: &dyn Harness) {
    let scene = Scene::new();
    let seeded = scene.file();
    let fresh = scene.file();
    let pending = scene.file();
    seed(harness, &scene, std::slice::from_ref(&seeded), latest(1)).await;
    harness
        .store()
        .mark_pending(
            scene.repository,
            scene.scope,
            std::slice::from_ref(&pending),
        )
        .await
        .unwrap();

    let transaction = TransactionId::now();
    let chains = reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        &[seeded, fresh, pending],
    )
    .await;

    assert_eq!(
        chains,
        [Chain::Latest(latest(1)), Chain::None, Chain::Pending]
    );
    assert_eq!(
        holder(harness, &seeded).await,
        Some(LockHolder {
            branch: scene.a,
            owner: ALICE.into(),
            transaction,
            confirmed: false,
            expires_at: harness.clock().now() + harness.lease().reservation_ms,
            observed_latest: None,
            granted_content: Some(hash(7)),
            node_id: 3,
            resolved_revision: hash(9),
        })
    );
}

/// A reservation of a held key under another transaction fails with its holder and chain, on
/// the holder's own branch and for its own user included.
pub async fn reserve_contention_returns_the_holder_and_the_chain(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    seed(harness, &scene, std::slice::from_ref(&file), latest(1)).await;
    let first = TransactionId::now();
    reserve(
        harness,
        &scene,
        first,
        scene.a,
        ALICE,
        std::slice::from_ref(&file),
    )
    .await;
    let reserved = holder(harness, &file).await.expect("the key is reserved");

    for (branch, owner) in [(scene.b, BOB), (scene.a, ALICE)] {
        let found = conflict(harness, &scene, TransactionId::now(), branch, owner, &file).await;
        assert_eq!(
            found,
            ReservationConflict {
                holder: reserved.clone(),
                chain: Chain::Latest(latest(1)),
            }
        );
    }

    harness
        .store()
        .confirm(first, &[(file.key, None)])
        .await
        .expect("confirming succeeds");
    let found = conflict(harness, &scene, TransactionId::now(), scene.b, BOB, &file).await;
    assert!(
        found.holder.confirmed,
        "the conflict reports the confirmed lock"
    );
}

/// A reservation under the transaction that holds the key unconfirmed reserves it again,
/// returning its chain and rewriting its grant and expiry, and leaves one reservation; once the
/// transaction confirms the key, reserving it again is a conflict.
pub async fn reserve_again_under_its_transaction_rewrites_its_unconfirmed_reservation(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let file = scene.file();
    seed(harness, &scene, std::slice::from_ref(&file), latest(1)).await;
    let transaction = TransactionId::now();
    let first = reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        std::slice::from_ref(&file),
    )
    .await;
    harness.clock().advance(1_000);
    let regranted = Reservation {
        granted_content: Some(hash(40)),
        node_id: 8,
        resolved_revision: hash(41),
        ..reservation(&file)
    };

    let again = harness
        .store()
        .reserve_one(
            transaction,
            scene.a,
            &ALICE.into(),
            scene.repository,
            &regranted,
        )
        .await
        .expect("the transaction's reservation is reserved again");

    assert_eq!(first, [Chain::Latest(latest(1))]);
    assert_eq!(again, Chain::Latest(latest(1)));
    let held: Vec<LockHolder> = harness
        .store()
        .held(scene.repository, HeldFilter::All)
        .await
        .expect("listing succeeds")
        .map_ok(|lock| lock.holder)
        .try_collect()
        .await
        .expect("every lock is read");
    assert_eq!(
        held,
        [LockHolder {
            branch: scene.a,
            owner: ALICE.into(),
            transaction,
            confirmed: false,
            expires_at: harness.clock().now() + harness.lease().reservation_ms,
            observed_latest: None,
            granted_content: Some(hash(40)),
            node_id: 8,
            resolved_revision: hash(41),
        }],
        "one reservation, with the grant rewritten, holds the key"
    );

    harness
        .store()
        .confirm(transaction, &[(file.key, None)])
        .await
        .expect("confirming succeeds");
    let found = conflict(harness, &scene, transaction, scene.a, ALICE, &file).await;
    assert!(
        found.holder.confirmed && found.holder.transaction == transaction,
        "the conflict reports the transaction's confirmed lock"
    );
}

/// A reservation takes over a key whose lock has expired, and keeps its chain; at its expiry the
/// lock still holds, and past it the key reads as unheld.
pub async fn expiry_takeover_keeps_the_chain(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    seed(harness, &scene, std::slice::from_ref(&file), latest(1)).await;
    reserve(
        harness,
        &scene,
        TransactionId::now(),
        scene.a,
        ALICE,
        std::slice::from_ref(&file),
    )
    .await;

    harness.clock().advance(harness.lease().reservation_ms);
    conflict(harness, &scene, TransactionId::now(), scene.b, BOB, &file).await;
    assert!(holder(harness, &file).await.is_some());

    harness.clock().advance(1);
    assert_eq!(holder(harness, &file).await, None);
    let taker = TransactionId::now();
    let chains = reserve(
        harness,
        &scene,
        taker,
        scene.b,
        BOB,
        std::slice::from_ref(&file),
    )
    .await;
    assert_eq!(chains, [Chain::Latest(latest(1))]);
    assert_eq!(
        holder(harness, &file).await.map(|lock| lock.transaction),
        Some(taker)
    );
}

/// Confirm promotes the transaction's unexpired reservations, recording the observed latest and
/// a lock lease, and a repeat counts them again without changing them.
pub async fn confirm_holds_only_the_transactions_unexpired_reservations(harness: &dyn Harness) {
    let scene = Scene::new();
    let [mine, also_mine, theirs, late] = [scene.file(), scene.file(), scene.file(), scene.file()];
    let transaction = TransactionId::now();
    let other = TransactionId::now();
    reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        &[mine, also_mine],
    )
    .await;
    reserve(
        harness,
        &scene,
        other,
        scene.b,
        BOB,
        std::slice::from_ref(&theirs),
    )
    .await;

    let entries = [
        (mine.key, Some(hash(1))),
        (also_mine.key, None),
        (theirs.key, None),
    ];
    let confirmed = harness
        .store()
        .confirm(transaction, &entries)
        .await
        .unwrap();
    assert_eq!(confirmed, 2);
    let lock = holder(harness, &mine).await.expect("the key is held");
    assert!(lock.confirmed);
    assert_eq!(lock.observed_latest, Some(hash(1)));
    assert_eq!(
        lock.expires_at,
        harness.clock().now() + harness.lease().lock_ms
    );
    assert!(!holder(harness, &theirs).await.unwrap().confirmed);

    harness.clock().advance(1_000);
    let again = harness
        .store()
        .confirm(transaction, &entries)
        .await
        .unwrap();
    assert_eq!(again, 2);
    assert_eq!(holder(harness, &mine).await, Some(lock));

    let late_transaction = TransactionId::now();
    reserve(
        harness,
        &scene,
        late_transaction,
        scene.c,
        ALICE,
        std::slice::from_ref(&late),
    )
    .await;
    harness.clock().advance(harness.lease().reservation_ms + 1);
    let expired = harness
        .store()
        .confirm(late_transaction, &[(late.key, None)])
        .await
        .unwrap();
    assert_eq!(expired, 0);
}

/// A move takes a held lock to the new branch and transaction, rewrites what the grant names,
/// restarts the lease, and keeps the owner and the observed latest.
pub async fn confirm_moves_moves_a_held_lock_keeping_owner_and_observed_latest(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let file = scene.file();
    let from_transaction = TransactionId::now();
    reserve(
        harness,
        &scene,
        from_transaction,
        scene.a,
        ALICE,
        std::slice::from_ref(&file),
    )
    .await;
    harness
        .store()
        .confirm(from_transaction, &[(file.key, Some(hash(1)))])
        .await
        .unwrap();
    harness.clock().advance(1_000);

    let transaction = TransactionId::now();
    let moved = harness
        .store()
        .confirm_moves(
            transaction,
            scene.b,
            ALICE,
            &[move_from(&file, scene.a, from_transaction)],
        )
        .await
        .unwrap();

    assert_eq!(moved, 1);
    assert_eq!(
        holder(harness, &file).await,
        Some(LockHolder {
            branch: scene.b,
            owner: ALICE.into(),
            transaction,
            confirmed: true,
            expires_at: harness.clock().now() + harness.lease().lock_ms,
            observed_latest: Some(hash(1)),
            granted_content: Some(hash(20)),
            node_id: 5,
            resolved_revision: hash(21),
        })
    );
}

/// A conclusion, a release, or a fresh acquisition on the source branch after the reservation
/// found the session leaves the key where that session left it.
pub async fn confirm_moves_leaves_a_key_concluded_released_or_retaken_in_between(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let [concluded, released, retaken] = [scene.file(), scene.file(), scene.file()];
    let session = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        &[concluded, released, retaken],
    )
    .await;

    let refused = harness
        .store()
        .conclude(
            scene.repository,
            scene.scope,
            scene.a,
            ALICE,
            &[conclusion(&concluded, session, latest(2))],
        )
        .await
        .unwrap();
    assert!(refused.is_empty());
    harness
        .store()
        .release(scene.a, Some(ALICE), &[released.key, retaken.key])
        .await
        .unwrap();
    let fresh = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&retaken),
    )
    .await;

    let moves: Vec<Move> = [concluded, released, retaken]
        .iter()
        .map(|file| move_from(file, scene.a, session))
        .collect();
    let moved = harness
        .store()
        .confirm_moves(TransactionId::now(), scene.b, ALICE, &moves)
        .await
        .unwrap();

    assert_eq!(moved, 0);
    assert_eq!(holder(harness, &concluded).await, None);
    assert_eq!(
        chain(harness, &scene, &concluded).await,
        Chain::Latest(latest(2))
    );
    assert_eq!(holder(harness, &released).await, None);
    let lock = holder(harness, &retaken).await.expect("the key is held");
    assert_eq!(
        (lock.branch, lock.transaction),
        (scene.a, fresh),
        "the fresh session keeps the key"
    );
}

/// Of two moves of one key from the same session, the first to confirm takes it.
pub async fn confirm_moves_first_of_two_moves_takes_the_key(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    let session = acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&file)).await;
    let entry = [move_from(&file, scene.a, session)];

    let first = TransactionId::now();
    let second = TransactionId::now();
    let store = harness.store();
    assert_eq!(
        store
            .confirm_moves(first, scene.b, ALICE, &entry)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .confirm_moves(second, scene.c, ALICE, &entry)
            .await
            .unwrap(),
        0
    );

    let lock = holder(harness, &file).await.expect("the key is held");
    assert_eq!((lock.branch, lock.transaction), (scene.b, first));
}

/// A key listed twice in one call counts as moved twice: once its first write has applied, the
/// second listing finds it held by the new branch under the moving transaction.
pub async fn confirm_moves_counts_a_key_listed_twice_each_time(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    let session = acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&file)).await;
    let entry = move_from(&file, scene.a, session);
    let transaction = TransactionId::now();

    let moved = harness
        .store()
        .confirm_moves(transaction, scene.b, ALICE, &[entry, entry])
        .await
        .unwrap();

    assert_eq!(moved, 2);
    let lock = holder(harness, &file).await.expect("the key is held");
    assert_eq!((lock.branch, lock.transaction), (scene.b, transaction));
}

/// A move refuses a key held for another user, by another branch, unconfirmed, or past its
/// lease.
pub async fn confirm_moves_refuses_another_user_an_unconfirmed_lock_and_an_expired_one(
    harness: &dyn Harness,
) {
    let scene = Scene::new();
    let [held, reserved, expired] = [scene.file(), scene.file(), scene.file()];
    let session = acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&held)).await;
    let reservation_session = TransactionId::now();
    reserve(
        harness,
        &scene,
        reservation_session,
        scene.a,
        ALICE,
        std::slice::from_ref(&reserved),
    )
    .await;
    let store = harness.store();

    let other_user = store
        .confirm_moves(
            TransactionId::now(),
            scene.b,
            BOB,
            &[move_from(&held, scene.a, session)],
        )
        .await
        .unwrap();
    let other_branch = store
        .confirm_moves(
            TransactionId::now(),
            scene.b,
            ALICE,
            &[move_from(&held, scene.c, session)],
        )
        .await
        .unwrap();
    let unconfirmed = store
        .confirm_moves(
            TransactionId::now(),
            scene.b,
            ALICE,
            &[move_from(&reserved, scene.a, reservation_session)],
        )
        .await
        .unwrap();
    assert_eq!((other_user, other_branch, unconfirmed), (0, 0, 0));
    let lock = holder(harness, &held).await.expect("the key is held");
    assert_eq!((lock.branch, lock.transaction), (scene.a, session));

    let expired_session = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&expired),
    )
    .await;
    harness.clock().advance(harness.lease().lock_ms + 1);
    let past_lease = store
        .confirm_moves(
            TransactionId::now(),
            scene.b,
            ALICE,
            &[move_from(&expired, scene.a, expired_session)],
        )
        .await
        .unwrap();
    assert_eq!(past_lease, 0);
}

/// Releasing or cancelling the lock of a file with no chain removes its item; a file with a
/// chain keeps it.
pub async fn release_and_cancel_leave_no_item_for_a_file_with_no_chain(harness: &dyn Harness) {
    let scene = Scene::new();
    let [released, cancelled, released_chain, cancelled_chain] =
        [scene.file(), scene.file(), scene.file(), scene.file()];
    seed(
        harness,
        &scene,
        &[released_chain, cancelled_chain],
        latest(1),
    )
    .await;
    acquire(harness, &scene, scene.a, ALICE, &[released, released_chain]).await;
    let transaction = TransactionId::now();
    reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        &[cancelled, cancelled_chain],
    )
    .await;
    let store = harness.store();

    store
        .release(scene.a, Some(ALICE), &[released.key, released_chain.key])
        .await
        .unwrap();
    store
        .cancel(transaction, &[cancelled.key, cancelled_chain.key])
        .await
        .unwrap();

    assert!(!harness.has_item(released.key).await);
    assert!(!harness.has_item(cancelled.key).await);
    for file in [released_chain, cancelled_chain] {
        assert_eq!(holder(harness, &file).await, None);
        assert_eq!(
            chain(harness, &scene, &file).await,
            Chain::Latest(latest(1))
        );
    }
}

/// A release removes an unconfirmed reservation and a lock past its lease, under the same
/// holder and owner conditions as a held lock.
pub async fn release_removes_a_reservation_and_an_expired_lock(harness: &dyn Harness) {
    let scene = Scene::new();
    let [reserved, kept, released] = [scene.file(), scene.file(), scene.file()];
    let store = harness.store();
    reserve(
        harness,
        &scene,
        TransactionId::now(),
        scene.a,
        ALICE,
        std::slice::from_ref(&reserved),
    )
    .await;

    store
        .release(scene.a, Some(BOB), &[reserved.key])
        .await
        .unwrap();
    assert!(holder(harness, &reserved).await.is_some());
    store
        .release(scene.a, Some(ALICE), &[reserved.key])
        .await
        .unwrap();
    assert_eq!(holder(harness, &reserved).await, None);
    assert!(!harness.has_item(reserved.key).await);

    seed(harness, &scene, std::slice::from_ref(&kept), latest(1)).await;
    acquire(harness, &scene, scene.a, ALICE, &[kept, released]).await;
    harness.clock().advance(harness.lease().lock_ms + 1);
    store.release(scene.b, None, &[kept.key]).await.unwrap();
    store
        .release(scene.a, Some(BOB), &[kept.key])
        .await
        .unwrap();
    store
        .release(scene.a, Some(ALICE), &[released.key])
        .await
        .unwrap();

    assert!(!harness.has_item(released.key).await);
    assert_eq!(
        store.reap(&[scene.repository]).await,
        Reaped {
            abandoned: 0,
            expired: 1,
            failed: 0
        },
        "the releases by another branch and another user left the expired lock"
    );
    assert_eq!(
        chain(harness, &scene, &kept).await,
        Chain::Latest(latest(1))
    );
}

/// A release by another branch, or by another user where one is given, leaves the lock held.
pub async fn release_is_conditional_on_holder_and_owner(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&file)).await;
    let store = harness.store();

    store.release(scene.b, None, &[file.key]).await.unwrap();
    store
        .release(scene.a, Some(BOB), &[file.key])
        .await
        .unwrap();
    assert!(holder(harness, &file).await.is_some());

    store.release(scene.a, None, &[file.key]).await.unwrap();
    assert_eq!(holder(harness, &file).await, None);
    store.release(scene.a, None, &[file.key]).await.unwrap();
}

/// A pending mark reads as pending, not as a chain, and seeding replaces it in one write; a
/// chain is left alone by both seeding and marking.
pub async fn pending_mark_reads_as_pending_and_seeding_clears_it(harness: &dyn Harness) {
    let scene = Scene::new();
    let [pending, locked] = [scene.file(), scene.file()];
    let store = harness.store();
    let transaction = TransactionId::now();
    reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        std::slice::from_ref(&locked),
    )
    .await;
    store
        .mark_pending(scene.repository, scene.scope, &[pending, locked])
        .await
        .unwrap();

    assert_eq!(chain(harness, &scene, &pending).await, Chain::Pending);
    assert_eq!(chain(harness, &scene, &locked).await, Chain::Pending);
    let mut listed = keys(&[pending, locked]);
    listed.sort();
    assert_eq!(scope_entries(harness, &scene).await, listed);

    seed(harness, &scene, &[pending, locked], latest(1)).await;
    assert_eq!(
        chain(harness, &scene, &pending).await,
        Chain::Latest(latest(1))
    );
    assert_eq!(
        chain(harness, &scene, &locked).await,
        Chain::Latest(latest(1))
    );
    assert_eq!(
        holder(harness, &locked).await.map(|lock| lock.transaction),
        Some(transaction),
        "seeding keeps the lock"
    );

    seed(harness, &scene, std::slice::from_ref(&pending), latest(2)).await;
    store
        .mark_pending(
            scene.repository,
            scene.scope,
            std::slice::from_ref(&pending),
        )
        .await
        .unwrap();
    assert_eq!(
        chain(harness, &scene, &pending).await,
        Chain::Latest(latest(1))
    );
}

/// Cancel at 10 keys: see [`cancel_drops_only_its_transactions_reservations`].
pub async fn cancel_drops_only_its_transactions_reservations_at_ten_keys(harness: &dyn Harness) {
    cancel_drops_only_its_transactions_reservations(harness, 10).await;
}

/// Cancel at 10,000 keys: see [`cancel_drops_only_its_transactions_reservations`].
pub async fn cancel_drops_only_its_transactions_reservations_at_ten_thousand_keys(
    harness: &dyn Harness,
) {
    cancel_drops_only_its_transactions_reservations(harness, 10_000).await;
}

/// A cancel over `count` reserved keys with chains, and as many of another transaction's, drops
/// exactly its own reservations, keeps every chain under them, the other transaction's
/// reservations and its own confirmed lock.
async fn cancel_drops_only_its_transactions_reservations(harness: &dyn Harness, count: usize) {
    let scene = Scene::new();
    let mine = scene.files(count);
    let theirs = scene.files(count);
    let confirmed = scene.file();
    seed(harness, &scene, &mine, latest(1)).await;
    let transaction = TransactionId::now();
    let other = TransactionId::now();
    reserve(harness, &scene, transaction, scene.a, ALICE, &mine).await;
    reserve(harness, &scene, other, scene.b, BOB, &theirs).await;
    reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        std::slice::from_ref(&confirmed),
    )
    .await;
    let store = harness.store();
    store
        .confirm(transaction, &[(confirmed.key, None)])
        .await
        .unwrap();

    let mut cancelled = keys(&mine);
    cancelled.extend(keys(&theirs));
    cancelled.push(confirmed.key);
    store.cancel(transaction, &cancelled).await.unwrap();

    let mine_keys = keys(&mine);
    let held = store.holders(&mine_keys).await.unwrap();
    assert!(
        held.iter().all(Option::is_none),
        "every reservation is dropped"
    );
    let chains = store.latest(scene.repository, &mine_keys).await.unwrap();
    assert!(
        chains
            .iter()
            .all(|chain| *chain == Chain::Latest(latest(1))),
        "every chain is kept"
    );
    let others = store.holders(&keys(&theirs)).await.unwrap();
    assert!(
        others
            .iter()
            .all(|lock| lock.as_ref().is_some_and(|lock| lock.transaction == other)),
        "the other transaction keeps its reservations"
    );
    assert!(
        holder(harness, &confirmed)
            .await
            .is_some_and(|lock| lock.confirmed)
    );
}

/// An unconfirmed reservation reads as unconfirmed, can't conclude, and once its reservation
/// lease passes is reaped as abandoned, keeping the chain and the repository's backfill marker.
pub async fn an_abandoned_reservation_is_never_pushable_and_is_reaped(harness: &dyn Harness) {
    let scene = Scene::new();
    let [with_chain, without_chain] = [scene.file(), scene.file()];
    seed(
        harness,
        &scene,
        std::slice::from_ref(&with_chain),
        latest(1),
    )
    .await;
    let transaction = TransactionId::now();
    reserve(
        harness,
        &scene,
        transaction,
        scene.a,
        ALICE,
        &[with_chain, without_chain],
    )
    .await;
    let store = harness.store();
    store
        .mark_backfill_complete(scene.repository)
        .await
        .unwrap();

    assert!(!holder(harness, &with_chain).await.unwrap().confirmed);
    let refused = store
        .conclude(
            scene.repository,
            scene.scope,
            scene.a,
            ALICE,
            &[conclusion(&with_chain, transaction, latest(2))],
        )
        .await
        .unwrap();
    assert_eq!(refused, [with_chain.key]);
    assert_eq!(
        chain(harness, &scene, &with_chain).await,
        Chain::Latest(latest(1))
    );

    harness.clock().advance(harness.lease().reservation_ms);
    assert_eq!(store.reap(&[scene.repository]).await, Reaped::default());
    harness.clock().advance(1);
    assert_eq!(
        store.reap(&[scene.repository]).await,
        Reaped {
            abandoned: 2,
            expired: 0,
            failed: 0
        }
    );
    assert_eq!(
        chain(harness, &scene, &with_chain).await,
        Chain::Latest(latest(1))
    );
    assert_eq!(holder(harness, &with_chain).await, None);
    assert!(!harness.has_item(without_chain.key).await);
    assert_eq!(store.reap(&[scene.repository]).await, Reaped::default());
    assert_eq!(
        store.backfill_state(scene.repository).await.unwrap(),
        Some(Arc::new(BackfillState::default()))
    );
}

/// A confirmed lock past its lease is reaped as expired, keeping the chain; a renewed lock and
/// the lock of a repository the reap doesn't list are left alone.
pub async fn an_expired_lock_is_reaped_and_a_renewed_one_is_not(harness: &dyn Harness) {
    let scene = Scene::new();
    let elsewhere = Scene::new();
    let [with_chain, without_chain, renewed] = [scene.file(), scene.file(), scene.file()];
    let other_repository = elsewhere.file();
    seed(
        harness,
        &scene,
        std::slice::from_ref(&with_chain),
        latest(1),
    )
    .await;
    let session = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        &[with_chain, without_chain, renewed],
    )
    .await;
    acquire(
        harness,
        &elsewhere,
        elsewhere.a,
        ALICE,
        std::slice::from_ref(&other_repository),
    )
    .await;
    let store = harness.store();
    let lease = harness.lease().lock_ms;

    harness.clock().advance(lease - 10);
    let expiry = store
        .renew(scene.a, Some(ALICE), &[renewed.key])
        .await
        .unwrap();
    assert_eq!(expiry, [Some(harness.clock().now() + lease)]);
    harness.clock().advance(11);

    assert_eq!(
        store.reap(&[scene.repository]).await,
        Reaped {
            abandoned: 0,
            expired: 2,
            failed: 0
        }
    );
    assert_eq!(
        chain(harness, &scene, &with_chain).await,
        Chain::Latest(latest(1))
    );
    assert_eq!(holder(harness, &with_chain).await, None);
    assert!(!harness.has_item(without_chain.key).await);
    assert_eq!(
        holder(harness, &renewed).await.map(|lock| lock.transaction),
        Some(session)
    );
    assert!(harness.has_item(other_repository.key).await);
    assert_eq!(
        store.reap(&[scene.repository, elsewhere.repository]).await,
        Reaped {
            abandoned: 0,
            expired: 1,
            failed: 0
        }
    );
}

/// Renewal extends a confirmed, unexpired lock of the holder branch, and of the user where one
/// is given, and nothing else.
pub async fn renew_is_conditional_on_holder_owner_and_a_held_lock(harness: &dyn Harness) {
    let scene = Scene::new();
    let [held, reserved, expired] = [scene.file(), scene.file(), scene.file()];
    acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&expired),
    )
    .await;
    harness.clock().advance(harness.lease().lock_ms + 1);
    acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&held)).await;
    reserve(
        harness,
        &scene,
        TransactionId::now(),
        scene.a,
        ALICE,
        std::slice::from_ref(&reserved),
    )
    .await;
    let store = harness.store();
    harness.clock().advance(1_000);
    let renewed = Some(harness.clock().now() + harness.lease().lock_ms);

    assert_eq!(
        store.renew(scene.b, None, &[held.key]).await.unwrap(),
        [None]
    );
    assert_eq!(
        store.renew(scene.a, Some(BOB), &[held.key]).await.unwrap(),
        [None]
    );
    assert_eq!(
        store
            .renew(scene.a, None, &[held.key, reserved.key, expired.key])
            .await
            .unwrap(),
        [renewed, None, None]
    );
    assert_eq!(
        store
            .renew(scene.a, Some(ALICE), &[held.key])
            .await
            .unwrap(),
        [renewed]
    );
    assert_eq!(
        holder(harness, &held).await.map(|lock| lock.expires_at),
        renewed
    );
}

/// A conclusion writes the latest entry, clearing a pending mark or replacing a chain, and
/// releases the lock in one write; a delete writes a tombstone.
pub async fn conclude_writes_the_latest_and_releases_the_lock_in_one_write(harness: &dyn Harness) {
    let scene = Scene::new();
    let [first, deleted, pending] = [scene.file(), scene.file(), scene.file()];
    seed(harness, &scene, std::slice::from_ref(&deleted), latest(1)).await;
    let store = harness.store();
    store
        .mark_pending(
            scene.repository,
            scene.scope,
            std::slice::from_ref(&pending),
        )
        .await
        .unwrap();
    let session = acquire(harness, &scene, scene.a, ALICE, &[first, deleted, pending]).await;
    let tombstone = Latest {
        deleted: Some(hash(30)),
        ..latest(1)
    };

    let refused = store
        .conclude(
            scene.repository,
            scene.scope,
            scene.a,
            ALICE,
            &[
                conclusion(&first, session, latest(2)),
                conclusion(&deleted, session, tombstone),
                conclusion(&pending, session, latest(3)),
            ],
        )
        .await
        .unwrap();

    assert!(refused.is_empty());
    assert_eq!(
        store
            .latest(scene.repository, &keys(&[first, deleted, pending]))
            .await
            .unwrap(),
        [
            Chain::Latest(latest(2)),
            Chain::Latest(tombstone),
            Chain::Latest(latest(3))
        ]
    );
    assert_eq!(
        store
            .holders(&keys(&[first, deleted, pending]))
            .await
            .unwrap(),
        [None, None, None]
    );
    let mut listed = keys(&[first, deleted, pending]);
    listed.sort();
    assert_eq!(scope_entries(harness, &scene).await, listed);
}

/// A conclusion refuses a lock retaken under another transaction, and one held by another branch
/// or user, leaving its chain; an expired lock nobody took since still concludes.
pub async fn conclude_refuses_a_lock_retaken_by_another_transaction(harness: &dyn Harness) {
    let scene = Scene::new();
    let [retaken, lapsed] = [scene.file(), scene.file()];
    seed(harness, &scene, std::slice::from_ref(&retaken), latest(1)).await;
    let session = acquire(harness, &scene, scene.a, ALICE, &[retaken, lapsed]).await;
    harness.clock().advance(harness.lease().lock_ms + 1);
    let retaking = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&retaken),
    )
    .await;
    let store = harness.store();
    let conclude = async |holder: BranchId, owner: &str, entry: Conclusion| {
        store
            .conclude(scene.repository, scene.scope, holder, owner, &[entry])
            .await
            .expect("concluding succeeds")
    };

    let earlier_session = conclude(scene.a, ALICE, conclusion(&retaken, session, latest(2))).await;
    let other_branch = conclude(scene.b, ALICE, conclusion(&retaken, retaking, latest(2))).await;
    let other_user = conclude(scene.a, BOB, conclusion(&retaken, retaking, latest(2))).await;
    let lapsed_session = conclude(scene.a, ALICE, conclusion(&lapsed, session, latest(2))).await;

    assert_eq!(earlier_session, [retaken.key]);
    assert_eq!(other_branch, [retaken.key]);
    assert_eq!(other_user, [retaken.key]);
    assert!(lapsed_session.is_empty());
    assert_eq!(
        chain(harness, &scene, &retaken).await,
        Chain::Latest(latest(1))
    );
    assert_eq!(
        holder(harness, &retaken).await.map(|lock| lock.transaction),
        Some(retaking)
    );
    assert_eq!(
        chain(harness, &scene, &lapsed).await,
        Chain::Latest(latest(2))
    );
}

/// A key listed twice in one call isn't refused: once its first write has applied, the second
/// listing finds the lock gone and the entry's latest entry written. A released key whose chain
/// is another latest entry is refused, and so is a key the store holds nothing for, which is
/// left without a chain.
pub async fn conclude_refuses_no_key_listed_twice(harness: &dyn Harness) {
    let scene = Scene::new();
    let [twice, released, absent] = [scene.file(), scene.file(), scene.file()];
    seed(harness, &scene, std::slice::from_ref(&released), latest(1)).await;
    let session = acquire(harness, &scene, scene.a, ALICE, &[twice, released]).await;
    let store = harness.store();
    store
        .release(scene.a, Some(ALICE), &[released.key])
        .await
        .unwrap();
    let entry = conclusion(&twice, session, latest(2));

    let mut refused = store
        .conclude(
            scene.repository,
            scene.scope,
            scene.a,
            ALICE,
            &[
                entry,
                entry,
                conclusion(&released, session, latest(2)),
                conclusion(&absent, session, latest(2)),
            ],
        )
        .await
        .unwrap();

    let mut expected = [released.key, absent.key];
    expected.sort();
    refused.sort();
    assert_eq!(refused, expected);
    assert_eq!(chain(harness, &scene, &absent).await, Chain::None);
    assert!(!harness.has_item(absent.key).await);
    assert_eq!(
        chain(harness, &scene, &twice).await,
        Chain::Latest(latest(2))
    );
    assert_eq!(
        chain(harness, &scene, &released).await,
        Chain::Latest(latest(1))
    );
}

/// A conclusion writes its latest entry whole: concluding over an off-protocol marker or a
/// tombstone the entry doesn't carry removes it, whichever of the two the entry carries, and a
/// seed writes a marker without a tombstone.
pub async fn conclude_writes_its_latest_entry_whole(harness: &dyn Harness) {
    let scene = Scene::new();
    let [file, seeded] = [scene.file(), scene.file()];
    let marked = Latest {
        off_protocol: Some(OffProtocol {
            revision: hash(40),
            branch: scene.b,
            at: 1_700_000_000_000,
        }),
        ..latest(1)
    };
    let tombstone = Latest {
        deleted: Some(hash(41)),
        ..latest(2)
    };
    let marked_tombstone = Latest {
        deleted: Some(hash(42)),
        ..marked
    };
    seed(harness, &scene, std::slice::from_ref(&seeded), marked).await;
    assert_eq!(chain(harness, &scene, &seeded).await, Chain::Latest(marked));

    for entry in [marked, tombstone, marked, marked_tombstone, latest(3)] {
        let session = acquire(harness, &scene, scene.a, ALICE, std::slice::from_ref(&file)).await;
        let refused = harness
            .store()
            .conclude(
                scene.repository,
                scene.scope,
                scene.a,
                ALICE,
                &[conclusion(&file, session, entry)],
            )
            .await
            .unwrap();
        assert!(refused.is_empty());
        assert_eq!(chain(harness, &scene, &file).await, Chain::Latest(entry));
    }
}

/// A scope's entries are the keys of that scope in that repository, and none of another scope
/// or another repository.
pub async fn scope_entries_lists_only_the_scopes_keys(harness: &dyn Harness) {
    let scene = Scene::new();
    let other_scope = Scene {
        repository: scene.repository,
        ..Scene::new()
    };
    let other_repository = Scene {
        scope: scene.scope,
        ..Scene::new()
    };
    let listed = scene.file();
    seed(harness, &scene, std::slice::from_ref(&listed), latest(1)).await;
    for other in [&other_scope, &other_repository] {
        seed(harness, other, &[other.file()], latest(1)).await;
    }

    assert_eq!(scope_entries(harness, &scene).await, [listed.key]);
}

/// One file id in one scope id names a separate item in each repository: a latest entry in one
/// repository and a reservation in the other leave each other as they are.
pub async fn the_same_scope_and_file_in_two_repositories_stay_apart(harness: &dyn Harness) {
    let scene = Scene::new();
    let other = Scene {
        scope: scene.scope,
        ..Scene::new()
    };
    let file = scene.file();
    let same = FileKey {
        key: entry_key(other.repository, other.scope, file.file),
        file: file.file,
    };
    seed(harness, &scene, std::slice::from_ref(&file), latest(1)).await;

    assert_eq!(chain(harness, &other, &same).await, Chain::None);
    let chains = reserve(
        harness,
        &other,
        TransactionId::now(),
        other.a,
        ALICE,
        std::slice::from_ref(&same),
    )
    .await;
    assert_eq!(chains, [Chain::None]);
    let chains = reserve(
        harness,
        &scene,
        TransactionId::now(),
        scene.b,
        BOB,
        std::slice::from_ref(&file),
    )
    .await;
    assert_eq!(chains, [Chain::Latest(latest(1))]);
    assert_eq!(scope_entries(harness, &other).await, []);
    assert_eq!(scope_entries(harness, &scene).await, [file.key]);
}

/// A forced release releases whoever holds the key, and keeps the chain.
pub async fn force_release_releases_without_a_holder_check(harness: &dyn Harness) {
    let scene = Scene::new();
    let [without_chain, with_chain] = [scene.file(), scene.file()];
    seed(
        harness,
        &scene,
        std::slice::from_ref(&with_chain),
        latest(1),
    )
    .await;
    acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        &[without_chain, with_chain],
    )
    .await;

    harness
        .store()
        .force_release(&keys(&[without_chain, with_chain]))
        .await
        .unwrap();

    assert_eq!(holder(harness, &with_chain).await, None);
    assert_eq!(
        chain(harness, &scene, &with_chain).await,
        Chain::Latest(latest(1))
    );
    assert!(!harness.has_item(without_chain.key).await);
}

/// The held listing gives the repository's unexpired locks and reservations, all of them, one
/// branch's, or one user's.
pub async fn held_lists_unexpired_locks_by_branch_and_owner(harness: &dyn Harness) {
    let scene = Scene::new();
    let elsewhere = Scene::new();
    let [expired, alice_a, bob_a, alice_b] =
        [scene.file(), scene.file(), scene.file(), scene.file()];
    acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&expired),
    )
    .await;
    harness.clock().advance(harness.lease().lock_ms + 1);
    acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&alice_a),
    )
    .await;
    reserve(
        harness,
        &scene,
        TransactionId::now(),
        scene.a,
        BOB,
        std::slice::from_ref(&bob_a),
    )
    .await;
    acquire(
        harness,
        &scene,
        scene.b,
        ALICE,
        std::slice::from_ref(&alice_b),
    )
    .await;
    acquire(harness, &elsewhere, scene.a, ALICE, &[elsewhere.file()]).await;

    let listed = async |filter: HeldFilter| {
        let mut files: Vec<Context> = harness
            .store()
            .held(scene.repository, filter)
            .await
            .expect("listing succeeds")
            .map_ok(|lock| lock.file)
            .try_collect()
            .await
            .expect("every lock is read");
        files.sort();
        files
    };
    let files = |selected: &[FileKey]| {
        let mut files: Vec<Context> = selected.iter().map(|file| file.file).collect();
        files.sort();
        files
    };

    assert_eq!(
        listed(HeldFilter::All).await,
        files(&[alice_a, bob_a, alice_b])
    );
    assert_eq!(
        listed(HeldFilter::Branch(scene.a)).await,
        files(&[alice_a, bob_a])
    );
    assert_eq!(
        listed(HeldFilter::Owner(ALICE.to_string())).await,
        files(&[alice_a, alice_b])
    );
}

/// Clearing removes latest entries and pending marks, keeping any lock, and removes an item left
/// with nothing.
pub async fn clear_latest_removes_the_chain_and_keeps_the_lock(harness: &dyn Harness) {
    let scene = Scene::new();
    let [unlocked, locked, pending] = [scene.file(), scene.file(), scene.file()];
    seed(harness, &scene, &[unlocked, locked], latest(1)).await;
    let store = harness.store();
    store
        .mark_pending(
            scene.repository,
            scene.scope,
            std::slice::from_ref(&pending),
        )
        .await
        .unwrap();
    let session = acquire(
        harness,
        &scene,
        scene.a,
        ALICE,
        std::slice::from_ref(&locked),
    )
    .await;

    store
        .clear_latest(
            scene.repository,
            scene.scope,
            &keys(&[unlocked, locked, pending]),
        )
        .await
        .unwrap();

    assert_eq!(
        store
            .latest(scene.repository, &keys(&[unlocked, locked, pending]))
            .await
            .unwrap(),
        [Chain::None, Chain::None, Chain::None]
    );
    assert!(!harness.has_item(unlocked.key).await);
    assert!(!harness.has_item(pending.key).await);
    assert_eq!(
        holder(harness, &locked).await.map(|lock| lock.transaction),
        Some(session)
    );
    assert!(scope_entries(harness, &scene).await.is_empty());
}

/// The backfill marker is absent until completion, records nothing pending before it, and then
/// keeps the pending extensions across a repeated completion.
pub async fn backfill_marker_records_completion_and_pending_extensions(harness: &dyn Harness) {
    let scene = Scene::new();
    let elsewhere = Scene::new();
    let store = harness.store();
    let extensions = ["uasset".to_string(), "umap".to_string()];

    assert_eq!(store.backfill_state(scene.repository).await.unwrap(), None);
    store
        .set_pending_extensions(scene.repository, &extensions, &[])
        .await
        .unwrap();
    assert_eq!(store.backfill_state(scene.repository).await.unwrap(), None);

    store
        .mark_backfill_complete(scene.repository)
        .await
        .unwrap();
    assert_eq!(
        store.backfill_state(scene.repository).await.unwrap(),
        Some(Arc::new(BackfillState::default()))
    );
    store
        .set_pending_extensions(scene.repository, &extensions, &[])
        .await
        .unwrap();
    store
        .set_pending_extensions(scene.repository, &extensions[..1], &extensions[..1])
        .await
        .unwrap();
    store
        .mark_backfill_complete(scene.repository)
        .await
        .unwrap();

    assert_eq!(
        store.backfill_state(scene.repository).await.unwrap(),
        Some(Arc::new(BackfillState {
            pending_extensions: vec!["umap".to_string()]
        }))
    );
    assert_eq!(
        store.backfill_state(elsewhere.repository).await.unwrap(),
        None
    );
}

/// Adding an extension the backfill state already lists leaves it listed once.
pub async fn adding_a_listed_pending_extension_keeps_it_listed_once(harness: &dyn Harness) {
    let scene = Scene::new();
    let store = harness.store();
    let uasset = "uasset".to_string();
    let umap = "umap".to_string();
    store
        .mark_backfill_complete(scene.repository)
        .await
        .unwrap();

    store
        .set_pending_extensions(scene.repository, std::slice::from_ref(&uasset), &[])
        .await
        .unwrap();
    store
        .set_pending_extensions(scene.repository, &[uasset.clone(), umap.clone()], &[])
        .await
        .unwrap();

    assert_eq!(
        store.backfill_state(scene.repository).await.unwrap(),
        Some(Arc::new(BackfillState {
            pending_extensions: vec![uasset, umap]
        }))
    );
}
