// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The causal lock store: one item per `(repository, scope, file)` carrying both halves of the
//! file's state in the scope, the lock while one is held and the chain latest.
//!
//! A lock is reserved, then confirmed. A reservation is already exclusive and blocks other
//! acquirers as a held lock does, but it is not held: [`LockHolder::confirmed`] is false until
//! [`CausalLockStore::confirm`] promotes it. The store owns every expiry. [`Lease`] sets how long
//! a reservation and a held lock last, and a lock whose expiry is earlier than the store's
//! [`Clock`] reads as free.

use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use lore_base::types::Context;

use crate::hash;
use crate::lock::LockError;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::node::NodeID;
use crate::repository;

#[cfg(feature = "test-util")]
pub mod suite;

pub mod metrics;
pub mod transaction;

/// How long an unconfirmed reservation lasts by default, in milliseconds: 30 seconds, from
/// [`CausalLockStore::reserve_one`].
pub const DEFAULT_RESERVATION_MS: u64 = 30_000;

/// How long a confirmed lock lasts without renewal by default, in milliseconds: 7 days, from
/// [`CausalLockStore::confirm`], [`CausalLockStore::confirm_moves`] or
/// [`CausalLockStore::renew`].
pub const DEFAULT_LOCK_LEASE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// The key of the item that carries `file`'s lock and latest entry in `scope` of `repository`.
pub fn entry_key(repository: RepositoryId, scope: Context, file: Context) -> Hash {
    hash::hash_function_three_args_slice(
        repository::SALT_LORE,
        "unmergeable-entry",
        repository.data(),
        scope.data(),
        file.data(),
    )
}

/// The key of the item that records `repository`'s backfill state, beside its latest entries.
pub fn backfill_key(repository: RepositoryId) -> Hash {
    hash::hash_function_arg_slice(
        repository::SALT_LORE,
        "unmergeable-backfill",
        repository.data(),
    )
}

/// The id of one acquisition, which groups the reservations it takes.
///
/// It has the layout of a version 7 UUID (RFC 9562): bytes 0 to 5 hold the Unix time in
/// milliseconds, big-endian, and the rest hold the version, the variant, a counter and random
/// bits. Ids compare by their bytes, so byte order is time order: the id of a transaction opened
/// in an earlier millisecond compares less, and ids made in one process within one millisecond
/// compare in the order they were made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId([u8; 16]);

impl TransactionId {
    /// A fresh id for a transaction that opens now.
    pub fn now() -> Self {
        Self(uuid::Uuid::now_v7().into_bytes())
    }

    /// The id with the 16 bytes `bytes`.
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The id's 16 bytes.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// How long the store keeps locks it grants, in milliseconds from the operation that sets the
/// expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    /// The life of an unconfirmed reservation, from [`CausalLockStore::reserve_one`].
    pub reservation_ms: u64,
    /// The life of a confirmed lock, from [`CausalLockStore::confirm`],
    /// [`CausalLockStore::confirm_moves`] and [`CausalLockStore::renew`].
    pub lock_ms: u64,
}

impl Default for Lease {
    fn default() -> Self {
        Self {
            reservation_ms: DEFAULT_RESERVATION_MS,
            lock_ms: DEFAULT_LOCK_LEASE_MS,
        }
    }
}

/// The time source a store judges expiry against, in Unix milliseconds.
#[derive(Clone, Debug)]
pub struct Clock(ClockSource);

#[derive(Clone, Debug)]
enum ClockSource {
    System,
    #[cfg(feature = "test-util")]
    Manual(Arc<std::sync::atomic::AtomicU64>),
}

impl Clock {
    /// The system clock.
    pub fn system() -> Self {
        Self(ClockSource::System)
    }

