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

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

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

/// How many store calls a multi-key operation of a causal lock store, or a transaction's
/// reservations, keep in flight at most.
pub const IN_FLIGHT: usize = 32;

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
///
/// The id of a transaction that brings a lock already held elsewhere into the store
/// ([`Self::for_held_lock`]) is a version 8 UUID, with the time the lock was taken in the same bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransactionId([u8; 16]);

impl TransactionId {
    /// A fresh id for a transaction that opens now.
    pub fn now() -> Self {
        Self(uuid::Uuid::now_v7().into_bytes())
    }

    /// A fresh id for a transaction that brings into the store a lock its holder took at `taken_at`,
    /// in Unix milliseconds, and has held since: every such id is another, however often one lock is
    /// brought. The transaction reserves the key of that one lock alone: acquisitions wait for its
    /// reservation whatever their age, so with a second key to wait for it could wait on one of them
    /// while that one waits on it.
    pub fn for_held_lock(taken_at: u64) -> Self {
        let mut bytes = uuid::Uuid::new_v4().into_bytes();
        bytes[..6].copy_from_slice(&taken_at.to_be_bytes()[2..]);
        Self(
            uuid::Builder::from_custom_bytes(bytes)
                .into_uuid()
                .into_bytes(),
        )
    }

    /// Whether [`Self::for_held_lock`] made the id. Its time tells nothing of when its transaction
    /// reserves, nor does an acquisition's, which can reserve long after it opened.
    pub fn is_for_held_lock(&self) -> bool {
        uuid::Uuid::from_bytes(self.0).get_version_num() == 8
    }

