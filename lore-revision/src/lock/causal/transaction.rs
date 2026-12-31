// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! One transaction's reservations, run to an outcome under the oldest-wins tiebreak.
//!
//! Two transactions that meet on a key's unconfirmed reservation settle it by age: the newer
//! cancels everything it holds and starts again after a randomized backoff, under the same id,
//! and the older waits and retries the key it met, keeping what it holds. Ids are time ordered
//! and assigned by the server, so the oldest transaction wins every meeting and none starves.
//! Entries in one order that every two overlapping transactions share, the acquisition's file-id
//! order, bound the work a yield throws away. A transaction that brings a held lock into the store
//! ([`TransactionId::for_held_lock`]) is waited for whatever its age: its id is as old as its lock,
//! and it reserves one key alone, for a moment. A transaction whose conflicts are final
//! ([`Transaction::with_final_conflicts`]) settles no meeting: another transaction's reservation is
//! its entry's outcome, as a confirmed lock is.
//!
//! Reservations run in the order of the entries through a window of [`IN_FLIGHT`] entries,
//! starting at the first entry without an outcome. The window moves on as each outcome arrives,
//! so a transaction reserves at most `IN_FLIGHT - 1` keys past a key where it yields or waits.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::hash::Hash as _;
use std::hash::Hasher;
use std::pin::Pin;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lore_base::cancellation::check_cancelled;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_base::retry::Retry;
use lore_base::types::Context;
use lore_error_set::prelude::*;
use pin_project::pin_project;
use tokio::time::Instant;
use tokio::time::Sleep;

use super::Chain;
use super::IN_FLIGHT;
use super::Lease;
use super::Reservation;
use super::ReservationConflict;
use super::ReservationFailure;
use super::TransactionId;
use crate::errors::Cancelled;
use crate::errors::InvalidArguments;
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

/// How far inside the reservation lease a transaction's deadline ends, in milliseconds.
///
/// A reservation lapses one lease after it was written, and a lapsed reservation can't be
/// confirmed. The deadline stops a transaction starting reservations, and reservations in flight
/// at the deadline still finish, each within the store's back-off ladder. On a server the ladder
/// sends a write up to ten times, a shed or timed-out attempt included, with nine waits between
/// them of about 5.5 seconds in all, up to about 8.3 seconds with their jitter, and each attempt
/// takes up to the store call's operation budget, 5 seconds by default on `DynamoDB`: about 58
/// seconds for a write whose every attempt times out. A transaction whose last outcome arrives
/// less than `DEADLINE_MARGIN_MS - CONFIRM_MARGIN_MS` past its deadline settles, leaving at least
/// [`CONFIRM_MARGIN_MS`] before its first reservation lapses under [`Bounds::within`] a lease
/// longer than this margin; one whose last outcome arrives at or after that gives up as at its
/// deadline.
pub const DEADLINE_MARGIN_MS: u64 = 10_000;

/// How far inside the reservation lease, counted from the start of its first call, a transaction
/// can still settle, in milliseconds: one store call's default operation budget, so a transaction
/// that settles leaves its confirm one store call's full budget.
pub const CONFIRM_MARGIN_MS: u64 = 5_000;

/// How long past its deadline a transaction can still settle.
const SETTLE_GRACE: Duration = Duration::from_millis(DEADLINE_MARGIN_MS - CONFIRM_MARGIN_MS);

/// The backoff of a transaction with the default bounds, which spreads each wait across half of
/// itself either way, by no more than 100 milliseconds.
pub fn default_backoff() -> Retry {
    lore_base::retry::retry(
        DEFAULT_BACKOFF_START_MS,
        DEFAULT_BACKOFF_MAX_MS,
        DEFAULT_BACKOFF_LIMIT,
    )
}

/// How long a transaction goes on before it gives up.
#[derive(Clone)]
pub struct Bounds {
    /// The backoffs of its yields and waits: each takes one.
    pub backoff: Retry,
    /// How long it reserves, from the start of its first call of [`reserve_all`].
    pub deadline: Duration,
}

impl Bounds {
    /// [`default_backoff`], and a deadline [`DEADLINE_MARGIN_MS`] inside `lease`'s reservation
    /// lease, the lease of the store the transaction reserves in.
    pub fn within(lease: &Lease) -> Self {
        Self {
            backoff: default_backoff(),
            deadline: Duration::from_millis(
                lease.reservation_ms.saturating_sub(DEADLINE_MARGIN_MS),
            ),
        }
    }
}

impl Default for Bounds {
    /// The bounds [`within`](Self::within) the default lease.
    fn default() -> Self {
        Self::within(&Lease::default())
    }
}

/// How a call of [`reserve_all`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserved {
    /// Every entry has an outcome. [`Transaction::held`] lists the keys the transaction holds.
    Settled,
    /// The transaction gave up without settling, and holds nothing. An outcome
    /// delivered as a reservation in an attempt before it gave up is stale: its key isn't held.
    GaveUp(GaveUp),
}

/// Why a transaction gave up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaveUp {
    /// Its backoff ran out.
    Backoff,
    /// Its deadline passed.
    Deadline,
}

