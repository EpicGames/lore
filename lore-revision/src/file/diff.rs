// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::borrow::Cow;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio_util::task::AbortOnDropHandle;

use crate::branch;
use crate::change;
use crate::change::NodeChange;
use crate::change::NodeChangeState;
use crate::diff;
use crate::errors::*;
use crate::event;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::with_read_operation;
use crate::immutable;
use crate::immutable::read_options_from_repository;
use crate::infer::DIFFABLE_HEAD;
use crate::infer::infer_is_diffable_by_slice;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_warn;
use crate::merge::merge3_text;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::revision;
use crate::state;
use crate::state::NodeMapping;
use crate::state::State;
use crate::util::collect_stream::collect_stream_with_summary;
use crate::util::encoding::decode_text_for_display;
use crate::util::encoding::is_utf16_bom;
use crate::util::path::RelativePath;

/// Default number of unchanged context lines around each unified-diff hunk.
/// Mirrors the diffy default and the universal unified-diff convention.
pub const DEFAULT_CONTEXT_LINES: u32 = 3;

#[error_set]
pub enum DiffError {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    InvalidPath,
    RevisionNotFound,
    FileNotFound,
    AddressNotFound,
    Disconnected,
    InvalidNodeHierarchy,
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

/// Data for the event carrying the diff of a single file.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileDiffEventData {
    /// Path of the file.
    pub path: LoreString,
    /// Unified-diff text describing the change.
    pub patch: LoreString,
    /// Action applied to the file.
    pub action: LoreFileAction,
}

/// Display options threaded through the file-diff pipeline.
#[derive(Clone, Copy, Debug)]
pub struct DiffOptions {
    /// Number of unchanged context lines around each unified-diff hunk.
    pub context_lines: u32,
    /// Treat lines that differ only in trailing whitespace as unchanged.
    pub ignore_whitespace_eol: bool,
    /// Collapse runs of internal whitespace to a single space before comparing.
    pub ignore_whitespace_inline: bool,
}

/// What a diff reads one side from: a revision, or the working tree through an operation.
///
/// Only the target of a diff against the working tree reads from the tree, so an operation is
/// opened for the output of such a diff alone and not around the whole of it: calculating the
/// changes against the filesystem opens one of its own, and a filesystem holds one at a time.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) enum DiffSide<'a> {
    Revision(&'a Arc<State>),
    Working(&'a Arc<InstanceReadOperationImpl>),
}

/// The names the labels of a three-way diff's conflicts give its two sides.
#[derive(Clone, Copy)]
pub(crate) struct Diff3SideNames {
    /// The name of the side read from the source state.
    pub(crate) source: &'static str,
    /// The name of the side read from the target.
    pub(crate) target: &'static str,
}

/// The names the labels of a three-way file diff's conflicts give its sides.
const SIDE_NAMES: Diff3SideNames = Diff3SideNames {
    source: "source",
    target: "target",
};

impl<'a> DiffSide<'a> {
    /// The revision the side reads from, and `None` for the working tree, which names none.
    fn revision(self) -> Option<&'a Arc<State>> {
        match self {
            DiffSide::Revision(state) => Some(state),
            DiffSide::Working(_) => None,
        }
    }
}

pub async fn diff(
    repository: Arc<RepositoryContext>,
    source_revision: Option<String>,
    target_revision: Option<String>,
    paths: Vec<RelativePath>,
    diff3: bool,
    options: DiffOptions,
) -> Result<(), DiffError> {
    // Resolve the source revision
    let revision_source = if let Some(signature) = source_revision {
        revision::resolve(
            repository.clone(),
            signature.as_str(),
            execution_context().globals().search_location(),
        )
        .await
        .map_err(|err| {
            forward_refusal_or(err, "resolving the source revision", |err| {
                DiffError::RevisionNotFound(
                    RevisionNotFound {
                        revision: signature.clone(),
                    }
                    .chain_err_from(err, "source revision not found"),
                )
            })
        })?
    } else {
        let (current_revision, _current_branch) = crate::instance::load_current_anchor(&repository)
            .await
            .forward::<DiffError>("Failed deserializing revision state")?;
        current_revision
    };

    // Optionally resolve the target revision
    let revision_target = if let Some(signature) = target_revision.as_ref() {
        Some(
            revision::resolve(
                repository.clone(),
                signature.as_str(),
                execution_context().globals().search_location(),
            )
            .await
            .map_err(|err| {
                forward_refusal_or(err, "resolving the target revision", |err| {
                    DiffError::RevisionNotFound(
                        RevisionNotFound {
                            revision: signature.clone(),
                        }
                        .chain_err_from(err, "target revision not found"),
                    )
                })
            })?,
        )
    } else {
        None
    };

    let state_source = State::deserialize(repository.clone(), revision_source)
        .await
        .forward::<DiffError>("Failed deserializing revision state")?;

    let state_target = if let Some(revision_target) = revision_target {
        Some(
            State::deserialize(repository.clone(), revision_target)
                .await
                .forward::<DiffError>("Failed deserializing revision state")?,
        )
    } else {
        None
    };

    require_working_tree_target(&repository, state_target.as_ref())?;

    if diff3 {
        Box::pin(file_diff3(
            repository,
            state_source,
            state_target,
            revision_source,
            revision_target,
            paths,
            options,
        ))
        .await
    } else {
        file_diff2(repository, state_source, state_target, paths, options).await
    }
}

/// [`diff`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn diff_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    source_revision: Option<String>,
    target_revision: Option<String>,
    paths: Vec<RelativePath>,
    diff3: bool,
    options: DiffOptions,
) -> impl Future<Output = Result<(), DiffError>> + Send + 'static {
    diff(
        repository,
        source_revision,
        target_revision,
        paths,
        diff3,
        options,
    )
}