    /// The id with the 16 bytes `bytes`.
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The id's 16 bytes.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The Unix time in milliseconds at which the transaction opened, or the lock it brings was
    /// taken: the id's first 6 bytes.
    pub fn millis(&self) -> u64 {
        let mut time = [0u8; 8];
        time[2..].copy_from_slice(&self.0[..6]);
        u64::from_be_bytes(time)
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

    /// Moves a manual clock, and every clone of it, `millis` back. A system clock is left alone.
    pub fn rewind(&self, millis: u64) {
        if let ClockSource::Manual(now) = &self.0 {
            now.fetch_sub(millis, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// A change to an unmergeable file that landed without the protocol's approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OffProtocol {
    /// The revision that carried the change.
    pub revision: Hash,
    /// The branch it landed on.
    pub branch: BranchId,
    /// When it landed, in Unix milliseconds.
    pub at: u64,
}

/// A file's latest entry in a scope: its chain latest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Latest {
    /// The revision that produced the content.
    pub revision: Hash,
    /// The file's content hash at the last conclusion.
    pub content: Hash,
    /// On a tombstone, the revision that concluded the delete.
    pub deleted: Option<Hash>,
    /// The most recent off-protocol edit, until a conclusion that isn't behind clears it.
    pub off_protocol: Option<OffProtocol>,
    /// Whether `revision` holds the file's content exactly as its first parent does, as a merge
    /// that kept the holder's content over other content, or a rename, does: a walk then also
    /// counts the holder's edit beneath it, by its hash
    /// ([`CaughtUpWalk`](crate::revision::caught_up::CaughtUpWalk)).
    pub kept: Kept,
}

/// Whether a chain latest's revision kept the file's content from its first parent, and how the
/// walk finds the holder's edit beneath it, through `K_c`: the first slot of the file's history in
/// that revision. One byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Kept {
    /// The revision produced the content, or holds other content than its first parent.
    #[default]
    No,
    /// The revision kept the content, and `K_c` is the holder's edit.
    Yes,
    /// The revision kept the content, and `K_c` only carried it on the producing-revision lookup's
    /// path, as a rename, a metadata change, or a merge that kept its first side's content does;
    /// the holder's edit lies further back in the file's history.
    RenamedSinceEdit,
}

impl Kept {
    /// Whether the revision kept the content, in either form.
    pub fn is_kept(self) -> bool {
        self != Kept::No
    }
}

/// A key's chain state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
pub struct Conclusion {
    /// The entry key.
    pub key: Hash,
    /// The file id the key derives from.
    pub file: Context,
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

/// Which held locks of a repository [`CausalLockStore::held`] lists: the locks in `range`, and of
/// those, where `owner` is given, the ones that user acquired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldFilter {
    /// The part of the repository listed.
    pub range: HeldRange,
    /// The user whose locks are kept, or every user's where absent.
    pub owner: Option<String>,
}

impl HeldFilter {
    /// Every lock in `range`, whoever acquired it.
    pub fn of(range: HeldRange) -> Self {
        Self { range, owner: None }
    }
}

/// The part of a repository a listing of held locks reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldRange {
    /// Every lock of the repository.
    Repository,
    /// The locks of one scope.
    Scope(Context),
    /// The locks one branch holds, in the scope the branch belongs to.
    Branch {
        /// The branch's scope.
        scope: Context,
        /// The holder branch.
        branch: BranchId,
    },
}

/// A lock [`CausalLockStore::held`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldLock {
    /// The entry key.
    pub key: Hash,
    /// The scope the key derives from.
    pub scope: Context,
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reaped {
    /// Unconfirmed reservations past their expiry.
    pub abandoned: u64,
    /// Confirmed locks past their lease.
    pub expired: u64,
    /// Repositories whose reap failed and were skipped.
    pub failed: u64,
    /// Each lock released, in no set order: one per reservation `abandoned` counts and per lock
    /// `expired` counts, as [`CausalLockStore::reap`] answers them; during
    /// [`CausalLockStore::reap_into`], the batch not yet handed to its sink. Empty, with nothing
    /// allocated, when nothing was released.
    pub released: Vec<ReleasedLock>,
}

/// A lock [`CausalLockStore::release`], [`CausalLockStore::force_release`] or
/// [`CausalLockStore::reap`] released, as the item it released carried it, or one that
/// [`CausalLockStore::confirm_moves`] moved, as its source branch held it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasedLock {
    /// The repository the lock was in.
    pub repository: RepositoryId,
    /// The branch that held it.
    pub branch: BranchId,
    /// The user who acquired it.
    pub owner: Arc<str>,
    /// The acquisition that took it, or that moved it to the branch.
    pub transaction: TransactionId,
    /// The locked file.
    pub file: Context,
    /// The file's node at the holder branch, at `resolved_revision`.
    pub node_id: NodeID,
    /// Whether the lock was confirmed, rather than a reservation.
    pub confirmed: bool,
    /// The revision `node_id` was resolved against.
    pub resolved_revision: Hash,
}

/// What [`CausalLockStore::release`] did with its keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Released {
    /// The keys whose condition failed. Empty, with nothing allocated, when none failed.
    pub refused: Vec<Hash>,
    /// Each lock released, in no set order. Empty, with nothing allocated, when none was.
    pub released: Vec<ReleasedLock>,
}

/// The held locks [`CausalLockStore::held`] lists.
pub type HeldStream = BoxStream<'static, Result<HeldLock, LockError>>;

/// The entry keys [`CausalLockStore::scope_entries`] lists.
pub type KeyStream = BoxStream<'static, Result<Hash, LockError>>;