/// What a transaction keeps of one entry between its outcomes, in one byte. Each state that
/// follows an answered reservation of a key the store may hold for the transaction has a `Chain`
/// form, where that reservation found a chain or a pending mark, as [`CausalLockStore::cancel`]
/// takes it; any other key the store may hold is cancelled as one whose reservation found neither.
///
/// [`cancel`] lists the key of each entry in a state where the store may hold it, and only those.
/// [`Transaction::held`] lists the keys in `Reserved`, where the store answered that the
/// transaction holds the key and no cancel of it has started since. An event leaves an entry's
/// hold as follows:
///
/// | Hold | Queued | Unstarted | Applied | Lock | Tiebreak | Store failure | Cancel starts |
/// | --- | --- | --- | --- | --- | --- | --- | --- |
/// | `Undecided` | `InFlight` | | | | | | `Undecided` |
/// | `InFlight` | `Unsettled` | `Undecided` | `Reserved` | `Decided` | `Undecided` | `Failed` | `Unsettled` |
/// | `Unsettled` | `Unsettled` | `Unsettled` | `Reserved` | `Decided` | `Undecided` | `Failed` | `Unsettled` |
/// | `Decided` | | | | | | | `Decided` |
/// | `Reserved`, `Failed` | | | | | | | `Unsettled` |
///
/// The store answers a reservation with the key's chain where it applied, and otherwise with a
/// confirmed lock, with another transaction's unconfirmed reservation, which the tiebreak settles,
/// or which counts as a lock in a transaction whose conflicts are final
/// ([`Transaction::with_final_conflicts`]), or with a store failure. The hold changes once the
/// answer's delivery returns, and at once for a tiebreak, which isn't delivered. A key's
/// found-chain bit is kept from `Reserved` through `Unsettled` and `Failed`. An entry is queued
/// only from `Undecided`, `InFlight` or `Unsettled`, and is `InFlight` when queued only where a
/// dropped call left it so. A cancel that succeeds leaves every hold `Undecided`; one that fails or
/// is dropped, and a dropped call, leave each hold as it is.
///
/// [`CausalLockStore::cancel`]: super::CausalLockStore::cancel
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// The entry has no outcome in the current attempt, and no reservation of its key for the
    /// transaction is left to cancel.
    Undecided,
    /// The entry's reservation is queued or in flight, or its outcome is being delivered, or was
    /// when a call was dropped.
    InFlight,
    /// The entry's delivered outcome is a conflict, which the store answered in place of a
    /// reservation.
    Decided,
    /// The transaction holds the entry's key: the store answered its reservation with
    /// [`Chain::None`], and no cancel has started since.
    Reserved,
    /// [`Self::Reserved`], where the store answered with a chain or a pending mark.
    ReservedChain,
    /// The entry has no outcome in the current attempt, and the store may hold its key: a cancel
    /// of it started and failed or was dropped, or its reservation was in flight when an earlier
    /// call was dropped and it is queued again.
    Unsettled,
    /// [`Self::Unsettled`], where the key's reservation found a chain or a pending mark.
    UnsettledChain,
    /// The entry's delivered outcome is a store failure, which may follow a write the store
    /// applied: its back-off ladder sends a timed-out write again as it sends a shed one.
    Failed,
    /// [`Self::Failed`], where an earlier reservation of the key found a chain or a pending mark.
    FailedChain,
}

impl Hold {
    /// Whether the entry has its outcome in the current attempt, delivered.
    fn is_decided(self) -> bool {
        matches!(
            self,
            Self::Decided | Self::Reserved | Self::ReservedChain | Self::Failed | Self::FailedChain
        )
    }

    /// Whether the transaction holds the entry's key, with whether its reservation found a chain
    /// or a pending mark: `None` where it doesn't.
    fn held(self) -> Option<bool> {
        match self {
            Self::Reserved => Some(false),
            Self::ReservedChain => Some(true),
            _ => None,
        }
    }

    /// Whether the store may hold the entry's key for the transaction although the transaction
    /// doesn't hold it, with whether its reservation found a chain or a pending mark, as a cancel
    /// drops it: `None` where the transaction holds the key, or the store can't.
    fn unheld(self) -> Option<bool> {
        match self {
            Self::Reserved | Self::ReservedChain => None,
            hold => hold.cancelled(),
        }
    }

    /// Whether the store may hold the entry's key for the transaction, with whether its
    /// reservation found a chain or a pending mark, as a cancel drops it: `None` where it doesn't.
    fn cancelled(self) -> Option<bool> {
        match self {
            Self::Undecided | Self::Decided => None,
            Self::InFlight | Self::Reserved | Self::Unsettled | Self::Failed => Some(false),
            Self::ReservedChain | Self::UnsettledChain | Self::FailedChain => Some(true),
        }
    }

    /// The hold of an entry whose key the store may hold, where it has no outcome: `Unsettled`,
    /// keeping whether the reservation found a chain.
    fn unsettled(self) -> Self {
        match self.cancelled() {
            Some(false) => Self::Unsettled,
            Some(true) => Self::UnsettledChain,
            None => self,
        }
    }

    /// The hold of an entry whose reservation is queued.
    fn queued(self) -> Self {
        match self {
            Self::Undecided => Self::InFlight,
            hold => hold.unsettled(),
        }
    }

    /// The hold of an entry whose queued reservation never started.
    fn unstarted(self) -> Self {
        match self {
            Self::InFlight => Self::Undecided,
            hold => hold,
        }
    }