/// Refuses a diff against the working tree from a context holding no path to one.
///
/// The target side of such a diff is read from the tree. A context without a path -- a server or
/// in-memory handle -- carries a filesystem rooted at the empty path, which resolves against the
/// process working directory rather than against any tree a revision describes.
fn require_working_tree_target(
    repository: &RepositoryContext,
    state_target: Option<&Arc<State>>,
) -> Result<(), DiffError> {
    if state_target.is_none() {
        repository.require_path()?;
    }
    Ok(())
}

async fn file_diff2(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Option<Arc<State>>,
    paths: Vec<RelativePath>,
    options: DiffOptions,
) -> Result<(), DiffError> {
    let changes = if let Some(state_target) = state_target.as_ref() {
        let (_, mut changes) = collect_stream_with_summary(|tx| {
            diff::diff_revision_paths(
                repository.clone(),
                state_source.clone(),
                state_target.clone(),
                if !paths.is_empty() { Some(paths) } else { None },
                tx,
            )
        })
        .await
        .forward::<DiffError>("Failed to calculate diff")?;
        state::detect_and_coalesce_moves(&mut changes);
        change::sort_by_path(&mut changes);
        changes
    } else {
        let (state_current, state_staged, _branch) =
            State::deserialize_current_and_staged(repository.clone())
                .await
                .forward::<DiffError>("Failed deserializing revision state")?;
        let state_staged = state_staged.unwrap_or_else(|| state_current.clone());
        let mut changes = diff::diff_filesystem_paths(
            repository.clone(),
            state_source.clone(),
            state_staged.clone(),
            if !paths.is_empty() { Some(paths) } else { None },
        )
        .await
        .forward::<DiffError>("Failed to calculate diff")?;

        coalesce_staged_moves(
            repository.clone(),
            &state_current,
            &state_staged,
            &mut changes,
        )
        .await?;

        changes
    };

    let emit = async |target: DiffSide<'_>| {
        emit_unified_diffs(
            repository.clone(),
            &state_source,
            target,
            &changes,
            &[],
            options,
        )
        .await
    };

    match state_target {
        Some(state_target) => emit(DiffSide::Revision(&state_target)).await,
        None => {
            with_read_operation(repository.file_system(), async |operation| {
                emit(DiffSide::Working(&operation)).await
            })
            .await
        }
    }
}

async fn coalesce_staged_moves(
    repository: Arc<RepositoryContext>,
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    changes: &mut Vec<NodeChange>,
) -> Result<(), DiffError> {
    if Arc::ptr_eq(state_current, state_staged)
        || state_current.revision() == state_staged.revision()
    {
        return Ok(());
    }

    let staged = state::diff_collect(
        repository.clone(),
        state_current.clone(),
        repository.clone(),
        state_staged.clone(),
        None,
        crate::filter::FilterMode::Full,
    )
    .await
    .forward::<DiffError>("Failed to detect staged moves")?;

    for staged_change in staged {
        if staged_change.action != change::FileAction::Move {
            continue;
        }
        let Some(from_path) = staged_change.move_source() else {
            continue;
        };
        let to_path = staged_change.path();

        let delete_idx = changes
            .iter()
            .position(|c| c.action == change::FileAction::Delete && c.path() == from_path);
        let add_idx = changes
            .iter()
            .position(|c| c.action == change::FileAction::Add && c.path() == to_path);

        let (Some(delete_idx), Some(add_idx)) = (delete_idx, add_idx) else {
            continue;
        };

        changes[add_idx].action = change::FileAction::Move;
        changes[add_idx].from = changes[delete_idx].from.clone();

        changes.remove(delete_idx);
    }

    change::sort_by_path(changes);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn file_diff3(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_target: Option<Arc<State>>,
    revision_source: crate::lore::Hash,
    revision_target: Option<crate::lore::Hash>,
    paths: Vec<RelativePath>,
    options: DiffOptions,
) -> Result<(), DiffError> {
    let source_branch = state_source
        .revision_metadata(repository.clone())
        .await
        .forward::<DiffError>("Failed deserializing revision state")?
        .branch;

    let (target_branch, target_revision_for_diff3) = if let Some(state_target) =
        state_target.as_ref()
    {
        let target_branch = state_target
            .revision_metadata(repository.clone())
            .await
            .forward::<DiffError>("Failed deserializing revision state")?
            .branch;
        let target_rev = revision_target.unwrap_or_default();
        (target_branch, target_rev)
    } else {
        let (current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
            .await
            .forward::<DiffError>("Failed deserializing revision state")?;
        (current_branch, current_revision)
    };

    // Swap CLI args to match branch::diff3's convention:
    //   CLI --source (baseline) → branch::diff3 target
    //   CLI --target → branch::diff3 source
    let diff_result = Box::pin(branch::diff3_collect(
        repository.clone(),
        target_branch,
        target_revision_for_diff3,
        source_branch,
        revision_source,
        None,
        false,
        false,
    ))
    .await
    .forward::<DiffError>("Failed to calculate diff")?;

    let state_base = State::deserialize(repository.clone(), diff_result.base)
        .await
        .forward::<DiffError>("Failed deserializing revision state")?;

    let emit = async |target: DiffSide<'_>| {
        emit_diff3_changes(
            repository.clone(),
            &state_source,
            target,
            &state_base,
            &diff_result.changes,
            &paths,
            options,
        )
        .await?;

        emit_diff3_conflicts(
            repository.clone(),
            &state_source,
            target,
            &state_base,
            &diff_result.conflicts,
            &paths,
            &SIDE_NAMES,
            options,
        )
        .await
    };

    match state_target {
        Some(state_target) => emit(DiffSide::Revision(&state_target)).await,
        None => {
            with_read_operation(repository.file_system(), async |operation| {
                emit(DiffSide::Working(&operation)).await
            })
            .await
        }
    }
}

/// Emit diffs for non-conflicting changes in diff3 mode.
///
/// `changes` come from a three-way diff whose target revision `state_source` is and whose source
/// `target` reads, and each side is read from the node its change holds, through the operation by
/// its path where `target` is the working tree. A side marked as one in the target revision is
/// read from its node and labelled with `state_source`. A change of the side `target` reads gets the patch from its `from`
/// side, the base or the target revision's node where it stands on one, to its `to` side. A change
/// of the target revision's own, which merging leaves as it is, gets no patch, and nor does a
/// change whose `to` side stands on the target revision's node, but for a move.
#[lore_macro::test_pub]
pub(crate) async fn emit_diff3_changes(
    repository: Arc<RepositoryContext>,
    state_source: &Arc<State>,
    target: DiffSide<'_>,
    state_base: &Arc<State>,
    changes: &[NodeChange],
    paths: &[RelativePath],
    options: DiffOptions,
) -> Result<(), DiffError> {
    for change in changes {
        let from_target = change.flags.contains(change::Flags::FromTarget);
        let to_target = change.flags.contains(change::Flags::ToTarget);
        let from_side = DiffSide::Revision(if from_target {
            state_source
        } else {
            state_base
        });
        let to_side = if to_target {
            DiffSide::Revision(state_source)
        } else {
            target
        };
        if change.action == change::FileAction::Move
            && let Some(from_path) = change.move_source()
        {
            if (to_target && !from_target) || !move_matches_paths(paths, change.path(), from_path) {
                continue;
            }
            match emit_move_diff(
                repository.clone(),
                change,
                from_path,
                from_side,
                to_side,
                options,
            )
            .await
            {
                Err(err) if err.is_file_not_found() => {}
                result => result?,
            }
            continue;
        }

        let is_from_file = change.from.flags.contains(NodeFlags::File);
        let is_to_file = change.to.flags.contains(NodeFlags::File);

        if to_target || (!is_from_file && !is_to_file) {
            continue;
        }

        if !paths.is_empty() && !paths.contains(change.path()) {
            continue;
        }

        let [from_content, to_content] = match read_sides([
            is_from_file.then(|| SideSource::of(&repository, from_side, &change.from)),
            is_to_file.then(|| SideSource::of(&repository, to_side, &change.to)),
        ])
        .await
        {
            Ok(contents) => contents,
            Err(err) if err.is_file_not_found() => continue,
            Err(err) => return Err(err),
        };

        let action = file_action(is_from_file, is_to_file);
        if from_content.is_binary() || to_content.is_binary() {
            emit_binary_diff(change.path(), action);
            continue;
        }

        let label = |is_file: bool, side: DiffSide<'_>| {
            if is_file {
                diff_label(change.path(), side)
            } else {
                "/dev/null".to_string()
            }
        };
        emit_diff_event(
            from_content.text(),
            to_content.text(),
            &label(is_from_file, from_side),
            &label(is_to_file, to_side),
            change.path(),
            action,
            options,
        );
    }

    Ok(())
}

