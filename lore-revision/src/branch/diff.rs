// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_error_set::prelude::*;

use crate::branch;
use crate::branch::BranchError;
use crate::change;
use crate::change::NodeChange;
use crate::errors::absent_unless_refused;
use crate::file;
use crate::file::diff::Diff3SideNames;
use crate::file::diff::DiffOptions;
use crate::file::diff::DiffSide;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::repository::RepositoryContext;
use crate::revision;
use crate::revision::DiffResult;
use crate::state;
use crate::state::State;
use crate::util::path::RelativePath;

/// The names the labels of a branch diff's conflict patches give its sides: the source state of
/// the three-way patch is the latest of the diff's target branch.
const SIDE_NAMES: Diff3SideNames = Diff3SideNames {
    source: "target",
    target: "source",
};

/// What a branch diff sends after the event of each change and of each conflict: nothing
/// ([`NoPatch`]), or the three-way patch of the item's file ([`Diff3Patches`]).
pub(crate) trait FollowDiffItem: Sync {
    /// The future of [`Self::follow_change`].
    type FollowChange<'a>: Future<Output = Result<(), BranchError>> + Send
    where
        Self: 'a;

    /// The future of [`Self::follow_conflict`].
    type FollowConflict<'a>: Future<Output = Result<(), BranchError>> + Send
    where
        Self: 'a;

    /// Sends what follows the `BranchDiffChange` event of `change`.
    fn follow_change<'a>(&'a self, change: &'a NodeChange) -> Self::FollowChange<'a>;

    /// Sends what follows the `BranchDiffConflict` event of `conflict`.
    fn follow_conflict<'a>(
        &'a self,
        conflict: &'a (NodeChange, NodeChange),
    ) -> Self::FollowConflict<'a>;
}

/// Sends nothing after a change's or a conflict's event.
pub(crate) struct NoPatch;

/// [`NoPatch`]'s follow-up: ready at once, holding nothing.
pub(crate) struct NothingFollows;

impl Future for NothingFollows {
    type Output = Result<(), BranchError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl FollowDiffItem for NoPatch {
    type FollowChange<'a> = NothingFollows;
    type FollowConflict<'a> = NothingFollows;

    fn follow_change<'a>(&'a self, _change: &'a NodeChange) -> NothingFollows {
        NothingFollows
    }

    fn follow_conflict<'a>(&'a self, _conflict: &'a (NodeChange, NodeChange)) -> NothingFollows {
        NothingFollows
    }
}

/// A function that sends what follows the event of an item of a branch diff, given what follows
/// it, as [`Diff3Patch::follow_change`] and [`Diff3Patch::follow_conflict`] do. Each such function
/// is a type of its own, so the diff holds the future of the function it calls as it is. The
/// future is named, and `Send` by this bound, so that the diff's future is `Send` from the bound.
pub(crate) trait FollowItem<Follower, Item>: Copy + Send + Sync {
    /// The future of [`Self::follow`].
    type Follow: Future<Output = Result<(), BranchError>> + Send;

    /// Sends what follows the event of `item`, with `follower`.
    fn follow(self, follower: Follower, item: Item) -> Self::Follow;
}

impl<Follower, Item, F, R> FollowItem<Follower, Item> for F
where
    F: Fn(Follower, Item) -> R + Copy + Send + Sync,
    R: Future<Output = Result<(), BranchError>> + Send,
{
    type Follow = R;

    fn follow(self, follower: Follower, item: Item) -> R {
        self(follower, item)
    }
}

/// The three-way patch of each item's file ([`Diff3Patch`]), sent by `change` after a change's
/// event and by `conflict` after a conflict's: [`Diff3Patch::follow_change`] and
/// [`Diff3Patch::follow_conflict`]. Generic over the functions, whose futures are named this way
/// alone.
pub(crate) struct Diff3Patches<C, K> {
    patch: Diff3Patch,
    change: C,
    conflict: K,
}

impl<C, K> FollowDiffItem for Diff3Patches<C, K>
where
    C: for<'a> FollowItem<&'a Diff3Patch, &'a NodeChange>,
    K: for<'a> FollowItem<&'a Diff3Patch, &'a (NodeChange, NodeChange)>,
{
    type FollowChange<'a>
        = <C as FollowItem<&'a Diff3Patch, &'a NodeChange>>::Follow
    where
        Self: 'a;
    type FollowConflict<'a>
        = <K as FollowItem<&'a Diff3Patch, &'a (NodeChange, NodeChange)>>::Follow
    where
        Self: 'a;

    fn follow_change<'a>(&'a self, change: &'a NodeChange) -> Self::FollowChange<'a> {
        self.change.follow(&self.patch, change)
    }

    fn follow_conflict<'a>(
        &'a self,
        conflict: &'a (NodeChange, NodeChange),
    ) -> Self::FollowConflict<'a> {
        self.conflict.follow(&self.patch, conflict)
    }
}