    /// The hold of an entry whose reservation was answered with `outcome`.
    fn answered(self, outcome: &Result<Chain, ReservationFailure>) -> Self {
        match outcome {
            Ok(Chain::None) => Self::Reserved,
            Ok(_) => Self::ReservedChain,
            Err(ReservationFailure::Conflict(_)) => Self::Decided,
            Err(ReservationFailure::Store(_)) if self == Self::UnsettledChain => Self::FailedChain,
            Err(ReservationFailure::Store(_)) => Self::Failed,
        }
    }
}

/// One transaction: who it reserves for, how long it goes on, and what it keeps per entry across
/// calls of [`reserve_all`].
///
/// Per entry it keeps its one-byte [`Hold`] and the eight-byte fingerprint of the outcome it last
/// delivered, not the outcome. Its caller keeps the entries.
pub struct Transaction {
    /// The transaction's id.
    pub id: TransactionId,
    /// The branch it reserves for.
    pub holder: BranchId,
    /// The user it reserves for.
    pub owner: Arc<str>,
    /// The repository its keys are in.
    pub repository: RepositoryId,
    /// The scope its keys are in.
    pub scope: Context,
    backoff: Retry,
    deadline: Duration,
    ends_at: Option<Instant>,
    holds: Vec<Hold>,
    undecided: usize,
    delivered: Vec<u64>,
    fingerprints: RandomState,
    /// Whether [`cancel`] dropped keys the transaction held since [`Self::take_dropped`] last
    /// answered.
    dropped: bool,
    /// Whether another transaction's unconfirmed reservation is its entry's outcome
    /// ([`Self::with_final_conflicts`]).
    final_conflicts: bool,
}

impl Transaction {
    /// A transaction that holds nothing yet.
    pub fn new(
        id: TransactionId,
        holder: BranchId,
        owner: Arc<str>,
        repository: RepositoryId,
        scope: Context,
        bounds: Bounds,
    ) -> Self {
        Self {
            id,
            holder,
            owner,
            repository,
            scope,
            backoff: bounds.backoff,
            deadline: bounds.deadline,
            ends_at: None,
            holds: Vec::new(),
            undecided: 0,
            delivered: Vec::new(),
            fingerprints: RandomState::new(),
            dropped: false,
            final_conflicts: false,
        }
    }

    /// The transaction, ending at `ends_at` rather than its bounds' deadline after its first call of
    /// [`reserve_all`].
    pub fn ending_at(mut self, ends_at: Instant) -> Self {
        self.ends_at = Some(ends_at);
        self
    }

    /// Until when the transaction can settle, and each of its reservations has at least
    /// [`CONFIRM_MARGIN_MS`] left, so that a confirm still has one store call's full budget, where its
    /// deadline is [`DEADLINE_MARGIN_MS`] inside a reservation lease that begins no later than its
    /// first reservation. `None` before its first call of [`reserve_all`], unless it was given its end
    /// ([`Self::ending_at`]).
    pub fn confirms_until(&self) -> Option<Instant> {
        self.ends_at.map(|ends_at| ends_at + SETTLE_GRACE)
    }

    /// The transaction, with another transaction's unconfirmed reservation of a key as that key's
    /// outcome, as a confirmed lock is: it never yields and never waits, so it delivers each
    /// entry's outcome once. For a transaction that keeps no reservation, which has none to give up
    /// or to wait for.
    pub fn with_final_conflicts(mut self) -> Self {
        self.final_conflicts = true;
        self
    }

    /// Whether a cancel dropped keys the transaction held, as a yield's or a give-up's does, since
    /// this last answered, and forgets it.
    pub fn take_dropped(&mut self) -> bool {
        std::mem::take(&mut self.dropped)
    }

    /// The entries of `entries`, the entries of its last call of [`reserve_all`], whose keys the
    /// transaction holds, in the order given: each entry's index in `entries`, with its key and
    /// whether its reservation found a chain or a pending mark, as [`CausalLockStore::cancel`]
    /// takes them.
    ///
    /// [`CausalLockStore::cancel`]: super::CausalLockStore::cancel
    pub fn held<'a>(
        &'a self,
        entries: &'a [Reservation],
    ) -> impl Iterator<Item = (usize, (Hash, bool))> + 'a {
        self.keys(entries, Hold::held)
    }

    /// The entries of `entries`, the entries of its last call of [`reserve_all`], whose keys the
    /// store may hold for the transaction although the transaction doesn't hold them, in the order
    /// given: a reservation in flight or unsettled, or one the store answered with a failure, which
    /// may follow a write it applied. Each comes with its index in `entries`, its key and whether
    /// its reservation found a chain or a pending mark, as [`CausalLockStore::cancel`] takes them.
    /// With [`Self::held`], it lists every key [`cancel`] drops.
    ///
    /// One pass over the entries' holds, and no allocation.
    pub fn unheld<'a>(
        &'a self,
        entries: &'a [Reservation],
    ) -> impl Iterator<Item = (usize, (Hash, bool))> + 'a {
        self.keys(entries, Hold::unheld)
    }

    /// The keys of `entries`, each with its entry's index and what `chosen` answers of what the
    /// transaction keeps of it, where it answers anything.
    fn keys<'a>(
        &'a self,
        entries: &'a [Reservation],
        chosen: fn(Hold) -> Option<bool>,
    ) -> impl Iterator<Item = (usize, (Hash, bool))> + 'a {
        self.holds
            .iter()
            .zip(entries)
            .enumerate()
            .filter_map(move |(index, (hold, entry))| {
                chosen(*hold).map(|found| (index, (entry.key, found)))
            })
    }

    /// The heap bytes the transaction keeps for its entries, its lists' capacities.
    #[cfg(feature = "test-util")]
    pub fn entry_bytes(&self) -> usize {
        self.holds.capacity() * size_of::<Hold>() + self.delivered.capacity() * size_of::<u64>()
    }

    /// Fails as invalid arguments where `entries` are fewer than the entries of the transaction's
    /// earlier calls, which a call goes on from.
    fn covers(&self, entries: &[Reservation]) -> Result<(), LockError> {
        if entries.len() < self.holds.len() {
            return Err(InvalidArguments {
                reason: "a transaction's entries go on from those of its earlier calls".into(),
            }
            .into());
        }
        Ok(())
    }
}

