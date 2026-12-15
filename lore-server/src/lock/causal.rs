// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! [`LocalCausalLockStore`], a causal lock store in memory, and [`CausalStore`], the server's
//! causal lock store.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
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
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::backfill_key;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::metrics::Operation;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;

/// A causal lock store in memory, one map item per entry key and one per repository's backfill
/// marker, so that both are lost together when the process ends.
///
/// Each key is read and written under its map shard's lock, which makes every per-key condition
/// and its write one step. The listings ([`CausalLockStore::held`],
/// [`CausalLockStore::scope_entries`]) collect their items before streaming them.
pub struct LocalCausalLockStore {
    items: DashMap<Hash, Item>,
    lease: Lease,
    clock: Clock,
    metrics: CausalLockMetrics,
}

/// One map item. Nearly every item is an entry and a repository has one backfill marker, so the
/// entry stays inline: boxing it would allocate per entry to shrink the markers.
enum Item {
    Entry(Row),
    Backfill(Arc<BackfillState>),
}

/// Both halves of a `(repository, scope, file)`, with the repository the scope belongs to, which
/// the write that creates the row records. A row with neither half is removed.
///
/// The lock half is boxed: a row carries one only while a lock is held, and inline it would make
/// every row that carries only a chain carry the lock's size too.
struct Row {
    repository: RepositoryId,
    chain: Option<ChainHalf>,
    lock: Option<Box<LockHalf>>,
}

/// The chain half, with the scope [`CausalLockStore::scope_entries`] selects by.
struct ChainHalf {
    scope: Context,
    state: ChainState,
}

enum ChainState {
    Pending,
    Latest(Latest),
}

struct LockHalf {
    file: Context,
    holder: LockHolder,
}

impl Row {
    fn chain(&self) -> Chain {
        match &self.chain {
            None => Chain::None,
            Some(ChainHalf {
                state: ChainState::Pending,
                ..
            }) => Chain::Pending,
            Some(ChainHalf {
                state: ChainState::Latest(latest),
                ..
            }) => Chain::Latest(*latest),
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
            lease,
            clock,
            metrics,
        }
    }

    /// Applies `change` to the row under `key`, where one exists, and removes the row when it is
    /// left with neither half.
    fn change_row(&self, key: Hash, change: impl FnOnce(&mut Row)) {
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        let Entry::Occupied(mut entry) = self.items.entry(key) else {
            return;
        };
        let Item::Entry(row) = entry.get_mut() else {
            return;
        };
        change(row);
        if row.chain.is_none() && row.lock.is_none() {
            entry.remove();
        }
    }