    /// The current time in Unix milliseconds.
    pub fn now(&self) -> u64 {
        match &self.0 {
            ClockSource::System => crate::util::time::timestamp(),
            #[cfg(feature = "test-util")]
            ClockSource::Manual(now) => now.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

#[cfg(feature = "test-util")]
impl Clock {
    /// A clock that reads `start` until a test moves it.
    pub fn manual(start: u64) -> Self {
        Self(ClockSource::Manual(Arc::new(
            std::sync::atomic::AtomicU64::new(start),
        )))
    }

    /// Moves a manual clock, and every clone of it, `millis` forward. A system clock is left
    /// alone.
    pub fn advance(&self, millis: u64) {
        if let ClockSource::Manual(now) = &self.0 {
            now.fetch_add(millis, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// A change to an unmergeable file that landed without the protocol's approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OffProtocol {
    /// The revision that carried the change.
    pub revision: Hash,
    /// The branch it landed on.
    pub branch: BranchId,
    /// When it landed, in Unix milliseconds.
    pub at: u64,
}

/// A file's latest entry in a scope: its chain latest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Latest {
    /// The revision that produced the content.
    pub revision: Hash,
    /// The file's content hash at the last conclusion.
    pub content: Hash,
    /// On a tombstone, the revision that concluded the delete.
    pub deleted: Option<Hash>,
    /// The most recent off-protocol edit, until a conclusion that isn't behind clears it.
    pub off_protocol: Option<OffProtocol>,
}

/// A key's chain state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chain {
    /// The key holds no latest entry and no pending mark.
    None,
    /// The file holds no chain and is marked as waiting for its own backfill.
    Pending,
    /// The file's latest entry.
    Latest(Latest),
}

/// The lock on a key, as the store records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockHolder {
    /// The branch that holds the lock.
    pub branch: BranchId,
    /// The user who acquired it.
    pub owner: Arc<str>,
    /// The acquisition that took it, or that moved it to the branch.
    pub transaction: TransactionId,
    /// Whether the reservation has been confirmed, so that the lock is held.
    pub confirmed: bool,
    /// When the lock expires, in Unix milliseconds.
    pub expires_at: u64,
    /// The chain revision the lock was granted against, set at confirm.
    pub observed_latest: Option<Hash>,
    /// The file's content at the holder branch when granted, absent on a deleted file.
    pub granted_content: Option<Hash>,
    /// The file's node at the holder branch, at `resolved_revision`.
    pub node_id: NodeID,
    /// The revision `node_id` was resolved against.
    pub resolved_revision: Hash,
}

/// One key [`CausalLockStore::reserve_one`] reserves, with what the grant names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    /// The entry key, [`entry_key`] of the repository, the scope and `file`.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
    /// The file's content at the holder branch, absent on a deleted file.
    pub granted_content: Option<Hash>,
    /// The file's node, at `resolved_revision`.
    pub node_id: NodeID,
    /// The revision `node_id` was resolved against.
    pub resolved_revision: Hash,
}

/// What a failed reservation found: the key's lock and its chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReservationConflict {
    /// The lock that holds the key.
    pub holder: LockHolder,
    /// The key's chain state.
    pub chain: Chain,
}

/// Why [`CausalLockStore::reserve_one`] didn't reserve its key.
///
/// A conflict is boxed: it is the cold path, and inline it would make every outcome of a
/// reservation as large as the lock it reports.
#[derive(Debug)]
pub enum ReservationFailure {
    /// Another transaction's unexpired reservation, or an unexpired confirmed lock, holds the
    /// key.
    Conflict(Box<ReservationConflict>),
    /// The store failed to read or write the key.
    Store(LockError),
}

/// One held lock [`CausalLockStore::confirm_moves`] moves to another branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
    /// The branch the reservation found holding the key.
    pub from: BranchId,
    /// The transaction the reservation found holding the key: the session to continue.
    pub from_transaction: TransactionId,
    /// The file's content at the new holder branch, absent on a deleted file.
    pub granted_content: Option<Hash>,
    /// The file's node at the new holder branch, at `resolved_revision`.
    pub node_id: NodeID,
    /// The revision `node_id` was resolved against.
    pub resolved_revision: Hash,
}

/// One key [`CausalLockStore::conclude`] concludes, with the session the push validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conclusion<'a> {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
    /// The user who holds the lock.
    pub owner: &'a str,
    /// The transaction that holds the lock.
    pub transaction: TransactionId,
    /// The latest entry to write.
    pub latest: Latest,
}