/// The store calls [`reserve_all`] makes, with futures whose type each store names, so a store
/// called by its own type reserves each key without a boxed future.
pub trait Reserve: Sync {
    /// Reserves one key, as [`CausalLockStore::reserve_one`] describes. The future calls the store
    /// only once polled: [`reserve_all`] relies on it to start no reservation once it stops.
    ///
    /// [`CausalLockStore::reserve_one`]: super::CausalLockStore::reserve_one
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
    ///
    /// [`CausalLockStore::cancel`]: super::CausalLockStore::cancel
    fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a;
}

/// What one attempt at a key decides.
enum Step {
    /// The key has its outcome.
    Next(Result<Chain, ReservationFailure>),
    /// Another transaction holds the key unconfirmed, and the tiebreak settles it by `Age`.
    Met(Box<ReservationConflict>, Age),
}

/// The age of the transaction a key's reservation meets, against the transaction's own.
enum Age {
    /// Older: the transaction cancels everything and starts again.
    Older,
    /// Newer, or one that brings a held lock into the store: the transaction waits and retries the
    /// key.
    Newer,
}

/// The step the outcome of reserving one key under `transaction` decides.
fn step(transaction: TransactionId, outcome: Result<Chain, ReservationFailure>) -> Step {
    match outcome {
        Err(ReservationFailure::Conflict(conflict)) => match contender(&conflict) {
            Some(holder) if holder < transaction && !holder.is_for_held_lock() => {
                Step::Met(conflict, Age::Older)
            }
            Some(_newer) => Step::Met(conflict, Age::Newer),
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

/// Why an attempt stopped without settling.
#[derive(Clone, Copy)]
enum Stop {
    /// An older transaction holds a key unconfirmed, and the transaction yields to it.
    Yield,
    /// The transaction ends.
    End(End),
}

/// Why a transaction ends without settling.
#[derive(Clone, Copy)]
enum End {
    /// The call was cancelled.
    Cancelled,
    /// The transaction gives up.
    GaveUp(GaveUp),
}

/// The tiebreak conflicts of the current attempt: each entry's last meeting with another
/// transaction's unconfirmed reservation that has no outcome since. At most one per entry of the
/// window, so at most [`IN_FLIGHT`].
type Conflicts = Vec<(usize, Box<ReservationConflict>)>;

/// Records `conflict` as the tiebreak conflict of entry `index`, in place of an earlier one.
fn record_conflict(conflicts: &mut Conflicts, index: usize, conflict: Box<ReservationConflict>) {
    match conflicts.iter_mut().find(|(at, _)| *at == index) {
        Some(recorded) => recorded.1 = conflict,
        None => conflicts.push((index, conflict)),
    }
}

/// A fingerprint of `outcome` that two outcomes share where they carry the same chain, or the
/// same holder branch, user, transaction and confirmation and the same chain, or a store failure
/// of the same code. It is never 0, which marks an entry with no outcome delivered.
///
/// It is keyed by `fingerprints`, so outcomes a client chooses can't be made to collide.
fn fingerprint(fingerprints: &RandomState, outcome: &Result<Chain, ReservationFailure>) -> u64 {
    let mut state = fingerprints.build_hasher();
    match outcome {
        Ok(chain) => {
            state.write_u8(0);
            chain.hash(&mut state);
        }
        Err(ReservationFailure::Conflict(conflict)) => {
            let holder = &conflict.holder;
            state.write_u8(1);
            holder.branch.hash(&mut state);
            holder.owner.hash(&mut state);
            holder.transaction.hash(&mut state);
            holder.confirmed.hash(&mut state);
            conflict.chain.hash(&mut state);
        }
        Err(ReservationFailure::Store(error)) => {
            state.write_u8(2);
            state.write_i32(error.ffi_code());
        }
    }
    state.finish().max(1)
}

/// Hands `outcome` to `deliver` as entry `index`'s where it differs from the outcome the entry
/// last delivered, `delivered`, by [`fingerprint`], and records it in `delivered` once `deliver`'s
/// future has returned.
///
/// Not an `async fn`, which would hold `fingerprints` and the outcome across the delivery: the
/// outcome moves into `deliver`'s future when this is called.
#[allow(clippy::manual_async_fn)]
fn deliver_changed<'a, D, F>(
    deliver: &'a mut D,
    fingerprints: &RandomState,
    delivered: &'a mut u64,
    index: usize,
    outcome: Result<Chain, ReservationFailure>,
) -> impl Future<Output = ()> + 'a
where
    D: FnMut(usize, Result<Chain, ReservationFailure>) -> F,
    F: Future<Output = ()> + 'a,
{
    let fingerprint = fingerprint(fingerprints, &outcome);
    let delivering = (*delivered != fingerprint).then(|| deliver(index, outcome));
    async move {
        if let Some(delivering) = delivering {
            delivering.await;
            *delivered = fingerprint;
        }
    }
}

/// Cancels each key of `entries`, the entries of `transaction`'s last call of [`reserve_all`],
/// that the store may hold for it, as [`Hold`] lists them, then marks every entry undecided, with
/// no store call where there is none: the end of a transaction that doesn't confirm, and the
/// rollback of a yield. Before the store's cancel starts, each of those keys is marked unsettled,
/// as the store may drop some keys and not others: where the cancel fails or is dropped, the
/// transaction holds none of them, a later cancel drops them, and a later call of [`reserve_all`]
/// reserves them again. The store leaves a lock the transaction confirmed as it is.
///
/// It runs to its end under a cancel. Per call it makes one pass over the holds to count the keys
/// the store takes, and one allocation of exactly that many.
/// It fails as invalid arguments, and cancels nothing, where `entries` are fewer than those of the
/// last call.
pub async fn cancel<S: Reserve + ?Sized>(
    store: &S,
    transaction: &mut Transaction,
    entries: &[Reservation],
) -> Result<(), LockError> {
    transaction.covers(entries)?;
    let count = transaction
        .holds
        .iter()
        .filter(|hold| hold.cancelled().is_some())
        .count();
    let mut keys = Vec::with_capacity(count);
    for (hold, entry) in transaction.holds.iter_mut().zip(entries) {
        if let Some(found_chain) = hold.cancelled() {
            keys.push((entry.key, found_chain));
            *hold = hold.unsettled();
        }
    }
    transaction.undecided = 0;
    if !keys.is_empty() {
        let _rollback = no_cancel();
        store.cancel(transaction.id, &keys).await?;
        transaction.dropped = true;
    }
    transaction.holds.fill(Hold::Undecided);
    Ok(())
}

/// Reserves `entries` for `transaction`, whose keys are in its scope of its repository, in the
/// order given: the acquisition's file-id order, which every transaction that can overlap it
/// shares. Calls `deliver` with each entry's index and outcome, which it takes, as the outcome is
/// decided: the key's chain where it was reserved, and otherwise the confirmed lock that holds it,
/// another transaction's reservation of it where the transaction's conflicts are final
/// ([`Transaction::with_final_conflicts`]), or the store's failure. A confirmed, unexpired lock is
/// the entry's outcome, a conflict the caller decides on, and the transaction doesn't yield for it.
/// A reservation the store still sheds once its back-off ladder runs out is the entry's
/// [`SlowDown`](crate::errors::SlowDown) failure. An entry whose reservation fails in the store
/// isn't held, and [`cancel`] drops its key, which the store may have reserved all the same.
///
/// `entries` starts with the entries of the transaction's earlier calls, which it doesn't reserve
/// again, and goes on with entries it reserves now, so a caller can reserve its entries as they
/// arrive. A call settles once every entry has an outcome. Entries that name one key more than
/// once carry the same grant: the window reserves them concurrently, and the store rewrites a
/// transaction's own reservation of a key, in no set order. An acquisition's entries name distinct
/// keys, as its file ids ascend strictly.
///
/// Reservations run through a window of [`IN_FLIGHT`] entries from the first entry with no outcome,
/// so the transaction reserves at most `IN_FLIGHT - 1` keys past one it yields or waits on. Each
/// meeting with another transaction's unconfirmed reservation is settled by the oldest-wins
/// tiebreak, except in a transaction whose conflicts are final, and with one that brings a held lock
/// into the store ([`TransactionId::for_held_lock`]), which it waits for. A yield cancels what the
/// transaction holds and, after a backoff, reserves every entry again from the first under the same
/// id. Where the retry changes an entry's outcome, `deliver` is called with its new outcome, which
/// replaces the one delivered before; an unchanged outcome isn't delivered again. The transaction
/// awaits each call of `deliver` before it reads another reservation's answer, starts another
/// reservation or checks its deadline, so a caller that holds a delivery back delays all three.
///
/// Each yield takes one backoff, and so does each round of waits: entries that wait at the same
/// time retry together. Once the backoff runs out, or once the deadline, counted from the start of
/// the transaction's first call or given as its end ([`Transaction::ending_at`]), passes while an
/// entry has no outcome, the transaction cancels what it holds, delivers each entry still waiting
/// on, or yielded to, another transaction's reservation as that conflict, which names its holder,
/// and gives up.
///
/// The deadline stops only reservations the transaction would start: where those in flight give
/// every entry its outcome, the call settles, unless the last outcome arrives
/// `DEADLINE_MARGIN_MS - CONFIRM_MARGIN_MS` or more past the deadline, when the transaction gives
/// up as at its deadline, since its first reservation may lapse before the caller confirms it.
///
/// It checks for cancellation each time it queues reservations, at each reservation's first poll,
/// once none is in flight, and, when it gives up, after its rollback and after each conflict it
/// delivers; once cancelled it starts none, waits for those in flight, cancels what it holds and
/// fails with [`Cancelled`](crate::errors::Cancelled), whatever else stopped it. A reservation
/// starts at its first poll, before which it calls no store, unless its attempt has stopped, its
/// call is cancelled or its deadline has passed by then: one the window holds unpolled when the
/// transaction stops never starts. Where a cancel fails, the call fails with it, and the keys it
/// was cancelling are left to [`cancel`] and to a later call, which reserves them again.
///
/// Where the call is dropped part way, each entry whose reservation was queued or in flight, or
/// whose outcome was being delivered, stays in [`cancel`]'s list with the keys the transaction
/// holds, and a later call reserves again only the entries without a delivered outcome, leaving
/// such a key in that list until the store answers its reservation. A store write already sent when
/// the call is dropped may apply after a later cancel: its reservation lapses with its lease.
///
/// Allocates once per reservation, for its place in the window, besides what the store's call
/// allocates, the list of keys at each cancel, and the lists of the waits and conflicts of
/// an attempt that meets another transaction's reservation, and while entries wait on a newer
/// transaction, the cancellation wait of each wait of the window. Checks for a stop once per
/// reservation at its first poll, and once per outcome before it queues more: each a cancellation
/// check and a clock read. Polling the window checks nothing.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn reserve_all<'a, S, D, F>(
    store: &'a S,
    transaction: &'a mut Transaction,
    entries: &'a [Reservation],
    mut deliver: D,
) -> impl Future<Output = Result<Reserved, LockError>> + Send + 'a
where
    S: Reserve + ?Sized,
    D: FnMut(usize, Result<Chain, ReservationFailure>) -> F + Send + 'a,
    F: Future<Output = ()> + Send,
{
    async move {
        transaction.covers(entries)?;
        transaction.holds.resize(entries.len(), Hold::Undecided);
        transaction.delivered.resize(entries.len(), 0);
        let deadline = transaction.deadline;
        let signal = StopSignal::until(
            *transaction
                .ends_at
                .get_or_insert_with(|| Instant::now() + deadline),
        );
        let mut conflicts = Conflicts::new();
        loop {
            let stop = attempt(
                store,
                transaction,
                entries,
                &signal,
                &mut deliver,
                &mut conflicts,
            )
            .await;
            let end = match stop {
                None => return Ok(Reserved::Settled),
                Some(Stop::Yield) => {
                    cancel(store, transaction, entries).await?;
                    let Some(end) = back_off(&mut transaction.backoff, signal.ends_at).await else {
                        conflicts.clear();
                        signal.restart();
                        continue;
                    };
                    end
                }
                Some(Stop::End(end)) => end,
            };
            return end_transaction(
                store,
                transaction,
                entries,
                &mut deliver,
                &mut conflicts,
                end,
            )
            .await;
        }
    }
}

/// Ends `transaction` without settling, for `end`: cancels what it
/// holds, then fails as cancelled, or delivers each entry's tiebreak conflict in `conflicts`,
/// which names its holder, and gives up. A transaction that gives up checks for cancellation after
/// its rollback and after each delivery, and fails as cancelled once cancelled.
async fn end_transaction<S, D, F>(
    store: &S,
    transaction: &mut Transaction,
    entries: &[Reservation],
    deliver: &mut D,
    conflicts: &mut Conflicts,
    end: End,
) -> Result<Reserved, LockError>
where
    S: Reserve + ?Sized,
    D: FnMut(usize, Result<Chain, ReservationFailure>) -> F,
    F: Future<Output = ()>,
{
    cancel(store, transaction, entries).await?;
    let End::GaveUp(gave_up) = end else {
        return Err(Cancelled.into());
    };
    for (index, conflict) in conflicts.drain(..) {
        check_cancelled()?;
        let outcome = Err(ReservationFailure::Conflict(conflict));
        deliver_changed(
            deliver,
            &transaction.fingerprints,
            &mut transaction.delivered[index],
            index,
            outcome,
        )
        .await;
    }
    check_cancelled()?;
    Ok(Reserved::GaveUp(gave_up))
}

/// The next backoff from `backoff`, or the end of a transaction whose backoff has run out.
fn next_backoff(backoff: &mut Retry) -> Result<Duration, End> {
    backoff.next_interval().ok_or(End::GaveUp(GaveUp::Backoff))
}

/// Takes one backoff from `backoff` and waits it out, no later than `ends_at` and no later than a
/// cancel. Returns why the transaction ends instead of starting again, if it does.
async fn back_off(backoff: &mut Retry, ends_at: Instant) -> Option<End> {
    let interval = match next_backoff(backoff) {
        Ok(interval) => interval,
        Err(end) => return Some(end),
    };
    let sleep = tokio::time::sleep_until((Instant::now() + interval).min(ends_at));
    if unless_cancelled(sleep).await.is_err() {
        return Some(End::Cancelled);
    }
    (Instant::now() >= ends_at).then_some(End::GaveUp(GaveUp::Deadline))
}

/// One attempt at the entries of `transaction` that have no outcome, as [`reserve_all`] describes,
/// until each has one or the attempt stops. Records each outcome in the entry's hold once it is
/// delivered, and each tiebreak conflict in `conflicts`, which a transaction whose conflicts are
/// final has none of: a conflict with an older transaction stops the attempt as a yield, and one
/// with a newer transaction, or with one that brings a held lock into the store, has the entry wait
/// for the window's retry, which stops the attempt where the backoff has run out. Returns why it
/// stopped, if it did. It waits for every reservation in flight before it returns. `signal` carries
/// the transaction's deadline, and records the attempt's stop for the reservations it queues.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn attempt<'a, S, D, F>(
    store: &'a S,
    transaction: &'a mut Transaction,
    entries: &'a [Reservation],
    signal: &'a StopSignal,
    deliver: &'a mut D,
    conflicts: &'a mut Conflicts,
) -> impl Future<Output = Option<Stop>> + Send + 'a
where
    S: Reserve + ?Sized,
    D: FnMut(usize, Result<Chain, ReservationFailure>) -> F + Send,
    F: Future<Output = ()> + Send,
{
    async move {
        let Transaction {
            id,
            holder,
            owner,
            repository,
            scope,
            backoff,
            holds,
            undecided,
            delivered,
            fingerprints,
            final_conflicts,
            ..
        } = transaction;
        let (id, holder, owner, repository, scope) = (*id, *holder, &*owner, *repository, *scope);
        let final_conflicts = *final_conflicts;
        let len = entries.len();
        let mut window = Window::new(*undecided, signal);
        window.pass_decided(holds);
        let mut timer = pin!(tokio::time::sleep_until(signal.ends_at));
        let mut stop = None;
        loop {
            let now = Instant::now();
            if window.low == len {
                return settled(now, signal.ends_at);
            }
            if stop.is_none() {
                stop = stop_at(now, signal.ends_at);
            }
            if stop.is_none() {
                window.fill(now, len, |index| {
                    if holds[index].is_decided() {
                        return None;
                    }
                    holds[index] = holds[index].queued();
                    Some(store.reserve_one(id, holder, owner, repository, scope, &entries[index]))
                });
            } else {
                window.stop();
            }
            let (index, outcome) = match window.next(timer.as_mut()).await {
                Event::Completed(index, outcome) => (index, outcome),
                Event::Unstarted(index) => {
                    holds[index] = holds[index].unstarted();
                    continue;
                }
                Event::Woke => continue,
                Event::Idle => return cancelled_or(stop),
            };
            let outcome = match step(id, outcome) {
                Step::Next(outcome) => outcome,
                Step::Met(conflict, _) if final_conflicts => {
                    Err(ReservationFailure::Conflict(conflict))
                }
                Step::Met(conflict, age) => {
                    holds[index] = Hold::Undecided;
                    record_conflict(conflicts, index, conflict);
                    if stop.is_none() {
                        stop = match age {
                            Age::Older => Some(Stop::Yield),
                            Age::Newer => window.wait(index, backoff).err().map(Stop::End),
                        };
                    }
                    continue;
                }
            };
            conflicts.retain(|(at, _)| *at != index);
            let answered = holds[index].answered(&outcome);
            deliver_changed(deliver, fingerprints, &mut delivered[index], index, outcome).await;
            holds[index] = answered;
            window.pass_decided(holds);
            *undecided = window.low;
        }
    }
}

