// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! [`LocalCausalLockStore`], a causal lock store in memory, and [`CausalStore`], the server's
//! causal lock store.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use futures::StreamExt;
use futures::future::Either;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::BackfillState;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::Conclusion;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldLock;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::REAP_BATCH;
use lore_revision::lock::causal::ReapSink;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Released;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::backfill_key;
use lore_revision::lock::causal::hand_reaped;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::metrics::Operation;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;

/// A causal lock store in memory, one map item per entry key and one per repository's backfill
/// marker, so that both are lost together when the process ends.
///
/// Each key is read and written under its map shard's lock, which makes every per-key condition
/// and its write one step. Beside the items, an index per repository lists, by scope, the keys
/// that carry a lock, by the holder branch, and the keys that carry a chain. Every write changes
/// the index in the same step as the item, under the item's lock, so the index lists a key
/// exactly while its item carries what the index lists it for. [`CausalLockStore::held`],
/// [`CausalLockStore::scope_entries`] and [`CausalLockStore::reap`] read the index, and so read
/// only the keys of the repository, scope or branch they list, collecting their items before
/// streaming them.
///
/// The index holds each listed key once more, in a hash set: a 32-byte slot and a control byte,
/// at a load of between seven sixteenths and seven eighths, so 38 to 75 bytes per lock and per
/// chain. Each holder branch of a scope adds a map slot of about 65 bytes and a set of its own,
/// and each scope with a listed key a slot of about 113 bytes, against a full walk of the map for
/// every listing. A write that changes what the item is listed for takes the index's lock for its
/// repository after the item's; a listing copies the keys out of the index and releases its lock
/// before it reads an item, so the two locks are never taken in the other order.
pub struct LocalCausalLockStore {
    items: DashMap<Hash, Item>,
    index: DashMap<RepositoryId, RepositoryIndex>,
    lease: Lease,
    clock: Clock,
    metrics: CausalLockMetrics,
    #[cfg(feature = "test-util")]
    visits: std::sync::atomic::AtomicU64,
    #[cfg(feature = "test-util")]
    largest_page: std::sync::atomic::AtomicUsize,
    #[cfg(feature = "test-util")]
    after_held_keys: std::sync::Mutex<Option<test_util::HeldKeysHook>>,
    /// Whether `after_held_keys` holds a hook, read without its lock.
    #[cfg(feature = "test-util")]
    after_held_keys_armed: std::sync::atomic::AtomicBool,
}

/// One map item. Nearly every item is an entry and a repository has one backfill marker, so the
/// entry stays inline: boxing it would allocate per entry to shrink the markers.
enum Item {
    Entry(Row),
    Backfill(Arc<BackfillState>),
}

/// Both halves of a `(repository, scope, file)`, with the repository and the scope the key
/// derives from, which the write that creates the row records. A row with neither half is
/// removed.
///
/// The lock half is boxed: a row carries one only while a lock is held, and inline it would make
/// every row that carries only a chain carry the lock's size too.
struct Row {
    repository: RepositoryId,
    scope: Context,
    chain: Option<ChainState>,
    lock: Option<Box<LockHalf>>,
}

enum ChainState {
    Pending,
    Latest(Latest),
}

struct LockHalf {
    file: Context,
    holder: LockHolder,
}

impl LockHalf {
    /// The lock, released from a row of `repository`, as a release reports it.
    fn released(self, repository: RepositoryId) -> ReleasedLock {
        let LockHalf { file, holder } = self;
        ReleasedLock {
            repository,
            branch: holder.branch,
            owner: holder.owner,
            transaction: holder.transaction,
            file,
            node_id: holder.node_id,
            confirmed: holder.confirmed,
            resolved_revision: holder.resolved_revision,
        }
    }
}

/// What the index lists a row for: the branch that holds its lock, expired or not, and whether
/// it carries a chain.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Indexed {
    holder: Option<BranchId>,
    chain: bool,
}

impl Indexed {
    const NOTHING: Self = Self {
        holder: None,
        chain: false,
    };
}

/// One repository's index, by scope. A scope is listed while it has a key to list.
#[derive(Default)]
struct RepositoryIndex {
    scopes: HashMap<Context, ScopeIndex>,
}

/// One scope's keys that carry a lock, by the holder branch, and that carry a chain. A branch is
/// listed while it holds a lock.
#[derive(Default)]
struct ScopeIndex {
    held: HashMap<BranchId, HashSet<Hash>>,
    chains: HashSet<Hash>,
}

impl ScopeIndex {
    fn is_empty(&self) -> bool {
        self.held.is_empty() && self.chains.is_empty()
    }

    /// Lists `key` from what `before` lists it for to what `after` does.
    fn change(&mut self, key: Hash, before: Indexed, after: Indexed) {
        if before.holder != after.holder {
            if let Some(branch) = before.holder
                && let Some(keys) = self.held.get_mut(&branch)
            {
                keys.remove(&key);
                if keys.is_empty() {
                    self.held.remove(&branch);
                }
            }
            if let Some(branch) = after.holder {
                self.held.entry(branch).or_default().insert(key);
            }
        }
        if before.chain != after.chain {
            if after.chain {
                self.chains.insert(key);
            } else {
                self.chains.remove(&key);
            }
        }
    }

    /// How many locks `branch` holds, or every branch where absent.
    fn held_count(&self, branch: Option<BranchId>) -> usize {
        match branch {
            Some(branch) => self.held.get(&branch).map_or(0, HashSet::len),
            None => self.held.values().map(HashSet::len).sum(),
        }
    }