/// Emit the patch of a conflict the branch diff's auto-resolve resolved, `source_change` the
/// change of the side `target` reads and `resolved` the change of the target revision
/// `state_source` it resolves to, as [`emit_diff3_conflicts`] reads the sides of a conflict: the
/// patch from the target revision's content to the clean merge of the two sides, each labelled
/// with the path and the revision it is read from, `state_base` naming the base's.
pub(crate) async fn emit_diff3_resolved(
    repository: Arc<RepositoryContext>,
    state_source: &Arc<State>,
    target: DiffSide<'_>,
    state_base: &Arc<State>,
    source_change: &NodeChange,
    resolved: &NodeChange,
    options: DiffOptions,
) -> Result<(), DiffError> {
    let is_from_file = resolved.from.flags.contains(NodeFlags::File);
    let is_to_file = resolved.to.flags.contains(NodeFlags::File);
    if !is_from_file && !is_to_file {
        return Ok(());
    }
    let path = resolved.path();
    let sides =
        read_conflict_sides(&repository, state_source, target, source_change, resolved).await?;
    let labels = || {
        [
            diff_label(path, DiffSide::Revision(state_base)),
            diff_label(path, DiffSide::Revision(state_source)),
            diff_label(path, target),
        ]
    };
    if let Some(text) = emit_merge_patch(
        path,
        &sides,
        file_action(is_from_file, is_to_file),
        labels,
        options,
    ) {
        lore_warn!(
            "Unexpected merge conflict for auto-resolved file {}: skipping",
            path.as_str()
        );
        lore_debug!("Conflict output: {text}");
    }
    Ok(())
}

/// The contents of the three sides of a conflict between `source_change`, the change of the side
/// `target` reads, and `target_change`, the change of the target revision `state_source`: the
/// base, from the `from` side of `source_change`, or of `target_change` where the former stands
/// on the target revision's node; the target revision's, from the `to` side of `target_change`;
/// and the side `target` reads, from the `to` side of `source_change`, read from the target
/// revision's node where it stands on one. Each side is read from its node, through the operation
/// by its path where `target` is the working tree, and empty where it holds no file.
async fn read_conflict_sides(
    repository: &Arc<RepositoryContext>,
    state_source: &Arc<State>,
    target: DiffSide<'_>,
    source_change: &NodeChange,
    target_change: &NodeChange,
) -> Result<[DiffContent; 3], DiffError> {
    let in_target = DiffSide::Revision(state_source);
    let base = if source_change.flags.contains(change::Flags::FromTarget) {
        &target_change.from
    } else {
        &source_change.from
    };
    let source_side = if source_change.flags.contains(change::Flags::ToTarget) {
        in_target
    } else {
        target
    };
    let read = |reader: DiffSide<'_>, side: &NodeChangeState| {
        side.flags
            .contains(NodeFlags::File)
            .then(|| SideSource::of(repository, reader, side))
    };
    read_sides([
        read(in_target, base),
        read(in_target, &target_change.to),
        read(source_side, &source_change.to),
    ])
    .await
}

