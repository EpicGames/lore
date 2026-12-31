// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use async_trait::async_trait;
use lore_base::types::LockData;
use lore_base::types::LockResource;
use lore_error_set::prelude::*;

use crate::errors::Cancelled;
use crate::errors::InvalidArguments;
use crate::errors::LockNotFound;
use crate::errors::LockNotOwned;
use crate::errors::SlowDown;
use crate::errors::Unavailable;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;

pub mod causal;
pub mod causal_client;
pub mod enforcement;
pub mod file;
pub mod util;

/// The user a lock is held for where the server took it from a caller it knows no identity of: every
/// caller, on a server without authentication that trusts no unsigned identity.
pub const UNAUTHENTICATED_USER: &str = "<unknown>";

/// What a lock store can fail with. [`InvalidArguments`] is a request the store refuses,
/// [`LockNotFound`] a lock that doesn't exist and [`LockNotOwned`] one another owner holds.
/// [`SlowDown`] is a store that sheds a call under load, and [`Unavailable`] one that couldn't be
/// reached, didn't answer in time or failed on its side: a retry can clear either. [`Cancelled`]
/// is a call that stopped at its caller's cancel. Any other failure is internal.
#[error_set]
pub enum LockError {
    Cancelled,
    InvalidArguments,
    LockNotFound,
    LockNotOwned,
    SlowDown,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LockQuery {
    Hash(Hash),
    HashRepository(Hash, RepositoryId),
    HashRepositoryBranch(Hash, RepositoryId, BranchId),
    Owner(String),
    OwnerRepository(String, RepositoryId),
    OwnerRepositoryBranch(String, RepositoryId, BranchId),
    Repository(RepositoryId),
    RepositoryBranch(RepositoryId, BranchId),
    RepositoryBranchDescription(RepositoryId, BranchId, String),
}

/// Somewhere resource locks are held.
///
/// A resource is identified by its branch and hash; its description is not part of that key, so two
/// entries differing only in description name one lock. A batch names each resource once. The
/// outcome of a batch naming one resource more than once is defined by the implementation: it may
/// apply the repeat, collapse it, or refuse the batch.
#[async_trait]
pub trait LockStore: Send + Sync {
    /// Acquire locks for all of the requested resources. If any resource cannot be locked the
    /// entire operation will fail.
    ///
    /// Returns the locks this call newly granted: a resource whose lock `owner_id` already holds
    /// is left out.
    async fn lock_resources(
        &self,
        owner_id: &str,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockData>, LockError>;

    /// Query for locks in a variety of ways.
    async fn query_locks(&self, query: LockQuery) -> Result<Vec<LockData>, LockError>;

    /// Check the lock status for the provided resources.
    async fn check_locks_status(
        &self,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockData>, LockError>;

    /// Releases the locks held on `resources`, and returns the resources whose lock it released, in
    /// the order given. A resource without a lock is left out, and where none of `resources` has a
    /// lock the call fails with [`LockNotFound`].
    ///
    /// With `validate_user`, a lock that another user than `owner_id` holds when the call checks the
    /// resource fails the call with [`LockNotOwned`], and it releases nothing, for as many resources
    /// as [`Self::max_lock_batch`] says apply as one, while a lock that another user takes on a
    /// resource the call found without one is left alone and left out of the answer. Without
    /// `validate_user`, each lock is released whoever holds it.
    ///
    /// Fails with [`SlowDown`] only where it released nothing, for the same number of resources, so
    /// that a caller that calls again and finds no lock knows that there was none. Where it may have
    /// released locks, it fails with [`Unavailable`] or, where a retry can't clear the failure, with
    /// the error of that failure.
    async fn unlock_resources(
        &self,
        owner_id: &str,
        validate_user: bool,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockResource>, LockError>;

    /// Whether the store may hold a lock in `repository`: `false` only where it holds none. This
    /// default answers `true` without a read, so a caller that would skip work on `false` does it
    /// as before; a store that can tell from at most one lock read overrides it.
    async fn holds_any(&self, _repository: RepositoryId) -> Result<bool, LockError> {
        Ok(true)
    }

    /// The most resources this store applies as one atomic operation, if it has a limit.
    ///
    /// A request larger than a `Some` limit is not applied atomically: some of its resources can
    /// succeed while others fail.
    fn max_lock_batch(&self) -> Option<usize> {
        None
    }
}
