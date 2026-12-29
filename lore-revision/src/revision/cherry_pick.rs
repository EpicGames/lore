// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::branch;
use crate::branch::merge::ApplyDiffResults;
use crate::branch::merge::MergeError;
use crate::branch::merge::MergeType;
use crate::branch::merge::emit_conflict_events;
use crate::branch::merge::merge_abort;
use crate::branch::merge::validate_merge_in_progress;
use crate::branch::merge::validate_merge_type;
use crate::commit;
use crate::commit::CommitOptions;
use crate::event;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_info;
use crate::metadata::MetadataInherit;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::revision;
use crate::revision::sync::LoreRevisionSyncProgressEventData;
use crate::runtime::check_cancelled;
use crate::runtime::execution_context;
use crate::runtime::no_cancel;
use crate::stage;
use crate::stage::StageError;
use crate::state::NodeMapping;
use crate::state::State;

/// Event data reported at the start of a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickStartBeginEventData {
    /// Branch identifier.
    pub branch: BranchId,
    /// Identifier of the revision being cherry-picked.
    pub revision: Hash,
    /// Number of the revision being cherry-picked.
    pub revision_number: u64,
}

/// Event data reported at the end of a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickStartEndEventData {
    /// Progress statistics for the applied changes.
    pub stats: LoreRevisionSyncProgressEventData,
    /// Resulting revision hash signature.
    pub signature: Hash,
    /// Flag indicating the cherry-pick produced conflicts.
    pub has_conflicts: u8,
}

/// Event data reported at the start of aborting a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickAbortBeginEventData {
    /// Identifier of the staged revision being discarded.
    pub state_staged_revision: Hash,
    /// Identifier of the current revision being restored.
    pub state_current_revision: Hash,
}

/// Event data reported at the end of aborting a cherry-pick.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickAbortEndEventData {
    /// Unused placeholder field.
    pub _unused: u32,
}

/// Event data reported for a file in conflict during a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickConflictFileEventData {
    /// Path of the file.
    pub path: LoreString,
}

/// Event data reported when a file, or a directory with a conflict of its own, is unresolved
/// during a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickUnresolveFileEventData {
    /// Path of the file or directory.
    pub path: LoreString,
}

/// Event data reported when a revision is unresolved during a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickUnresolveRevisionEventData {
    /// Repository identifier.
    pub repository: RepositoryId,
    /// Identifier of the revision.
    pub revision: Hash,
}

/// Event data reported when a file, or a directory with a conflict of its own, is resolved
/// during a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickResolveFileEventData {
    /// Path of the file or directory.
    pub path: LoreString,
}

/// Event data reported when a revision is resolved during a cherry-pick.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCherryPickResolveRevisionEventData {
    /// Repository identifier.
    pub repository: RepositoryId,
    /// Identifier of the revision.
    pub revision: Hash,
}

#[derive(Clone, Debug)]
pub struct CherryPickOptions {
    /// Message to use for an auto commit if no conflicts arise
    pub message: String,
    /// Disable auto commits, even if no conflicts arise.
    pub no_commit: bool,
    /// Which of the picked revision's metadata keys to carry onto the revision
    /// this creates. Carries nothing unless the caller names keys.
    pub inherit_metadata: MetadataInherit,
}