/// Why an attempt stops at `now`, if it does: its call was cancelled, or its deadline `ends_at`
/// has passed.
fn stop_at(now: Instant, ends_at: Instant) -> Option<Stop> {
    if check_cancelled().is_err() {
        Some(Stop::End(End::Cancelled))
    } else if now >= ends_at {
        Some(Stop::End(End::GaveUp(GaveUp::Deadline)))
    } else {
        None
    }
}

/// What an attempt returns once its reservations have ended: a cancel, whatever else stopped it,
/// and otherwise `stop`.
fn cancelled_or(stop: Option<Stop>) -> Option<Stop> {
    if check_cancelled().is_err() {
        return Some(Stop::End(End::Cancelled));
    }
    stop
}

/// What an attempt whose every entry has its outcome at `now` returns, under a deadline of
/// `ends_at`: a cancel; otherwise nothing, since the deadline stops only reservations the attempt
/// would start, unless `now` is [`SETTLE_GRACE`] or more past the deadline, when the transaction
/// gives up as at its deadline. A yield, or a backoff that runs out, leaves an entry without its
/// outcome, so neither reaches here.
fn settled(now: Instant, ends_at: Instant) -> Option<Stop> {
    cancelled_or(
        (now >= ends_at + SETTLE_GRACE).then_some(Stop::End(End::GaveUp(GaveUp::Deadline))),
    )
}