    /// Appends to `keys` the keys of the locks every branch holds, in the index's order, past the
    /// first `skip`, which it counts down by the keys it passes, until `keys` holds `limit`. Passes
    /// a branch's set by its length, and the keys it skips within a set one by one.
    fn held_page(&self, skip: &mut usize, keys: &mut Vec<Hash>, limit: usize) {
        for held in self.held.values() {
            let room = limit - keys.len();
            if room == 0 {
                return;
            }
            if *skip >= held.len() {
                *skip -= held.len();
                continue;
            }
            keys.extend(held.iter().skip(*skip).take(room));
            *skip = 0;
        }
    }

    /// The keys of the locks `branch` holds, or every branch's where absent, appended to `keys`,
    /// which the caller sizes with [`Self::held_count`].
    fn held_keys(&self, branch: Option<BranchId>, keys: &mut Vec<Hash>) {
        match branch {
            Some(branch) => {
                if let Some(held) = self.held.get(&branch) {
                    keys.extend(held);
                }
            }
            None => {
                for held in self.held.values() {
                    keys.extend(held);
                }
            }
        }
    }
}

impl Row {
    fn chain(&self) -> Chain {
        match &self.chain {
            None => Chain::None,
            Some(ChainState::Pending) => Chain::Pending,
            Some(ChainState::Latest(latest)) => Chain::Latest(*latest),
        }
    }

    fn indexed(&self) -> Indexed {
        Indexed {
            holder: self.lock.as_ref().map(|lock| lock.holder.branch),
            chain: self.chain.is_some(),
        }
    }

    /// The row's lock where it hasn't expired at `now`.
    fn live_lock(&self, now: u64) -> Option<&LockHolder> {
        self.lock
            .as_ref()
            .map(|lock| &lock.holder)
            .filter(|holder| holder.expires_at >= now)
    }

    /// The row's lock where it hasn't expired at `now`, for writing.
    fn live_lock_mut(&mut self, now: u64) -> Option<&mut LockHolder> {
        self.lock
            .as_mut()
            .map(|lock| &mut lock.holder)
            .filter(|holder| holder.expires_at >= now)
    }

    /// Whether the row's lock, live or not, is still in `range`, where the index listed the row
    /// for it. The row's scope is the one its key derives from, so only the holder branch, which a
    /// move changes after the listing copied the key out of the index, needs checking.
    fn still_in_range(&self, range: HeldRange) -> bool {
        match range {
            HeldRange::Repository | HeldRange::Scope(_) => true,
            HeldRange::Branch { branch, .. } => self
                .lock
                .as_ref()
                .is_some_and(|lock| lock.holder.branch == branch),
        }
    }
}

/// Whether `lock` is held by `holder`, and by `owner` where one is given.
fn held_by(lock: &LockHolder, holder: BranchId, owner: Option<&str>) -> bool {
    lock.branch == holder && owner.is_none_or(|owner| *lock.owner == *owner)
}

