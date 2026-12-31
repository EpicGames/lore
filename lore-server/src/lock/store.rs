// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use lore_base::error::InvalidArguments;
use lore_base::error::LockNotFound;
use lore_base::error::LockNotOwned;
use lore_base::types::Hash;
use lore_base::types::LockData;
use lore_base::types::LockResource;
use lore_revision::lock::LockError;
use lore_revision::lock::LockQuery;
use lore_revision::lock::LockStore;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::util;
use smallvec::SmallVec;

#[derive(Eq, Hash, PartialEq)]
pub struct LockKey {
    repository: RepositoryId,
    branch: BranchId,
    hash: Hash,
}

impl LockKey {
    /// The key of the lock on `resource` of `repository`.
    fn of(repository: RepositoryId, resource: &LockResource) -> Self {
        Self {
            repository,
            branch: resource.branch,
            hash: resource.hash,
        }
    }
}

#[derive(Default)]
pub struct LocalLockStore {
    storage: DashMap<LockKey, LockData>,
    /// The branches that hold a lock on each path hash of each repository, so that a query by
    /// path hash reads only the locks on that path. A lock and unlock update it while they hold
    /// the lock's entry in `storage`, so it changes in the order the locks do.
    branches_by_path: DashMap<(RepositoryId, Hash), SmallVec<[BranchId; 1]>>,
    /// How many locks each repository holds, kept with `branches_by_path`, so that whether a
    /// repository holds any is one read.
    locks_by_repository: DashMap<RepositoryId, usize>,
}

impl LocalLockStore {
    /// Records that `branch` holds the lock on the path hash `hash` of `repository`.
    fn index(&self, repository: RepositoryId, hash: Hash, branch: BranchId) {
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        self.branches_by_path
            .entry((repository, hash))
            .or_default()
            .push(branch);
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        {
            *self.locks_by_repository.entry(repository).or_default() += 1;
        }
    }

    /// Records that `branch` no longer holds the lock on the path hash `hash` of `repository`.
    fn unindex(&self, repository: RepositoryId, hash: Hash, branch: BranchId) {
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        let removed = match self.branches_by_path.entry((repository, hash)) {
            Entry::Occupied(mut entry) => {
                let held = entry.get().len();
                entry.get_mut().retain(|held| *held != branch);
                let removed = held - entry.get().len();
                if entry.get().is_empty() {
                    entry.remove();
                }
                removed
            }
            Entry::Vacant(_) => 0,
        };
        if removed > 0 {
            self.forget_locks(repository, removed);
        }
    }

