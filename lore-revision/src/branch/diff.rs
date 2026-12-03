// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_error_set::prelude::*;

use crate::branch;
use crate::branch::BranchError;
use crate::change::NodeChange;
use crate::errors::absent_unless_refused;
use crate::file;
use crate::file::diff::Diff3SideNames;
use crate::file::diff::DiffOptions;
use crate::file::diff::DiffSide;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::repository::RepositoryContext;
use crate::revision::DiffResult;
use crate::state;
use crate::state::State;
use crate::util::path::RelativePath;

/// What a branch diff sends after the event of each change and of each conflict.
pub(crate) trait FollowDiffItem: Sync {
    /// Sends what follows the `BranchDiffChange` event of `change`.
    fn follow_change(
        &self,
        change: &NodeChange,
    ) -> impl Future<Output = Result<(), BranchError>> + Send;

    /// Sends what follows the `BranchDiffConflict` event of `conflict`.
    fn follow_conflict(
        &self,
        conflict: &(NodeChange, NodeChange),
    ) -> impl Future<Output = Result<(), BranchError>> + Send;
}

/// Sends nothing after a change's or a conflict's event.
pub(crate) struct NoPatch;

impl FollowDiffItem for NoPatch {
    async fn follow_change(&self, _change: &NodeChange) -> Result<(), BranchError> {
        Ok(())
    }

    async fn follow_conflict(
        &self,
        _conflict: &(NodeChange, NodeChange),
    ) -> Result<(), BranchError> {
        Ok(())
    }
}

/// The names the labels of a branch diff's conflict patches give its sides: the source state of
/// the three-way patch is the latest of the diff's target branch.
const SIDE_NAMES: Diff3SideNames = Diff3SideNames {
    source: "target",
    target: "source",
};

/// Sends the `FileDiff` event of each change's and each conflict's file, its three-way patch
/// against the base of the diff.
///
/// The patch reads the target branch's latest as its source and the source branch's latest as
/// its target, as a three-way file diff from the one to the other does.
struct Diff3Patch {
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Arc<State>,
    state_base: Arc<State>,
    options: DiffOptions,
}

impl Diff3Patch {
    /// The patches of `diff`, reading its revisions from `repository`.
    async fn new(
        repository: Arc<RepositoryContext>,
        diff: &DiffResult,
        options: DiffOptions,
    ) -> Result<Self, BranchError> {
        let state_source = State::deserialize(repository.clone(), diff.target)
            .await
            .forward::<BranchError>("reading the target latest state")?;
        let state_target = State::deserialize(repository.clone(), diff.source)
            .await
            .forward::<BranchError>("reading the source latest state")?;
        let state_base = State::deserialize(repository.clone(), diff.base)
            .await
            .forward::<BranchError>("reading the base state")?;
        Ok(Diff3Patch {
            repository,
            state_source,
            state_target,
            state_base,
            options,
        })
    }
}

impl FollowDiffItem for Diff3Patch {
    fn follow_change(
        &self,
        change: &NodeChange,
    ) -> impl Future<Output = Result<(), BranchError>> + Send {
        futures::FutureExt::map(
            file::diff::emit_diff3_changes(
                self.repository.clone(),
                &self.state_source,
                DiffSide::Revision(&self.state_target),
                &self.state_base,
                std::slice::from_ref(change),
                &[],
                self.options,
            ),
            |diffed| diffed.forward::<BranchError>("diffing the changed file's content"),
        )
    }

    fn follow_conflict(
        &self,
        conflict: &(NodeChange, NodeChange),
    ) -> impl Future<Output = Result<(), BranchError>> + Send {
        futures::FutureExt::map(
            file::diff::emit_diff3_conflicts(
                self.repository.clone(),
                &self.state_source,
                DiffSide::Revision(&self.state_target),
                &self.state_base,
                std::slice::from_ref(conflict),
                &[],
                &SIDE_NAMES,
                self.options,
            ),
            |diffed| diffed.forward::<BranchError>("diffing the conflicting file's content"),
        )
    }
}

/// Diffs the latest revisions of the branches `source` and `target`, sending the branch diff
/// events.
pub fn diff(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
) -> impl Future<Output = Result<(), BranchError>> {
    diff_following(
        repository,
        source,
        target,
        path,
        auto_resolve,
        async |_diff: &DiffResult| Ok(NoPatch),
    )
}

/// [`diff`], with each change's and each conflict's event followed by the `FileDiff` event of its
/// file, where the file has a patch under `options`.
pub fn diff_with_patches(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
    options: DiffOptions,
) -> impl Future<Output = Result<(), BranchError>> {
    let patch_repository = repository.clone();
    diff_following(
        repository,
        source,
        target,
        path,
        auto_resolve,
        async move |diff: &DiffResult| Diff3Patch::new(patch_repository, diff, options).await,
    )
}