impl LocalCausalLockStore {
    /// An empty store that grants locks for `lease`, judges expiry by `clock` and records its
    /// operations in `metrics`.
    pub fn new(lease: Lease, clock: Clock, metrics: CausalLockMetrics) -> Self {
        Self {
            items: DashMap::new(),
            index: DashMap::new(),
            lease,
            clock,
            metrics,
            #[cfg(feature = "test-util")]
            visits: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "test-util")]
            largest_page: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(feature = "test-util")]
            after_held_keys: std::sync::Mutex::new(None),
            #[cfg(feature = "test-util")]
            after_held_keys_armed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Counts `count` keys a listing or a reap reads, for the tests that check what one costs.
    #[inline]
    fn visited(&self, count: usize) {
        #[cfg(feature = "test-util")]
        self.visits
            .fetch_add(count as u64, std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(feature = "test-util"))]
        let _ = count;
    }

    /// Lists `key`, of `scope` in `repository`, in the index as `after` says, where `before` is
    /// what it was listed for. Called under the item's lock.
    fn reindex(
        &self,
        key: Hash,
        repository: RepositoryId,
        scope: Context,
        before: Indexed,
        after: Indexed,
    ) {
        if before == after {
            return;
        }
        // `DashMap::entry` is safe here: it is not held across any awaits, and no lock is taken
        // while it is held
        #[allow(clippy::disallowed_methods)]
        match self.index.entry(repository) {
            Entry::Occupied(mut entry) => {
                let scopes = &mut entry.get_mut().scopes;
                let scope_index = scopes.entry(scope).or_default();
                scope_index.change(key, before, after);
                if scope_index.is_empty() {
                    scopes.remove(&scope);
                    if scopes.is_empty() {
                        entry.remove();
                    }
                }
            }
            Entry::Vacant(entry) => {
                let mut scope_index = ScopeIndex::default();
                scope_index.change(key, before, after);
                if !scope_index.is_empty() {
                    entry.insert(RepositoryIndex {
                        scopes: HashMap::from([(scope, scope_index)]),
                    });
                }
            }
        }
    }

    /// The keys of `repository` whose lock, expired or not, the index lists in `range`, copied
    /// out of the index so that its lock is released before any item is read.
    fn held_keys(&self, repository: RepositoryId, range: HeldRange) -> Vec<Hash> {
        let Some(index) = self.index.get(&repository) else {
            return Vec::new();
        };
        let (scope, branch) = match range {
            HeldRange::Repository => {
                let count = index
                    .scopes
                    .values()
                    .map(|scope| scope.held_count(None))
                    .sum();
                let mut keys = Vec::with_capacity(count);
                for scope in index.scopes.values() {
                    scope.held_keys(None, &mut keys);
                }
                return keys;
            }
            HeldRange::Scope(scope) => (scope, None),
            HeldRange::Branch { scope, branch } => (scope, Some(branch)),
        };
        let Some(scope) = index.scopes.get(&scope) else {
            return Vec::new();
        };
        let mut keys = Vec::with_capacity(scope.held_count(branch));
        scope.held_keys(branch, &mut keys);
        keys
    }

    /// Appends to `keys`, which the caller empties, at most [`REAP_BATCH`] keys of `repository`
    /// whose lock, expired or not, the index lists, in the index's order past the first `passed`
    /// of them, copied out of the index so that its lock is released before any item is read. It
    /// copies only the page's keys, and its time under the index's lock grows with the keys it
    /// passes to reach them: a whole reap of n keys one branch holds walks past about
    /// n² / (2 × [`REAP_BATCH`]) of them in total, fewer where they spread over branches, whose
    /// sets it passes whole, in passes none longer than one full copy.
    fn held_page(&self, repository: RepositoryId, passed: usize, keys: &mut Vec<Hash>) {
        let Some(index) = self.index.get(&repository) else {
            return;
        };
        let mut skip = passed;
        for scope in index.scopes.values() {
            if keys.len() == REAP_BATCH {
                break;
            }
            scope.held_page(&mut skip, keys, REAP_BATCH);
        }
        #[cfg(feature = "test-util")]
        self.largest_page
            .fetch_max(keys.len(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Applies `change` to the row under `key`, where one exists, keeps the index to what the
    /// row then carries, and removes the row when it is left with neither half. What `change`
    /// returns, absent where no row exists.
    fn change_row<R>(&self, key: Hash, change: impl FnOnce(&mut Row) -> R) -> Option<R> {
        // `DashMap::entry` is safe here: it is not held across any awaits, and the only lock taken
        // while it is held is the index's, which is never held while an item's is taken
        #[allow(clippy::disallowed_methods)]
        let Entry::Occupied(mut entry) = self.items.entry(key) else {
            return None;
        };
        let Item::Entry(row) = entry.get_mut() else {
            return None;
        };
        let before = row.indexed();
        let changed = change(row);
        let after = row.indexed();
        self.reindex(key, row.repository, row.scope, before, after);
        if after == Indexed::NOTHING {
            entry.remove();
        }
        Some(changed)
    }

    /// Writes `chain` as the chain half of the row under `key` where `writes` accepts the row's
    /// current chain half, creating the row, of `repository` and `scope`, where none exists.
    fn write_chain(
        &self,
        key: Hash,
        repository: RepositoryId,
        scope: Context,
        chain: ChainState,
        writes: impl FnOnce(Option<&ChainState>) -> bool,
    ) {
        // `DashMap::entry` is safe here: it is not held across any awaits, and the only lock taken
        // while it is held is the index's, which is never held while an item's is taken
        #[allow(clippy::disallowed_methods)]
        match self.items.entry(key) {
            Entry::Vacant(entry) => {
                let after = Indexed {
                    holder: None,
                    chain: true,
                };
                self.reindex(key, repository, scope, Indexed::NOTHING, after);
                entry.insert(Item::Entry(Row {
                    repository,
                    scope,
                    chain: Some(chain),
                    lock: None,
                }));
            }
            Entry::Occupied(mut entry) => {
                if let Item::Entry(row) = entry.get_mut()
                    && writes(row.chain.as_ref())
                {
                    let before = row.indexed();
                    row.chain = Some(chain);
                    self.reindex(key, row.repository, row.scope, before, row.indexed());
                }
            }
        }
    }

    /// Reserves `entry.key` as [`CausalLockStore::reserve_one`] describes.
    fn reserve_entry(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let now = self.clock.now();
        let lock = || LockHalf {
            file: entry.file,
            holder: LockHolder {
                branch: holder,
                owner: Arc::clone(owner),
                transaction,
                confirmed: false,
                expires_at: now.saturating_add(self.lease.reservation_ms),
                observed_latest: None,
                granted_content: entry.granted_content,
                node_id: entry.node_id,
                resolved_revision: entry.resolved_revision,
            },
        };
        // `DashMap::entry` is safe here: it is not held across any awaits, and the only lock taken
        // while it is held is the index's, which is never held while an item's is taken
        #[allow(clippy::disallowed_methods)]
        match self.items.entry(entry.key) {
            Entry::Vacant(vacant) => {
                let after = Indexed {
                    holder: Some(holder),
                    chain: false,
                };
                self.reindex(entry.key, repository, scope, Indexed::NOTHING, after);
                vacant.insert(Item::Entry(Row {
                    repository,
                    scope,
                    chain: None,
                    lock: Some(Box::new(lock())),
                }));
                Ok(Chain::None)
            }
            Entry::Occupied(mut occupied) => {
                let Item::Entry(row) = occupied.get_mut() else {
                    return Err(ReservationFailure::Store(LockError::internal(
                        "an entry key names a backfill marker",
                    )));
                };
                if let Some(current) = row.live_lock(now)
                    && (current.confirmed || current.transaction != transaction)
                {
                    return Err(ReservationFailure::Conflict(Box::new(
                        ReservationConflict {
                            holder: current.clone(),
                            chain: row.chain(),
                        },
                    )));
                }
                let before = row.indexed();
                match &mut row.lock {
                    Some(half) => **half = lock(),
                    None => row.lock = Some(Box::new(lock())),
                }
                self.reindex(entry.key, row.repository, row.scope, before, row.indexed());
                Ok(row.chain())
            }
        }
    }

    /// The lock `row` carries as a listing of `filter` reports it, where it is unexpired at
    /// `now` and `filter` selects it.
    fn listed(row: &Row, key: Hash, now: u64, filter: &HeldFilter) -> Option<HeldLock> {
        let lock = row.lock.as_ref()?;
        if lock.holder.expires_at < now
            || !row.still_in_range(filter.range)
            || filter
                .owner
                .as_ref()
                .is_some_and(|owner| *lock.holder.owner != **owner)
        {
            return None;
        }
        Some(HeldLock {
            key,
            scope: row.scope,
            file: lock.file,
            holder: lock.holder.clone(),
        })
    }
}

impl LocalCausalLockStore {
    /// [`CausalLockStore::reserve_one`], synchronously.
    pub fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let started = Instant::now();
        let outcome = self.reserve_entry(transaction, holder, owner, repository, scope, entry);
        self.metrics.record_reserve(started, &outcome);
        outcome
    }

    /// [`CausalLockStore::confirm`], without a boxed future.
    pub fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send {
        self.metrics.timed(Operation::Confirm, async move {
            let now = self.clock.now();
            let expires_at = now.saturating_add(self.lease.lock_ms);
            let mut not_confirmed = Vec::new();
            for (key, observed_latest) in entries {
                let confirmed = self.change_row(*key, |row| {
                    let Some(lock) = row.live_lock_mut(now) else {
                        return false;
                    };
                    if lock.transaction != transaction {
                        return false;
                    }
                    if !lock.confirmed {
                        lock.confirmed = true;
                        lock.observed_latest = *observed_latest;
                        lock.expires_at = expires_at;
                    }
                    true
                });
                if confirmed != Some(true) {
                    not_confirmed.push(*key);
                }
            }
            Ok(not_confirmed)
        })
    }

    /// [`CausalLockStore::cancel`], without a boxed future. A row's lock and its chain change in
    /// one step under the row's lock, so whether the reservation found a chain decides nothing
    /// here: the row is removed where it is left with neither half.
    pub fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::Cancel, async move {
            for (key, _found_chain) in entries {
                self.change_row(*key, |row| {
                    if row.lock.as_ref().is_some_and(|lock| {
                        lock.holder.transaction == transaction && !lock.holder.confirmed
                    }) {
                        row.lock = None;
                    }
                });
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::confirm_moves`], without a boxed future. The row records its scope, so
    /// `scope` isn't read.
    pub fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        _scope: Context,
        moves: &[Move],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send {
        self.metrics.timed(Operation::ConfirmMoves, async move {
            let now = self.clock.now();
            let expires_at = now.saturating_add(self.lease.lock_ms);
            let mut not_moved = Vec::new();
            for entry in moves {
                let moved = self.change_row(entry.key, |row| {
                    let Some(lock) = row.live_lock_mut(now) else {
                        return false;
                    };
                    if lock.confirmed && lock.branch == holder && lock.transaction == transaction {
                        return true;
                    }
                    if !lock.confirmed
                        || lock.transaction != entry.from_transaction
                        || !held_by(lock, entry.from, Some(owner))
                    {
                        return false;
                    }
                    lock.branch = holder;
                    lock.transaction = transaction;
                    lock.expires_at = expires_at;
                    lock.granted_content = entry.granted_content;
                    lock.node_id = entry.node_id;
                    lock.resolved_revision = entry.resolved_revision;
                    true
                });
                if moved != Some(true) {
                    not_moved.push(entry.key);
                }
            }
            Ok(not_moved)
        })
    }

    /// [`CausalLockStore::renew`], without a boxed future.
    pub fn renew(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> impl Future<Output = Result<Vec<Option<u64>>, LockError>> + Send {
        self.metrics.timed(Operation::Renew, async move {
            let now = self.clock.now();
            let expires_at = now.saturating_add(self.lease.lock_ms);
            let mut renewed = Vec::with_capacity(keys.len());
            for key in keys {
                let expiry = self.items.get_mut(key).and_then(|mut item| {
                    let Item::Entry(row) = &mut *item else {
                        return None;
                    };
                    let lock = row.live_lock_mut(now)?;
                    if !lock.confirmed || !held_by(lock, holder, owner) {
                        return None;
                    }
                    lock.expires_at = expires_at;
                    Some(expires_at)
                });
                renewed.push(expiry);
            }
            Ok(renewed)
        })
    }

    /// [`CausalLockStore::release`], without a boxed future.
    pub fn release<'a>(
        &'a self,
        owner: Option<&'a str>,
        keys: &'a [(BranchId, FileKey)],
        released: &'a mut Released,
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        self.metrics.timed(Operation::Release, async move {
            for &(holder, FileKey { key, .. }) in keys {
                let lock = self.change_row(key, |row| {
                    row.lock
                        .take_if(|lock| held_by(&lock.holder, holder, owner))
                        .map(|lock| (*lock).released(row.repository))
                });
                match lock.flatten() {
                    Some(lock) => released.released.push(lock),
                    None => released.refused.push(key),
                }
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::release_taken`], without a boxed future.
    pub fn release_taken(
        &self,
        transaction: TransactionId,
        keys: &[FileKey],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::ReleaseTaken, async move {
            for file in keys {
                self.change_row(file.key, |row| {
                    row.lock
                        .take_if(|lock| lock.holder.transaction == transaction);
                });
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::conclude`], without a boxed future.
    pub fn conclude(
        &self,
        _repository: RepositoryId,
        _scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send {
        self.metrics.timed(Operation::Conclude, async move {
            let mut refused = Vec::new();
            for conclusion in entries {
                let concluded = self.change_row(conclusion.key, |row| {
                    let Some(lock) = &row.lock else {
                        return row.chain() == Chain::Latest(conclusion.latest);
                    };
                    if !lock.holder.confirmed
                        || lock.holder.transaction != conclusion.transaction
                        || !held_by(&lock.holder, holder, Some(owner))
                    {
                        return false;
                    }
                    row.lock = None;
                    row.chain = Some(ChainState::Latest(conclusion.latest));
                    true
                });
                if concluded != Some(true) {
                    refused.push(conclusion.key);
                }
            }
            Ok(refused)
        })
    }

    /// [`CausalLockStore::force_release`], without a boxed future: the owner check is made under
    /// the item's lock.
    pub fn force_release<'a>(
        &'a self,
        keys: &'a [FileKey],
        owner: Option<&'a str>,
        released: &'a mut Vec<ReleasedLock>,
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        self.metrics.timed(Operation::ForceRelease, async move {
            for FileKey { key, .. } in keys {
                let lock = self.change_row(*key, |row| {
                    row.lock
                        .take_if(|lock| owner.is_none_or(|owner| *lock.holder.owner == *owner))
                        .map(|lock| (*lock).released(row.repository))
                });
                released.extend(lock.flatten());
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::holders`], without a boxed future.
    pub fn holders(
        &self,
        keys: &[Hash],
    ) -> impl Future<Output = Result<Vec<Option<LockHolder>>, LockError>> + Send {
        self.metrics.timed(Operation::Holders, async move {
            let now = self.clock.now();
            let mut holders = Vec::with_capacity(keys.len());
            for key in keys {
                holders.push(self.items.get(key).and_then(|item| match &*item {
                    Item::Entry(row) => row.live_lock(now).cloned(),
                    Item::Backfill(_) => None,
                }));
            }
            Ok(holders)
        })
    }

    /// [`CausalLockStore::held`], without a boxed future. Reads the keys the index lists in
    /// `filter.range`, and each of their items.
    pub fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> impl Future<Output = Result<HeldStream, LockError>> + Send {
        self.metrics.timed(Operation::Held, async move {
            let now = self.clock.now();
            let keys = self.held_keys(repository, filter.range);
            #[cfg(feature = "test-util")]
            self.held_keys_copied();
            self.visited(keys.len());
            let mut held = Vec::with_capacity(keys.len());
            for key in keys {
                let Some(item) = self.items.get(&key) else {
                    continue;
                };
                if let Item::Entry(row) = &*item
                    && let Some(lock) = Self::listed(row, key, now, &filter)
                {
                    held.push(lock);
                }
            }
            Ok(futures::stream::iter(held).map(Ok).boxed())
        })
    }

    /// [`CausalLockStore::latest`], without a boxed future.
    pub fn latest(
        &self,
        _repository: RepositoryId,
        keys: &[Hash],
    ) -> impl Future<Output = Result<Vec<Chain>, LockError>> + Send {
        self.metrics.timed(Operation::Latest, async move {
            let mut chains = Vec::with_capacity(keys.len());
            for key in keys {
                chains.push(
                    self.items
                        .get(key)
                        .map_or(Chain::None, |item| match &*item {
                            Item::Entry(row) => row.chain(),
                            Item::Backfill(_) => Chain::None,
                        }),
                );
            }
            Ok(chains)
        })
    }

    /// [`CausalLockStore::clear_latest`], without a boxed future.
    pub fn clear_latest(
        &self,
        _repository: RepositoryId,
        _scope: Context,
        keys: &[Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::ClearLatest, async move {
            for key in keys {
                self.change_row(*key, |row| row.chain = None);
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::set_if_absent`], without a boxed future.
    pub fn set_if_absent(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[Seed],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::SetIfAbsent, async move {
            for seed in entries {
                self.write_chain(
                    seed.key,
                    repository,
                    scope,
                    ChainState::Latest(seed.latest),
                    |current| current.is_none_or(|current| matches!(current, ChainState::Pending)),
                );
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::mark_pending`], without a boxed future.
    pub fn mark_pending(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[FileKey],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::MarkPending, async move {
            for entry in entries {
                self.write_chain(
                    entry.key,
                    repository,
                    scope,
                    ChainState::Pending,
                    |current| current.is_none(),
                );
            }
            Ok(())
        })
    }
    /// [`CausalLockStore::backfill_state`], without a boxed future.
    pub fn backfill_state(
        &self,
        repository: RepositoryId,
    ) -> impl Future<Output = Result<Option<Arc<BackfillState>>, LockError>> + Send {
        self.metrics.timed(Operation::BackfillState, async move {
            Ok(self
                .items
                .get(&backfill_key(repository))
                .and_then(|item| match &*item {
                    Item::Backfill(state) => Some(Arc::clone(state)),
                    Item::Entry(_) => None,
                }))
        })
    }

    /// [`CausalLockStore::mark_backfill_complete`], without a boxed future.
    pub fn mark_backfill_complete(
        &self,
        repository: RepositoryId,
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics
            .timed(Operation::MarkBackfillComplete, async move {
                // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
                #[allow(clippy::disallowed_methods)]
                self.items
                    .entry(backfill_key(repository))
                    .or_insert_with(|| Item::Backfill(Arc::default()));
                Ok(())
            })
    }

    /// [`CausalLockStore::set_pending_extensions`], without a boxed future. The state is copied
    /// where a reader still holds it, and changed in place otherwise.
    pub fn set_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics
            .timed(Operation::SetPendingExtensions, async move {
                let Some(mut item) = self.items.get_mut(&backfill_key(repository)) else {
                    return Ok(());
                };
                let Item::Backfill(shared) = &mut *item else {
                    return Ok(());
                };
                let state = Arc::make_mut(shared);
                for extension in add {
                    if !state.pending_extensions.contains(extension) {
                        state.pending_extensions.push(extension.clone());
                    }
                }
                state
                    .pending_extensions
                    .retain(|extension| !remove.contains(extension));
                Ok(())
            })
    }

    /// [`CausalLockStore::scope_entries`], without a boxed future: the keys the index lists for
    /// the scope.
    pub fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> impl Future<Output = Result<KeyStream, LockError>> + Send {
        self.metrics.timed(Operation::ScopeEntries, async move {
            let keys: Vec<Hash> = self
                .index
                .get(&repository)
                .and_then(|index| {
                    index
                        .scopes
                        .get(&scope)
                        .map(|scope| scope.chains.iter().copied().collect())
                })
                .unwrap_or_default();
            self.visited(keys.len());
            Ok(futures::stream::iter(keys).map(Ok).boxed())
        })
    }

    /// [`CausalLockStore::count`], without a boxed future: the size of the map, every row,
    /// whether it carries a latest entry, a pending mark or only a lock, and every backfill
    /// marker.
    pub fn count(&self) -> impl Future<Output = Result<u64, LockError>> + Send {
        self.metrics
            .timed(Operation::Count, async move { Ok(self.items.len() as u64) })
    }

    /// [`Self::reap_into`] of every repository the index lists a key of, which include every
    /// repository whose locks the store holds, so a sweep of it needs no listing of the server's
    /// repositories. Allocates the list of those repositories.
    pub async fn reap_indexed_into(&self, reaped: &mut Reaped, sink: &mut dyn ReapSink) {
        let repositories: Vec<RepositoryId> = self.index.iter().map(|entry| *entry.key()).collect();
        self.reap_into(&repositories, reaped, sink).await;
    }

    /// [`CausalLockStore::reap_into`]: reads each lock the index lists for each of `repositories`,
    /// a page of at most [`REAP_BATCH`] keys copied out of the index at a time
    /// ([`Self::held_page`]), releases each expired one under its item's lock, and hands the locks
    /// released in a page to `sink` before it copies the next, which goes on past the keys the page
    /// left listed. A write that reorders or removes listed keys between two pages can make the
    /// reap pass over a key, which the next reap reads, or read a key again, which releases nothing
    /// more. Each page costs what [`Self::held_page`] says. The reap yields to the runtime after
    /// each page, the last of each repository included, holding no lock of the index, so that its
    /// worker runs other tasks during a reap of many pages or many repositories. Holds one buffer
    /// of [`REAP_BATCH`] keys per call. A reap in memory can't fail.
    pub async fn reap_into(
        &self,
        repositories: &[RepositoryId],
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
    ) {
        let started = Instant::now();
        let mut in_sink = Duration::ZERO;
        let now = self.clock.now();
        let mut keys = Vec::with_capacity(REAP_BATCH);
        for repository in repositories {
            let mut passed = 0;
            loop {
                keys.clear();
                self.held_page(*repository, passed, &mut keys);
                self.visited(keys.len());
                let released = reaped.released.len();
                self.reap_keys(&keys, now, reaped);
                passed += keys.len() - (reaped.released.len() - released);
                in_sink += hand_reaped(&self.metrics, &mut reaped.released, sink, now).await;
                tokio::task::yield_now().await;
                if keys.len() < REAP_BATCH {
                    break;
                }
            }
        }
        self.metrics.record_reap(started, in_sink, reaped);
    }

    /// Releases each lock of `keys` whose expiry is earlier than `now`, under its item's lock,
    /// counting it in `reaped` and adding it to [`Reaped::released`].
    fn reap_keys(&self, keys: &[Hash], now: u64, reaped: &mut Reaped) {
        for &key in keys {
            self.change_row(key, |row| {
                let Some(lock) = row.lock.take_if(|lock| lock.holder.expires_at < now) else {
                    return;
                };
                if lock.holder.confirmed {
                    reaped.expired += 1;
                } else {
                    reaped.abandoned += 1;
                }
                reaped.released.push((*lock).released(row.repository));
            });
        }
    }
}

#[lore_macro::async_trait_impl]
impl CausalLockStore for LocalCausalLockStore {
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        LocalCausalLockStore::reserve_one(
            self,
            transaction,
            holder,
            owner,
            repository,
            scope,
            entry,
        )
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<Vec<Hash>, LockError> {
        LocalCausalLockStore::confirm(self, transaction, entries).await
    }

    async fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::cancel(self, transaction, entries).await
    }

    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        scope: Context,
        moves: &[Move],
    ) -> Result<Vec<Hash>, LockError> {
        LocalCausalLockStore::confirm_moves(self, transaction, holder, owner, scope, moves).await
    }

    async fn renew(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<Vec<Option<u64>>, LockError> {
        LocalCausalLockStore::renew(self, holder, owner, keys).await
    }

    async fn release(
        &self,
        owner: Option<&str>,
        keys: &[(BranchId, FileKey)],
        released: &mut Released,
    ) -> Result<(), LockError> {
        LocalCausalLockStore::release(self, owner, keys, released).await
    }

    async fn release_taken(
        &self,
        transaction: TransactionId,
        keys: &[FileKey],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::release_taken(self, transaction, keys).await
    }

    async fn conclude(
        &self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> Result<Vec<Hash>, LockError> {
        LocalCausalLockStore::conclude(self, repository, scope, holder, owner, entries).await
    }

    async fn force_release(
        &self,
        keys: &[FileKey],
        owner: Option<&str>,
        released: &mut Vec<ReleasedLock>,
    ) -> Result<(), LockError> {
        LocalCausalLockStore::force_release(self, keys, owner, released).await
    }

    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError> {
        LocalCausalLockStore::holders(self, keys).await
    }

    async fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> Result<HeldStream, LockError> {
        LocalCausalLockStore::held(self, repository, filter).await
    }

    async fn latest(
        &self,
        repository: RepositoryId,
        keys: &[Hash],
    ) -> Result<Vec<Chain>, LockError> {
        LocalCausalLockStore::latest(self, repository, keys).await
    }

    async fn clear_latest(
        &self,
        repository: RepositoryId,
        scope: Context,
        keys: &[Hash],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::clear_latest(self, repository, scope, keys).await
    }

    async fn set_if_absent(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[Seed],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::set_if_absent(self, repository, scope, entries).await
    }

    async fn mark_pending(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[FileKey],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::mark_pending(self, repository, scope, entries).await
    }

    async fn backfill_state(
        &self,
        repository: RepositoryId,
    ) -> Result<Option<Arc<BackfillState>>, LockError> {
        LocalCausalLockStore::backfill_state(self, repository).await
    }

    async fn mark_backfill_complete(&self, repository: RepositoryId) -> Result<(), LockError> {
        LocalCausalLockStore::mark_backfill_complete(self, repository).await
    }

    async fn set_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::set_pending_extensions(self, repository, add, remove).await
    }

    async fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> Result<KeyStream, LockError> {
        LocalCausalLockStore::scope_entries(self, repository, scope).await
    }

    async fn count(&self) -> Result<u64, LockError> {
        LocalCausalLockStore::count(self).await
    }

    async fn reap_into(
        &self,
        repositories: &[RepositoryId],
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
    ) {
        LocalCausalLockStore::reap_into(self, repositories, reaped, sink).await;
    }
}

/// The server's causal lock store: the in-memory store, called directly, or a plugin's, called
/// through [`CausalLockStore`].
///
/// It has the methods of [`CausalLockStore`], `reserve_one` and `cancel` through [`Reserve`], each
/// returning the store's own future. A call on the in-memory store allocates no boxed future; a
/// plugin's call boxes its future, as every call through the trait does.
#[derive(Clone)]
pub enum CausalStore {
    /// The in-memory store of lock-store mode `local`.
    Local(Arc<LocalCausalLockStore>),
    /// The causal lock store of a lock-store plugin.
    Plugin(Arc<dyn CausalLockStore>),
}

impl CausalStore {
    /// [`CausalLockStore::confirm`].
    pub fn confirm<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, Option<Hash>)],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.confirm(transaction, entries)),
            Self::Plugin(store) => Either::Right(store.confirm(transaction, entries)),
        }
    }

    /// [`CausalLockStore::confirm_moves`].
    pub fn confirm_moves<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a str,
        scope: Context,
        moves: &'a [Move],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => {
                Either::Left(store.confirm_moves(transaction, holder, owner, scope, moves))
            }
            Self::Plugin(store) => {
                Either::Right(store.confirm_moves(transaction, holder, owner, scope, moves))
            }
        }
    }

    /// [`CausalLockStore::renew`].
    pub fn renew<'a>(
        &'a self,
        holder: BranchId,
        owner: Option<&'a str>,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<Vec<Option<u64>>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.renew(holder, owner, keys)),
            Self::Plugin(store) => Either::Right(store.renew(holder, owner, keys)),
        }
    }

    /// [`CausalLockStore::release`].
    pub fn release<'a>(
        &'a self,
        owner: Option<&'a str>,
        keys: &'a [(BranchId, FileKey)],
        released: &'a mut Released,
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.release(owner, keys, released)),
            Self::Plugin(store) => Either::Right(store.release(owner, keys, released)),
        }
    }

    /// [`CausalLockStore::release_taken`].
    pub fn release_taken<'a>(
        &'a self,
        transaction: TransactionId,
        keys: &'a [FileKey],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.release_taken(transaction, keys)),
            Self::Plugin(store) => Either::Right(store.release_taken(transaction, keys)),
        }
    }

    /// [`CausalLockStore::conclude`].
    pub fn conclude<'a>(
        &'a self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &'a str,
        entries: &'a [Conclusion],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => {
                Either::Left(store.conclude(repository, scope, holder, owner, entries))
            }
            Self::Plugin(store) => {
                Either::Right(store.conclude(repository, scope, holder, owner, entries))
            }
        }
    }

    /// [`CausalLockStore::force_release`].
    pub fn force_release<'a>(
        &'a self,
        keys: &'a [FileKey],
        owner: Option<&'a str>,
        released: &'a mut Vec<ReleasedLock>,
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.force_release(keys, owner, released)),
            Self::Plugin(store) => Either::Right(store.force_release(keys, owner, released)),
        }
    }

    /// [`CausalLockStore::holders`].
    pub fn holders<'a>(
        &'a self,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<Vec<Option<LockHolder>>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.holders(keys)),
            Self::Plugin(store) => Either::Right(store.holders(keys)),
        }
    }

    /// [`CausalLockStore::held`].
    pub fn held<'a>(
        &'a self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> impl Future<Output = Result<HeldStream, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.held(repository, filter)),
            Self::Plugin(store) => Either::Right(store.held(repository, filter)),
        }
    }

    /// [`CausalLockStore::latest`].
    pub fn latest<'a>(
        &'a self,
        repository: RepositoryId,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<Vec<Chain>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.latest(repository, keys)),
            Self::Plugin(store) => Either::Right(store.latest(repository, keys)),
        }
    }

    /// [`CausalLockStore::clear_latest`].
    pub fn clear_latest<'a>(
        &'a self,
        repository: RepositoryId,
        scope: Context,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.clear_latest(repository, scope, keys)),
            Self::Plugin(store) => Either::Right(store.clear_latest(repository, scope, keys)),
        }
    }

    /// [`CausalLockStore::set_if_absent`].
    pub fn set_if_absent<'a>(
        &'a self,
        repository: RepositoryId,
        scope: Context,
        entries: &'a [Seed],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.set_if_absent(repository, scope, entries)),
            Self::Plugin(store) => Either::Right(store.set_if_absent(repository, scope, entries)),
        }
    }

    /// [`CausalLockStore::mark_pending`].
    pub fn mark_pending<'a>(
        &'a self,
        repository: RepositoryId,
        scope: Context,
        entries: &'a [FileKey],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.mark_pending(repository, scope, entries)),
            Self::Plugin(store) => Either::Right(store.mark_pending(repository, scope, entries)),
        }
    }

    /// [`CausalLockStore::backfill_state`].
    pub fn backfill_state<'a>(
        &'a self,
        repository: RepositoryId,
    ) -> impl Future<Output = Result<Option<Arc<BackfillState>>, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.backfill_state(repository)),
            Self::Plugin(store) => Either::Right(store.backfill_state(repository)),
        }
    }

    /// [`CausalLockStore::mark_backfill_complete`].
    pub fn mark_backfill_complete<'a>(
        &'a self,
        repository: RepositoryId,
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.mark_backfill_complete(repository)),
            Self::Plugin(store) => Either::Right(store.mark_backfill_complete(repository)),
        }
    }

    /// [`CausalLockStore::set_pending_extensions`].
    pub fn set_pending_extensions<'a>(
        &'a self,
        repository: RepositoryId,
        add: &'a [String],
        remove: &'a [String],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => {
                Either::Left(store.set_pending_extensions(repository, add, remove))
            }
            Self::Plugin(store) => {
                Either::Right(store.set_pending_extensions(repository, add, remove))
            }
        }
    }

    /// [`CausalLockStore::scope_entries`].
    pub fn scope_entries<'a>(
        &'a self,
        repository: RepositoryId,
        scope: Context,
    ) -> impl Future<Output = Result<KeyStream, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.scope_entries(repository, scope)),
            Self::Plugin(store) => Either::Right(store.scope_entries(repository, scope)),
        }
    }

    /// [`CausalLockStore::scope_index_lag`].
    pub fn scope_index_lag(&self) -> Duration {
        match self {
            Self::Local(store) => CausalLockStore::scope_index_lag(store.as_ref()),
            Self::Plugin(store) => store.scope_index_lag(),
        }
    }

    /// [`CausalLockStore::count`].
    pub fn count<'a>(&'a self) -> impl Future<Output = Result<u64, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.count()),
            Self::Plugin(store) => Either::Right(store.count()),
        }
    }

    /// [`CausalLockStore::reap_into`].
    pub fn reap_into<'a>(
        &'a self,
        repositories: &'a [RepositoryId],
        reaped: &'a mut Reaped,
        sink: &'a mut dyn ReapSink,
    ) -> impl Future<Output = ()> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.reap_into(repositories, reaped, sink)),
            Self::Plugin(store) => Either::Right(store.reap_into(repositories, reaped, sink)),
        }
    }
}