/// Applies the changes of `revision` onto the instance's current revision, and commits them unless
/// the cherry-pick stops on conflicts or `options` asks for none.
///
/// A cancel of the call stops it in the three-way diff and at one check just before the apply.
/// Where the staged state holds dirty marks alone, the call first stores the carry of those marks,
/// with a check just before, and a stop after that leaves the carry, which only a commit on the
/// same revision with no second parent uses. From the apply to the end it takes no cancel; the
/// changes applied and the files the cherry-pick commits bound it.
pub(crate) async fn cherry_pick(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    revision: Hash,
    options: CherryPickOptions,
) -> Result<Hash, MergeError> {
    let (state_current, state_staged, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;

    // Check if cherry-picking the current revision
    if state_current.revision() == revision {
        return Err(MergeError::internal("Cannot merge a branch with itself"));
    }

    // Refuse on actually-staged nodes; tolerate dirty-only tracking by
    // snapshotting it into a `merge_carry` blob so it can be replayed
    // against the eventual cherry-pick commit (see `commit_impl`).
    // Cherry-pick commits set `parent_other = 0` (the source is recorded
    // in `CHERRY_PICKED_FROM` metadata, not the parent chain), so the
    // carry mirrors that for `take_matching` to fire.
    branch::merge::check_and_capture_dirty_for_merge(
        repository.clone(),
        state_staged.as_ref(),
        Hash::default(),
        state_current.revision(),
    )
    .await?;

    // Check if a merge/cherry-pick is already in progress
    validate_merge_in_progress(repository.clone()).await?;

    let target_revision = state_current.revision();

    let source_state = State::deserialize(repository.clone(), revision)
        .await
        .forward::<MergeError>("deserializing source state")?;
    let source_revision_number = source_state.revision_number();
    let source_revision = source_state.revision();
    let base_revision = source_state.parent_self();

    lore_info!(
        "Starting cherry-pick of revision {source_revision} onto revision {target_revision}"
    );
    event::LoreEvent::CherryPickStartBegin(LoreCherryPickStartBeginEventData {
        branch: current_branch,
        revision: source_revision,
        revision_number: source_revision_number,
    })
    .send();

    let include_same = true;
    // Diff over the full tree. A view-scoped diff drops the picked revision's
    // out-of-view changes.
    let diff = revision::diff3_collect(
        repository.to_full_tree_context(),
        base_revision,
        source_revision,
        target_revision,
        None,
        include_same,
    )
    .await
    .forward::<MergeError>("running diff3 for cherry-pick")?;

    check_cancelled()?;
    let _applying = no_cancel();
    let ApplyDiffResults {
        signature,
        conflicts,
        state_staged,
        stats,
    } = branch::merge::apply_diff(
        repository.clone(),
        token,
        diff,
        NodeMapping::root(repository.clone(), state_current.clone()),
        MergeType::CherryPick,
        false,
        current_branch,
        &options.inherit_metadata,
    )
    .await?;

    let has_conflicts = state_staged.is_conflict();

    event::LoreEvent::CherryPickStartEnd(LoreCherryPickStartEndEventData {
        stats: LoreRevisionSyncProgressEventData::new(&stats),
        signature,
        has_conflicts: has_conflicts as u8,
    })
    .send();

    if has_conflicts {
        emit_conflict_events(
            repository.clone(),
            &state_staged,
            &conflicts,
            MergeType::CherryPick,
        )
        .await;
    }

    let dry_run = execution_context().globals().dry_run();
    let signature = if !has_conflicts && !dry_run && !options.no_commit {
        let message = if options.message.is_empty() {
            source_state
                .revision_metadata(repository.clone())
                .await
                .forward::<MergeError>("loading source revision metadata")?
                .message
        } else {
            options.message
        };
        let commit_options = CommitOptions {
            message,
            link_messages: std::collections::HashMap::new(),
            link: None,
            layer_messages: std::collections::HashMap::new(),
            layer: None,
        };

        commit::commit_boxed(repository.clone(), token, commit_options)
            .await
            .forward::<MergeError>("committing cherry-pick")?
    } else {
        signature
    };

    Ok(signature)
}

/// Boxed version of [`cherry_pick`] for cross-crate use.
pub fn cherry_pick_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    revision: Hash,
    options: CherryPickOptions,
) -> crate::BoxFuture<'_, Result<Hash, MergeError>> {
    Box::pin(cherry_pick(repository, token, revision, options))
}

pub(crate) async fn cherry_pick_abort(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
) -> Result<(), MergeError> {
    merge_abort(repository, token, MergeType::CherryPick).await
}