/// Emit three-way merge output for conflicting changes in diff3 mode.
///
/// Each pair holds the change of the side `target` reads, then the change of the side
/// `state_source` reads, the target revision of the three-way diff, and each side is read as
/// [`read_conflict_sides`] reads it. The merge takes `state_source`'s content as its first side
/// and `target`'s as its second, and `names` names the two sides in the labels of each conflict's
/// patch.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn emit_diff3_conflicts(
    repository: Arc<RepositoryContext>,
    state_source: &Arc<State>,
    target: DiffSide<'_>,
    state_base: &Arc<State>,
    conflicts: &[(NodeChange, NodeChange)],
    paths: &[RelativePath],
    names: &Diff3SideNames,
    options: DiffOptions,
) -> Result<(), DiffError> {
    for (source_change, target_change) in conflicts {
        let target_is_file = source_change.from.flags.contains(NodeFlags::File)
            || source_change.to.flags.contains(NodeFlags::File);
        let source_is_file = target_change.from.flags.contains(NodeFlags::File)
            || target_change.to.flags.contains(NodeFlags::File);

        if !target_is_file && !source_is_file {
            continue;
        }

        if !paths.is_empty() && !paths.contains(source_change.path()) {
            continue;
        }

        let sides = read_conflict_sides(
            &repository,
            state_source,
            target,
            source_change,
            target_change,
        )
        .await?;
        let labels = || {
            [
                format!("base@{}", state_base.revision_number()),
                format!("{}@{}", names.source, state_source.revision_number()),
                match target.revision() {
                    Some(state_target) => {
                        format!("{}@{}", names.target, state_target.revision_number())
                    }
                    None => names.target.to_string(),
                },
            ]
        };
        if let Some(conflict_text) = emit_merge_patch(
            source_change.path(),
            &sides,
            LoreFileAction::Keep,
            labels,
            options,
        ) {
            event::LoreEvent::FileDiff(LoreFileDiffEventData {
                path: source_change.path().clone().into(),
                patch: conflict_text.into(),
                action: LoreFileAction::Keep,
            })
            .send();
        }
    }

    Ok(())
}

/// Emit, at `path` with `action`, the patch of the merge of `sides`, the contents of a conflict's
/// base, target revision and other side: the `Binary files differ` marker where one of them is
/// binary, and else, where the two sides merge cleanly, the patch from the target revision's
/// content to the merge. `labels` gives the labels of the base, the target revision and the other
/// side, the patch labelling its sides with the latter two and ` (merged)` after the last. Answers
/// the conflict text of a merge that is not clean, its sides marked with `labels`.
fn emit_merge_patch(
    path: &RelativePath,
    sides: &[DiffContent; 3],
    action: LoreFileAction,
    labels: impl FnOnce() -> [String; 3],
    options: DiffOptions,
) -> Option<String> {
    let [base, source, target] = sides;
    if base.is_binary() || source.is_binary() || target.is_binary() {
        emit_binary_diff(path, action);
        return None;
    }
    let [base_label, source_label, target_label] = labels();
    match merge3_text(
        base.text(),
        source.text(),
        target.text(),
        Some(&base_label),
        Some(&source_label),
        Some(&target_label),
    ) {
        Ok(merged) => {
            emit_diff_event(
                source.text(),
                &merged,
                &source_label,
                &format!("{target_label} (merged)"),
                path,
                action,
                options,
            );
            None
        }
        Err(conflict_text) => Some(conflict_text),
    }
}