    /// Releases the lock on each of `resources` that has one, only those `holder` holds where it
    /// names a user, and answers the resources whose lock it released, in the order given.
    #[lore_macro::test_pub]
    fn release<'a>(
        &self,
        repository: RepositoryId,
        resources: impl ExactSizeIterator<Item = &'a LockResource>,
        holder: Option<&str>,
    ) -> Vec<LockResource> {
        let mut released = Vec::with_capacity(resources.len());
        for resource in resources {
            let key = LockKey::of(repository, resource);
            // `DashMap::entry` is safe here as it is not held across any awaits, and the only lock
            // taken while it is held is the index's, always after the storage's
            #[allow(clippy::disallowed_methods)]
            if let Entry::Occupied(entry) = self.storage.entry(key)
                && holder.is_none_or(|holder| entry.get().owner == holder)
            {
                self.unindex(repository, resource.hash, resource.branch);
                entry.remove();
                released.push(resource.clone());
            }
        }
        released
    }

    /// Records that `repository` holds `count` fewer locks.
    fn forget_locks(&self, repository: RepositoryId, count: usize) {
        // `DashMap::entry` is safe here as it is not held across any awaits and no other locks are acquired while held
        #[allow(clippy::disallowed_methods)]
        if let Entry::Occupied(mut entry) = self.locks_by_repository.entry(repository) {
            *entry.get_mut() = entry.get().saturating_sub(count);
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

#[lore_macro::async_trait_impl]
impl LockStore for LocalLockStore {
    async fn lock_resources(
        &self,
        owner_id: &str,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockData>, LockError> {
        let mut locks = Vec::<LockData>::with_capacity(resources.len());
        let mut failed = false;
        let timestamp = util::time::timestamp();
        for resource in resources {
            let key = LockKey::of(repository, resource);

            let lock = LockData {
                resource: resource.clone(),
                owner: owner_id.to_string(),
                locked_at: timestamp,
            };
            // `DashMap::entry` is safe here as it is not held across any awaits, and the only lock
            // taken while it is held is the index's, always after the storage's
            #[allow(clippy::disallowed_methods)]
            match self.storage.entry(key) {
                Entry::Vacant(entry) => {
                    let _locked = entry.insert(lock.clone());
                    self.index(repository, resource.hash, resource.branch);
                }
                Entry::Occupied(entry) => {
                    if entry.get().owner == lock.owner {
                        continue;
                    }
                    failed = true;
                    break;
                }
            };

            locks.push(lock);
        }

        if failed {
            let taken = locks.iter().map(|lock| &lock.resource);
            self.release(repository, taken, Some(owner_id));
            return Err(LockError::internal("resource already locked"));
        }

        Ok(locks)
    }

    async fn query_locks(&self, query: LockQuery) -> Result<Vec<LockData>, LockError> {
        let mut locks = Vec::new();

        match query {
            LockQuery::Repository(repository) => {
                for lock in self.storage.iter() {
                    if lock.key().repository == repository {
                        locks.push(lock.value().clone());
                    }
                }
            }
            LockQuery::RepositoryBranch(repository, branch) => {
                for lock in self.storage.iter() {
                    let key = lock.key();
                    let value = lock.value();
                    if key.repository == repository && key.branch == branch {
                        locks.push(value.clone());
                    }
                }
            }
            LockQuery::RepositoryBranchDescription(repository, branch, description) => {
                for lock in self.storage.iter() {
                    let key = lock.key();
                    let value = lock.value();
                    if key.repository == repository
                        && key.branch == branch
                        && value.resource.description == description
                    {
                        locks.push(value.clone());
                    }
                }
            }
            LockQuery::OwnerRepository(owner, repository) => {
                for lock in self.storage.iter() {
                    let key = lock.key();
                    let value = lock.value();
                    if key.repository == repository && value.owner == owner {
                        locks.push(value.clone());
                    }
                }
            }
            LockQuery::OwnerRepositoryBranch(owner, repository, branch) => {
                for lock in self.storage.iter() {
                    let key = lock.key();
                    let value = lock.value();
                    if key.repository == repository && key.branch == branch && value.owner == owner
                    {
                        locks.push(value.clone());
                    }
                }
            }
            LockQuery::HashRepository(resource, repository) => {
                let branches = self
                    .branches_by_path
                    .get(&(repository, resource))
                    .map_or_else(SmallVec::new, |branches| branches.clone());
                for branch in branches {
                    let key = LockKey {
                        hash: resource,
                        repository,
                        branch,
                    };
                    if let Some(lock) = self.storage.get(&key) {
                        locks.push(lock.value().clone());
                    }
                }
            }
            LockQuery::HashRepositoryBranch(resource, repository, branch) => {
                let key = LockKey {
                    hash: resource,
                    repository,
                    branch,
                };

                if let Some(lock) = self.storage.get(&key) {
                    locks.push(lock.value().clone());
                }
            }
            _ => {
                return Err(InvalidArguments {
                    reason: "unsupported lock query".into(),
                }
                .into());
            }
        }

        Ok(locks)
    }

    async fn holds_any(&self, repository: RepositoryId) -> Result<bool, LockError> {
        Ok(self.locks_by_repository.contains_key(&repository))
    }

    async fn check_locks_status(
        &self,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockData>, LockError> {
        let mut locked = vec![];

        for resource in resources {
            let key = LockKey::of(repository, resource);

            if let Some(lock) = self.storage.get(&key) {
                locked.push(lock.value().clone());
            }
        }

        Ok(locked)
    }

    /// Where `validate_user` is set, checks who holds each lock before it releases the first, so
    /// that a lock another user holds at its check fails the call with every lock still held. A lock
    /// that another user takes once its resource is checked, whether or not it had a lock then, is
    /// left alone and left out of the answer.
    async fn unlock_resources(
        &self,
        owner_id: &str,
        validate_user: bool,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockResource>, LockError> {
        let holder = validate_user.then_some(owner_id);
        if let Some(holder) = holder
            && resources.iter().any(|resource| {
                self.storage
                    .get(&LockKey::of(repository, resource))
                    .is_some_and(|lock| lock.owner != holder)
            })
        {
            return Err(LockNotOwned.into());
        }
        let released = self.release(repository, resources.iter(), holder);
        if released.is_empty() {
            return Err(LockNotFound.into());
        }
        Ok(released)
    }
}