/// [`diff`], where `prepare` makes from the diff's result what follows each item's event.
async fn diff_following<F: FollowDiffItem>(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
    prepare: impl AsyncFnOnce(&DiffResult) -> Result<F, BranchError>,
) -> Result<(), BranchError> {
    let source_branch = if source.is_empty() {
        let (_revision, branch) =
            crate::instance::load_current_anchor(&repository)
                .await
                .forward::<BranchError>("Failed to deserialize current revision anchor")?;
        branch.to_string()
    } else {
        source
    };
    let source_branch = branch::resolve(repository.clone(), source_branch.as_str()).await?;

    let target_branch = branch::resolve(repository.clone(), target.as_str()).await?;

    let path = if path.is_empty() {
        None
    } else {
        let path = RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
            .forward::<BranchError>("Invalid path")?;
        Some(path)
    };

    let mut source_latest = branch::load_latest(repository.clone(), source_branch.id)
        .await
        .unwrap_or_default();
    let mut target_latest = branch::load_latest(repository.clone(), target_branch.id)
        .await
        .unwrap_or_default();

    if !execution_context().globals().local()
        && let Some(remote) = absent_unless_refused::<_, _, BranchError>(
            repository.remote().await,
            "connecting to the remote",
        )?
    {
        let source_task = {
            let remote = remote.clone();
            let source_branch = source_branch.clone();
            let repository_id = repository.id;
            lore_spawn!(async move {
                if !source_branch.local {
                    Ok(source_branch.latest)
                } else {
                    absent_unless_refused::<_, _, BranchError>(
                        branch::load_remote_latest(remote, repository_id, source_branch.id).await,
                        "loading source remote latest",
                    )
                    .map(Option::unwrap_or_default)
                }
            })
        };
        let target_task = {
            let remote = remote.clone();
            let target_branch = target_branch.clone();
            let repository_id = repository.id;
            lore_spawn!(async move {
                if !target_branch.local {
                    Ok(target_branch.latest)
                } else {
                    absent_unless_refused::<_, _, BranchError>(
                        branch::load_remote_latest(remote, repository_id, target_branch.id).await,
                        "loading target remote latest",
                    )
                    .map(Option::unwrap_or_default)
                }
            })
        };
        let (source_result, target_result) = tokio::join!(source_task, target_task);
        let source_remote_latest = source_result.internal("loading source remote latest")??;
        let target_remote_latest = target_result.internal("loading target remote latest")??;

        // If remote is > local, use remote
        if source_latest.is_zero() {
            source_latest = source_remote_latest;
        } else if let Some(local_revision) = absent_unless_refused::<_, _, BranchError>(
            state::State::deserialize(repository.clone(), source_latest).await,
            "reading the source latest state",
        )? {
            if let Some(remote_revision) = absent_unless_refused::<_, _, BranchError>(
                state::State::deserialize(repository.clone(), source_remote_latest).await,
                "reading the source remote latest state",
            )? && local_revision.revision_number() > 0
                && remote_revision.revision_number() > local_revision.revision_number()
            {
                source_latest = source_remote_latest;
            }
        } else {
            source_latest = source_remote_latest;
        }

        // If remote is > local, use remote
        if target_latest.is_zero() {
            target_latest = target_remote_latest;
        } else if let Some(local_revision) = absent_unless_refused::<_, _, BranchError>(
            state::State::deserialize(repository.clone(), target_latest).await,
            "reading the target latest state",
        )? {
            if let Some(remote_revision) = absent_unless_refused::<_, _, BranchError>(
                state::State::deserialize(repository.clone(), target_remote_latest).await,
                "reading the target remote latest state",
            )? && local_revision.revision_number() > 0
                && remote_revision.revision_number() > local_revision.revision_number()
            {
                target_latest = target_remote_latest;
            }
        } else {
            target_latest = target_remote_latest;
        }
    }

    if source_latest.is_zero() {
        return Err(BranchError::internal(
            "Unable to find latest revision of source branch",
        ));
    }
    if target_latest.is_zero() {
        return Err(BranchError::internal(
            "Unable to find latest revision of target branch",
        ));
    }

    let (source_metadata, target_metadata) = tokio::join!(
        branch::metadata(repository.clone(), source_branch.id),
        branch::metadata(repository.clone(), target_branch.id),
    );
    let source_name = source_metadata
        .map_or_default(|metadata| branch::name(&metadata).unwrap_or_default().to_string());
    let target_name = target_metadata
        .map_or_default(|metadata| branch::name(&metadata).unwrap_or_default().to_string());

    let diff = branch::diff3_collect(
        repository,
        source_branch.id,
        source_latest,
        target_branch.id,
        target_latest,
        path,
        false, /* Do not include identical changes */
        auto_resolve,
    )
    .await?;

    send_diff_events(
        diff,
        source_branch.id,
        source_name,
        target_branch.id,
        target_name,
        prepare,
    )
    .await
}

/// Sends the events of `diff`, each item's event followed by what the strategy `prepare` makes
/// from the diff sends for it.
///
/// A phase of its own, so that what it holds across its two awaits is not reserved in every
/// state of the diff. Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn send_diff_events<F: FollowDiffItem>(
    diff: DiffResult,
    source_branch: BranchId,
    source_name: String,
    target_branch: BranchId,
    target_name: String,
    prepare: impl AsyncFnOnce(&DiffResult) -> Result<F, BranchError>,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        let follow = prepare(&diff).await?;
        branch::dispatch_diff_events(
            &diff,
            source_branch,
            source_name.as_str(),
            target_branch,
            target_name.as_str(),
            &follow,
        )
        .await
    }
}