/// Emit a `FileDiff` event for each file of `changes` that `paths` names, or of every change
/// where `paths` is empty, that has a patch from its content in `state_source` to its content in
/// `target`. Each side is read from the node its change holds, and through the operation by its
/// path where `target` is the working tree.
#[lore_macro::test_pub]
pub(crate) async fn emit_unified_diffs(
    repository: Arc<RepositoryContext>,
    state_source: &Arc<State>,
    target: DiffSide<'_>,
    changes: &[NodeChange],
    paths: &[RelativePath],
    options: DiffOptions,
) -> Result<(), DiffError> {
    let source = DiffSide::Revision(state_source);
    for change in changes {
        if change.action == change::FileAction::Move
            && let Some(from_path) = change.move_source()
        {
            if !move_matches_paths(paths, change.path(), from_path) {
                continue;
            }
            emit_move_diff(
                repository.clone(),
                change,
                from_path,
                source,
                target,
                options,
            )
            .await?;
            continue;
        }

        let is_from_file = change.from.flags.contains(NodeFlags::File);
        let is_to_file = match (target, &change.to.observed) {
            (DiffSide::Revision(_), _) => change.to.flags.contains(NodeFlags::File),
            (DiffSide::Working(_), Some(observed)) => observed.is_file(),
            (DiffSide::Working(operation), None) => operation
                .file_info(change.path())
                .await
                .forward::<DiffError>("Failed to query the working file")?
                .is_file(),
        };

        if !is_from_file && !is_to_file {
            continue;
        }

        if !paths.is_empty() && !paths.contains(change.path()) {
            continue;
        }

        let [source_content, target_content] = read_sides([
            is_from_file.then(|| SideSource::of(&repository, source, &change.from)),
            is_to_file.then(|| SideSource::of(&repository, target, &change.to)),
        ])
        .await?;

        let action = file_action(is_from_file, is_to_file);
        if source_content.is_binary() || target_content.is_binary() {
            emit_binary_diff(change.path(), action);
            continue;
        }
        let either_is_link = change.from.mode & crate::node::NodeFileMode::SYMBOLIC_LINK != 0
            || change.to.mode & crate::node::NodeFileMode::SYMBOLIC_LINK != 0;
        let (from_label, to_label) = match action {
            LoreFileAction::Delete => (
                format!(
                    "{}{}",
                    diff_label(change.path(), source),
                    if either_is_link {
                        diff_kind_suffix(change.from.mode)
                    } else {
                        ""
                    }
                ),
                "/dev/null".to_string(),
            ),
            LoreFileAction::Add => (
                "/dev/null".to_string(),
                format!(
                    "{}{}",
                    change.path().as_str(),
                    if either_is_link {
                        diff_kind_suffix(change.to.mode)
                    } else {
                        ""
                    }
                ),
            ),
            _ => (
                format!(
                    "{}{}",
                    diff_label(change.path(), source),
                    if either_is_link {
                        diff_kind_suffix(change.from.mode)
                    } else {
                        ""
                    }
                ),
                format!(
                    "{}{}",
                    diff_label(change.path(), target),
                    if either_is_link {
                        diff_kind_suffix(change.to.mode)
                    } else {
                        ""
                    }
                ),
            ),
        };
        emit_diff_event(
            source_content.text(),
            target_content.text(),
            &from_label,
            &to_label,
            change.path(),
            action,
            options,
        );
    }

    Ok(())
}

/// The action of a patch from a side holding a file where `from_file` says to a side holding a
/// file where `to_file` says, where one of the two holds one.
fn file_action(from_file: bool, to_file: bool) -> LoreFileAction {
    match (from_file, to_file) {
        (true, true) => LoreFileAction::Keep,
        (true, false) => LoreFileAction::Delete,
        (false, _) => LoreFileAction::Add,
    }
}

fn diff_label(path: &RelativePath, side: DiffSide<'_>) -> String {
    match side.revision() {
        Some(state) => format!("{}@{}", path.as_str(), state.revision_number()),
        None => path.as_str().to_string(),
    }
}

/// The kind a diff header names for a side whose node `mode` is given: `(symbolic link)` for a
/// symbolic link node, `(file)` for a file. Headers carry it where either side is a symbolic
/// link, so a change of type reads as one.
fn diff_kind_suffix(mode: u16) -> &'static str {
    if mode & crate::node::NodeFileMode::SYMBOLIC_LINK != 0 {
        " (symbolic link)"
    } else {
        " (file)"
    }
}

fn move_matches_paths(
    paths: &[RelativePath],
    to_path: &RelativePath,
    from_path: &RelativePath,
) -> bool {
    paths.is_empty()
        || paths
            .iter()
            .any(|p| p.is_empty() || p == to_path || p == from_path)
}

/// Emit a `Binary files differ` marker as a `FileDiff` event, bypassing the
/// text diff/merge pipeline. Used when any participating side of a diff is
/// detected as binary, so raw bytes are never rendered through the lossy text
/// decoder (which would produce U+FFFD replacement characters).
fn emit_binary_diff(path: &RelativePath, action: LoreFileAction) {
    event::LoreEvent::FileDiff(LoreFileDiffEventData {
        path: path.clone().into(),
        patch: "Binary files differ\n".into(),
        action,
    })
    .send();
}

/// Format a unified diff with proper labels and emit as a `FileDiff` event.
/// Returns `true` if a non-empty patch was emitted, `false` if skipped.
///
/// When `ignore_whitespace_eol` or `ignore_whitespace_inline` is set, the diff
/// is computed against a per-line normalised view of the content, but the
/// emitted patch text shows the original (un-normalised) line content. This
/// mirrors git's `--ignore-space-at-eol` / `--ignore-space-change` behaviour.
fn emit_diff_event(
    old: &str,
    new: &str,
    from_label: &str,
    to_label: &str,
    path: &RelativePath,
    action: LoreFileAction,
    options: DiffOptions,
) -> bool {
    let Some(patch) = build_unified_patch(old, new, from_label, to_label, options) else {
        return false;
    };
    event::LoreEvent::FileDiff(LoreFileDiffEventData {
        path: path.clone().into(),
        patch: patch.into(),
        action,
    })
    .send();
    true
}

fn build_unified_patch(
    old: &str,
    new: &str,
    from_label: &str,
    to_label: &str,
    options: DiffOptions,
) -> Option<String> {
    let patch = if options.ignore_whitespace_eol || options.ignore_whitespace_inline {
        format_patch_preserving_originals(
            old,
            new,
            options.context_lines,
            options.ignore_whitespace_eol,
            options.ignore_whitespace_inline,
        )?
    } else {
        // diffy's `Display`/`to_string()` defaults to `suppress_blank_empty: true`,
        // which drops the leading space on blank context lines (bare `\n`). Standard
        // unified-diff parsers require every hunk-body line to start with a sentinel
        // (' ', '+', '-', '\'), so format explicitly with suppression disabled.
        let patch = diffy::DiffOptions::new()
            .set_context_len(options.context_lines as usize)
            .create_patch(old, new);
        let s = diffy::PatchFormatter::new()
            .suppress_blank_empty(false)
            .fmt_patch(&patch)
            .to_string();
        if s.ends_with("+++ modified\n") {
            return None;
        }
        s
    };
    let patch = patch.replace("--- original", &format!("--- {from_label}"));
    let patch = patch.replace("+++ modified", &format!("+++ {to_label}"));
    Some(patch)
}

