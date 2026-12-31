// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The refusal to archive a branch that holds causal locks.

use std::sync::Arc;

use lore_base::error::is_absent;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lore::BranchId;
use lore_revision::metadata::Metadata;
use lore_revision::repository::RepositoryContext;
use tokio_stream::StreamExt;
use tonic::Status;
use tracing::warn;

use super::acquire::read_status;
use crate::grpc::lock_service::handle_lock_error;
use crate::lock::causal::CausalStore;

/// Refuses with `FAILED_PRECONDITION` to archive `branch` while it holds a lock or a reservation in
/// `causal`, which its holder releases or concludes, or an `Owner` or `Admin` force-releases. A
/// server without a causal lock store, a branch whose metadata, or the pointer to it, the store
/// doesn't hold, which the archive answers for, and a branch an archive would find archived already
/// ([`awaits_archive`]) refuse nothing, so an archive sent again answers as the first did whatever
/// the lock store answers. The archive's own refusals win, answered as `refused` maps them: a
/// protected branch or one without a branch point is refused before the lock store is asked
/// ([`branch::refuse_unarchivable`], from the metadata held, no read), and the repository's default
/// branch where the store finds a lock or fails ([`branch::refuse_default`], two reads, only on that
/// path, its future boxed: a cold path), so the path where the branch holds no lock reads nothing
/// more. Where those reads fail, the lock store's answer stands, and the failure is logged. A
/// restore or a rename that lands between that check and the archive can leave a branch archived
/// with no listing of its locks.
///
/// Reads the branch's metadata where the caller hasn't passed it as `metadata`, and its scope from
/// it, then lists the branch's locks in the store's index of held locks, which stops at the first
/// lock it finds: on `DynamoDB`, a query of each of the index's shards for a branch that holds
/// none. The listing reads the store before the archive, so on every store a lock taken after the
/// listing, as by an acquisition opened before the archive, is missed and stays held by the
/// archived branch, until its holder releases it, an `Owner` or `Admin` force-releases it, or its
/// lease ends. On `DynamoDB` the index also trails the table, so a lock taken just before the
/// listing can be missed too.
pub(crate) async fn refuse_while_locked(
    causal: Option<&CausalStore>,
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    metadata: Option<&Metadata>,
    refused: fn(BranchId, BranchError) -> Status,
) -> Result<(), Status> {
    let Some(causal) = causal else {
        return Ok(());
    };
    let repository_id = repository.id;
    let read;
    let metadata = match metadata {
        Some(metadata) => metadata,
        None => match branch::metadata_stacked_in_debug(repository.clone(), branch).await {
            Ok(metadata) => {
                read = metadata;
                &read
            }
            Err(error) if is_absent(&error) => return Ok(()),
            Err(error) => return Err(read_status(&error)),
        },
    };
    branch::refuse_unarchivable(branch, metadata).map_err(|error| refused(branch, error))?;
    if !awaits_archive(repository.clone(), branch, metadata).await? {
        return Ok(());
    }
    let scope = branch::scope(metadata, repository_id).map_err(|error| read_status(&error))?;
    let refusal = match causal
        .held(
            repository_id,
            HeldFilter::of(HeldRange::Branch { scope, branch }),
        )
        .await
    {
        Ok(mut locks) => match locks.next().await {
            None => return Ok(()),
            Some(Ok(_)) => Status::failed_precondition(
                "The branch holds locks: release them, or have an Owner or Admin force-release \
                 them, before archiving the branch",
            ),
            Some(Err(error)) => handle_lock_error(&error),
        },
        Err(error) => handle_lock_error(&error),
    };
    match Box::pin(branch::refuse_default(&repository, branch, metadata)).await {
        Err(error) if error.is_delete_default() => Err(refused(branch, error)),
        Err(error) => {
            warn!(?error, %branch, "Failed to read whether the branch is the default one");
            Err(refusal)
        }
        Ok(()) => Err(refusal),
    }
}

/// Whether an archive of `branch`, whose metadata is `metadata`, has anything to do: a restore it
/// settles, in progress or stopped ([`branch::restoring`]), or a name that still maps to the
/// branch. One lookup of the branch's name in the local store, which writes nothing; a failed read
/// fails the check.
async fn awaits_archive(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    metadata: &Metadata,
) -> Result<bool, Status> {
    if branch::restoring(metadata).is_some() {
        return Ok(true);
    }
    match branch::lookup_name_local_unwritten(
        repository,
        branch::name(metadata).unwrap_or_default(),
    )
    .await
    {
        Ok(named) => Ok(named.is_some_and(|named| named.branch() == branch)),
        Err(error) => Err(read_status(&error)),
    }
}