/// A transaction's deadline, and whether its current attempt has stopped, which each reservation
/// of the attempt checks once, at its first poll.
struct StopSignal {
    stopped: AtomicBool,
    ends_at: Instant,
}

impl StopSignal {
    /// The signal of a transaction whose deadline is `ends_at`, for an attempt that hasn't
    /// stopped.
    fn until(ends_at: Instant) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            ends_at,
        }
    }

    /// Readies the signal for the next attempt, which hasn't stopped.
    fn restart(&self) {
        self.stopped.store(false, Ordering::Relaxed);
    }

    /// Records that the attempt has stopped.
    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// Whether the attempt has stopped, or its call was cancelled or its deadline has passed, as
    /// [`stop_at`] decides. One relaxed load, and where the attempt hasn't stopped, one
    /// cancellation check and one clock read.
    fn stops(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || stop_at(Instant::now(), self.ends_at).is_some()
    }
}

/// What one attempt has under way: its reservations in flight, and the entries that wait to
/// reserve again once a newer transaction's reservation of their keys may be gone.
///
/// An entry that meets a newer transaction's reservation while a retry is ahead joins that retry,
/// so one backoff serves every entry that waits at the same time. A reservation the window holds
/// may not have started: `FuturesUnordered` polls a reservation only when it is polled itself, and
/// hands back the first that completes without polling the rest.
struct Window<'a, R> {
    /// The first entry without an outcome.
    low: usize,
    /// The first entry the window hasn't queued or passed.
    next: usize,
    in_flight: FuturesUnordered<Slot<'a, R>>,
    waiting: Vec<usize>,
    retry_at: Option<Instant>,
    /// The attempt's stop, which each reservation checks at its first poll.
    signal: &'a StopSignal,
}