/// Emit the patch of `change`, a move from `from_path`, its `from` side read and named as `source`
/// says and its `to` side as `target` says. A move of a directory gets none.
async fn emit_move_diff(
    repository: Arc<RepositoryContext>,
    change: &NodeChange,
    from_path: &RelativePath,
    source: DiffSide<'_>,
    target: DiffSide<'_>,
    options: DiffOptions,
) -> Result<(), DiffError> {
    if !change.from.flags.contains(NodeFlags::File) && !change.to.flags.contains(NodeFlags::File) {
        return Ok(());
    }
    let to_path = change.path();
    let [source_content, target_content] = read_sides([
        Some(SideSource::of(&repository, source, &change.from)),
        Some(SideSource::of(&repository, target, &change.to)),
    ])
    .await?;

    let header = format!(
        "move from {}\nmove to {}\n",
        from_path.as_str(),
        to_path.as_str()
    );

    let patch = if source_content.is_binary() || target_content.is_binary() {
        if source_content.text() != target_content.text() {
            format!("{header}Binary files differ\n")
        } else {
            header
        }
    } else {
        let either_is_link = change.from.mode & crate::node::NodeFileMode::SYMBOLIC_LINK != 0
            || change.to.mode & crate::node::NodeFileMode::SYMBOLIC_LINK != 0;
        let from_label = format!(
            "{}{}",
            diff_label(from_path, source),
            if either_is_link {
                diff_kind_suffix(change.from.mode)
            } else {
                ""
            }
        );
        let to_label = format!(
            "{}{}",
            diff_label(to_path, target),
            if either_is_link {
                diff_kind_suffix(change.to.mode)
            } else {
                ""
            }
        );
        match build_unified_patch(
            source_content.text(),
            target_content.text(),
            &from_label,
            &to_label,
            options,
        ) {
            Some(body) => format!("{header}{body}"),
            None => header,
        }
    };

    event::LoreEvent::FileDiff(LoreFileDiffEventData {
        path: to_path.clone().into(),
        patch: patch.into(),
        action: LoreFileAction::Move,
    })
    .send();
    Ok(())
}

/// One entry of a walk over a patch: the start of a hunk, or one line of the
/// hunk in progress numbered on each side it exists on.
#[derive(Clone, Copy)]
pub(crate) enum PatchEntry {
    /// The start of a hunk, carrying the lines it spans on each side.
    HunkStart {
        old_range: diffy::HunkRange,
        new_range: diffy::HunkRange,
    },
    /// A line present unchanged on both sides, 1-based on each.
    Context { old: usize, new: usize },
    /// A line present on the old side alone, 1-based.
    Delete { old: usize },
    /// A line present on the new side alone, 1-based.
    Insert { new: usize },
}

/// Walk each hunk of `patch` in order, reporting its start and then each of its
/// lines.
///
/// diffy reports the kind of every line and the range of every hunk, but no
/// per-line numbers, so the numbering is counted here. Each number is 1-based
/// and indexes the side of the patch it names.
pub(crate) fn walk_patch(patch: &diffy::Patch<'_, str>, mut visit: impl FnMut(PatchEntry)) {
    for hunk in patch.hunks() {
        visit(PatchEntry::HunkStart {
            old_range: hunk.old_range(),
            new_range: hunk.new_range(),
        });

        let mut old = hunk.old_range().start();
        let mut new = hunk.new_range().start();
        for line in hunk.lines() {
            match line {
                diffy::Line::Context(_) => {
                    visit(PatchEntry::Context { old, new });
                    old += 1;
                    new += 1;
                }
                diffy::Line::Delete(_) => {
                    visit(PatchEntry::Delete { old });
                    old += 1;
                }
                diffy::Line::Insert(_) => {
                    visit(PatchEntry::Insert { new });
                    new += 1;
                }
            }
        }
    }
}

/// Normalise `old` and `new` per-line for comparison, run diffy, then re-emit
/// the unified diff with original (un-normalised) line content. Returns
/// `None` when no hunks remain after normalisation (i.e. the files are equal
/// under the selected whitespace rules).
///
/// The line count of each normalised side equals the line count of the
/// original side, so diffy's 1-based hunk line numbers index back into the
/// original line arrays correctly.
#[lore_macro::test_pub]
fn format_patch_preserving_originals(
    old: &str,
    new: &str,
    context_lines: u32,
    ignore_eol: bool,
    ignore_inline: bool,
) -> Option<String> {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();

    let old_norm = normalise_text(old, ignore_eol, ignore_inline);
    let new_norm = normalise_text(new, ignore_eol, ignore_inline);

    let patch = diffy::DiffOptions::new()
        .set_context_len(context_lines as usize)
        .create_patch(&old_norm, &new_norm);

    if patch.hunks().is_empty() {
        return None;
    }

    let mut out = String::new();
    out.push_str("--- original\n");
    out.push_str("+++ modified\n");

    walk_patch(&patch, |entry| match entry {
        PatchEntry::HunkStart {
            old_range,
            new_range,
        } => out.push_str(&format!("@@ -{old_range} +{new_range} @@\n")),
        PatchEntry::Context { old, .. } => {
            write_patch_line(&mut out, ' ', line_at(&old_lines, old));
        }
        PatchEntry::Delete { old } => {
            write_patch_line(&mut out, '-', line_at(&old_lines, old));
        }
        PatchEntry::Insert { new } => {
            write_patch_line(&mut out, '+', line_at(&new_lines, new));
        }
    });

    Some(out)
}

