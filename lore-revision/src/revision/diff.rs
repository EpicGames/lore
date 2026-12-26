// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::change;
use crate::change::NodeChange;
use crate::diff;
use crate::errors::*;
use crate::event;
use crate::file;
use crate::file::diff::DiffOptions;
use crate::file::diff::DiffSide;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::link;
use crate::lore::Address;
use crate::lore::Hash;
use crate::node::INVALID_NODE;
use crate::repository::RepositoryContext;
use crate::state;
use crate::state::State;
use crate::util::collect_stream::collect_stream_with_summary;
use crate::util::path::RelativePath;

/// Details of a single file that differs between two revisions.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionDiffFileEventData {
    /// Path of the file, relative to the root of the working tree.
    pub path: LoreString,
    /// Action applied to the file.
    pub action: LoreFileAction,
    /// Flag indicating the entry on the source side is a file rather than a directory.
    pub old_is_file: u8,
    /// Flag indicating the entry on the target side is a file rather than a directory.
    pub new_is_file: u8,
    /// Address of the file content on the source side.
    pub old_address: Address,
    /// Address of the file content on the target side.
    pub new_address: Address,
    /// Previous path of the file when it was moved or copied, relative to the root of the
    /// working tree. Empty otherwise.
    pub from_path: LoreString,
}

impl LoreRevisionDiffFileEventData {
    pub fn from_node_change(change: &NodeChange, old_is_file: bool, new_is_file: bool) -> Self {
        LoreRevisionDiffFileEventData {
            path: LoreString::from(change.path()),
            action: LoreFileAction::from(change.action),
            old_is_file: old_is_file.into(),
            new_is_file: new_is_file.into(),
            old_address: change.from.address,
            new_address: change.to.address,
            from_path: change.move_source().map(|path| path.as_str()).into(),
        }
    }

    pub fn action_as_string_short(&self) -> &'static str {
        self.action.as_string_short()
    }
}

#[error_set]
pub enum DiffError {
    Cancelled,
    LinkPinsDiverge,
    AddressNotFound,
    InvalidNodeHierarchy,
    InvalidPath,
    LinkNotFound,
    NodeNotFound,
    NotFound,
    Oversized,
    RevisionNotFound,
    WriteRequired,
    Disconnected,
    InvalidArguments,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotSupported,
    PayloadNotFound,
    SlowDown,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    FileNotFound,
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

/// A request scoped *inside* a link asks for that subtree, so the link's own
/// entry is left out.
#[lore_macro::test_pub]
fn link_path_in_scope(link_path: &str, paths: Option<&[RelativePath]>) -> bool {
    let Some(paths) = paths else {
        return true;
    };
    if paths.is_empty() {
        return true;
    }
    paths.iter().any(|path| {
        let prefix = path.as_str();
        prefix.is_empty()
            || link_path == prefix
            || link_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// What follows the event of each change in a revision diff ([`send_file_changes`]), for changes
/// borrowed for `'a`.
#[lore_macro::test_pub]
pub(crate) trait FollowChange<'a>: Sync {
    /// The future of [`Self::follow`].
    type Follow: Future<Output = Result<(), DiffError>> + Send + 'a;

    /// Sends what follows the event of `change`, a change from `source` to `target`.
    fn follow(
        &'a self,
        repository: &'a Arc<RepositoryContext>,
        source: &'a Arc<State>,
        target: &'a Arc<State>,
        change: &'a NodeChange,
    ) -> Self::Follow;
}

/// Sends nothing after a change's event.
#[lore_macro::test_pub]
pub(crate) struct NoPatch;

/// [`NoPatch`]'s follow-up: ready at once, holding nothing.
#[lore_macro::test_pub]
pub(crate) struct NothingFollows;

impl Future for NothingFollows {
    type Output = Result<(), DiffError>;

    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(Ok(()))
    }
}

impl<'a> FollowChange<'a> for NoPatch {
    type Follow = NothingFollows;

    fn follow(
        &'a self,
        _repository: &'a Arc<RepositoryContext>,
        _source: &'a Arc<State>,
        _target: &'a Arc<State>,
        _change: &'a NodeChange,
    ) -> NothingFollows {
        NothingFollows
    }
}

/// Sends the `FileDiff` event of a change's file, its unified diff under the options, through the
/// function it holds, [`send_unified_patch`]. Generic over the function, whose future is named
/// this way alone, so the diff holds that future as it is.
struct UnifiedPatch<F>(DiffOptions, F);

impl<'a, F, R> FollowChange<'a> for UnifiedPatch<F>
where
    F: Fn(
            &'a Arc<RepositoryContext>,
            &'a Arc<State>,
            &'a Arc<State>,
            &'a NodeChange,
            DiffOptions,
        ) -> R
        + Sync,
    R: Future<Output = Result<(), DiffError>> + Send + 'a,
{
    type Follow = R;

    fn follow(
        &'a self,
        repository: &'a Arc<RepositoryContext>,
        source: &'a Arc<State>,
        target: &'a Arc<State>,
        change: &'a NodeChange,
    ) -> R {
        (self.1)(repository, source, target, change, self.0)
    }
}

/// Sends the `FileDiff` event of the file of `change`, a change from `source` to `target`, its
/// unified diff under `options`.
fn send_unified_patch<'a>(
    repository: &'a Arc<RepositoryContext>,
    source: &'a Arc<State>,
    target: &'a Arc<State>,
    change: &'a NodeChange,
    options: DiffOptions,
) -> impl Future<Output = Result<(), DiffError>> + Send + 'a {
    futures::FutureExt::map(
        file::diff::emit_unified_diffs(
            repository.clone(),
            source,
            DiffSide::Revision(target),
            std::slice::from_ref(change),
            &[],
            options,
        ),
        |diffed| diffed.forward::<DiffError>("diffing the file's content"),
    )
}

