// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A causal lock store whose scope index fails, lags, or runs a step of the test, whose
//! reservations, confirms, cancels or reads of the holders take a while, fail or run a step of the
//! test, whose releases fail or run a step of the test, or whose listing of held locks runs a step
//! of the test, when a test arms it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::BackfillState;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::Conclusion;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldLock;
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::ReapSink;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Released;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::release_taken_by_holder;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;

/// A step a test runs where the fault that holds it says.
pub(super) type Step = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// A step a test runs on each entry key the store's scope index streams.
pub(super) type OnEntry = Arc<dyn Fn() + Send + Sync>;

/// A step a test runs before each listing of the store's scope index, given how many listings came
/// before it.
pub(super) type OnListing = Box<dyn Fn(usize) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a [`FaultyCausalStore`] does beside forwarding to the store it wraps.
pub(crate) enum Fault {
    /// [`CausalLockStore::scope_entries`] fails.
    ScopeEntries,
    /// [`CausalLockStore::clear_latest`] fails.
    ClearLatest,
    /// [`CausalLockStore::clear_latest`] runs the step first.
    BeforeClear(Step),
    /// [`CausalLockStore::scope_entries`] runs the step on each key it streams.
    OnEntry(OnEntry),
    /// [`CausalLockStore::scope_entries`] runs `step` before each listing, counted in `listed`,
    /// and [`CausalLockStore::scope_index_lag`] answers `lag`, or the wrapped store's lag where
    /// `lag` is `None`.
    Listing {
        lag: Option<Duration>,
        listed: AtomicUsize,
        step: OnListing,
    },
    /// [`CausalLockStore::reserve_one`] takes `delay` before it forwards, and counts the
    /// reservations in flight, with the most at once in `peak`, and every reservation that
    /// completed in `completed`. `reserved` holds, for each key the wrapped store reserved, the
    /// chain its last reservation found.
    SlowReserve {
        delay: Duration,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
        completed: AtomicUsize,
        reserved: std::sync::Mutex<HashMap<Hash, Chain>>,
    },
    /// [`CausalLockStore::reserve_one`] runs the step, then forwards.
    BeforeReserve(Step),
    /// [`CausalLockStore::reserve_one`] fails with the error `error` makes.
    ReserveFails(fn() -> LockError),
    /// [`CausalLockStore::held`] fails with the error `error` makes.
    HeldFails(fn() -> LockError),
    /// [`CausalLockStore::reserve_one`] of `key`, or of every key where `key` is `None`, forwards,
    /// then takes `delay`, as a store's retries of a write it keeps shedding do, and fails with
    /// `SlowDown`, as a write the store applied and then shed does.
    ReserveShedAfter { delay: Duration, key: Option<Hash> },
    /// [`CausalLockStore::reserve_one`] forwards, then fails with the error `error` makes, as a
    /// write the store applied and answered too late does.
    ReserveAppliesThenFails(fn() -> LockError),
    /// [`CausalLockStore::cancel`] takes this long before it forwards.
    SlowCancel(Duration),
    /// [`CausalLockStore::cancel`] fails once, while the flag is still set.
    CancelFailsOnce(AtomicBool),
    /// [`CausalLockStore::release`], [`CausalLockStore::release_taken`] and
    /// [`CausalLockStore::force_release`] forward their first `allowed` keys, counted in
    /// `forwarded`, and a call that reaches past them forwards the keys before it, reports what the
    /// wrapped store released of them, and fails as unavailable, as a store whose write of a later
    /// key fails does.
    ReleaseFails {
        allowed: usize,
        forwarded: AtomicUsize,
    },
    /// [`CausalLockStore::release_taken`] is what a store that doesn't implement it gets by default.
    ReleaseTakenByHolder,
    /// [`CausalLockStore::held`] runs the step on each call, after the wrapped store answers it.
    AfterHeld(Step),
    /// [`CausalLockStore::held`] lists the wrapped store's locks one holder branch after another
    /// in turn, as a listing that merges an index's shards names them, rather than branch by
    /// branch.
    InterleavedHeld,
    /// [`CausalLockStore::release`] runs the step on each call, after the wrapped store answers it.
    AfterRelease(Step),
    /// [`CausalLockStore::release`] forwards, then the function changes what the call reports, as
    /// a store whose writes raced another call's on the same keys reports it.
    ReleaseReports(fn(&mut Released)),
    /// [`CausalLockStore::cancel`] records the keys of each call, and fails the second.
    CancelFailsSecond(std::sync::Mutex<Vec<Vec<Hash>>>),
    /// [`CausalLockStore::confirm`] confirms the first key it is given, then fails with
    /// `Unavailable`, as a store that confirms each key on its own and fails part way does.
    ConfirmFailsAfterOne,
    /// [`Fault::ConfirmFailsAfterOne`] on the second call, counted in the field.
    ConfirmFailsSecond(AtomicUsize),
    /// [`CausalLockStore::confirm`] confirms every key it is given, then it and
    /// [`CausalLockStore::holders`] fail with `Unavailable`, as an outage that starts as the store
    /// answers the confirm makes them.
    OutageAtConfirm,
    /// [`CausalLockStore::confirm`] runs the step on each call, then forwards.
    BeforeConfirm(Step),
    /// [`CausalLockStore::holders`] fails with the error `error` makes.
    HoldersFail(fn() -> LockError),
    /// [`CausalLockStore::confirm_moves`] moves the first lock it is given, then fails with
    /// `Unavailable`.
    MovesFailAfterOne,
    /// [`CausalLockStore::confirm_moves`] and [`CausalLockStore::holders`] fail with `Unavailable`,
    /// as an outage that starts once the reservations are confirmed makes them.
    OutageAtMoves,
}