/// One latest entry [`CausalLockStore::set_if_absent`] seeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seed {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
    /// The latest entry to write.
    pub latest: Latest,
}

/// An entry key with the file id it derives from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileKey {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
}

/// Which held locks of a repository [`CausalLockStore::held`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeldFilter {
    /// Every lock.
    All,
    /// The locks one branch holds.
    Branch(BranchId),
    /// The locks one user acquired.
    Owner(String),
}

/// A lock [`CausalLockStore::held`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldLock {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
    /// The lock.
    pub holder: LockHolder,
}

/// A repository's backfill state, recorded once its backfill completes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillState {
    /// Extensions listed after backfill, waiting for their own.
    pub pending_extensions: Vec<String>,
}

/// What [`CausalLockStore::reap`] released.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reaped {
    /// Unconfirmed reservations past their expiry.
    pub abandoned: u64,
    /// Confirmed locks past their lease.
    pub expired: u64,
    /// Repositories whose reap failed and were skipped.
    pub failed: u64,
}

/// The held locks [`CausalLockStore::held`] lists.
pub type HeldStream = BoxStream<'static, Result<HeldLock, LockError>>;

/// The entry keys [`CausalLockStore::scope_entries`] lists.
pub type KeyStream = BoxStream<'static, Result<Hash, LockError>>;

/// A store of reservations, locks and latest entries, both halves of a
/// `(repository, scope, file)` under its [`entry_key`].
///
/// Every operation that takes several keys applies a separate conditional write per key: a key
/// whose condition fails leaves the others as they are. A lock whose expiry is earlier than the
/// store's clock is free: [`Self::reserve_one`] takes it over, [`Self::holders`] and [`Self::held`]
/// report it absent, and [`Self::confirm`], [`Self::confirm_moves`] and [`Self::renew`] refuse it.
/// An item left with no lock, no chain and no pending mark is deleted. Each call that completes
/// records one `store.latency` sample through [`metrics::CausalLockMetrics`].
#[async_trait]
pub trait CausalLockStore: Send + Sync {
    /// Reserves `entry.key` for `holder` and `owner` under `transaction`, unconfirmed, recording
    /// what the grant names and an expiry one reservation lease from now. The condition is that
    /// the key is unheld, its lock has expired, or `transaction` holds it unconfirmed; a takeover
    /// keeps the key's chain. A key `transaction` holds unconfirmed is reserved again, with the
    /// holder, the owner, the grant and the expiry rewritten.
    ///
    /// Returns the key's chain state where it was reserved, and otherwise the lock and the chain
    /// of the unexpired lock that holds it: one another transaction took, on any branch and for
    /// any user, or one `transaction` confirmed. The caller decides what a conflict means.
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure>;

    /// Confirms each key reserved under `transaction` whose reservation hasn't expired,
    /// recording the given chain revision as its observed latest and an expiry one lock lease
    /// from now. A key the transaction already confirmed keeps its state. Returns how many of
    /// `entries` the transaction holds confirmed.
    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<u32, LockError>;

    /// Drops each key's unconfirmed reservation under `transaction`. Another transaction's
    /// reservation, a confirmed lock and every chain are left as they are.
    async fn cancel(&self, transaction: TransactionId, keys: &[Hash]) -> Result<(), LockError>;