/// A store of reservations, locks and latest entries, both halves of a
/// `(repository, scope, file)` under its [`entry_key`].
///
/// Every operation that takes several keys applies a separate conditional write per key: a key
/// whose condition fails leaves the others as they are. An operation that reports the keys whose
/// condition failed returns an empty list, with nothing allocated, when every key's condition held.
/// A lock whose expiry is earlier than the store's clock is free: [`Self::reserve_one`] takes it
/// over, [`Self::holders`] and [`Self::held`] report it absent, and [`Self::confirm`],
/// [`Self::confirm_moves`] and [`Self::renew`] refuse it. An item left with no lock, no chain and
/// no pending mark is deleted, unless that delete fails after the write that emptied the item
/// applied. The empty item then stays: [`Self::release`] reports the key released, [`Self::reap`]
/// reports the lock released and counts its repository failed, [`Self::force_release`] reports the
/// lock released and returns the failure, and [`Self::cancel`], [`Self::release_taken`] where the
/// store implements it, and [`Self::clear_latest`] return the failure. No listing returns the empty
/// item, though [`Self::count`] counts it, and the file's next lock reuses it. Each call that
/// completes records one `store.latency` sample through [`metrics::CausalLockMetrics`], except a
/// [`Self::count`] answered from a count the store read before, which reads nothing.
///
/// A store reports a failure a retry can clear as [`LockError::SlowDown`] where the store shed the
/// call under load, and as [`LockError::Unavailable`] where it couldn't be reached, didn't answer
/// in time or failed on its side.
///
/// The costs given are per key of the call unless stated: in memory, one map access under the
/// key's shard lock, and an update of the repository's index under its lock where a write changes
/// what the key is listed for: its lock's holder branch, or whether it carries a latest entry or a
/// pending mark; on `DynamoDB`, the write and read units named. Every lock carries an
/// entry in the store's index of held locks, by repository, scope and holder branch, and every
/// latest entry and pending mark one in its index by repository and scope, which the listings
/// read.
#[async_trait]
pub trait CausalLockStore: Send + Sync {
    /// Reserves `entry.key`, which derives from `repository`, `scope` and `entry.file`, for
    /// `holder` and `owner` under `transaction`, unconfirmed, recording what the grant names and
    /// an expiry one reservation lease from now. The condition is that the key is unheld, its
    /// lock has expired, or `transaction` holds it unconfirmed; a takeover keeps the key's chain.
    /// A key `transaction` holds unconfirmed is reserved again, with the holder, the owner, the
    /// grant and the expiry rewritten.
    ///
    /// Returns the key's chain state where it was reserved, and otherwise the lock and the chain
    /// of the unexpired lock that holds it: one another transaction took, on any branch and for
    /// any user, or one `transaction` confirmed. The caller decides what a conflict means.
    ///
    /// One conditional write that returns the item as it was: on `DynamoDB` two write units where
    /// the key holds no lock, the item's and the held index row's, one fewer where the lock it
    /// replaces names the same branch, and one more where it names another.
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure>;

    /// Confirms each key reserved under `transaction` whose reservation hasn't expired,
    /// recording the given chain revision as its observed latest and an expiry one lock lease
    /// from now. A key the transaction already confirmed keeps its state and counts as
    /// confirmed, as a key listed again finds it once its first write has applied.
    ///
    /// Returns the keys it couldn't confirm: those whose reservation lapsed before the call, and
    /// those `transaction` doesn't hold. One conditional write per key, one write unit on
    /// `DynamoDB`.
    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<Vec<Hash>, LockError>;

    /// Drops each key's unconfirmed reservation under `transaction`, given with whether the key's
    /// reservation found a chain or a pending mark: [`Chain::Latest`] or [`Chain::Pending`]
    /// rather than [`Chain::None`]. Another transaction's reservation, a confirmed lock and every
    /// chain are left as they are.
    ///
    /// A key whose reservation found a chain or a mark has its lock removed with one conditional
    /// write, on the reservation still being `transaction`'s and unconfirmed; where the chain was
    /// cleared since, the item left bare is deleted with a second write, conditional on its being
    /// bare. A key whose reservation found neither is deleted with one conditional write, on the
    /// reservation still being `transaction`'s and unconfirmed and the item holding no chain and
    /// no pending mark; where a chain or a mark was written onto the key since, the delete is
    /// refused and the lock is removed with a second write, which keeps the chain; where that
    /// chain or mark was cleared again before the second write, so it left the item bare, a third
    /// write deletes the item, conditional on its being bare. No item is deleted unconditionally.
    async fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> Result<(), LockError>;