/// Calculate the difference between two revisions, as the set of changes that describe
/// going from revision 'source' to revision 'target', optionally filtered by a set of paths
#[lore_macro::test_pub]
pub(crate) fn diff(
    repository: Arc<RepositoryContext>,
    source: Hash,
    target: Hash,
    paths: Option<Vec<RelativePath>>,
) -> impl Future<Output = Result<(), DiffError>> {
    diff_following(repository, source, target, paths, NoPatch)
}

/// [`diff`], with each change's event followed by what `follow` sends.
async fn diff_following(
    repository: Arc<RepositoryContext>,
    source: Hash,
    target: Hash,
    paths: Option<Vec<RelativePath>>,
    follow: impl for<'a> FollowChange<'a>,
) -> Result<(), DiffError> {
    let state_source = State::deserialize(repository.clone(), source)
        .await
        .forward::<DiffError>("deserializing source state")?;
    let state_target = State::deserialize(repository.clone(), target)
        .await
        .forward::<DiffError>("deserializing target state")?;

    let (_, mut diff) = collect_stream_with_summary(|tx| {
        diff::diff_revision_paths(
            repository.clone(),
            state_source.clone(),
            state_target.clone(),
            paths.clone(),
            tx,
        )
    })
    .await
    .forward::<DiffError>("diffing states")?;
    state::detect_and_coalesce_moves(&mut diff);
    change::sort_by_path(&mut diff);

    let pin_changes = link::diff_link_branches(repository.clone(), &state_source, &state_target)
        .await
        .forward::<DiffError>("diffing link pins")?;
    for pin_change in pin_changes {
        if !link_path_in_scope(&pin_change.link_path, paths.as_deref()) {
            continue;
        }
        event::LoreEvent::RevisionDiffFile(LoreRevisionDiffFileEventData {
            path: LoreString::from(pin_change.link_path.as_str()),
            action: LoreFileAction::Keep,
            old_is_file: 0,
            new_is_file: 0,
            old_address: Address {
                hash: pin_change.revision_from,
                context: pin_change.link_repository.into(),
            },
            new_address: Address {
                hash: pin_change.revision_to,
                context: pin_change.link_repository.into(),
            },
            from_path: LoreString::default(),
        })
        .send();
    }

    send_file_changes(&repository, &state_source, &state_target, diff, &follow).await
}

/// Sends a `RevisionDiffFile` event for each change, reading from each side's node whether it is
/// a file, and after each what `follow` sends.
///
/// Reads the changes by reference, so it holds no change across the node reads.
#[lore_macro::test_pub]
async fn send_file_changes(
    repository: &Arc<RepositoryContext>,
    source: &Arc<State>,
    target: &Arc<State>,
    diff: Vec<NodeChange>,
    follow: &impl for<'a> FollowChange<'a>,
) -> Result<(), DiffError> {
    for change in &diff {
        let mut old_is_file = false;
        if change.from.mapping.node != INVALID_NODE {
            old_is_file = change
                .from
                .get_node()
                .await
                .forward::<DiffError>("deserializing source state")?
                .is_file();
        }

        let mut new_is_file = false;
        if change.to.mapping.node != INVALID_NODE {
            new_is_file = change
                .to
                .get_node()
                .await
                .forward::<DiffError>("deserializing target state")?
                .is_file();
        }

        event::LoreEvent::RevisionDiffFile(LoreRevisionDiffFileEventData::from_node_change(
            change,
            old_is_file,
            new_is_file,
        ))
        .send();

        follow.follow(repository, source, target, change).await?;
    }

    Ok(())
}

/// Boxed version of [`diff`] for cross-crate use.
pub fn diff_boxed(
    repository: Arc<RepositoryContext>,
    source: Hash,
    target: Hash,
    paths: Option<Vec<RelativePath>>,
) -> crate::BoxFuture<'static, Result<(), DiffError>> {
    Box::pin(diff(repository, source, target, paths))
}

/// [`diff`], with each change's event followed by the `FileDiff` event of its file, where the file
/// has a unified diff under `options`. Boxed for cross-crate use.
pub fn diff_with_patches_boxed(
    repository: Arc<RepositoryContext>,
    source: Hash,
    target: Hash,
    paths: Option<Vec<RelativePath>>,
    options: DiffOptions,
) -> crate::BoxFuture<'static, Result<(), DiffError>> {
    Box::pin(diff_following(
        repository,
        source,
        target,
        paths,
        UnifiedPatch(options, send_unified_patch),
    ))
}