impl Fault {
    /// [`Fault::Listing`] with `lag` and `step`, which has listed nothing yet.
    pub(super) fn listing(lag: Option<Duration>, step: OnListing) -> Self {
        Self::Listing {
            lag,
            listed: AtomicUsize::new(0),
            step,
        }
    }

    /// [`Fault::SlowReserve`] with `delay`, which has reserved nothing yet.
    pub(crate) fn slow_reserve(delay: Duration) -> Self {
        Self::SlowReserve {
            delay,
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            reserved: std::sync::Mutex::default(),
        }
    }
}

/// A causal lock store that forwards every call to `inner`, except where `fault` says otherwise.
pub(crate) struct FaultyCausalStore {
    pub(crate) inner: Arc<dyn CausalLockStore>,
    pub(crate) fault: Fault,
}

impl FaultyCausalStore {
    /// The most reservations [`Fault::SlowReserve`] saw in flight at once, and zero for any other
    /// fault.
    pub(crate) fn peak_reservations(&self) -> usize {
        match &self.fault {
            Fault::SlowReserve { peak, .. } => peak.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    /// The reservations [`Fault::SlowReserve`] completed, and zero for any other fault.
    pub(crate) fn completed_reservations(&self) -> usize {
        match &self.fault {
            Fault::SlowReserve { completed, .. } => completed.load(Ordering::Relaxed),
            _ => 0,
        }
    }

    /// The chain the wrapped store's last reservation of `key` found under [`Fault::SlowReserve`],
    /// and `None` where it reserved none, and for any other fault.
    pub(crate) fn reserved_chain(&self, key: Hash) -> Option<Chain> {
        match &self.fault {
            Fault::SlowReserve { reserved, .. } => reserved.lock().unwrap().get(&key).copied(),
            _ => None,
        }
    }
}

impl FaultyCausalStore {
    /// The keys of `keys` a release forwards under [`Fault::ReleaseFails`], with the failure the
    /// call answers once the wrapped store has released them: all of `keys` and no failure under
    /// any other fault, or while `keys` stays within the keys allowed.
    fn forwarded<'k, K>(&self, keys: &'k [K]) -> (&'k [K], Result<(), LockError>) {
        let Fault::ReleaseFails { allowed, forwarded } = &self.fault else {
            return (keys, Ok(()));
        };
        let before = forwarded.fetch_add(keys.len(), Ordering::Relaxed);
        let within = allowed.saturating_sub(before);
        if keys.len() <= within {
            return (keys, Ok(()));
        }
        (
            &keys[..within],
            Err(LockError::from(lore_base::error::Unavailable)),
        )
    }
}

/// The failure an armed call answers.
fn failed() -> LockError {
    LockError::internal("the test's causal lock store fails")
}

#[async_trait]
impl CausalLockStore for FaultyCausalStore {
    async fn reserve_one(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &Arc<str>,
        repository: RepositoryId,
        scope: Context,
        entry: &Reservation,
    ) -> Result<Chain, ReservationFailure> {
        if let Fault::ReserveFails(error) = &self.fault {
            return Err(ReservationFailure::Store(error()));
        }
        if let Fault::ReserveShedAfter { delay, key } = &self.fault
            && key.is_none_or(|key| key == entry.key)
        {
            let applied = self
                .inner
                .reserve_one(transaction, holder, owner, repository, scope, entry)
                .await;
            assert!(applied.is_ok(), "the faulty store's write applies");
            tokio::time::sleep(*delay).await;
            return Err(ReservationFailure::Store(lore_base::error::SlowDown.into()));
        }
        if let Fault::BeforeReserve(step) = &self.fault {
            step().await;
        }
        if let Fault::ReserveAppliesThenFails(error) = &self.fault {
            let applied = self
                .inner
                .reserve_one(transaction, holder, owner, repository, scope, entry)
                .await;
            assert!(applied.is_ok(), "the faulty store's write applies");
            return Err(ReservationFailure::Store(error()));
        }
        let Fault::SlowReserve {
            delay,
            in_flight,
            peak,
            completed,
            reserved: chains,
        } = &self.fault
        else {
            return self
                .inner
                .reserve_one(transaction, holder, owner, repository, scope, entry)
                .await;
        };
        let now = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        peak.fetch_max(now, Ordering::Relaxed);
        tokio::time::sleep(*delay).await;
        let reserved = self
            .inner
            .reserve_one(transaction, holder, owner, repository, scope, entry)
            .await;
        in_flight.fetch_sub(1, Ordering::Relaxed);
        if let Ok(chain) = &reserved {
            chains.lock().unwrap().insert(entry.key, *chain);
        }
        completed.fetch_add(1, Ordering::Relaxed);
        reserved
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<Vec<Hash>, LockError> {
        let fails = match &self.fault {
            Fault::ConfirmFailsAfterOne => true,
            Fault::ConfirmFailsSecond(calls) => calls.fetch_add(1, Ordering::Relaxed) == 1,
            Fault::BeforeConfirm(step) => {
                step().await;
                false
            }
            _ => false,
        };
        if fails {
            self.inner.confirm(transaction, &entries[..1]).await?;
            return Err(lore_base::error::Unavailable.into());
        }
        if let Fault::OutageAtConfirm = &self.fault {
            self.inner.confirm(transaction, entries).await?;
            return Err(lore_base::error::Unavailable.into());
        }
        self.inner.confirm(transaction, entries).await
    }

    async fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> Result<(), LockError> {
        match &self.fault {
            Fault::SlowCancel(delay) => tokio::time::sleep(*delay).await,
            Fault::CancelFailsOnce(armed) if armed.swap(false, Ordering::Relaxed) => {
                return Err(failed());
            }
            Fault::CancelFailsSecond(calls) => {
                let mut calls = calls.lock().unwrap();
                calls.push(entries.iter().map(|(key, _)| *key).collect());
                if calls.len() == 2 {
                    return Err(failed());
                }
            }
            _ => {}
        }
        self.inner.cancel(transaction, entries).await
    }

    async fn confirm_moves(
        &self,
        transaction: TransactionId,
        holder: BranchId,
        owner: &str,
        scope: Context,
        moves: &[Move],
    ) -> Result<Vec<Hash>, LockError> {
        if let Fault::MovesFailAfterOne = &self.fault {
            self.inner
                .confirm_moves(transaction, holder, owner, scope, &moves[..1])
                .await?;
            return Err(lore_base::error::Unavailable.into());
        }
        if let Fault::OutageAtMoves = &self.fault {
            return Err(lore_base::error::Unavailable.into());
        }
        self.inner
            .confirm_moves(transaction, holder, owner, scope, moves)
            .await
    }

    async fn renew(
        &self,
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<Vec<Option<u64>>, LockError> {
        self.inner.renew(holder, owner, keys).await
    }

    async fn release(
        &self,
        owner: Option<&str>,
        keys: &[(BranchId, FileKey)],
        released: &mut Released,
    ) -> Result<(), LockError> {
        let (keys, failed) = self.forwarded(keys);
        let outcome = self.inner.release(owner, keys, released).await;
        match &self.fault {
            Fault::AfterRelease(step) => step().await,
            Fault::ReleaseReports(report) => report(released),
            _ => {}
        }
        outcome.and(failed)
    }

    async fn release_taken(
        &self,
        transaction: TransactionId,
        keys: &[FileKey],
    ) -> Result<(), LockError> {
        if let Fault::ReleaseTakenByHolder = &self.fault {
            return release_taken_by_holder(&*self.inner, transaction, keys).await;
        }
        let (keys, failed) = self.forwarded(keys);
        self.inner
            .release_taken(transaction, keys)
            .await
            .and(failed)
    }

    async fn conclude(
        &self,
        repository: RepositoryId,
        scope: Context,
        holder: BranchId,
        owner: &str,
        entries: &[Conclusion],
    ) -> Result<Vec<Hash>, LockError> {
        self.inner
            .conclude(repository, scope, holder, owner, entries)
            .await
    }

    async fn force_release(
        &self,
        keys: &[FileKey],
        owner: Option<&str>,
        released: &mut Vec<ReleasedLock>,
    ) -> Result<(), LockError> {
        let (keys, failed) = self.forwarded(keys);
        self.inner
            .force_release(keys, owner, released)
            .await
            .and(failed)
    }

    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError> {
        if let Fault::OutageAtConfirm | Fault::OutageAtMoves = &self.fault {
            return Err(lore_base::error::Unavailable.into());
        }
        if let Fault::HoldersFail(error) = &self.fault {
            return Err(error());
        }
        self.inner.holders(keys).await
    }

    async fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> Result<HeldStream, LockError> {
        if let Fault::HeldFails(error) = &self.fault {
            return Err(error());
        }
        let held = self.inner.held(repository, filter).await;
        match &self.fault {
            Fault::AfterHeld(step) => step().await,
            Fault::InterleavedHeld => return Ok(interleaved(held?).await),
            _ => {}
        }
        held
    }

    async fn latest(
        &self,
        repository: RepositoryId,
        keys: &[Hash],
    ) -> Result<Vec<Chain>, LockError> {
        self.inner.latest(repository, keys).await
    }

    async fn clear_latest(
        &self,
        repository: RepositoryId,
        scope: Context,
        keys: &[Hash],
    ) -> Result<(), LockError> {
        match &self.fault {
            Fault::ClearLatest => return Err(failed()),
            Fault::BeforeClear(step) => step().await,
            Fault::ScopeEntries
            | Fault::OnEntry(_)
            | Fault::Listing { .. }
            | Fault::SlowReserve { .. }
            | Fault::BeforeReserve(_)
            | Fault::ReserveFails(_)
            | Fault::HeldFails(_)
            | Fault::ReserveShedAfter { .. }
            | Fault::ReserveAppliesThenFails(_)
            | Fault::SlowCancel(_)
            | Fault::CancelFailsOnce(_)
            | Fault::ReleaseFails { .. }
            | Fault::ReleaseTakenByHolder
            | Fault::AfterHeld(_)
            | Fault::InterleavedHeld
            | Fault::AfterRelease(_)
            | Fault::ReleaseReports(_)
            | Fault::CancelFailsSecond(_)
            | Fault::ConfirmFailsAfterOne
            | Fault::ConfirmFailsSecond(_)
            | Fault::OutageAtConfirm
            | Fault::BeforeConfirm(_)
            | Fault::HoldersFail(_)
            | Fault::MovesFailAfterOne
            | Fault::OutageAtMoves => {}
        }
        self.inner.clear_latest(repository, scope, keys).await
    }

    async fn set_if_absent(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[Seed],
    ) -> Result<(), LockError> {
        self.inner.set_if_absent(repository, scope, entries).await
    }

    async fn mark_pending(
        &self,
        repository: RepositoryId,
        scope: Context,
        entries: &[FileKey],
    ) -> Result<(), LockError> {
        self.inner.mark_pending(repository, scope, entries).await
    }

    async fn backfill_state(
        &self,
        repository: RepositoryId,
    ) -> Result<Option<Arc<BackfillState>>, LockError> {
        self.inner.backfill_state(repository).await
    }

    async fn mark_backfill_complete(&self, repository: RepositoryId) -> Result<(), LockError> {
        self.inner.mark_backfill_complete(repository).await
    }

    async fn set_pending_extensions(
        &self,
        repository: RepositoryId,
        add: &[String],
        remove: &[String],
    ) -> Result<(), LockError> {
        self.inner
            .set_pending_extensions(repository, add, remove)
            .await
    }

    async fn scope_entries(
        &self,
        repository: RepositoryId,
        scope: Context,
    ) -> Result<KeyStream, LockError> {
        let keys = match &self.fault {
            Fault::ScopeEntries => return Err(failed()),
            Fault::OnEntry(step) => step.clone(),
            Fault::Listing { listed, step, .. } => {
                step(listed.fetch_add(1, Ordering::Relaxed)).await;
                return self.inner.scope_entries(repository, scope).await;
            }
            Fault::ClearLatest
            | Fault::BeforeClear(_)
            | Fault::SlowReserve { .. }
            | Fault::BeforeReserve(_)
            | Fault::ReserveFails(_)
            | Fault::HeldFails(_)
            | Fault::ReserveShedAfter { .. }
            | Fault::ReserveAppliesThenFails(_)
            | Fault::SlowCancel(_)
            | Fault::CancelFailsOnce(_)
            | Fault::ReleaseFails { .. }
            | Fault::ReleaseTakenByHolder
            | Fault::AfterHeld(_)
            | Fault::InterleavedHeld
            | Fault::AfterRelease(_)
            | Fault::ReleaseReports(_)
            | Fault::CancelFailsSecond(_)
            | Fault::ConfirmFailsAfterOne
            | Fault::ConfirmFailsSecond(_)
            | Fault::OutageAtConfirm
            | Fault::BeforeConfirm(_)
            | Fault::HoldersFail(_)
            | Fault::MovesFailAfterOne
            | Fault::OutageAtMoves => {
                return self.inner.scope_entries(repository, scope).await;
            }
        };
        Ok(self
            .inner
            .scope_entries(repository, scope)
            .await?
            .inspect(move |_| keys())
            .boxed())
    }

    fn scope_index_lag(&self) -> Duration {
        match &self.fault {
            Fault::Listing { lag: Some(lag), .. } => *lag,
            _ => self.inner.scope_index_lag(),
        }
    }

    async fn count(&self) -> Result<u64, LockError> {
        self.inner.count().await
    }

    async fn reap_into(
        &self,
        repositories: &[RepositoryId],
        reaped: &mut Reaped,
        sink: &mut dyn ReapSink,
    ) {
        self.inner.reap_into(repositories, reaped, sink).await;
    }
}

/// The locks `held` lists, one holder branch after another in turn.
async fn interleaved(held: HeldStream) -> HeldStream {
    let mut branches: Vec<Vec<Result<HeldLock, LockError>>> = Vec::new();
    let mut names: Vec<BranchId> = Vec::new();
    for lock in held.collect::<Vec<_>>().await {
        let branch = lock
            .as_ref()
            .map_or(BranchId::default(), |lock| lock.holder.branch);
        if let Some(at) = names.iter().position(|name| *name == branch) {
            branches[at].push(lock);
        } else {
            names.push(branch);
            branches.push(vec![lock]);
        }
    }
    let mut turns: Vec<_> = branches.into_iter().map(Vec::into_iter).collect();
    let mut locks = Vec::new();
    while !turns.is_empty() {
        turns.retain_mut(|turn| turn.next().map(|lock| locks.push(lock)).is_some());
    }
    futures::stream::iter(locks).boxed()
}