    /// Writes `chain` as the chain half of the row under `key` where `writes` accepts the row's
    /// current chain half, creating the row, of `repository`, where none exists.
    fn write_chain(
        &self,
        key: Hash,
        repository: RepositoryId,
        chain: ChainHalf,
        writes: impl FnOnce(Option<&ChainHalf>) -> bool,
    ) {
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        match self.items.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Item::Entry(Row {
                    repository,
                    chain: Some(chain),
                    lock: None,
                }));
            }
            Entry::Occupied(mut entry) => {
                if let Item::Entry(row) = entry.get_mut()
                    && writes(row.chain.as_ref())
                {
                    row.chain = Some(chain);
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
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        match self.items.entry(entry.key) {
            Entry::Vacant(vacant) => {
                vacant.insert(Item::Entry(Row {
                    repository,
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
                match &mut row.lock {
                    Some(half) => **half = lock(),
                    None => row.lock = Some(Box::new(lock())),
                }
                Ok(row.chain())
            }
        }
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
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        let started = Instant::now();
        let outcome = self.reserve_entry(transaction, holder, owner, repository, entry);
        self.metrics.record_reserve(started, &outcome);
        outcome
    }

    /// [`CausalLockStore::confirm`], without a boxed future.
    pub fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> impl Future<Output = Result<u32, LockError>> + Send {
        self.metrics.timed(Operation::Confirm, async move {
            let now = self.clock.now();
            let expires_at = now.saturating_add(self.lease.lock_ms);
            let mut confirmed = 0;
            for (key, observed_latest) in entries {
                let Some(mut item) = self.items.get_mut(key) else {
                    continue;
                };
                let Item::Entry(row) = &mut *item else {
                    continue;
                };
                let Some(lock) = row.live_lock_mut(now) else {
                    continue;
                };
                if lock.transaction != transaction {
                    continue;
                }
                if !lock.confirmed {
                    lock.confirmed = true;
                    lock.observed_latest = *observed_latest;
                    lock.expires_at = expires_at;
                }
                confirmed += 1;
            }
            Ok(confirmed)
        })
    }

    /// [`CausalLockStore::cancel`], without a boxed future.
    pub fn cancel(
        &self,
        transaction: TransactionId,
        keys: &[Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::Cancel, async move {
            for key in keys {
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

    /// [`CausalLockStore::confirm_moves`], without a boxed future.
    pub fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        moves: &[Move],
    ) -> impl Future<Output = Result<u32, LockError>> + Send {
        self.metrics.timed(Operation::ConfirmMoves, async move {
            let now = self.clock.now();
            let expires_at = now.saturating_add(self.lease.lock_ms);
            let mut moved = 0;
            for entry in moves {
                let Some(mut item) = self.items.get_mut(&entry.key) else {
                    continue;
                };
                let Item::Entry(row) = &mut *item else {
                    continue;
                };
                let Some(lock) = row.live_lock_mut(now) else {
                    continue;
                };
                if lock.confirmed && lock.branch == holder && lock.transaction == transaction {
                    moved += 1;
                    continue;
                }
                if !lock.confirmed
                    || lock.transaction != entry.from_transaction
                    || !held_by(lock, entry.from, Some(owner))
                {
                    continue;
                }
                lock.branch = holder;
                lock.transaction = transaction;
                lock.expires_at = expires_at;
                lock.granted_content = entry.granted_content;
                lock.node_id = entry.node_id;
                lock.resolved_revision = entry.resolved_revision;
                moved += 1;
            }
            Ok(moved)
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
    pub fn release(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::Release, async move {
            for key in keys {
                self.change_row(*key, |row| {
                    if row
                        .lock
                        .as_ref()
                        .is_some_and(|lock| held_by(&lock.holder, holder, owner))
                    {
                        row.lock = None;
                    }
                });
            }
            Ok(())
        })
    }

    /// [`CausalLockStore::conclude`], without a boxed future.
    pub fn conclude(
        &self,
        _repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> impl Future<Output = Result<Vec<Hash>, LockError>> + Send {
        self.metrics.timed(Operation::Conclude, async move {
            let mut refused = Vec::new();
            for conclusion in entries {
                let concluded = self.items.get_mut(&conclusion.key).is_some_and(|mut item| {
                    let Item::Entry(row) = &mut *item else {
                        return false;
                    };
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
                    row.chain = Some(ChainHalf {
                        scope,
                        state: ChainState::Latest(conclusion.latest),
                    });
                    true
                });
                if !concluded {
                    refused.push(conclusion.key);
                }
            }
            Ok(refused)
        })
    }

    /// [`CausalLockStore::force_release`], without a boxed future.
    pub fn force_release(
        &self,
        keys: &[Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send {
        self.metrics.timed(Operation::ForceRelease, async move {
            for key in keys {
                self.change_row(*key, |row| row.lock = None);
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

    /// [`CausalLockStore::held`], without a boxed future.
    pub fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> impl Future<Output = Result<HeldStream, LockError>> + Send {
        self.metrics.timed(Operation::Held, async move {
            let now = self.clock.now();
            let mut held = Vec::new();
            for item in self.items.iter() {
                let Item::Entry(row) = item.value() else {
                    continue;
                };
                let Some(lock) = &row.lock else {
                    continue;
                };
                if row.repository != repository || lock.holder.expires_at < now {
                    continue;
                }
                let selected = match &filter {
                    HeldFilter::All => true,
                    HeldFilter::Branch(branch) => lock.holder.branch == *branch,
                    HeldFilter::Owner(owner) => *lock.holder.owner == **owner,
                };
                if selected {
                    held.push(Ok(HeldLock {
                        key: *item.key(),
                        file: lock.file,
                        holder: lock.holder.clone(),
                    }));
                }
            }
            Ok(futures::stream::iter(held).boxed())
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
                let chain = ChainHalf {
                    scope,
                    state: ChainState::Latest(seed.latest),
                };
                self.write_chain(seed.key, repository, chain, |current| {
                    current.is_none_or(|current| matches!(current.state, ChainState::Pending))
                });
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
                let chain = ChainHalf {
                    scope,
                    state: ChainState::Pending,
                };
                self.write_chain(entry.key, repository, chain, |current| current.is_none());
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

    /// [`CausalLockStore::scope_entries`], without a boxed future.
    pub fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> impl Future<Output = Result<KeyStream, LockError>> + Send {
        self.metrics.timed(Operation::ScopeEntries, async move {
            let mut keys = Vec::new();
            for item in self.items.iter() {
                if let Item::Entry(Row {
                    repository: row_repository,
                    chain: Some(chain),
                    ..
                }) = item.value()
                    && *row_repository == repository
                    && chain.scope == scope
                {
                    keys.push(Ok(*item.key()));
                }
            }
            Ok(futures::stream::iter(keys).boxed())
        })
    }

    /// [`CausalLockStore::count`], without a boxed future: the size of the map, every row,
    /// whether it carries a latest entry, a pending mark or only a lock, and every backfill
    /// marker.
    pub fn count(&self) -> impl Future<Output = Result<u64, LockError>> + Send {
        self.metrics
            .timed(Operation::Count, async move { Ok(self.items.len() as u64) })
    }

    /// [`CausalLockStore::reap`], synchronously, in one pass over the map under each shard's lock
    /// in turn. A reap in memory can't fail.
    pub fn reap(&self, repositories: &[RepositoryId]) -> Reaped {
        let started = Instant::now();
        let now = self.clock.now();
        let listed: HashSet<RepositoryId> = repositories.iter().copied().collect();
        let mut reaped = Reaped::default();
        self.items.retain(|_, item| {
            let Item::Entry(row) = item else {
                return true;
            };
            let Some(lock) = &row.lock else {
                return true;
            };
            if lock.holder.expires_at >= now || !listed.contains(&row.repository) {
                return true;
            }
            if lock.holder.confirmed {
                reaped.expired += 1;
            } else {
                reaped.abandoned += 1;
            }
            row.lock = None;
            row.chain.is_some()
        });
        self.metrics.record_reap(started, reaped);
        reaped
    }
}

#[async_trait]
impl CausalLockStore for LocalCausalLockStore {
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        LocalCausalLockStore::reserve_one(self, transaction, holder, owner, repository, entry)
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<u32, LockError> {
        LocalCausalLockStore::confirm(self, transaction, entries).await
    }

    async fn cancel(&self, transaction: TransactionId, keys: &[Hash]) -> Result<(), LockError> {
        LocalCausalLockStore::cancel(self, transaction, keys).await
    }

    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        moves: &[Move],
    ) -> Result<u32, LockError> {
        LocalCausalLockStore::confirm_moves(self, transaction, holder, owner, moves).await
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
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<(), LockError> {
        LocalCausalLockStore::release(self, holder, owner, keys).await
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

    async fn force_release(&self, keys: &[Hash]) -> Result<(), LockError> {
        LocalCausalLockStore::force_release(self, keys).await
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

    async fn reap(&self, repositories: &[RepositoryId]) -> Reaped {
        LocalCausalLockStore::reap(self, repositories)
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
    ) -> impl Future<Output = Result<u32, LockError>> + Send + 'a {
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
        moves: &'a [Move],
    ) -> impl Future<Output = Result<u32, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => {
                Either::Left(store.confirm_moves(transaction, holder, owner, moves))
            }
            Self::Plugin(store) => {
                Either::Right(store.confirm_moves(transaction, holder, owner, moves))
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
        holder: BranchId,
        owner: Option<&'a str>,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.release(holder, owner, keys)),
            Self::Plugin(store) => Either::Right(store.release(holder, owner, keys)),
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
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.force_release(keys)),
            Self::Plugin(store) => Either::Right(store.force_release(keys)),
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

    /// [`CausalLockStore::count`].
    pub fn count<'a>(&'a self) -> impl Future<Output = Result<u64, LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.count()),
            Self::Plugin(store) => Either::Right(store.count()),
        }
    }

    /// [`CausalLockStore::reap`].
    pub fn reap<'a>(
        &'a self,
        repositories: &'a [RepositoryId],
    ) -> impl Future<Output = Reaped> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(async move { store.reap(repositories) }),
            Self::Plugin(store) => Either::Right(store.reap(repositories)),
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
        entry: &'a Reservation,
    ) -> impl Future<Output = Result<Chain, ReservationFailure>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(async move {
                store.reserve_one(transaction, holder, owner, repository, entry)
            }),
            Self::Plugin(store) => Either::Right(CausalLockStore::reserve_one(
                &**store,
                transaction,
                holder,
                owner,
                repository,
                entry,
            )),
        }
    }

    fn cancel<'a>(
        &'a self,
        transaction: TransactionId,
        keys: &'a [Hash],
    ) -> impl Future<Output = Result<(), LockError>> + Send + 'a {
        match self {
            Self::Local(store) => Either::Left(store.cancel(transaction, keys)),
            Self::Plugin(store) => {
                Either::Right(CausalLockStore::cancel(&**store, transaction, keys))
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
    }
}