/// Calls the in-memory store with no boxed future.
///
/// Not `async fn`s, which would hold a second copy of their arguments.
impl Reserve for CausalStore {
    fn reserve_one<'a>(
        &'a self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &'a Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &'a Reservation,
    ) -> impl Future<Output = Result<Chain, ReservationFailure>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(async move {
                store.reserve_one(transaction, holder, owner, repository, scope, entry)
            }),
            Self::Plugin(store) => Either::Right(CausalLockStore::reserve_one(
                &**store,
                transaction,
                holder,
                owner,
                repository,
                scope,
                entry,
            )),
        }
    }

    fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        entries: &'a [(Hash, bool)],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.cancel(transaction, entries)),
            Self::Plugin(store) => {
                Either::Right(CausalLockStore::cancel(&**store, transaction, entries))
            }
        }
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use lore_base::types::Hash;

    use super::LocalCausalLockStore;

    impl LocalCausalLockStore {
        /// Whether the store holds an item under `key`.
        pub fn has_item(&self, key: &Hash) -> bool {
            self.items.contains_key(key)
        }

        /// How many keys the store's listings and reaps have read since it was made.
        pub fn visits(&self) -> u64 {
            self.visits.load(std::sync::atomic::Ordering::Relaxed)
        }

        /// The most keys one page of a reap has copied out of the index since the store was made.
        pub fn largest_reap_page(&self) -> usize {
            self.largest_page.load(std::sync::atomic::Ordering::Relaxed)
        }

        /// Runs `hook` on the store once, in the next listing of locks, after the listing has
        /// copied its keys out of the index and before it reads their items.
        pub fn after_held_keys(
            &self,
            hook: impl Fn(&LocalCausalLockStore) + Send + Sync + 'static,
        ) {
            let mut armed = self
                .after_held_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *armed = Some(Box::new(hook));
            self.after_held_keys_armed
                .store(true, std::sync::atomic::Ordering::Release);
        }

        /// Runs the hook [`Self::after_held_keys`] armed, where one is armed, and disarms it;
        /// returns at once where none is.
        pub(super) fn held_keys_copied(&self) {
            if !self
                .after_held_keys_armed
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            let hook = {
                let mut armed = self
                    .after_held_keys
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.after_held_keys_armed
                    .store(false, std::sync::atomic::Ordering::Release);
                armed.take()
            };
            if let Some(hook) = hook {
                hook(self);
            }
        }
    }

    /// A hook a test runs between a listing's copy of its keys and its reads of their items.
    pub(super) type HeldKeysHook = Box<dyn Fn(&LocalCausalLockStore) + Send + Sync>;
}