/// An entry's place in a window: its reservation, which starts at its first poll unless the
/// attempt has stopped by then, as [`StopSignal::stops`] checks once. Later polls check nothing.
#[pin_project]
struct Slot<'a, R> {
    index: usize,
    /// The attempt's stop, until the reservation starts.
    signal: Option<&'a StopSignal>,
    #[pin]
    reservation: R,
}

impl<'a, R> Slot<'a, R> {
    /// Entry `index`'s place, for `reservation` of the attempt `signal` stops.
    fn new(index: usize, signal: &'a StopSignal, reservation: R) -> Self {
        Self {
            index,
            signal: Some(signal),
            reservation,
        }
    }
}

impl<R: Future> Future for Slot<'_, R> {
    /// The entry's index, with the reservation's outcome where it started.
    type Output = (usize, Option<R::Output>);

    fn poll(self: Pin<&mut Self>, context: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if let Some(signal) = this.signal.take()
            && signal.stops()
        {
            return Poll::Ready((*this.index, None));
        }
        this.reservation
            .poll(context)
            .map(|outcome| (*this.index, Some(outcome)))
    }
}

/// What a window hands back next.
enum Event<T> {
    /// An entry's reservation completed.
    Completed(usize, T),
    /// An entry's reservation was polled first once the attempt had stopped, and never started.
    Unstarted(usize),
    /// The waiting entries' retry, the deadline or a cancel came first.
    Woke,
    /// Nothing is in flight or waiting.
    Idle,
}