/// Sends the `FileDiff` event of each change's and each conflict's file, its three-way patch
/// against the base of the diff ([`Diff3Patches`]).
///
/// The patch reads the target branch's latest as its source and the source branch's latest as
/// its target, as a three-way file diff from the one to the other does. A change the diff's
/// auto-resolve resolved a conflict to gets the patch of the merge of the conflict, read with the
/// source branch's change of it, which `resolved_sources` holds sorted by path.
pub(crate) struct Diff3Patch {
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Arc<State>,
    state_base: Arc<State>,
    resolved_sources: Vec<NodeChange>,
    options: DiffOptions,
}

impl Diff3Patch {
    /// The patches of `diff`, reading its revisions from `repository`. `resolved_sources` holds
    /// the source branch's change of each conflict the diff's auto-resolve resolved.
    async fn new(
        repository: Arc<RepositoryContext>,
        diff: &DiffResult,
        mut resolved_sources: Vec<NodeChange>,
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
        change::sort_by_path(&mut resolved_sources);
        Ok(Diff3Patch {
            repository,
            state_source,
            state_target,
            state_base,
            resolved_sources,
            options,
        })
    }

    /// The source branch's change of the conflict the auto-resolve resolved to `change`, where it
    /// resolved one to it, found by the path of `change`: the two changes of a conflict the
    /// auto-resolve resolves stand at one path, as `merge::text_conflict` requires.
    fn resolved_source(&self, change: &NodeChange) -> Option<&NodeChange> {
        if !change.flags.is_conflict_automerged() {
            return None;
        }
        self.resolved_sources
            .binary_search_by(|source| source.path().as_str().cmp(change.path().as_str()))
            .ok()
            .map(|index| &self.resolved_sources[index])
    }

    /// Sends the `FileDiff` event of the file of `change`, after its `BranchDiffChange` event.
    pub(crate) async fn follow_change(&self, change: &NodeChange) -> Result<(), BranchError> {
        let target = DiffSide::Revision(&self.state_target);
        match self.resolved_source(change) {
            Some(source) => {
                file::diff::emit_diff3_resolved(
                    self.repository.clone(),
                    &self.state_source,
                    target,
                    &self.state_base,
                    source,
                    change,
                    self.options,
                )
                .await
            }
            None => {
                file::diff::emit_diff3_changes(
                    self.repository.clone(),
                    &self.state_source,
                    target,
                    &self.state_base,
                    std::slice::from_ref(change),
                    &[],
                    self.options,
                )
                .await
            }
        }
        .forward::<BranchError>("diffing the changed file's content")
    }

    /// Sends the `FileDiff` event of the file of `conflict`, after its `BranchDiffConflict` event.
    pub(crate) fn follow_conflict(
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
        revision::Dropped,
        async |_diff: &DiffResult, _resolved_sources| Ok(NoPatch),
    )
}

/// [`diff`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn diff_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
) -> impl Future<Output = Result<(), BranchError>> + Send + 'static {
    diff(repository, source, target, path, auto_resolve)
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
        Vec::new(),
        async move |diff: &DiffResult, resolved_sources| {
            Ok(Diff3Patches {
                patch: Diff3Patch::new(patch_repository, diff, resolved_sources, options).await?,
                change: Diff3Patch::follow_change,
                conflict: Diff3Patch::follow_conflict,
            })
        },
    )
}

/// Boxed version of [`diff_with_patches`] for cross-crate use, in every build: a branch diff takes
/// it only where patches are asked for, a cold path.
pub fn diff_with_patches_boxed(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
    options: DiffOptions,
) -> crate::BoxFuture<'static, Result<(), BranchError>> {
    Box::pin(diff_with_patches(
        repository,
        source,
        target,
        path,
        auto_resolve,
        options,
    ))
}

/// [`diff`], where `prepare` makes what follows each item's event from the diff's result and from
/// `resolved_sources`, to which the source branch's change of each conflict the auto-resolve
/// resolves is added.
async fn diff_following<F: FollowDiffItem, S: Extend<NodeChange>>(
    repository: Arc<RepositoryContext>,
    source: String,
    target: String,
    path: String,
    auto_resolve: bool,
    resolved_sources: S,
    prepare: impl AsyncFnOnce(&DiffResult, S) -> Result<F, BranchError>,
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

    let (diff, resolved_sources) = branch::diff3_collect_into(
        repository,
        source_branch.id,
        source_latest,
        target_branch.id,
        target_latest,
        path,
        false, /* Do not include identical changes */
        auto_resolve,
        None,
        revision::LinkSettlement::Display,
        resolved_sources,
    )
    .await?;

    send_diff_events(
        diff,
        resolved_sources,
        source_branch.id,
        source_name,
        target_branch.id,
        target_name,
        prepare,
    )
    .await
}

/// Sends the events of `diff`, each item's event followed by what the strategy `prepare` makes
/// from the diff and `resolved_sources` sends for it.
///
/// A phase of its own, so that what it holds across its two awaits is not reserved in every
/// state of the diff. Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn send_diff_events<F: FollowDiffItem, S>(
    diff: DiffResult,
    resolved_sources: S,
    source_branch: BranchId,
    source_name: String,
    target_branch: BranchId,
    target_name: String,
    prepare: impl AsyncFnOnce(&DiffResult, S) -> Result<F, BranchError>,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        let follow = prepare(&diff, resolved_sources).await?;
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