/// Boxed version of [`cherry_pick_abort`] for cross-crate use.
pub fn cherry_pick_abort_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
) -> crate::BoxFuture<'_, Result<(), MergeError>> {
    Box::pin(cherry_pick_abort(repository, token))
}

pub(crate) async fn cherry_pick_restart(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    let (state_current, state_staged, _current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let state_staged = state_staged.unwrap_or_else(|| state_current.clone());

    validate_merge_type(
        repository.clone(),
        state_staged.clone(),
        MergeType::CherryPick,
    )
    .await?;

    let state_staged_metadata = state_staged
        .revision_metadata(repository.clone())
        .await
        .forward::<MergeError>("loading staged revision metadata")?;

    let cherry_picked_from = state_staged_metadata.cherry_picked_from.ok_or_else(|| {
        MergeError::internal("The cherry-pick in progress has no valid cherry-picked-from revision")
    })?;
    let state_merge = State::deserialize(repository.clone(), cherry_picked_from)
        .await
        .forward::<MergeError>("deserializing cherry-picked-from state")?;

    let include_same = true;
    let diff = revision::diff3_collect(
        repository.to_full_tree_context(),
        state_merge.parent_self(),
        state_merge.revision(),
        state_current.revision(),
        None,
        include_same,
    )
    .await
    .forward::<MergeError>("running diff3 for cherry-pick restart")?;
    branch::merge::apply_restart_diff(
        repository,
        token,
        paths,
        diff,
        state_staged,
        branch::merge::MergeType::CherryPick,
    )
    .await
}

/// Boxed version of [`cherry_pick_restart`] for cross-crate use.
pub fn cherry_pick_restart_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> crate::BoxFuture<'_, Result<(), MergeError>> {
    Box::pin(cherry_pick_restart(repository, token, paths))
}

pub(crate) async fn cherry_pick_unresolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    branch::merge::merge_unresolve(repository, token, paths, MergeType::CherryPick).await
}

/// Boxed version of [`cherry_pick_unresolve`] for cross-crate use.
pub fn cherry_pick_unresolve_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> crate::BoxFuture<'_, Result<(), MergeError>> {
    Box::pin(cherry_pick_unresolve(repository, token, paths))
}

pub(crate) async fn cherry_pick_resolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    branch::merge::merge_resolve(repository, token, paths, MergeType::CherryPick).await
}

/// Boxed version of [`cherry_pick_resolve`] for cross-crate use.
pub fn cherry_pick_resolve_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> crate::BoxFuture<'_, Result<(), MergeError>> {
    Box::pin(cherry_pick_resolve(repository, token, paths))
}

pub(crate) async fn cherry_pick_resolve_mine(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), StageError> {
    validate_merge_type(repository.clone(), None, MergeType::CherryPick)
        .await
        .forward::<StageError>("Failed to deserialize revision state")?;

    stage::stage_from_parent_revision(repository, token, paths, stage::MergeParent::Mine).await
}

/// Boxed version of [`cherry_pick_resolve_mine`] for cross-crate use.
pub fn cherry_pick_resolve_mine_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> crate::BoxFuture<'_, Result<(), StageError>> {
    Box::pin(cherry_pick_resolve_mine(repository, token, paths))
}

pub(crate) async fn cherry_pick_resolve_theirs(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), StageError> {
    validate_merge_type(repository.clone(), None, MergeType::CherryPick)
        .await
        .forward::<StageError>("Failed to deserialize revision state")?;

    stage::stage_from_parent_revision(repository, token, paths, stage::MergeParent::CherryPick)
        .await
}

/// Boxed version of [`cherry_pick_resolve_theirs`] for cross-crate use.
pub fn cherry_pick_resolve_theirs_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> crate::BoxFuture<'_, Result<(), StageError>> {
    Box::pin(cherry_pick_resolve_theirs(repository, token, paths))
}
