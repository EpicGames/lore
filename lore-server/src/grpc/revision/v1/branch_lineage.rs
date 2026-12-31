// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::CachedRevisionItem;
use lore_revision::lore::BranchId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use tokio::sync::OnceCell;
use tonic::Status;

use crate::grpc::listed_record;

struct AncestorPoint {
    branch: BranchId,
    /// Revision this level was branched from, on `branch`.
    revision: Hash,
    /// Number of `revision`, read on first use. `None` where its state doesn't exist or is damaged.
    number: OnceCell<Option<u64>>,
}

impl AncestorPoint {
    async fn number(&self, repository: &Arc<RepositoryContext>) -> Result<Option<u64>, Status> {
        self.number
            .get_or_try_init(|| async {
                if self.revision.is_zero() {
                    return Ok(Some(0));
                }
                let state = State::deserialize(repository.clone(), self.revision).await;
                Ok(listed_record(state, "branch point", self.revision)?
                    .map(|state| state.revision_number()))
            })
            .await
            .copied()
    }
}

/// The branch whose acceleration data covers a revision number, and how much
/// of that branch's history the requested branch shares.
#[lore_macro::test_pub]
pub(crate) struct HistoryOwner {
    pub branch: BranchId,
    /// Highest number on `branch` that the requested branch's history
    /// includes. `None` when `branch` is the requested branch itself.
    limit: Option<u64>,
}

impl HistoryOwner {
    pub fn requested(branch: BranchId) -> Self {
        Self {
            branch,
            limit: None,
        }
    }

    /// The part of a newest-first cached segment that belongs to the requested
    /// branch's history.
    pub fn visible<'a>(&self, items: &'a [CachedRevisionItem]) -> &'a [CachedRevisionItem] {
        match self.limit {
            Some(limit) => &items[items.partition_point(|item| item.number > limit)..],
            None => items,
        }
    }
}

/// The ancestry of a requested branch, which decides whose acceleration data
/// describes a given revision number.
///
/// A revision belongs to the branch it was created on, and the step keys and
/// list cache describing it are keyed by that branch. A branch created from
/// another shares its parent's history up to the branch point, so a number at
/// or below that point is described by the ancestor and not by the branch.
///
/// Nothing is read until the first question about ownership, so a request the
/// requested branch's own data can answer never pays for it.
pub(crate) struct BranchLineage {
    branch: BranchId,
    /// Nearest ancestor first, matching the order of the branch stack. `None`
    /// where the branch's metadata doesn't exist or is damaged: a lookup by
    /// number goes on as it would without a lineage, and a page from an
    /// ancestor has no cursor to the newer page.
    ancestors: OnceCell<Option<Vec<AncestorPoint>>>,
}

impl BranchLineage {
    pub fn new(branch: BranchId) -> Self {
        Self {
            branch,
            ancestors: OnceCell::new(),
        }
    }

    pub fn branch(&self) -> BranchId {
        self.branch
    }

    async fn load_ancestors(
        &self,
        repository: &Arc<RepositoryContext>,
    ) -> Result<Option<Vec<AncestorPoint>>, Status> {
        let metadata = branch::metadata_local(repository.clone(), self.branch).await;
        Ok(
            listed_record(metadata, "branch", self.branch)?.map(|metadata| {
                branch::stack(&metadata)
                    .into_iter()
                    .map(|point| AncestorPoint {
                        branch: point.branch,
                        revision: point.revision,
                        number: OnceCell::new(),
                    })
                    .collect()
            }),
        )
    }

    /// The branch that holds `number` in the requested branch's history, or
    /// `None` where the ancestry needed to decide doesn't exist or is damaged.
    /// A read of it that fails fails the call.
    pub async fn owner_of(
        &self,
        repository: &Arc<RepositoryContext>,
        number: u64,
    ) -> Result<Option<HistoryOwner>, Status> {
        let Some(ancestors) = self
            .ancestors
            .get_or_try_init(|| self.load_ancestors(repository))
            .await?
        else {
            return Ok(None);
        };

        let mut owner = HistoryOwner::requested(self.branch);
        for ancestor in ancestors {
            // Levels are read in order and only while the number is still at
            // or below the previous branch point.
            let Some(point_number) = ancestor.number(repository).await? else {
                return Ok(None);
            };
            if number > point_number {
                break;
            }
            owner = HistoryOwner {
                branch: ancestor.branch,
                limit: Some(point_number),
            };
        }
        Ok(Some(owner))
    }
}
