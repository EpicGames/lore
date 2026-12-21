// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The oldest-wins tiebreak of [`reserve_all`] against a store under test.

use std::sync::Arc;

use lore_base::retry::Retry;
use lore_base::types::Context;
use rand::SeedableRng;
use rand::seq::SliceRandom;

use super::ALICE;
use super::Harness;
use super::Scene;
use super::holder;
use super::random_context;
use super::reservation;
use super::reserve;
use crate::lock::LockError;
use crate::lock::causal::CausalLockStore;
use crate::lock::causal::Chain;
use crate::lock::causal::Reservation;
use crate::lock::causal::ReservationFailure;
use crate::lock::causal::TransactionId;
use crate::lock::causal::transaction::Reserve;
use crate::lock::causal::transaction::Reserved;
use crate::lock::causal::transaction::reserve_all;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;

/// How many keys the transactions of a race contend for.
const KEYS: usize = 40;

/// The most acquisitions one transaction of a race makes before the test fails.
const ACQUISITION_LIMIT: usize = 1_000;

/// A backoff of one to four milliseconds, spread across all of itself, for up to 2,000 waits.
fn backoff() -> Retry {
    lore_base::retry::retry_with_jitter(1, 4, 2_000, 1.0)
}

/// A store that hands the runtime back before each reservation, so that transactions run
/// together on one thread take their keys in turn.
struct Interleaved<'a>(&'a dyn CausalLockStore);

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

/// [`KEYS`] reservations of the scene's scope, in ascending key order.
fn ascending(scene: &Scene) -> Vec<Reservation> {
    let mut entries: Vec<Reservation> = scene.files(KEYS).iter().map(reservation).collect();
    entries.sort_by_key(|entry| entry.key);
    entries
}

/// Fails the test unless every outcome is a grant or a confirmed lock: an unconfirmed
/// reservation is for the tiebreak to settle.
fn assert_settled_by_tiebreak(outcomes: &[Result<Chain, ReservationFailure>]) {
    for outcome in outcomes {
        match outcome {
            Ok(_) => {}
            Err(ReservationFailure::Conflict(conflict)) => assert!(
                conflict.holder.confirmed,
                "a conflict with an unconfirmed reservation was left to the caller"
            ),
            Err(ReservationFailure::Store(error)) => panic!("the store failed: {error:?}"),
        }
    }
}

