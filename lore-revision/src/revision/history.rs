// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::branch;
use crate::errors::*;
use crate::event;
use crate::find;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::revision;
use crate::runtime::CancellationCheck;
use crate::runtime::execution_context;
use crate::state::State;

/// Header information for a revision history listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionHistoryEventData {
    /// Repository identifier the history belongs to.
    pub repository: RepositoryId,
    /// Branch identifier the history is listed for.
    pub branch: BranchId,
}

impl LoreRevisionHistoryEventData {
    pub fn new(repository: RepositoryId, branch: BranchId) -> Self {
        LoreRevisionHistoryEventData { repository, branch }
    }
}

/// A single entry in a revision history listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionHistoryEntryEventData {
    /// Revision hash signature.
    pub revision: Hash,
    /// Revision number.
    pub revision_number: u64,
    /// Parent revision hashes; the first is the direct parent and the second
    /// is the other parent of a merge, or zero when there is none.
    pub parent: [Hash; 2],
}

impl LoreRevisionHistoryEntryEventData {
    pub fn new(state: Arc<State>) -> Self {
        LoreRevisionHistoryEntryEventData {
            revision: state.revision(),
            revision_number: state.revision_number(),
            parent: [state.parent_self(), state.parent_other()],
        }
    }
}

#[error_set]
pub enum RevisionHistoryError {
    Cancelled,
    LinkPinsDiverge,
    AddressNotFound,
    Disconnected,
    FileNotFound,
    InvalidArguments,
    InvalidNodeHierarchy,
    InvalidPath,
    LinkNotFound,
    Maintenance,
    NodeNotFound,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotFound,
    NotSupported,
    Oversized,
    PayloadNotFound,
    RevisionNotFound,
    SlowDown,
    WriteRequired,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    IdenticalMetadata,
    LayerNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotALayer,
    NotALink,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

#[derive(Clone, Debug)]
pub struct HistoryOptions {
    // Show specific revision list only
    pub revision: Option<String>,
    // Show revisions on specific branch
    pub branch: Option<String>,
    // Stop when reaching a revision created before this date
    pub date: u64,
    // Stop when this many revisions have been returned
    pub length: u32,
    // Stop when reaching a revision on a different branch (include the branch point)
    pub only_branch: bool,
}

/// Returns the start revision hash and, when identifiable, the branch context
/// to use for `only_branch` filtering. The branch is `None` when the revision
/// was given as a raw hash signature (no branch information available).
/// With `--remote`, failing to reach the remote is an error for every start.
async fn find_start_revision(
    repository: Arc<RepositoryContext>,
    options: HistoryOptions,
) -> Result<(Hash, Option<Context>), RevisionHistoryError> {
    // These list options are mutually exclusive.
    if options.revision.is_some() && options.branch.is_some() {
        lore_debug!("Revision and branch are mutually exclusive options.");
        return Err(RevisionHistoryError::internal(
            "cannot specify both revision and branch in history options",
        ));
    }

    if execution_context().globals().remote() {
        repository
            .remote()
            .await
            .forward::<RevisionHistoryError>("connecting to the remote")?;
    }

    if let Some(revision) = options.revision {
        let resolved = super::resolve_in_branch(
            repository.clone(),
            revision,
            execution_context().globals().search_location(),
        )
        .await
        .forward::<RevisionHistoryError>("resolving revision for history")?;

        // A bare hash signature names no branch, which leaves `only_branch`
        // nothing to stop at and reports the whole line of history.
        let branch = Some(resolved.branch).filter(|branch| !branch.is_zero());
        return Ok((resolved.revision, branch));
    }

    if let Some(target_branch) = options.branch {
        let branch = branch::load_name_to_id(repository.clone(), target_branch)
            .await
            .forward::<RevisionHistoryError>("loading branch name")?;

        if execution_context().globals().remote() {
            return Ok((
                require_remote_latest(repository, branch).await?,
                Some(branch),
            ));
        }

        let local_latest = branch::load_latest(repository.clone(), branch)
            .await
            .unwrap_or_default();

        // `--local` reports the local branch only, even when it does not exist.
        if execution_context().globals().local() {
            return Ok((local_latest, Some(branch)));
        }

        // Without an explicit location the local branch is preferred, falling
        // back to the remote when there is no local history.
        if !local_latest.is_zero() {
            return Ok((local_latest, Some(branch)));
        }

        return Ok((
            require_remote_latest(repository, branch)
                .await
                .unwrap_or_default(),
            Some(branch),
        ));
    }

    let (anchor_signature, anchor_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<RevisionHistoryError>("deserializing current anchor")?;

    if execution_context().globals().local() {
        let local_latest = branch::load_latest(repository.clone(), anchor_branch)
            .await
            .unwrap_or_default();
        return Ok((local_latest, Some(anchor_branch)));
    }

    if execution_context().globals().remote() {
        return Ok((
            require_remote_latest(repository, anchor_branch).await?,
            Some(anchor_branch),
        ));
    }

    Ok((anchor_signature, Some(anchor_branch)))
}

/// Latest revision of a branch on the remote, or a zero hash when the branch is unknown to it.
/// Failing to reach or query the remote is an error.
#[lore_macro::test_pub]
async fn require_remote_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Hash, RevisionHistoryError> {
    let remote = repository
        .remote()
        .await
        .forward::<RevisionHistoryError>("connecting to the remote")?;
    let latest = branch::remote_latest_if_present(remote, repository.id, branch)
        .await
        .forward::<RevisionHistoryError>("loading the remote branch latest")?;
    Ok(latest.unwrap_or_default())
}

/// Reports the revisions of the line from the start `options` names back through first parents,
/// each with its metadata, up to the length `options` gives, to a revision created before its date,
/// or, where it asks for one branch only, to the first revision of another branch.
///
/// Revisions the local store lacks are read from the remote a page at a time, with their metadata,
/// by a [`find::LinePager`] whose pages cache the metadata of the revisions they list
/// ([`find::WithMetadata`]). Its pages read no further down the line than the revision the length
/// stops the listing at where the line skips no revision number, as [`find::walk_floor`] answers.
/// A date or a branch boundary stops the listing, and doesn't bound its pages.
pub(crate) async fn history(
    repository: Arc<RepositoryContext>,
    options: HistoryOptions,
) -> Result<(), RevisionHistoryError> {
    let (signature, resolved_branch) =
        find_start_revision(repository.clone(), options.clone()).await?;
    let start_branch: Option<Context> = if options.only_branch {
        resolved_branch
    } else {
        None
    };

    let mut pager =
        find::LinePager::<find::WithMetadata>::new(repository.clone(), find::lines_ahead());
    let listed = list_line(&repository, &mut pager, &options, signature, start_branch).await;
    pager.finish().await;
    listed
}

/// The listing of [`history`] from `signature` back through first parents, each revision read with
/// `pager`. `start_branch` is the branch an `only_branch` listing stays on, or none to take it from
/// the first revision.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn list_line(
    repository: &Arc<RepositoryContext>,
    pager: &mut find::LinePager<find::WithMetadata>,
    options: &HistoryOptions,
    mut signature: Hash,
    mut start_branch: Option<Context>,
) -> impl Future<Output = Result<(), RevisionHistoryError>> {
    async move {
        let mut count = 0;
        let mut limit = if options.length > 0 {
            options.length
        } else {
            100
        };
        let mut below = u64::MAX;
        let cancellation = CancellationCheck::current();
        while limit > 0 && !signature.is_zero() {
            cancellation.check()?;
            let bound = find::walk_floor(below, Some(limit.into()), 0);
            pager.advance(below, bound).await;
            let state = pager
                .read_state(signature, bound)
                .await
                .forward::<RevisionHistoryError>("deserializing state")?;

            let metadata_hash = state.metadata_hash();
            let read = pager.read_metadata(
                state.revision(),
                state.revision_number(),
                metadata_hash,
                bound,
            );
            let metadata = revision::reported_metadata(metadata_hash, read).await;

            if options.date != 0
                && let Some(metadata) = &metadata
                && let Ok(ts) = metadata.get_timestamp()
                && ts < options.date
            {
                break;
            }

            let crossed_branch = if options.only_branch
                && let Some(metadata) = &metadata
                && let Ok(branch) = metadata.get_branch()
            {
                if let Some(ref start) = start_branch {
                    branch != *start
                } else {
                    start_branch = Some(branch);
                    false
                }
            } else {
                false
            };

            if count == 0 {
                let branch = if options.branch.is_some() {
                    branch::load_name_to_id(
                        repository.clone(),
                        options.branch.as_deref().unwrap_or_default(),
                    )
                    .await
                    .forward::<RevisionHistoryError>("loading branch name")?
                } else if let Some(metadata) = &metadata {
                    metadata
                        .get_branch()
                        .forward::<RevisionHistoryError>("getting branch from metadata")?
                } else {
                    BranchId::default()
                };

                event::LoreEvent::RevisionHistory(LoreRevisionHistoryEventData::new(
                    repository.id,
                    branch,
                ))
                .send();
            }

            event::LoreEvent::RevisionHistoryEntry(LoreRevisionHistoryEntryEventData::new(
                state.clone(),
            ))
            .send();

            if let Some(metadata) = &metadata {
                event::metadata::send(metadata);
            }

            if crossed_branch {
                break;
            }

            count += 1;
            limit -= 1;
            below = state.revision_number();
            signature = state.parent_self();
        }

        Ok(())
    }
}

/// Boxed version of [`history`] for cross-crate use.
pub fn history_boxed(
    repository: Arc<RepositoryContext>,
    options: HistoryOptions,
) -> crate::BoxFuture<'static, Result<(), RevisionHistoryError>> {
    Box::pin(history(repository, options))
}