/// The whole of one side, normalised a line at a time under the whitespace
/// rules the caller selected, and `text` itself where no rule is selected.
///
/// The normalised side holds as many lines as the original, so a comparison of
/// two normalised sides reports line numbers that index back into the originals.
#[lore_macro::test_pub]
pub(crate) fn normalise_text(text: &str, ignore_eol: bool, ignore_inline: bool) -> Cow<'_, str> {
    if !ignore_eol && !ignore_inline {
        return Cow::Borrowed(text);
    }

    // Normalising never lengthens a line, so one buffer the size of the input
    // holds the result, and each line is written into it directly.
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        push_normalised_line(&mut out, line, ignore_eol, ignore_inline);
    }
    Cow::Owned(out)
}

/// Appends `line` to `out`, normalised. Keeps the trailing `\n` (if present)
/// so the line count is preserved between original and normalised content.
/// `\r` is treated as whitespace so the EOL/inline rules apply uniformly to LF
/// and CRLF inputs.
///
/// Inline collapsing replaces runs of ASCII space, tab and CR with one space. It
/// does not invent whitespace where there was none, and does not touch the
/// terminator.
fn push_normalised_line(out: &mut String, line: &str, ignore_eol: bool, ignore_inline: bool) {
    let (content, terminator) = match line.strip_suffix('\n') {
        Some(rest) => (rest, "\n"),
        None => (line, ""),
    };

    let start = out.len();
    if ignore_inline {
        let mut in_whitespace = false;
        for c in content.chars() {
            if c == ' ' || c == '\t' || c == '\r' {
                if !in_whitespace {
                    out.push(' ');
                    in_whitespace = true;
                }
            } else {
                out.push(c);
                in_whitespace = false;
            }
        }
    } else {
        out.push_str(content);
    }

    if ignore_eol {
        let trimmed_len = out[start..].trim_end_matches([' ', '\t', '\r']).len();
        out.truncate(start + trimmed_len);
    }

    out.push_str(terminator);
}

/// One 1-based line of a side of a diff, and `""` past its end.
fn line_at<'a>(lines: &[&'a str], number: usize) -> &'a str {
    lines.get(number.saturating_sub(1)).copied().unwrap_or("")
}

/// Writes one unified-diff line. Every hunk-body line begins with its sentinel
/// (' ', '+', '-') — including blank context lines, which are emitted as `" \n"`
/// so standard unified-diff parsers count them as rows. Lines without a trailing
/// `\n` get a `\ No newline at end of file` marker.
fn write_patch_line(out: &mut String, sign: char, line: &str) {
    out.push(sign);
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push('\n');
        out.push_str("\\ No newline at end of file\n");
    }
}

/// One side of a diff: either decoded display text, or a marker that the raw
/// bytes were detected as binary (non-text) content. Binary content carries no
/// text — it is never rendered through the diff/merge pipeline.
#[lore_macro::test_pub]
pub(crate) enum DiffContent {
    Text(String),
    Binary,
}

impl DiffContent {
    /// An absent side (file missing on this revision / `/dev/null`). Treated as
    /// empty text, never binary.
    #[lore_macro::test_pub]
    fn empty() -> Self {
        DiffContent::Text(String::new())
    }

    #[lore_macro::test_pub]
    pub(crate) fn is_binary(&self) -> bool {
        matches!(self, DiffContent::Binary)
    }

    /// The decoded text for a text side; `""` for binary. Callers short-circuit
    /// on `is_binary()` before reaching this, so the binary case is never read
    /// in practice.
    #[lore_macro::test_pub]
    pub(crate) fn text(&self) -> &str {
        match self {
            DiffContent::Text(s) => s,
            DiffContent::Binary => "",
        }
    }

    /// The decoded text for a text side, taken out of the content; empty for
    /// binary.
    #[lore_macro::test_pub]
    pub(crate) fn into_text(self) -> String {
        match self {
            DiffContent::Text(s) => s,
            DiffContent::Binary => String::new(),
        }
    }
}

/// Whether `bytes`, a file's content or its first [`DIFFABLE_HEAD`] bytes, show as text in a diff.
///
/// An empty buffer (an absent side) is text, and so is UTF-16 with a byte order mark, which
/// `decode_text_for_display` renders as text. Everything else `infer_is_diffable_by_slice` rejects
/// (non-text MIME, Unreal packages, invalid UTF-8) is binary.
fn shows_as_text(bytes: &[u8]) -> bool {
    bytes.is_empty() || is_utf16_bom(bytes) || infer_is_diffable_by_slice(bytes)
}

/// Build display content from raw bytes, binary where they don't show as text, whose bytes are
/// never decoded.
#[lore_macro::test_pub]
fn make_diff_content(bytes: &[u8]) -> DiffContent {
    if shows_as_text(bytes) {
        DiffContent::Text(decode_text_for_display(bytes).into_owned())
    } else {
        DiffContent::Binary
    }
}

/// Where one side of a patch is read from.
enum SideSource {
    /// The node a side of a change holds, in the repository and the revision its mapping names.
    Node(NodeMapping),
    /// The file at a path of the working tree, through the operation, with the repository that
    /// reads its content.
    Working(
        Arc<RepositoryContext>,
        Arc<InstanceReadOperationImpl>,
        RelativePath,
    ),
}

impl SideSource {
    /// Where `reader` reads `side` from: the node it holds for a revision, and the file at its
    /// path for the working tree, whose content `repository` reads.
    fn of(
        repository: &Arc<RepositoryContext>,
        reader: DiffSide<'_>,
        side: &NodeChangeState,
    ) -> Self {
        match reader {
            DiffSide::Revision(_) => SideSource::Node(side.mapping.clone()),
            DiffSide::Working(operation) => SideSource::Working(
                repository.clone(),
                operation.clone(),
                side.mapping.path.clone(),
            ),
        }
    }