/// Runs `transaction` over `entries` until it holds them all, then confirms and releases them.
/// Between attempts it cancels what it holds, keeping its id.
async fn complete(
    store: &Interleaved<'_>,
    scene: &Scene,
    transaction: TransactionId,
    holder: BranchId,
    entries: &[Reservation],
) {
    let owner: Arc<str> = ALICE.into();
    for _ in 0..ACQUISITION_LIMIT {
        let reserved = reserve_all(
            store,
            transaction,
            holder,
            &owner,
            scene.repository,
            scene.scope,
            entries,
            backoff(),
        )
        .await
        .expect("reserving succeeds");
        let Reserved::Settled { outcomes, held } = reserved else {
            panic!("a transaction gave up");
        };
        assert_settled_by_tiebreak(&outcomes);
        if held.len() == entries.len() {
            let entries: Vec<(Hash, Option<Hash>)> =
                held.iter().map(|(key, _)| (*key, None)).collect();
            let keys: Vec<Hash> = held.iter().map(|(key, _)| *key).collect();
            store.0.confirm(transaction, &entries).await.unwrap();
            store.0.release(holder, Some(ALICE), &keys).await.unwrap();
            return;
        }
        store.0.cancel(transaction, &held).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    panic!("a transaction never held every key");
}

/// Two transactions over the same keys in opposite orders, round after round with either one
/// first, meet on each other's reservations; the older takes every key each round and the newer
/// ends with the older's confirmed locks.
pub async fn tiebreak_two_overlapping_transactions_converge_oldest_winning(harness: &dyn Harness) {
    let store = Interleaved(harness.store());
    let owner: Arc<str> = ALICE.into();
    for round in 0..8 {
        let scene = Scene::new();
        let older_entries = ascending(&scene);
        let mut newer_entries = older_entries.clone();
        newer_entries.reverse();
        let older = TransactionId::now();
        let newer = TransactionId::now();

        let run_older = async {
            let reserved = reserve_all(
                &store,
                older,
                scene.a,
                &owner,
                scene.repository,
                scene.scope,
                &older_entries,
                backoff(),
            )
            .await
            .expect("reserving succeeds");
            if let Reserved::Settled { held, .. } = &reserved {
                let entries: Vec<(Hash, Option<Hash>)> =
                    held.iter().map(|(key, _)| (*key, None)).collect();
                store.0.confirm(older, &entries).await.unwrap();
            }
            reserved
        };
        let run_newer = reserve_all(
            &store,
            newer,
            scene.b,
            &owner,
            scene.repository,
            scene.scope,
            &newer_entries,
            backoff(),
        );
        let (older_reserved, newer_reserved) = if round % 2 == 0 {
            futures::join!(run_older, run_newer)
        } else {
            let (newer_reserved, older_reserved) = futures::join!(run_newer, run_older);
            (older_reserved, newer_reserved)
        };

        let Reserved::Settled { outcomes, held } = older_reserved else {
            panic!("the older transaction gave up in round {round}");
        };
        assert!(outcomes.iter().all(Result::is_ok), "round {round}");
        assert_eq!(held.len(), KEYS);
        let Reserved::Settled { outcomes, held } = newer_reserved.expect("reserving succeeds")
        else {
            panic!("the newer transaction gave up in round {round}");
        };
        assert!(held.is_empty(), "round {round}");
        assert!(outcomes.iter().all(|outcome| matches!(
            outcome,
            Err(ReservationFailure::Conflict(conflict))
                if conflict.holder.transaction == older && conflict.holder.confirmed
        )));
    }
}

/// A transaction whose entries list one key twice reserves it both times, and holds it under one
/// unconfirmed reservation.
pub async fn reserve_all_reserves_a_key_listed_twice(harness: &dyn Harness) {
    let scene = Scene::new();
    let file = scene.file();
    let entry = reservation(&file);
    let transaction = TransactionId::now();

    let reserved = reserve_all(
        harness.store(),
        transaction,
        scene.a,
        &ALICE.into(),
        scene.repository,
        scene.scope,
        &[entry, entry],
        backoff(),
    )
    .await
    .expect("reserving succeeds");

    let Reserved::Settled { outcomes, .. } = reserved else {
        panic!("the transaction gave up");
    };
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Ok(Chain::None))),
        "both entries are reserved: {outcomes:?}"
    );
    let holders = harness.store().holders(&[file.key]).await.unwrap();
    assert!(
        matches!(&holders[..], [Some(lock)] if lock.transaction == transaction && !lock.confirmed)
    );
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

    let reserved = reserve_all(
        store,
        TransactionId::now(),
        scene.a,
        &ALICE.into(),
        scene.repository,
        scene.scope,
        &[
            reservation(&chained),
            reservation(&pending),
            reservation(&fresh),
        ],
        backoff(),
    )
    .await
    .expect("reserving succeeds");

    let Reserved::Settled { held, .. } = reserved else {
        panic!("the transaction gave up");
    };
    assert_eq!(
        held,
        [(chained.key, true), (pending.key, true), (fresh.key, false)]
    );
}

/// A transaction that meets a newer transaction's reservation and runs out of backoff while it
/// waits cancels what it holds and gives up, leaving the newer reservation in place.
pub async fn reserve_all_gives_up_holding_nothing_once_its_backoff_runs_out(harness: &dyn Harness) {
    let scene = Scene::new();
    let [k1, k2] = [scene.file(), scene.file()];
    let older = TransactionId::now();
    let newer = TransactionId::now();
    reserve(harness, &scene, newer, scene.b, ALICE, &[k2]).await;

    let reserved = reserve_all(
        harness.store(),
        older,
        scene.a,
        &ALICE.into(),
        scene.repository,
        scene.scope,
        &[reservation(&k1), reservation(&k2)],
        lore_base::retry::retry(1, 1, 1),
    )
    .await
    .expect("reserving succeeds");

    assert!(matches!(reserved, Reserved::GaveUp), "{reserved:?}");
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
    let store = Interleaved(harness.store());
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

    futures::future::join_all(racers.iter().rev().map(|(transaction, holder, entries)| {
        complete(&store, &scene, *transaction, *holder, entries)
    }))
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
