// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;

use crate::branch;
use crate::commit::LoreRevisionCommitRevisionEventData;
use crate::commit::clear_commit_intent;
use crate::commit::complete_interrupted_commit;
use crate::commit::latest_unless_advanced;
use crate::commit::store_branch_latest_and_make_current;
use crate::errors::*;
use crate::event;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::metadata;
use crate::metadata::Metadata;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::state::State;

#[error_set]
pub enum AmendRevisionError {
    Cancelled,
    LinkPinsDiverge,
    IdenticalMetadata,
    AddressNotFound,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Disconnected,
    Divergent,
    FileNotFound,
    InvalidArguments,
    InvalidNodeHierarchy,
    InvalidPath,
    LayerNotFound,
    LinkNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    Maintenance,
    MaxHistorySearchDepth,
    NodeNotFound,
    NoRemote,
    NotALayer,
    NotALink,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotFound,
    NothingStaged,
    NotSupported,
    Oversized,
    PayloadNotFound,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    RevisionNotFound,
    SharedStoreNotFound,
    SlowDown,
    TokenNotFound,
    WriteRequired,
    MissingIdentity,
}

#[derive(Clone, Debug)]
pub struct AmendRevisionOptions {
    /// Message
    pub message: Option<String>,
}

/// Amends the current revision with `options`, publishing the amended revision as the branch
/// latest and making it current.
///
/// A commit of this instance cut short before its anchors reached disk is finished first
/// ([`complete_interrupted_commit`]), so that the revision amended is the one it committed.
///
/// Fails with `BranchAdvanced`, before it writes anything of its own, where the branch latest is a
/// revision other than the current revision. A forced amend replaces that latest.
///
/// A cancel of the call stops it before it loads the current revision's state, before it writes
/// anything of its own. From the commit intent of the amended revision to its end it takes no
/// cancel.
pub(crate) async fn amend_revision(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    options: AmendRevisionOptions,
) -> Result<Hash, AmendRevisionError> {
    complete_interrupted_commit(&repository, token)
        .await
        .forward::<AmendRevisionError>("completing an interrupted commit")?;

    let (current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<AmendRevisionError>("Failed to deserialize current revision anchor")?;
    let branch_previous = latest_unless_advanced(
        branch::load_latest_local(repository.clone(), current_branch).await,
        current_revision,
    )
    .forward::<AmendRevisionError>("reading the branch latest")?;

    check_cancelled()?;
    let state_current = State::deserialize(repository.clone(), current_revision)
        .await
        .forward_with::<AmendRevisionError, _>(|| {
            format!("Failed to deserialize revision state {current_revision}")
        })?;

    let metadata_hash = state_current.metadata_hash();
    let original_metadata = if metadata_hash.is_zero() {
        Metadata::new()
    } else {
        Metadata::deserialize(repository.clone(), metadata_hash)
            .await
            .forward::<AmendRevisionError>("Failed to deserialize metadata")?
    };
    let mut amended_metadata = original_metadata.clone();

    if let Some(new_message) = &options.message {
        amended_metadata
            .set_string(metadata::MESSAGE, new_message)
            .forward::<AmendRevisionError>("Failed setting revision metadata")?;
    }

    let commit_user = execution_context().user_id().await;
    if !commit_user.is_empty() {
        amended_metadata
            .set_string(metadata::COMMITTED_BY, &commit_user)
            .forward::<AmendRevisionError>("Failed setting revision metadata")?;
        let created_by_missing = amended_metadata
            .get_string(metadata::CREATED_BY)
            .map_or(true, str::is_empty);
        if created_by_missing {
            amended_metadata
                .set_string(metadata::CREATED_BY, &commit_user)
                .forward::<AmendRevisionError>("Failed setting revision metadata")?;
        }
    }

    let amended_metadata_hash = amended_metadata
        .serialize(repository.clone())
        .await
        .forward::<AmendRevisionError>("Failed to write commit metadata")?;

    if amended_metadata_hash == metadata_hash {
        return Err(IdenticalMetadata.into());
    }

    state_current.set_metadata_hash(amended_metadata_hash);

    // Serialize the new current state
    let signature = state_current
        .serialize(repository.clone(), token)
        .await
        .forward::<AmendRevisionError>("Failed to serialize revision state")?;

    let _tail = no_cancel();
    store_branch_latest_and_make_current(
        repository.clone(),
        branch_previous,
        signature,
        current_branch,
        None,
    )
    .await
    .forward::<AmendRevisionError>("Failed to store branch latest")?;
    clear_commit_intent(&repository)
        .await
        .forward::<AmendRevisionError>("clearing the commit intent")?;

    event::LoreEvent::RevisionCommitRevision(LoreRevisionCommitRevisionEventData {
        repository: repository.id,
        branch: current_branch,
        revision: signature,
        revision_number: state_current.revision_number(),
        parent: state_current.parent_self(),
        parent_other: state_current.parent_other(),
    })
    .send();

    event::metadata::send(&amended_metadata);

    Ok(signature)
}

/// Boxed version of [`amend_revision`] for cross-crate use.
pub fn amend_revision_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    options: AmendRevisionOptions,
) -> crate::BoxFuture<'_, Result<Hash, AmendRevisionError>> {
    Box::pin(amend_revision(repository, token, options))
}
