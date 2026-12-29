// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A causal lock store whose scope index fails, lags, or runs a step of the test, when a test arms
//! it.

use std::sync::Arc;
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
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::KeyStream;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;

/// A step a test runs before the store clears latest entries.
pub(super) type BeforeClear = Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// A step a test runs on each entry key the store's scope index streams.
pub(super) type OnEntry = Arc<dyn Fn() + Send + Sync>;

/// A step a test runs before each listing of the store's scope index, given how many listings came
/// before it.
pub(super) type OnListing = Box<dyn Fn(usize) -> BoxFuture<'static, ()> + Send + Sync>;

/// What a [`FaultyCausalStore`] does beside forwarding to the store it wraps.
pub(super) enum Fault {
    /// [`CausalLockStore::scope_entries`] fails.
    ScopeEntries,
    /// [`CausalLockStore::clear_latest`] fails.
    ClearLatest,
    /// [`CausalLockStore::clear_latest`] runs the step first.
    BeforeClear(BeforeClear),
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
}

/// A causal lock store that forwards every call to `inner`, except where `fault` says otherwise.
pub(super) struct FaultyCausalStore {
    pub(super) inner: Arc<dyn CausalLockStore>,
    pub(super) fault: Fault,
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
        self.inner
            .reserve_one(transaction, holder, owner, repository, scope, entry)
            .await
    }

    async fn confirm(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, Option<Hash>)],
    ) -> Result<Vec<Hash>, LockError> {
        self.inner.confirm(transaction, entries).await
    }

    async fn cancel(
        &self,
        transaction: TransactionId,
        entries: &[(Hash, bool)],
    ) -> Result<(), LockError> {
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
        holder: BranchId,
        owner: Option<&str>,
        keys: &[Hash],
    ) -> Result<Vec<Hash>, LockError> {
        self.inner.release(holder, owner, keys).await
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

    async fn force_release(&self, keys: &[Hash]) -> Result<(), LockError> {
        self.inner.force_release(keys).await
    }

    async fn holders(&self, keys: &[Hash]) -> Result<Vec<Option<LockHolder>>, LockError> {
        self.inner.holders(keys).await
    }

    async fn held(
        &self,
        repository: RepositoryId,
        filter: HeldFilter,
    ) -> Result<HeldStream, LockError> {
        self.inner.held(repository, filter).await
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
            Fault::ScopeEntries | Fault::OnEntry(_) | Fault::Listing { .. } => {}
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
            Fault::ClearLatest | Fault::BeforeClear(_) => {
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

    async fn reap(&self, repositories: &[RepositoryId]) -> Reaped {
        self.inner.reap(repositories).await
    }
}