    /// Moves held locks of `scope` to `holder` under `transaction`, each conditional on the key
    /// being held by the move's source branch, for `owner`, confirmed, unexpired, and under the
    /// transaction the reservation found. Rewrites what the grant names and the lock's entry in
    /// the held index, which stays in `scope`, sets an expiry one lock lease from now, keeps the
    /// owner and the observed latest, and drops the lock's legacy path where the store records
    /// one. A move that finds the key held, confirmed and unexpired, by `holder` under
    /// `transaction` counts as moved, as a key listed again finds it once its first write has
    /// applied.
    ///
    /// Returns the keys that didn't move. One conditional write per key, on `DynamoDB` three
    /// write units: the item's, and the held index row's removal and rewrite.
    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        scope: Context,
        moves: &[Move],
    ) -> Result<Vec<Hash>, LockError>;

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
    /// holder branch beside the key and, when `owner` is given, on the user. Keeps the chain. Each
    /// key comes with its file id, which each lock released carries.
    ///
    /// Adds to `released` the keys whose condition failed, those holding no lock and those whose
    /// lock another branch, or another user where `owner` is given, holds, and each lock released
    /// as the write that released it found it, which allocates only where a key is added. A call
    /// that fails partway has added every key whose write the store answered before the failure:
    /// it starts no write after the failure, and lets those in flight end. Per key, one
    /// conditional delete where the item carries nothing else, and otherwise that refused delete
    /// and an update that removes the lock, each handing back the item as it was, at no capacity
    /// beyond the write's; where the chain or the mark was cleared between the two, so the update
    /// left the item bare, a delete conditional on its being bare follows. Where that last delete
    /// fails, the key is reported released and the empty item stays.
    /// A store that resends a write whose answer it lost, where the resend finds no lock to
    /// release, can't tell a lost write that released the lock from one that found none: it adds
    /// the key to neither list and fails the call with `Unavailable`, the key's outcome unknown.
    async fn release(
        &self,
        owner: Option<&str>,
        keys: &[(BranchId, FileKey)],
        released: &mut Released,
    ) -> Result<(), LockError>;

    /// Releases each key's lock that `transaction` took, reserved or confirmed, expired or not, and
    /// leaves every other as it is, one its branch and user have taken since included. Keeps the
    /// chain.
    ///
    /// Per key, one conditional delete where the item carries nothing else, and otherwise that
    /// refused delete and an update that removes the lock; where the chain or the mark was cleared
    /// between the two, so the update left the item bare, a delete conditional on its being bare
    /// follows. A call that fails partway starts no write after the failure, and lets those in
    /// flight end.
    ///
    /// By default it is [`release_taken_by_holder`], for a store without a write conditional on the
    /// transaction: it leaves an expired lock to the reaper, can release one its branch and user take
    /// again meanwhile, and succeeds where it leaves an item empty, as [`Self::release`] does.
    async fn release_taken(
        &self,
        transaction: TransactionId,
        keys: &[FileKey],
    ) -> Result<(), LockError> {
        release_taken_by_holder(self, transaction, keys).await
    }

    /// Writes each entry's latest entry, clearing a pending mark, and releases its lock in one
    /// write per key, conditional on the lock being confirmed and held by `holder` for `owner`
    /// under the entry's transaction. An expired lock that nobody has taken and the reaper hasn't
    /// released still concludes; one taken since carries another transaction and is left alone.
    /// Returns the keys whose condition failed, leaving out a key that holds no lock and whose
    /// latest entry is the entry's, as a key listed again finds it once its first write has
    /// applied.
    ///
    /// The store doesn't check the repository's backfill state: the caller concludes without
    /// writing a latest entry until [`Self::backfill_state`] records completion.
    async fn conclude(
        &self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> Result<Vec<Hash>, LockError>;

    /// Releases each key's lock, reserved or confirmed, expired or not, without a holder check.
    /// Keeps the chain. Each key comes with its file id, which each lock released carries. Adds to
    /// `released` each lock released as the write that released it found
    /// it, which allocates only for a lock released, also where the call fails partway, as
    /// [`Self::release`] does.
    ///
    /// Per key, one conditional delete where the item carries no chain and no pending mark, and
    /// otherwise, where it carries a lock, that refused delete and an update that removes the
    /// lock, each handing back the item as it was; where the chain or the mark was cleared between
    /// the two, so the update left the item bare, a delete conditional on its being bare follows.
    /// Where that last delete fails, the lock is reported released, and the call fails once the
    /// writes of its other keys end. A store that resends a write whose answer it lost, where the
    /// resend finds no lock, leaves the key out of what it reports and fails the call with
    /// `Unavailable`, as [`Self::release`] does.
    ///
    /// Where `owner` is given, releases a key's lock only while it is held for that user, as one
    /// condition of the same write: a lock held for another user is left held and out of what it
    /// reports.
    async fn force_release(
        &self,
        keys: &[FileKey],
        owner: Option<&str>,
        released: &mut Vec<ReleasedLock>,
    ) -> Result<(), LockError>;

    /// Each key's unexpired lock, reserved or confirmed, absent where unheld.
    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError>;

    /// The repository's unexpired locks, reserved or confirmed, that `filter` selects.
    ///
    /// Reads the held index over `filter.range`, then each lock it lists: in memory, the locks in
    /// the range; on `DynamoDB`, a query of each of the index's shards, by its sort key's prefix
    /// for a scope or a branch, at the read units of the range's index rows, and one strongly
    /// consistent read of each listed item. The owner is read from each item: there is no index
    /// on the owner, so a listing for one user costs the listing of its range.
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
    ///
    /// Per key, one conditional delete where the item carries no lock, and otherwise, where it
    /// carries a chain or a mark, that refused delete and an update that removes them; where the
    /// lock was released between the two, so the update left the item bare, a delete conditional
    /// on its being bare follows.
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

    /// The keys in the scope that carry a latest entry or a pending mark, read from the scope
    /// index alone: in memory, the scope's keys; on `DynamoDB`, a query of each of the index's
    /// shards at the read units of the scope's index rows.
    async fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> Result<KeyStream, LockError>;

    /// How long a write of an entry usually takes to show in [`Self::scope_entries`]: zero, the
    /// default, where the listing reads every entry as written. A caller that must find every entry
    /// of a scope lists it again once this has passed; that listing is best effort, as a store
    /// whose index propagates writes asynchronously, such as `DynamoDB`, answers a measured delay,
    /// not a bound, and can still leave out an entry written later than it covers.
    fn scope_index_lag(&self) -> Duration {
        Duration::ZERO
    }

    /// How many items the whole store holds, across every repository. What an item is and how
    /// exact the count is, each implementation documents, as does one that answers a count it read
    /// before again.
    async fn count(&self) -> Result<u64, LockError>;

    /// [`Self::reap_into`], with every lock it released kept in [`Reaped::released`]: for a caller
    /// that wants them all at once, which holds one record per lock released.
    async fn reap(&self, repositories: &[RepositoryId]) -> Reaped {
        let mut reaped = Reaped::default();
        let mut kept = Vec::new();
        self.reap_into(repositories, &mut reaped, &mut kept).await;
        reaped.released = kept;
        reaped
    }

    /// Releases, without concluding, each lock of `repositories` whose expiry is earlier than
    /// the store's clock, each conditional on that holding when written, so a lock renewed or
    /// taken over meanwhile is left alone. Keeps the chain. A repository whose reap fails is
    /// logged, counted in [`Reaped::failed`] and skipped, so the others are still reaped.
    /// Counts what it released in `reaped`, and hands each released lock, as the write that
    /// released it found it, to `sink`, in batches of at most [`REAP_BATCH`] it gathers in
    /// [`Reaped::released`] and hands over as their writes finish, the locks released before a
    /// failure included: it holds at most one batch of records, whatever the store holds, and
    /// leaves [`Reaped::released`] empty. Allocates only for a lock released.
    ///
    /// Reads every lock the held index lists for each repository, and writes each expired one:
    /// one conditional delete where the item carries nothing else, handing back the item as it
    /// was. Where a chain or a pending mark refuses the delete, an update removes the lock and
    /// hands back the item as it was, and where the chain or the mark was cleared since, so the
    /// update left the item bare, a delete conditional on its being bare follows, which asks for
    /// nothing back. Where that last delete fails, the lock is reported released, its repository
    /// is counted failed and the empty item stays. Handing back the item costs no capacity beyond
    /// the write's.
    /// A store that resends a write whose answer it lost leaves the lock that write released out
    /// of the report.
    ///
    /// The call is one `store.latency` sample for all of `repositories`, whose outcome is `error`
    /// where any repository failed.
    async fn reap_into(
        &self,
        repositories: &[RepositoryId],
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
    );
}