    /// Reads and classifies the content of the side in a task of its own, as large as the read
    /// of its kind of side.
    fn spawn(self) -> AbortOnDropHandle<Result<DiffContent, DiffError>> {
        AbortOnDropHandle::new(match self {
            SideSource::Node(mapping) => lore_spawn!(async move {
                #[cfg(feature = "test-util")]
                patch_side_step(mapping.repository.id, &mapping.path).await;
                read_node_content(
                    mapping.repository,
                    &mapping.state,
                    mapping.node,
                    &mapping.path,
                )
                .await
            }),
            SideSource::Working(repository, operation, path) => lore_spawn!(async move {
                #[cfg(feature = "test-util")]
                patch_side_step(repository.id, &path).await;
                read_working_file(&repository, &operation, &path).await
            }),
        })
    }
}

/// Stops the read of the side of a patch at `path` where a test holds the reads of `repository`.
#[cfg(feature = "test-util")]
async fn patch_side_step(repository: crate::lore::RepositoryId, path: &RelativePath) {
    crate::test_util::read_step(repository, || {
        crate::test_util::ReadStep::PatchSide(path.clone())
    })
    .await;
}

/// The content of each of `sides`, empty text for each `None`, each read in a task of its own.
/// Answers once every read has ended, with the error of the first side in order whose read
/// failed.
///
/// Not an `async fn`, which would hold the sides beside the tasks reading them.
#[allow(clippy::manual_async_fn)]
fn read_sides<const N: usize>(
    sides: [Option<SideSource>; N],
) -> impl Future<Output = Result<[DiffContent; N], DiffError>> {
    let mut tasks = sides.map(|side| side.map(SideSource::spawn));
    async move {
        let mut contents: [DiffContent; N] = std::array::from_fn(|_| DiffContent::empty());
        let mut failed = None;
        for (index, task) in tasks.iter_mut().enumerate() {
            let Some(task) = task else {
                continue;
            };
            let read = match task.await.internal("reading a side of a patch") {
                Ok(read) => read,
                Err(err) => Err(err.into()),
            };
            match read {
                Ok(content) => contents[index] = content,
                Err(err) => failed = failed.or(Some(err)),
            }
        }
        match failed {
            Some(err) => Err(err),
            None => Ok(contents),
        }
    }
}

/// Read and classify the content of the file at `relative_path` in the working tree, through
/// `operation`. [`read_working_content`] reads the file in place rather than through this, which
/// would make its future larger.
async fn read_working_file(
    repository: &Arc<RepositoryContext>,
    operation: &Arc<InstanceReadOperationImpl>,
    relative_path: &RelativePath,
) -> Result<DiffContent, DiffError> {
    let source = operation
        .content_source(relative_path)
        .await
        .forward::<DiffError>("naming the content of the working tree file")?;
    let content = immutable::read_source(repository, &source)
        .await
        .forward_any::<DiffError>("Failed reading file from the working tree")?;
    Ok(make_diff_content(&content))
}

/// Read and classify the content of one file node in a revision.
///
/// The read falls through to the remote, so a sparse instance holding no local payload still
/// answers. A file larger than [`FRAGMENT_SIZE_THRESHOLD`], which the store holds as several
/// fragments, has its first [`DIFFABLE_HEAD`] bytes read first, and one they show as binary is
/// read no further. A smaller file is read whole once: the store may hold it as one fragment,
/// which a read of part of it decodes whole. `relative_path` names the file in the errors alone.
#[lore_macro::test_pub]
pub(crate) async fn read_node_content(
    repository: Arc<RepositoryContext>,
    state: &Arc<State>,
    node_id: NodeID,
    relative_path: &RelativePath,
) -> Result<DiffContent, DiffError> {
    let node = state
        .node(repository.clone(), node_id)
        .await
        .forward::<DiffError>("reading the file's node")?;

    if !node.is_file() {
        return Err(DiffError::internal(format!(
            "The given path is not a file: {relative_path}"
        )));
    }

    if node.size > FRAGMENT_SIZE_THRESHOLD as u64
        && !shows_as_text(
            &immutable::read(
                repository.clone(),
                node.address,
                Some(0..DIFFABLE_HEAD),
                read_options_from_repository(&repository).with_decompress(),
            )
            .await
            .forward::<DiffError>("Failed reading data for diff")?,
        )
    {
        return Ok(DiffContent::Binary);
    }

    let content = immutable::read(
        repository.clone(),
        node.address,
        None,
        read_options_from_repository(&repository).with_decompress(),
    )
    .await
    .forward::<DiffError>("Failed reading data for diff")?;

    Ok(make_diff_content(&content))
}

/// Read and classify the content of one file as the working tree holds it, and
/// `None` where the working tree holds no file at that path.
///
/// A path the instance never materialized, one a view filter leaves out and one
/// removed on disk are all no file, and so is a directory.
pub(crate) async fn read_working_content(
    repository: Arc<RepositoryContext>,
    relative_path: &RelativePath,
) -> Result<Option<DiffContent>, DiffError> {
    with_read_operation(repository.file_system(), async |operation| {
        let info = operation
            .file_info(relative_path)
            .await
            .forward_any::<DiffError>("Failed reading working tree file information")?;

        if !info.is_file() {
            return Ok(None);
        }

        let source = operation
            .content_source(relative_path)
            .await
            .forward::<DiffError>("naming the content of the working tree file")?;
        let content = immutable::read_source(&repository, &source)
            .await
            .forward_any::<DiffError>("Failed reading file from the working tree")?;

        Ok(Some(make_diff_content(&content)))
    })
    .await
}