    /// Moves held locks to `holder` under `transaction`, each conditional on the key being held
    /// by the move's source branch, for `owner`, confirmed, unexpired, and under the
    /// transaction the reservation found. Rewrites what the grant names, sets an expiry one lock
    /// lease from now, keeps the owner and the observed latest, and drops the lock's legacy path
    /// where the store records one. Returns how many of `moves` moved, counting a move that
    /// finds the key held, confirmed, by `holder` under `transaction`, as a key listed again
    /// finds it once its first write has applied.
    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        moves: &[Move],
    ) -> Result<u32, LockError>;

    /// Sets the expiry of each confirmed, unexpired lock `holder` holds to one lock lease from
    /// now, conditional also on the user when `owner` is given. The new expiry per key, absent
    /// where the condition fails.
    async fn renew(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<Vec<Option<u64>>, LockError>;

    /// Releases each key's lock, reserved or confirmed, expired or not, conditional on the
    /// holder branch and, when `owner` is given, on the user. Keeps the chain.
    async fn release(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<(), LockError>;

    /// Writes each entry's latest entry, clearing a pending mark, and releases its lock in one
    /// write per key, conditional on the lock being confirmed and held by `holder` for the
    /// entry's owner under the entry's transaction. An expired lock that nobody has taken and the
    /// reaper hasn't released still concludes; one taken since carries another transaction and is
    /// left alone. Returns the keys whose condition failed, leaving out a key that holds no lock
    /// and whose latest entry is the entry's, as a key listed again finds it once its first write
    /// has applied.
    ///
    /// The store doesn't check the repository's backfill state: the caller concludes without
    /// writing a latest entry until [`Self::backfill_state`] records completion.
    async fn conclude(
        &self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        entries: &[Conclusion<'_>],
    ) -> Result<Vec<Hash>, LockError>;

    /// Releases each key's lock without a holder check. Keeps the chain.
    async fn force_release(&self, keys: &[Hash]) -> Result<(), LockError>;

    /// Each key's unexpired lock, reserved or confirmed, absent where unheld.
    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError>;

    /// The repository's unexpired locks, reserved or confirmed, that `filter` selects.
    async fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> Result<HeldStream, LockError>;

    /// Each key's chain state.
    async fn latest(
        &self,
        repository: RepositoryId,
        keys: &[Hash],
    ) -> Result<Vec<Chain>, LockError>;

    /// Removes each key's latest entry or pending mark, keeping any lock.
    async fn clear_latest(
        &self,
        repository: RepositoryId,
        scope: Context,
        keys: &[Hash],
    ) -> Result<(), LockError>;

    /// Writes each entry where its key holds no chain, clearing a pending mark in the same write
    /// and keeping any lock. A key that holds a chain is left as it is.
    async fn set_if_absent(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[Seed],
    ) -> Result<(), LockError>;

    /// Marks each key that holds no chain as waiting for its own backfill. A key that holds a
    /// chain is left as it is. The store doesn't check the repository's backfill state: the
    /// caller marks nothing until [`Self::backfill_state`] records completion.
    async fn mark_pending(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[FileKey],
    ) -> Result<(), LockError>;

    /// The repository's backfill state, absent until its backfill has completed. The state is
    /// shared: a later write records a new state and leaves the one returned as it is.
    async fn backfill_state(
        &self,
        repository: RepositoryId,
    ) -> Result<Option<Arc<BackfillState>>, LockError>;

    /// Records the repository's backfill as complete, with no extensions pending, under
    /// [`backfill_key`]. A repository already complete keeps its state.
    async fn mark_backfill_complete(&self, repository: RepositoryId) -> Result<(), LockError>;

    /// Adds `add` to, then removes `remove` from, the extensions the backfill state lists as
    /// waiting for their own backfill. Before the repository's backfill completes, it records
    /// nothing.
    async fn set_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> Result<(), LockError>;

    /// The keys in the scope that carry a latest entry or a pending mark.
    async fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> Result<KeyStream, LockError>;

    /// How many items the whole store holds, across every repository. What an item is, and how
    /// exact the count is, each implementation documents.
    async fn count(&self) -> Result<u64, LockError>;

    /// Releases, without concluding, each lock of `repositories` whose expiry is earlier than
    /// the store's clock, each conditional on that holding when written, so a lock renewed or
    /// taken over meanwhile is left alone. Keeps the chain. A repository whose reap fails is
    /// logged, counted in [`Reaped::failed`] and skipped, so the others are still reaped.
    /// Returns what it released.
    ///
    /// The call is one `store.latency` sample for all of `repositories`, whose outcome is `error`
    /// where any repository failed.
    async fn reap(&self, repositories: &[RepositoryId]) -> Reaped;
}