/// Releases each key's lock that `transaction` took: reads the lock of each of `keys`, and releases
/// those the transaction holds, each conditional on its branch and user. A lock that ends between the
/// two, and that its branch takes again for the same user meanwhile, is released with them. One that
/// has expired is left to the reaper.
pub async fn release_taken_by_holder(
    store: &(impl CausalLockStore + ?Sized),
    transaction: TransactionId,
    keys: &[FileKey],
) -> Result<(), LockError> {
    let locks: Vec<Hash> = keys.iter().map(|file| file.key).collect();
    let holders = store.holders(&locks).await?;
    let mut taken: BTreeMap<Arc<str>, Vec<(BranchId, FileKey)>> = BTreeMap::new();
    for (file, holder) in keys.iter().zip(holders) {
        if let Some(holder) = holder.filter(|holder| holder.transaction == transaction) {
            let of_user = taken.entry(holder.owner).or_default();
            of_user.push((holder.branch, *file));
        }
    }
    for (owner, files) in taken {
        store
            .release(Some(&owner), &files, &mut Released::default())
            .await?;
    }
    Ok(())
}

/// The most released locks a reap gathers before it hands them to its [`ReapSink`].
pub const REAP_BATCH: usize = 1_024;

/// Where [`CausalLockStore::reap_into`] hands the locks it released, a batch at a time.
#[async_trait]
pub trait ReapSink: Send {
    /// Takes the locks of `released`, leaving it empty.
    async fn take(&mut self, released: &mut Vec<ReleasedLock>);
}

/// Keeps every batch, as [`CausalLockStore::reap`] does.
#[async_trait]
impl ReapSink for Vec<ReleasedLock> {
    async fn take(&mut self, released: &mut Vec<ReleasedLock>) {
        self.append(released);
    }
}

/// Hands `released`, locks a reap released at `now_ms` by the store's clock, to `sink`, where it
/// holds any, after recording in `metrics` how long each confirmed one was held
/// ([`metrics::CausalLockMetrics::record_expired_holds`]), and answers how long `sink` took, which
/// a reap leaves out of its store latency ([`metrics::CausalLockMetrics::record_reap`]): two clock
/// reads where it hands any over, none otherwise.
pub async fn hand_reaped(
    metrics: &metrics::CausalLockMetrics,
    released: &mut Vec<ReleasedLock>,
    sink: &mut dyn ReapSink,
    now_ms: u64,
) -> Duration {
    if released.is_empty() {
        return Duration::ZERO;
    }
    metrics.record_expired_holds(released, now_ms);
    let handed = std::time::Instant::now();
    sink.take(released).await;
    handed.elapsed()
}
