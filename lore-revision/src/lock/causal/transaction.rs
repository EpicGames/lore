// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! One transaction's reservations, run to an outcome under the oldest-wins tiebreak.
//!
//! Two transactions that meet on a key's unconfirmed reservation settle it by age: the newer
//! cancels everything it holds and starts again after a randomized backoff, under the same id,
//! and the older waits and retries the key it met, keeping what it holds. Ids are time ordered
//! and assigned by the server, so the oldest transaction wins every meeting and none starves.
//! Entries in ascending key order bound the work a yield throws away.

use std::sync::Arc;

use lore_base::retry::Retry;
use lore_base::types::Context;

use super::CausalLockStore;
use super::Chain;
use super::Reservation;
use super::ReservationConflict;
use super::ReservationFailure;
use super::TransactionId;
use crate::lock::LockError;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;

/// The first backoff between two attempts by default, in milliseconds.
pub const DEFAULT_BACKOFF_START_MS: u64 = 10;

/// The longest backoff between two attempts by default, in milliseconds.
pub const DEFAULT_BACKOFF_MAX_MS: u64 = 500;

/// How many backoffs a transaction takes by default before it gives up.
pub const DEFAULT_BACKOFF_LIMIT: usize = 1_000;

/// The backoff of a transaction with the default bounds, which spreads each wait across half of
/// itself either way, by no more than 100 milliseconds.
pub fn default_backoff() -> Retry {
    lore_base::retry::retry(
        DEFAULT_BACKOFF_START_MS,
        DEFAULT_BACKOFF_MAX_MS,
        DEFAULT_BACKOFF_LIMIT,
    )
}

/// How a transaction's reservations ended.
#[derive(Debug)]
pub enum Reserved {
    /// Every entry has an outcome.
    Settled {
        /// One outcome per entry, in order: the key's chain where it was reserved, and otherwise
        /// the confirmed lock that holds it or the store's failure.
        outcomes: Vec<Result<Chain, ReservationFailure>>,
        /// The keys the transaction reserved, each with whether its reservation found a chain or
        /// a pending mark, which the caller confirms or cancels, as [`CausalLockStore::cancel`]
        /// takes them. A key whose reservation lapsed during a wait isn't confirmed, as
        /// [`CausalLockStore::confirm`] reports.
        held: Vec<(Hash, bool)>,
    },
    /// The backoff ran out before every entry had an outcome. The transaction holds nothing.
    GaveUp,
}

/// The store calls [`reserve_all`] makes, with futures whose type each store names, so a store
/// called by its own type reserves each key without a boxed future.
pub trait Reserve: Sync {
    /// Reserves one key, as [`CausalLockStore::reserve_one`] describes.
    fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &'a Reservation,
    ) -> impl Future<Output = Result<Chain, ReservationFailure>> + Send + 'a;

    /// Drops reservations, as [`CausalLockStore::cancel`] describes.
    fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a;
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

/// What one attempt at a key decides.
enum Step {
    /// The key has its outcome; go on to the next.
    Next(Result<Chain, ReservationFailure>),
    /// An older transaction holds the key unconfirmed: cancel everything and start again.
    Yield,
    /// A newer transaction holds the key unconfirmed: wait and retry the key.
    Wait,
}

/// The step the outcome of reserving one key under `transaction` decides.
fn step(transaction: TransactionId, outcome: Result<Chain, ReservationFailure>) -> Step {
    match outcome {
        Err(ReservationFailure::Conflict(conflict)) => match contender(&conflict) {
            Some(holder) if holder < transaction => Step::Yield,
            Some(_newer) => Step::Wait,
            None => Step::Next(Err(ReservationFailure::Conflict(conflict))),
        },
        other => Step::Next(other),
    }
}

/// The transaction behind `conflict` where it is an unconfirmed reservation, which the tiebreak
/// settles, and `None` where the conflict is final. The reservation is another transaction's:
/// a key the transaction holds unconfirmed itself is reserved again, not a conflict.
fn contender(conflict: &ReservationConflict) -> Option<TransactionId> {
    let holder = &conflict.holder;
    (!holder.confirmed).then_some(holder.transaction)
}

/// Cancels the keys `transaction` holds, with no store call where it holds none.
async fn cancel_held<S: Reserve + ?Sized>(
    store: &S,
    transaction: TransactionId,
    held: &[(Hash, bool)],
) -> Result<(), LockError> {
    if held.is_empty() {
        return Ok(());
    }
    store.cancel(transaction, held).await
}

/// Reserves `entries`, whose keys are in `scope` of `repository`, for `holder` and `owner` under
/// `transaction`, one key at a time in the order given, settling each meeting with another
/// transaction's unconfirmed reservation by the oldest-wins tiebreak. A confirmed, unexpired lock
/// is the entry's outcome, a conflict the caller decides on, and the transaction doesn't yield for
/// it.
///
/// Each yield and each wait takes one backoff from `backoff`. Once it has none left, the
/// transaction cancels what it holds and gives up. It keeps at most one outcome and one held key
/// per entry, and reserves one key per store call, so that it reserves no key past one where it
/// yields or waits.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn, clippy::too_many_arguments)]
pub fn reserve_all<'a, S: Reserve + ?Sized>(
    store: &'a S,
    transaction: TransactionId,
    holder: BranchId,
    owner: &'a Arc<str>,
    repository: RepositoryId,
    scope: Context,
    entries: &'a [Reservation],
    mut backoff: Retry,
) -> impl Future<Output = Result<Reserved, LockError>> + Send + 'a {
    async move {
        let mut outcomes = Vec::with_capacity(entries.len());
        let mut held = Vec::with_capacity(entries.len());
        while outcomes.len() < entries.len() {
            let entry = &entries[outcomes.len()];
            let outcome = store
                .reserve_one(transaction, holder, owner, repository, scope, entry)
                .await;
            let start_again = match step(transaction, outcome) {
                Step::Next(outcome) => {
                    if let Ok(chain) = &outcome {
                        held.push((entry.key, *chain != Chain::None));
                    }
                    outcomes.push(outcome);
                    continue;
                }
                Step::Yield => true,
                Step::Wait => false,
            };
            if start_again {
                cancel_held(store, transaction, &held).await?;
                held.clear();
                outcomes.clear();
            }
            if !backoff.wait().await {
                cancel_held(store, transaction, &held).await?;
                return Ok(Reserved::GaveUp);
            }
        }
        Ok(Reserved::Settled { outcomes, held })
    }
}