impl<T> Event<T> {
    /// The event of a reservation that ended, of entry `index`, with its outcome where it started.
    fn ended((index, outcome): (usize, Option<T>)) -> Self {
        match outcome {
            Some(outcome) => Self::Completed(index, outcome),
            None => Self::Unstarted(index),
        }
    }
}

impl<'a, R: Future> Window<'a, R> {
    /// A window that starts at entry `low`, the first without an outcome, of the attempt `signal`
    /// stops.
    fn new(low: usize, signal: &'a StopSignal) -> Self {
        Self {
            low,
            next: low,
            in_flight: FuturesUnordered::new(),
            waiting: Vec::new(),
            retry_at: None,
            signal,
        }
    }

    /// Queues the reservations the window has room for, of `len` entries, through `reserve`: the
    /// waiting entries once their retry is due at `now`, then the entries after those queued, up
    /// to [`IN_FLIGHT`] past the first entry without an outcome. An entry `reserve` answers `None`
    /// for, one with an outcome, isn't queued.
    fn fill(&mut self, now: Instant, len: usize, mut reserve: impl FnMut(usize) -> Option<R>) {
        let signal = self.signal;
        if self.retry_at.is_some_and(|at| at <= now) {
            self.retry_at = None;
            for index in self.waiting.drain(..) {
                if let Some(reservation) = reserve(index) {
                    self.in_flight.push(Slot::new(index, signal, reservation));
                }
            }
        }
        while self.next < len && self.next < self.low + IN_FLIGHT {
            if let Some(reservation) = reserve(self.next) {
                self.in_flight
                    .push(Slot::new(self.next, signal, reservation));
            }
            self.next += 1;
        }
    }

    /// Moves the first entry without an outcome past those `holds` records as decided.
    fn pass_decided(&mut self, holds: &[Hold]) {
        while holds.get(self.low).is_some_and(|hold| hold.is_decided()) {
            self.low += 1;
        }
        self.next = self.next.max(self.low);
    }

    /// Makes entry `index` wait for the retry ahead, or, where none is ahead, for one a backoff
    /// from now, which the waiting entries whose retry is due join.
    fn wait(&mut self, index: usize, backoff: &mut Retry) -> Result<(), End> {
        let now = Instant::now();
        if self.retry_at.is_none_or(|at| at <= now) {
            self.retry_at = Some(now + next_backoff(backoff)?);
        }
        self.waiting.push(index);
        Ok(())
    }

    /// Stops the attempt: drops the waiting entries, and keeps each reservation not yet polled
    /// from starting.
    fn stop(&mut self) {
        self.signal.stop();
        self.waiting.clear();
        self.retry_at = None;
    }

    /// The next reservation to end, started or not. Where entries wait, the wait also ends at their
    /// retry or at the attempt's deadline, whichever is earlier, on `timer`, which it resets in
    /// place, or at a cancel.
    async fn next(&mut self, mut timer: Pin<&mut Sleep>) -> Event<R::Output> {
        let Some(retry_at) = self.retry_at else {
            return match self.in_flight.next().await {
                Some(ended) => Event::ended(ended),
                None => Event::Idle,
            };
        };
        let wake = retry_at.min(self.signal.ends_at);
        if timer.deadline() != wake {
            timer.as_mut().reset(wake);
        }
        tokio::select! {
            biased;
            Some(ended) = self.in_flight.next() => Event::ended(ended),
            _ = unless_cancelled(timer) => Event::Woke,
        }
    }
}
