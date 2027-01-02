// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod amend;
pub mod bisect;
pub mod caught_up;
pub mod cherry_pick;
// Public to the tests alone, as `lore_macro::test_pub` makes an item.
#[cfg(feature = "test-util")]
pub mod deletions;
#[cfg(not(feature = "test-util"))]
mod deletions;
pub mod diff;
pub mod history;
pub mod info;
pub mod last_modified;
pub mod restore;
pub mod revert;
pub mod sync;

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use lore_base::error::Cancelled;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use lore_storage::options::ReadOptions;
use serde::Serialize;
use smallvec::SmallVec;
use tokio::join;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::branch;
use crate::change;
use crate::change::FileAction;
use crate::change::NodeChange;
use crate::change::is_conflict;
use crate::errors::NotSupported;
use crate::errors::Oversized;
use crate::errors::RevisionNotFound;
use crate::errors::absent_unless;
use crate::errors::absent_unless_refused;
use crate::errors::slowed_or_cancelled;
use crate::event;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::find;
use crate::history::find_branch_point;
use crate::lore::*;
use crate::lore_debug;
use crate::lore_warn;
use crate::metadata;
use crate::metadata::Metadata;
use crate::metadata::MetadataError;
use crate::node::INVALID_NODE;
use crate::node::Node;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::repository;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::runtime::check_cancelled;
use crate::state;
use crate::state::State;
use crate::state::StateData;
use crate::state::StateError;
use crate::state::TreeWalk;
use crate::state::gather_tree_paths;
use crate::util::path::RelativePath;
use crate::util::path::covered_by_any;
use crate::util::path::covers_any;
use crate::util::path::overlaps_any;
use crate::util::path::sorted_paths;

/// Base metadata for revision
#[derive(Default)]
pub struct RevisionMetadata {
    /// Commit message
    pub message: String,
    /// Timestamp, number of milliseconds since Unix epoch in UTC
    pub timestamp: u64,
    /// Branch where revision was committed
    pub branch: BranchId,
    /// Created by user names or identifiers (original authors of the revision)
    pub created_by: Option<String>,
    /// Committed by user name or identifier (user committing the revision to the branch)
    pub committed_by: Option<String>,
    /// Reviewed by user names or identifiers (user performing change review and approving revision)
    pub reviewed_by: Option<String>,
    /// Merged by user name or identifier (user performing the merge)
    pub merged_by: Option<String>,
    /// Perforce changelist association
    pub p4_changelist: Option<String>,
    /// Revision this was cherry-picked from, `None` when the key is absent or is not a hash
    pub cherry_picked_from: Option<Hash>,
    /// Revision this was reverted from, `None` when the key is absent or is not a hash
    pub reverted_from: Option<Hash>,
    /// Change Request ID
    pub change_request: Option<String>,
}

impl RevisionMetadata {
    /// Read the reserved keys a revision's metadata holds.
    ///
    /// Each key is read for the type its writer stored it under, taken from the
    /// entry's own tag. Picking a field by the width of the value instead would
    /// make two keys of one width indistinguishable, so eight bytes of text
    /// would report as a timestamp and thirty-two as an origin revision. A key
    /// carrying another type is left at its default, the same as one the
    /// revision does not hold: the value is not the thing the field names.
    pub fn from_metadata(metadata: Metadata) -> Self {
        let mut revision_metadata = RevisionMetadata::default();
        metadata.walk(|key, value, value_type| {
            let Ok(key) = std::str::from_utf8(key) else {
                return;
            };
            let text = || match value_type {
                metadata::MetadataType::String => Metadata::to_string(value).ok(),
                _ => None,
            };
            // The zero hash names no revision, so an origin holding it is absent.
            let hash = || match value_type {
                metadata::MetadataType::Hash => {
                    Metadata::to_hash(value).ok().filter(|hash| !hash.is_zero())
                }
                _ => None,
            };
            let number = || match value_type {
                metadata::MetadataType::Numeric => Metadata::to_u64(value).ok(),
                _ => None,
            };

            match key {
                metadata::MESSAGE => {
                    // A message is text by contract, so one whose bytes are not
                    // valid UTF-8 is reported as unreadable rather than dropped:
                    // a revision with no message and one whose message cannot be
                    // decoded are different things.
                    if value_type == metadata::MetadataType::String {
                        revision_metadata.message =
                            std::str::from_utf8(value).unwrap_or("<binary>").to_string();
                    }
                }
                metadata::TIMESTAMP => {
                    if let Some(value) = number() {
                        revision_metadata.timestamp = value;
                    }
                }
                metadata::BRANCH => {
                    if value_type == metadata::MetadataType::Context
                        && let Ok(value) = Metadata::to_context(value)
                    {
                        revision_metadata.branch = value;
                    }
                }
                metadata::CREATED_BY => {
                    revision_metadata.created_by = text().map(str::to_string);
                }
                metadata::COMMITTED_BY => {
                    revision_metadata.committed_by = text().map(str::to_string);
                }
                metadata::REVIEWED_BY => {
                    revision_metadata.reviewed_by = text().map(str::to_string);
                }
                metadata::MERGED_BY => {
                    revision_metadata.merged_by = text().map(str::to_string);
                }
                metadata::P4_CHANGELIST => {
                    revision_metadata.p4_changelist = text().map(str::to_string);
                }
                metadata::CHERRY_PICKED_FROM => {
                    revision_metadata.cherry_picked_from = hash();
                }
                metadata::REVERTED_FROM => {
                    revision_metadata.reverted_from = hash();
                }
                metadata::CHANGE_REQUEST => {
                    revision_metadata.change_request = text().map(str::to_string);
                }
                _ => {}
            }
        });
        revision_metadata
    }
}

#[derive(Debug, Default)]
pub struct DiffResult {
    /// Base revision
    pub base: Hash,
    /// Source revision
    pub source: Hash,
    /// Target revision
    pub target: Hash,
    /// Set of changes
    pub changes: Vec<NodeChange>,
    /// Set of conflicts, first element is source change, second element is target change
    pub conflicts: Vec<(NodeChange, NodeChange)>,
    /// The folders whose changes a merge carries into the link that replaced them.
    pub carried_folders: Vec<CarriedFolder>,
}

/// A folder one side of a 3-way diff replaced with a link and the other changed only files below,
/// which [`LinkSettlement::CarryingFolders`] leaves to the merge to carry into the linked
/// repository, in place of a conflict at the mount. The diff holds no change at or below the
/// mount.
#[derive(Debug, Clone)]
pub struct CarriedFolder {
    pub mount: RelativePath,
    /// Whether the source holds the link and the target the folder, rather than the other way.
    pub link_on_source: bool,
    /// The folder side's changes below the mount, each from the base.
    pub changes: Vec<NodeChange>,
    /// The conflict at the mount, which stands where the merge cannot carry the changes.
    pub conflict: (NodeChange, NodeChange),
}

/// One item emitted on the sender by a streaming 3-way diff: a single per-path
/// `Change`, a `Conflict` pair (source-side change, target-side change), or
/// `Resolved`: a conflict the branch diff's auto-resolve resolved, as the
/// source-side change and the change it resolves to, in the conflict's box.
/// `Change` and `Conflict` mirror the `oneof payload` shape of
/// `lore.thin_client.v1.RevisionDiffResponse`, which sends `Resolved` as the
/// `change` it resolves to.
///
/// `Conflict` boxes its pair so that `Change` (the hot path) does not pay
/// the inline-pair padding cost on every send. `Change` itself stays
/// unboxed because it is the common case and unboxed flow is cheaper than
/// the heap allocation a `Box<NodeChange>` would add per item.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum DiffItem {
    Change(NodeChange),
    Conflict(Box<(NodeChange, NodeChange)>),
    CarriedFolder(Box<CarriedFolder>),
    Resolved(Box<(NodeChange, NodeChange)>),
}

/// Per-conflict history-walk result, returned by tasks spawned in the
/// parallel history-walk pass. `index` is the conflict's position in
/// `joined_conflicts`, used to re-order outcomes deterministically
/// after the `JoinSet` drains in completion order.
#[derive(Debug, Clone, Copy)]
struct HistoryWalkOutcome {
    index: usize,
    is_merged_from_source: bool,
    is_merged_from_target: bool,
}

/// The small fixed-size facts a streaming 3-way diff reports after the stream
/// completes. Replaces the non-streaming fields of `DiffResult` (everything
/// except the `changes` / `conflicts` vectors, which are streamed instead).
#[derive(Debug, Default, Clone, Copy)]
pub struct Diff3Summary {
    /// Resolved common-ancestor base revision.
    pub base: Hash,
    /// Source revision (from-side).
    pub source: Hash,
    /// Target revision (to-side).
    pub target: Hash,
}

/// The metadata `metadata_hash` names, or `None` where there is none to read.
///
/// That blob carries the branch, date and message of the revision naming it, so a report
/// without it is a report without those, and the warning is what says so. A zero hash names
/// none, and a blob that cannot be read is warned about rather than failing the caller: a
/// revision list leaves the states of a segment in the local store without the metadata they
/// name, so a revision read out of that cache offline has nothing to take those fields from,
/// which is ordinary rather than damage.
///
/// `read` reads the blob, and is not polled for a zero hash. Not an `async fn`, which would hold
/// `read` twice: the answer is `read` with its output mapped.
pub(crate) fn reported_metadata(
    metadata_hash: Hash,
    read: impl Future<Output = Result<Metadata, MetadataError>>,
) -> impl Future<Output = Option<Metadata>> {
    futures::FutureExt::map(
        futures::future::OptionFuture::from((!metadata_hash.is_zero()).then_some(read)),
        move |read| match read? {
            Ok(metadata) => Some(metadata),
            Err(err) => {
                lore_warn!(
                    "Reporting revision without branch, date and message, metadata {metadata_hash} could not be read: {err}"
                );
                None
            }
        },
    )
}

/// A filter whose view scopes target's walk to what `source_changes` touch:
/// every path excluded, then each path of [`source_scope`] re-included with
/// everything below it, through
/// [`FilterInstance::add_path_inclusion`](crate::filter::FilterInstance::add_path_inclusion).
/// Were the blanket exclusion refused, the filter would be empty, and target's
/// walk would run unscoped and without the repository's view and ignore rules.
#[lore_macro::test_pub]
fn filter_from_source_changes(source_changes: &[NodeChange], repository: RepositoryId) -> Filter {
    let mut filter = match Filter::excluding_all_from_view() {
        Ok(filter) => filter,
        Err(err) => {
            lore_warn!("Failed to add target filter global exclusion: {err}");
            return Filter::default();
        }
    };
    for path in source_scope(source_changes, repository) {
        filter.view.add_path_inclusion(path);
    }
    filter
}

/// The paths a 3-way diff scopes target's walk to: the path of each of `source_changes` in
/// `repository`, and its move source. A change below a link is left out: the linked repository
/// merges on its own, and the conflicts of this diff can only spell nodes of `repository`.
fn source_scope(
    source_changes: &[NodeChange],
    repository: RepositoryId,
) -> impl Iterator<Item = &RelativePath> {
    source_changes
        .iter()
        .filter(move |change| change.resolved_side().mapping.repository.id == repository)
        .flat_map(|change| std::iter::once(change.path()).chain(change.move_source()))
}

/// Which of the target's changes a walk scoped to [`source_scope`] reports, for a target walk that
/// runs unscoped: a change at or below a path of the scope, and a directory or a link above one,
/// compared in lowercase as the scope's filter compares them ([`filter_from_source_changes`]). The
/// two walks report the same changes in a context with no view or ignore rules, since the scope's
/// filter holds none. The scope's paths are collected and sorted on the first change that stands at
/// no path a source change of the repository stands at, so a diff whose target changed nothing else
/// sorts none.
#[lore_macro::test_pub]
struct SourceScope<'a> {
    source_changes: &'a [NodeChange],
    repository: RepositoryId,
    sorted: Option<Vec<&'a str>>,
}

impl<'a> SourceScope<'a> {
    /// The scope of `source_changes`, which are in the order of their paths, in `repository`. Sorts
    /// nothing yet.
    #[lore_macro::test_pub]
    fn new(source_changes: &'a [NodeChange], repository: RepositoryId) -> Self {
        Self {
            source_changes,
            repository,
            sorted: None,
        }
    }

    /// Whether the scoped walk reports `change`, which stands at `at` among the source changes
    /// ([`index_at`]). The scope's filter takes a path above a scope path only to walk below it, so
    /// it reports a directory or a link there and leaves a file out.
    #[lore_macro::test_pub]
    fn reports(&mut self, change: &NodeChange, at: Result<usize, usize>) -> bool {
        let (source_changes, repository) = (self.source_changes, self.repository);
        if at.is_ok_and(|index| {
            source_changes[index].resolved_side().mapping.repository.id == repository
        }) {
            return true;
        }
        let sorted = self.sorted.get_or_insert_with(|| {
            let mut sorted = Vec::with_capacity(source_changes.len());
            sorted.extend(
                source_scope(source_changes, repository).map(RelativePath::as_lowercase_str),
            );
            sorted.sort_unstable();
            sorted
        });
        let path = change.path().as_lowercase_str();
        if change.resolved_side().flags.is_directory_or_link() {
            overlaps_any(sorted, path)
        } else {
            covered_by_any(sorted, path)
        }
    }
}

/// Number of source changes from which `diff3_with_source_cap` skips building a source-derived
/// path filter for target's walk. Tuned to bound filter-construction cost; from this count on, the
/// unfiltered walk is cheaper, and the join drops the target's changes the filter would have left
/// out ([`SourceScope`]).
#[lore_macro::test_pub]
const SOURCE_FILTER_THRESHOLD: usize = 10_000;

/// The number of source changes from which the 3-way diffs of `repository` walk the target
/// unscoped: [`SOURCE_FILTER_THRESHOLD`], or the threshold a test set for the repository.
fn source_filter_threshold(repository: RepositoryId) -> usize {
    #[cfg(feature = "test-util")]
    if let Some(threshold) = test_util::source_filter_threshold(repository) {
        return threshold;
    }
    let _ = repository;
    SOURCE_FILTER_THRESHOLD
}

#[allow(clippy::doc_overindented_list_items)]
/// Streaming 3-way diff. Drains source's `state::diff` into a sorted
/// `Vec`, then walks target streaming, joining each target change
/// against source via binary search and resolving conflicts /
/// post-merge fixups as items flow through. Memory bound is O(source
/// diff size); target streams without materialising.
///
/// Algorithm:
/// 1. Walk base→source via `state::diff_collect`, retain non-trivial
///    changes, sort by path (matches today's `diff3_collect` head).
/// 2. When source has fewer than `SOURCE_FILTER_THRESHOLD` changes,
///    derive a path-include filter and scope target's walk to
///    source-touched paths. With that many or more, walk target unscoped
///    and drop each target change the filter would have left out
///    ([`SourceScope`]), so the output is the same either way in a
///    context with no view or ignore rules.
/// 3. Stream target via `state::diff` into a bounded channel. For each
///    target change, binary-search source by path. Equal-path pairs
///    resolve via `is_conflict`; target-only changes at or below a
///    source-touched path emit, and directories and links above one. A
///    target delete of a file the source changed, and a target add at a
///    path the source changed, are halves of the target's move of the
///    file where the other tree holds the node with its ID, a file of the
///    same identity, or a file of its file ID that the target's walk or
///    one more finds ([`join_set_aside`]); the move pairs once, and where
///    the source changed both ends, the delete joins where the file
///    stood. The same move on both sides conflicts only where both edit
///    the file.
/// 4. Buffer joined output internally to fold three post-merge passes
///    (moved nodes, directory-delete overlap, history-walk resolution)
///    before emitting. History-walk runs in parallel via
///    a semaphore-bounded `JoinSet` (see the
///    `history_walk_concurrency` parameter of
///    `diff3_with_source_cap`, defaulting to
///    `DEFAULT_HISTORY_WALK_CONCURRENCY`).
///
/// Returns a `Diff3Summary` carrying the base / source / target
/// revisions. Items emit on `tx` as `DiffItem::Change` or
/// `DiffItem::Conflict`.
pub async fn diff3(
    repository: Arc<RepositoryContext>,
    base: Hash,
    source: Hash,
    target: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    tx: mpsc::Sender<Result<DiffItem, StateError>>,
) -> Result<Diff3Summary, StateError> {
    diff3_with_source_cap(
        repository,
        base,
        source,
        target,
        path,
        include_same,
        None,
        None,
        None,
        MergesAcross::Unknown,
        LinkSettlement::Tree,
        tx,
    )
    .await
}

/// What the search for the base of a 3-way diff proved about merges between its two sides, for
/// the pass that asks whether a conflicting change was already merged across.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergesAcross {
    /// Nothing proven: a change of either side may have been merged into the other.
    Unknown,
    /// No merge in the diff's repository joins the two sides above the base, so no change either
    /// made there since the base was merged into the other, and every conflict in it stands. A
    /// conflict below a link has the linked repository's history, which this proves nothing of.
    NoneAboveBase,
}

/// What settles two links a 3-way diff finds both sides put at one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkSettlement {
    /// The tree: nothing settles the links' rows, so two links that differ conflict in the tree.
    Tree,
    /// The links' rows, which the caller settles, as a branch merge does. Two links to one
    /// repository put where no link stood give way to the target's in the tree, which leaves a
    /// difference in pin, branch or flags to the row, and a mount both sides replaced so conflicts
    /// only where a conflict stands at or below it.
    Rows,
    /// [`Self::Rows`], and a folder one side replaced with a link, below which the other side
    /// only changed files, is a [`CarriedFolder`] rather than a conflict at the mount, as a branch
    /// merge of the repository the working tree holds carries such changes into the link.
    CarryingFolders,
    /// [`Self::Tree`], for a diff that is shown rather than applied: every link whose node either
    /// side changes is reported at its mount, whether or not the walk descends into it, and two
    /// sides that each remount a link to another node of one pin conflict, where [`Self::Tree`]
    /// leaves them to the link merge.
    Display,
}

impl LinkSettlement {
    fn settles_rows(self) -> bool {
        matches!(self, Self::Rows | Self::CarryingFolders)
    }

    fn walk_flags(self) -> state::DiffFlags {
        if self == Self::Display {
            state::DiffFlags::NotesLinkNodes
        } else {
            state::DiffFlags::empty()
        }
    }
}

/// Default in-flight count for the history-walk parallel pass when
/// the caller does not supply an explicit value. Set empirically via
/// `~/perf/perfkit` on a 100k 3-way fixture: wall-clock improvement
/// from parallelism plateaus around 24, while peak RSS climbs with
/// each additional in-flight walk (each pins an `Arc<State>` for a
/// deserialised revision blob).
pub const DEFAULT_HISTORY_WALK_CONCURRENCY: usize = 24;

/// `diff3` with optional tunables.
///
/// * `source_cap` — fail with `StateError::Oversized`, naming the cap, once the
///   source walk has produced more than `n` changes. Counted as they arrive
///   rather than once the walk is done, so a diff that will be rejected is not
///   walked to the end. Bounds peak memory for callers that need a ceiling, and
///   is what they map to `Status::resource_exhausted` through `is_oversized()`
///   rather than by matching the message. Library callers (filesystem diff,
///   merge, capi, CLI) pass `None` via `diff3` to stay unbounded.
/// * `history_walk_concurrency` — permit count for the semaphore
///   gating parallel `is_last_change_merged` history walks, and for the
///   revision comparisons the walks of the history lines for deleted paths
///   keep in flight between them, each with up to 64 path lookups in
///   flight. Passing `None` falls back to
///   `DEFAULT_HISTORY_WALK_CONCURRENCY`.
/// * `merges` — what the search for `base` proved about merges between
///   the sides. With [`MergesAcross::NoneAboveBase`] a conflict in
///   `repository` stands without a history walk.
/// * `link_settlement` — what settles two links both sides put at one path,
///   as [`LinkSettlement`] describes.
#[allow(clippy::too_many_arguments)]
pub async fn diff3_with_source_cap(
    repository: Arc<RepositoryContext>,
    base: Hash,
    source: Hash,
    target: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    source_cap: Option<usize>,
    history_walk_concurrency: Option<usize>,
    // Decides which subtrees the view excludes and may be adopted whole.
    // `None` disables adoption.
    graft_view: Option<Arc<crate::filter::Filter>>,
    merges: MergesAcross,
    link_settlement: LinkSettlement,
    tx: mpsc::Sender<Result<DiffItem, StateError>>,
) -> Result<Diff3Summary, StateError> {
    let (state_base, state_source, state_target) = join!(
        State::deserialize(repository.clone(), base),
        State::deserialize(repository.clone(), source),
        State::deserialize(repository.clone(), target)
    );
    let (state_base, state_source, state_target) = (state_base?, state_source?, state_target?);

    let source_branch = state_source
        .revision_metadata(repository.clone())
        .await?
        .branch;
    let target_branch = state_target
        .revision_metadata(repository.clone())
        .await?
        .branch;

    lore_debug!(
        "Calculating 3-way diff between\n  base {} -> {}\n  source {} -> {}\n  target {} -> {}",
        state_base.revision_number(),
        state_base.revision(),
        state_source.revision_number(),
        state_source.revision(),
        state_target.revision_number(),
        state_target.revision()
    );

    lore_debug!("Diff source branch revisions (streaming)");
    let source_walker_repo = repository.clone();
    let source_walker_state_base = state_base.clone();
    let source_walker_state_source = state_source.clone();
    let source_walker_path = path.clone();
    // Give the source walk the target tree, so it can adopt whole subtrees
    // the target never touched instead of descending.
    let source_walker_graft = graft_view.map(|view| {
        Arc::new(state::GraftOracle::new(
            repository.clone(),
            state_target.clone(),
            view,
        ))
    });
    let mut source_walk = state::ChangeStream::spawn(async move |changes| {
        state::diff_flagged(
            source_walker_repo.clone(),
            source_walker_state_base,
            source_walker_repo,
            source_walker_state_source,
            source_walker_path,
            source_walker_graft,
            link_settlement.walk_flags(),
            &changes,
            FilterMode::View,
        )
        .await
    });

    let mut source_changes: Vec<NodeChange> = Vec::new();
    let mut oversized = false;
    while let Some(change) = source_walk.next().await {
        source_changes.push(change);
        if let Some(cap) = source_cap
            && source_changes.len() > cap
        {
            oversized = true;
            break;
        }
    }
    if oversized {
        source_walk.abandon().await;
        return Err(StateError::from(Oversized {
            context: format!(
                "source-side diff change count exceeds configured limit of {}",
                source_cap.unwrap_or(0)
            ),
        }));
    }
    source_walk.finish().await?;
    drop_kept_file_ids(&mut source_changes).await?;
    state::detect_and_coalesce_moves(&mut source_changes);

    lore_debug!("Sorting {} source changes", source_changes.len());
    change::sort_by_path(&mut source_changes);

    // The subtree moves between repositories along with a mount either side replaced, so a change
    // the other side made below one cannot be applied on its own.
    let source_mounts = replaced_mount_paths(&source_changes);
    let source_replacements = file_directory_replacements(&source_changes);
    let mut target_mounts: Vec<RelativePath> = Vec::new();
    let mut conflicting_mounts: Vec<RelativePath> = Vec::new();

    let scoped = source_changes.len() < source_filter_threshold(repository.id);
    let target_filter = if scoped {
        Arc::new(filter_from_source_changes(&source_changes, repository.id))
    } else {
        repository.filter.clone()
    };
    let target_repository = Arc::new(repository.to_filter_context(target_filter));

    // The walks check as they go, but the source walk may have finished before the call was
    // cancelled.
    check_cancelled()?;

    lore_debug!("Diff target branch revisions (streaming)");
    let walker_repo = target_repository.clone();
    let walker_state_base = state_base.clone();
    let walker_path = path.clone();
    let walker_state_target = state_target.clone();
    let target_walk = state::ChangeStream::spawn(async move |changes| {
        state::diff_flagged(
            walker_repo.clone(),
            walker_state_base,
            walker_repo,
            walker_state_target,
            walker_path,
            // Adoption is a source-side decision.
            None,
            link_settlement.walk_flags(),
            &changes,
            FilterMode::View,
        )
        .await
    });

    // The parts of the join end with this block, so the awaits after it hold none of them.
    let (mut joined_changes, joined_conflicts, below_source_mounts) = {
        let Joined {
            changes: mut joined_changes,
            conflicts: mut joined_conflicts,
            mut target_changes,
            target_moves,
            renamed_alike,
            target_replacements,
            mut relinked_alike,
            source_consumed,
            churn_met: _,
            link_settlement: _,
            below_source_mounts,
            set_aside: _,
        } = {
            let mut scope = (!scoped).then(|| SourceScope::new(&source_changes, repository.id));
            Box::pin(join_target_walk(
                target_walk,
                &source_changes,
                scope.as_mut(),
                &source_mounts,
                &mut target_mounts,
                &mut conflicting_mounts,
                (&state_base, &state_target),
                (&repository, path.as_ref()),
                include_same,
                link_settlement,
            ))
            .await?
        };
        for (idx, consumed) in source_consumed.iter().enumerate() {
            if !*consumed {
                joined_changes.push(source_changes[idx].clone());
            }
        }

        let won_mounts = won_mounts(&target_mounts, &source_changes, &mut conflicting_mounts);
        if !won_mounts.is_empty() {
            joined_changes.retain(|change| !is_below_any(&won_mounts, change.path()));
            target_changes
                .retain(|change| !won_mounts.iter().any(|mount| mount.covers(change.path())));
        }
        drop(won_mounts);

        pair_moved_nodes(
            &mut joined_changes,
            &mut target_changes,
            target_moves,
            renamed_alike,
            &mut joined_conflicts,
            (&repository, &state_target),
            include_same,
            link_settlement,
        )
        .await?;
        let target_replacements = sorted_replacements(target_replacements);
        for path in conflicting_replacements(
            [
                (&source_replacements, &target_replacements, &target_changes),
                (&target_replacements, &source_replacements, &joined_changes),
            ],
            &joined_conflicts,
        ) {
            push_unique_path(&mut conflicting_mounts, &path);
        }
        joined_changes.append(&mut target_changes);
        // Both sides move the subtree into one repository, so only a conflict at or below the
        // mount, or taking its node from there, stands against it, and the links' rows settle the
        // mount.
        if !relinked_alike.is_empty() {
            let conflicted = sorted_paths(joined_conflicts.iter().flat_map(|(source, target)| {
                [
                    source.path(),
                    &source.from.mapping.path,
                    target.path(),
                    &target.from.mapping.path,
                ]
            }));
            relinked_alike.retain(|mount| !covers_any(&conflicted, mount.as_str()));
            let relinked = sorted_paths(relinked_alike.iter());
            conflicting_mounts.retain(|mount| relinked.binary_search(&mount.as_str()).is_err());
            joined_changes.retain(|change| !covered_by_any(&relinked, change.path().as_str()));
        }
        (joined_changes, joined_conflicts, below_source_mounts)
    };

    if !joined_conflicts.is_empty() {
        let conflicted = sorted_paths(joined_conflicts.iter().map(|(from, _to)| from.path()));
        joined_changes.retain(|item| {
            !(is_directory_delete(item) && overlaps_any(&conflicted, item.path().as_str()))
        });
        lore_debug!("Identify resolved conflicts through merges");
    }

    // Boxed: a cold path, run once a diff, whose walks would otherwise make every diff's future
    // as large as theirs.
    let outcomes = if joined_conflicts.is_empty() {
        Vec::new()
    } else {
        Box::pin(merged_across(
            &joined_conflicts,
            repository.id,
            merges,
            source_branch,
            target_branch,
            state_base.clone(),
            history_walk_concurrency.unwrap_or(DEFAULT_HISTORY_WALK_CONCURRENCY),
        ))
        .await?
    };

    let mut final_conflicts: Vec<(NodeChange, NodeChange)> = Vec::new();
    for outcome in outcomes {
        let (source_conflict, target_conflict) = &joined_conflicts[outcome.index];
        if !outcome.is_merged_from_source && !outcome.is_merged_from_target {
            lore_debug!("Conflict remains: {:?}", (source_conflict, target_conflict));
            final_conflicts.push((source_conflict.clone(), target_conflict.clone()));
        } else if !outcome.is_merged_from_source {
            let mut change = source_conflict.clone();
            lore_debug!(
                "Conflict resolved: {:?}",
                (source_conflict, target_conflict)
            );
            // A file both branches hold stands where it stood, whichever of them added it, so the
            // change states no move of it.
            if source_conflict.action == FileAction::Add
                && target_conflict.action != FileAction::Delete
            {
                change.action = FileAction::Keep;
            }
            // Since the target was merged into source, the change is
            // actually from the target state to the source current
            // latest state.
            change.from = target_conflict.to.clone();
            change.flags |= change::Flags::FromTarget;
            joined_changes.push(change);
        } else {
            lore_debug!(
                "Conflict resolved, source change merged: {:?}",
                (source_conflict, target_conflict)
            );
        }
    }
    // A mount conflict inside a linked repository is not resolvable yet, so there the removal
    // stands. Boxed: run once a diff, its walks would otherwise make every diff's future as large
    // as theirs.
    if !repository.is_link() {
        for mount in Box::pin(crate::link::removed_links_changed_by_the_other_side(
            &repository,
            &state_base,
            [
                (&state_source, source_branch),
                (&state_target, target_branch),
            ],
            path.as_ref(),
        ))
        .await
        .forward::<StateError>("Failed to compare the links of the merge")?
        {
            push_unique_path(&mut conflicting_mounts, &mount);
        }
    }
    let mut carried_folders = Vec::new();
    for mount in conflicting_mounts.iter() {
        let conflict = replacement_conflict(
            &repository,
            &state_base,
            &state_source,
            &state_target,
            mount,
        )
        .await;
        let carried = (link_settlement == LinkSettlement::CarryingFolders)
            .then(|| carried_changes(mount, &conflict, &source_changes, &below_source_mounts))
            .flatten();
        clear_mount(&mut joined_changes, &mut final_conflicts, mount);
        if let Some((link_on_source, changes)) = carried {
            lore_debug!("{mount} was replaced with a link, the merge carries the folder's changes");
            carried_folders.push(CarriedFolder {
                mount: mount.clone(),
                link_on_source,
                changes,
                conflict,
            });
        } else {
            lore_debug!(
                "{mount} was replaced on one side and changed on the other, conflict there"
            );
            final_conflicts.push(conflict);
        }
    }

    if !final_conflicts.is_empty() {
        lore_debug!("Final {} conflicts", final_conflicts.len());
    }

    let summary = Diff3Summary {
        base,
        source,
        target,
    };

    for change in joined_changes {
        let permit = tx
            .reserve()
            .await
            .map_err(|_closed| StateError::internal("3-way diff receiver dropped"))?;
        permit.send(Ok(DiffItem::Change(change)));
    }
    for (source_change, target_change) in final_conflicts {
        let permit = tx
            .reserve()
            .await
            .map_err(|_closed| StateError::internal("3-way diff receiver dropped"))?;
        permit.send(Ok(DiffItem::Conflict(Box::new((
            source_change,
            target_change,
        )))));
    }
    for carried in carried_folders {
        let permit = tx
            .reserve()
            .await
            .map_err(|_closed| StateError::internal("3-way diff receiver dropped"))?;
        permit.send(Ok(DiffItem::CarriedFolder(Box::new(carried))));
    }
    Ok(summary)
}

/// Whether the change of each side in each of `conflicts` was already merged into the other side,
/// as [`is_last_change_merged`] answers, in the order of `conflicts`.
///
/// Where `merges` proves that no merge in `repository` joins the sides above `state_base`, a
/// conflict whose every side is in `repository` stands without a walk. For the rest, the paths a
/// side deleted are first found on its history line, in one walk of the line for all of them
/// ([`deletions::Deletions::walk`]), down to `state_base`. Then up to `permits` conflicts are
/// checked at once.
#[allow(clippy::too_many_arguments)]
async fn merged_across(
    joined_conflicts: &[(NodeChange, NodeChange)],
    repository: RepositoryId,
    merges: MergesAcross,
    source_branch: BranchId,
    target_branch: BranchId,
    state_base: Arc<State>,
    permits: usize,
) -> Result<Vec<HistoryWalkOutcome>, StateError> {
    let stands =
        |conflict: &(NodeChange, NodeChange)| stands_unwalked(conflict, repository, merges);
    let standing = joined_conflicts
        .iter()
        .filter(|conflict| stands(conflict))
        .count();
    if standing > 0 {
        lore_debug!(
            "No merge joins the two sides above the base, so {standing} of {} conflicts stand",
            joined_conflicts.len()
        );
    }
    let mut outcomes: Vec<HistoryWalkOutcome> = Vec::with_capacity(joined_conflicts.len());
    let deletions = Arc::new(
        deletions::Deletions::walk(
            joined_conflicts.iter().filter(|conflict| !stands(conflict)),
            repository,
            state_base.revision_number(),
            permits,
        )
        .await?,
    );

    let merged = Arc::new(MergedHistories::default());

    // Producer loop acquires a permit before spawning, so the in-flight
    // set never exceeds `permits` tasks — each in-flight walk pins an
    // `Arc<State>` over a deserialised revision blob, and at 10k+
    // conflicts unbounded fan-out blows past tens of GB of pinned state.
    //
    // On error or cancellation we stop spawning and drain rather than abort: a walk aborted
    // part way would drop a store read in flight. A cancelled walk stops at its own next
    // check instead.
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(permits));
    let mut history_walks: JoinSet<Result<HistoryWalkOutcome, StateError>> = JoinSet::new();
    let mut walk_err: Option<StateError> = None;
    let cancellation = CancellationCheck::current();
    for (idx, conflict) in joined_conflicts.iter().enumerate() {
        if let Err(cancelled) = cancellation.check() {
            walk_err = Some(cancelled.into());
            break;
        }
        if stands(conflict) {
            outcomes.push(HistoryWalkOutcome {
                index: idx,
                is_merged_from_source: false,
                is_merged_from_target: false,
            });
            continue;
        }
        let (source_conflict, target_conflict) = conflict;
        let permit = match semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(err) => {
                walk_err = Some(StateError::internal_with_context(
                    err,
                    "history-walk semaphore closed",
                ));
                break;
            }
        };
        while let Some(joined) = history_walks.try_join_next() {
            match joined {
                Ok(Ok(outcome)) => outcomes.push(outcome),
                Ok(Err(err)) => walk_err = walk_err.or(Some(err)),
                Err(join_err) => {
                    walk_err = walk_err.or(Some(StateError::internal_with_context(
                        join_err,
                        "history-walk task failed",
                    )));
                }
            }
        }
        if walk_err.is_some() {
            drop(permit);
            break;
        }
        let source_conflict = source_conflict.clone();
        let target_conflict = target_conflict.clone();
        let state_branch_point = state_base.clone();
        let deletions = deletions.clone();
        let merged = merged.clone();
        lore_spawn!(history_walks, async move {
            let _permit = permit;
            let is_merged_from_target = is_last_change_merged(
                target_conflict.clone(),
                target_branch,
                source_conflict.clone(),
                source_branch,
                state_branch_point.clone(),
                &deletions,
                &merged,
            )
            .await?;
            let is_merged_from_source = is_last_change_merged(
                source_conflict,
                source_branch,
                target_conflict,
                target_branch,
                state_branch_point,
                &deletions,
                &merged,
            )
            .await?;
            Ok(HistoryWalkOutcome {
                index: idx,
                is_merged_from_source,
                is_merged_from_target,
            })
        });
    }

    while let Some(joined) = history_walks.join_next().await {
        match joined {
            Ok(Ok(outcome)) => outcomes.push(outcome),
            Ok(Err(err)) => walk_err = walk_err.or(Some(err)),
            Err(join_err) => {
                walk_err = walk_err.or(Some(StateError::internal_with_context(
                    join_err,
                    "history-walk task failed",
                )));
            }
        }
    }
    if let Some(err) = walk_err {
        return Err(err);
    }
    outcomes.sort_unstable_by_key(|o| o.index);
    Ok(outcomes)
}

/// Whether `conflict` stands without a walk of its history: where `merges` proves that no merge in
/// `repository` joins the sides above the base, and every side of the conflict is in `repository`.
/// A conflict below a link has the linked repository's history, which the proof says nothing of.
#[lore_macro::test_pub]
fn stands_unwalked(
    (source, target): &(NodeChange, NodeChange),
    repository: RepositoryId,
    merges: MergesAcross,
) -> bool {
    merges == MergesAcross::NoneAboveBase
        && source.belongs_to(repository)
        && target.belongs_to(repository)
}

#[lore_macro::test_pub]
fn is_below(mount: &RelativePath, path: &RelativePath) -> bool {
    mount.covers(path) && mount != path
}

fn is_directory_delete(change: &NodeChange) -> bool {
    change.action == FileAction::Delete && change.from.flags.is_directory()
}

#[lore_macro::test_pub]
fn push_unique_path(paths: &mut Vec<RelativePath>, path: &RelativePath) {
    if !paths.contains(path) {
        paths.push(path.clone());
    }
}

/// Drops what `changes` and `conflicts` hold at or below `mount`, and a directory delete covering
/// it, which a conflict at the mount or a [`CarriedFolder`] stands for.
fn clear_mount(
    changes: &mut Vec<NodeChange>,
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
    mount: &RelativePath,
) {
    changes.retain(|change| {
        !mount.covers(change.path())
            && !(is_directory_delete(change) && change.path().covers(mount))
    });
    conflicts.retain(|(source_conflict, target_conflict)| {
        !mount.covers(source_conflict.path()) && !mount.covers(target_conflict.path())
    });
}

/// The folder at `mount` a merge can carry into a link: whether the source holds the link, and the
/// folder's changes below the mount.
///
/// `conflict`, the conflict at the mount, must find a directory in the base. One side replaced it
/// with a link and the other kept it, changing only files below it: nothing at the mount, no move
/// into or out of it, and no node of another type. The folder's changes are among
/// `source_changes`, or `target_changes` where the source holds the link.
fn carried_changes(
    mount: &RelativePath,
    (source, target): &(NodeChange, NodeChange),
    source_changes: &[NodeChange],
    target_changes: &[NodeChange],
) -> Option<(bool, Vec<NodeChange>)> {
    if !source.from.is_directory() {
        return None;
    }
    let link_on_source = match (source.to.is_link(), target.to.is_link()) {
        (true, false) if target.to.is_directory() => true,
        (false, true) if source.to.is_directory() => false,
        _ => return None,
    };
    let folder_changes = if link_on_source {
        target_changes
    } else {
        source_changes
    };
    let changes: Vec<NodeChange> = folder_changes
        .iter()
        .filter(|change| reaches_into(mount, change))
        .cloned()
        .collect();
    let carries = !changes.is_empty()
        && changes.iter().all(|change| {
            is_below(mount, change.path())
                && change.relocated_from().is_none()
                && !change.from.is_link()
                && !change.to.is_link()
                && change::file_directory_replacement(change).is_none()
                && !is_directory_delete(change)
        });
    carries.then_some((link_on_source, changes))
}

/// Whether `change` stands at or below `mount`, or moves a node from there.
fn reaches_into(mount: &RelativePath, change: &NodeChange) -> bool {
    mount.covers(change.path())
        || change
            .relocated_from()
            .is_some_and(|from| mount.covers(from))
}

/// A replacement is walked as a delete of the old node and an add of the new one, so both changes
/// name the same path and it is collected once.
fn replaced_mount_paths(changes: &[NodeChange]) -> Vec<RelativePath> {
    let mut paths: Vec<RelativePath> = Vec::new();
    for change in changes.iter().filter(|c| change::is_link_replacement(c)) {
        push_unique_path(&mut paths, change.path());
    }
    paths
}

/// The paths where one side of a 3-way diff replaced a node with one of another type, and the other
/// made a change there or below that cannot stand beside the replacement.
///
/// Each of `sides` holds one side's replacements, the other side's, each sorted by path, and the
/// other side's changes the join left to apply. A replacement conflicts where a pair in
/// `conflicts` stands at or below it, or where a change of the other side is left there. Where
/// both sides put the same type of node there, the paths below it merge one by one. A pair in
/// `conflicts` where the sides put nodes of different types there conflicts the same way, though
/// neither replaced anything.
#[lore_macro::test_pub]
fn conflicting_replacements(
    sides: [(&[Replacement], &[Replacement], &[NodeChange]); 2],
    conflicts: &[(NodeChange, NodeChange)],
) -> Vec<RelativePath> {
    let mut paths = Vec::new();
    for (source, target) in conflicts {
        if change::node_type_clash(source, target) {
            push_unique_path(&mut paths, target.path());
        }
    }
    if sides
        .iter()
        .all(|(replacements, _, _)| replacements.is_empty())
    {
        return paths;
    }
    let conflicted: Vec<&str> = sorted_paths(
        conflicts
            .iter()
            .flat_map(|(source, target)| [source.path(), target.path()]),
    );
    for (replacements, others, other_changes) in sides {
        if replacements.is_empty() {
            continue;
        }
        let changed = sorted_paths(other_changes.iter().map(NodeChange::path));
        for (path, to_type) in replacements {
            if others
                .binary_search_by(|(other, _)| other.as_str().cmp(path.as_str()))
                .is_ok_and(|found| others[found].1 == *to_type)
            {
                continue;
            }
            if covers_any(&conflicted, path.as_str()) || covers_any(&changed, path.as_str()) {
                push_unique_path(&mut paths, path);
            }
        }
    }
    paths
}

/// A path one side replaced a file with a directory or a directory with a file at, and the type of
/// node it put there.
type Replacement = (RelativePath, crate::interface::LoreNodeType);

/// The replacements of a file with a directory and of a directory with a file among `changes`,
/// sorted by path.
fn file_directory_replacements(changes: &[NodeChange]) -> Vec<Replacement> {
    sorted_replacements(
        changes
            .iter()
            .filter_map(|change| {
                change::file_directory_replacement(change)
                    .map(|to_type| (change.path().clone(), to_type))
            })
            .collect(),
    )
}

/// `replacements` sorted by path, each path once: a replacement is walked as a delete and an add at
/// one path.
fn sorted_replacements(mut replacements: Vec<Replacement>) -> Vec<Replacement> {
    replacements.sort_unstable_by(|(lhs, _), (rhs, _)| lhs.as_str().cmp(rhs.as_str()));
    replacements.dedup_by(|(lhs, _), (rhs, _)| lhs == rhs);
    replacements
}

async fn replacement_conflict(
    repository: &Arc<RepositoryContext>,
    state_base: &Arc<State>,
    state_source: &Arc<State>,
    state_target: &Arc<State>,
    path: &RelativePath,
) -> (NodeChange, NodeChange) {
    let base = mount_node_change_state(repository, state_base, path).await;
    let source = mount_node_change_state(repository, state_source, path).await;
    let target = mount_node_change_state(repository, state_target, path).await;
    let mut target = mount_conflict_change(base.clone(), target);
    target.flags |= change::Flags::ToTarget;
    (mount_conflict_change(base, source), target)
}

/// The node `state` holds at `path`, which is the link node itself where the path ends at a mount
/// rather than anything the linked repository holds. A side that holds nothing there is the side
/// that deleted the path.
pub(crate) async fn mount_node_change_state(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> change::NodeChangeState {
    let mapping = state::NodeMapping::root(repository.clone(), state.clone());
    let node_id = mapping
        .node_at(path)
        .await
        .own_node()
        .unwrap_or(INVALID_NODE);
    let node = if node_id.is_valid_node_id() {
        state
            .node(repository.clone(), node_id)
            .await
            .unwrap_or_default()
    } else {
        Node::default()
    };
    change::NodeChangeState {
        mapping: state::NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: path.clone(),
            node: node_id,
        },
        observed: None,
        flags: NodeFlags::from_bits_retain(node.flags),
        address: node.address,
        mode: node.mode,
    }
}

fn mount_conflict_change(from: change::NodeChangeState, to: change::NodeChangeState) -> NodeChange {
    NodeChange {
        action: FileAction::Keep,
        flags: change::Flags::Conflict,
        from,
        to,
    }
}

/// The target's changes as `target_walk` streams them in, joined with the source's changes at their
/// paths, `source_changes` sorted by path. A target delete of a file the source changed, or moved
/// away from, and a target add at a path the source changed, are halves of the target's move of
/// the file where the other tree holds the node with its ID, a file of the same identity. The move
/// pairs with the source's changes once. Where the source changed both ends of the move, the delete
/// joins where the file stood, as with no move. A half whose node ID the other tree doesn't hold
/// as that file is set aside in [`Joined::set_aside`] and joins once the walk ends
/// ([`join_set_aside`]), which pairs the halves among themselves or finds their other halves in
/// one more walk of the diff's scope, `rewalk`'s repository and path, which `scope` doesn't
/// narrow. Records the target's mounts, and the source's mounts the target changed below, in
/// `target_mounts` and `conflicting_mounts`, and settles two links as `link_settlement` asks.
/// Where `target_walk` runs unscoped, `scope` drops each change a walk scoped to the source's
/// paths would not report, before anything reads it.
#[allow(clippy::too_many_arguments)]
#[lore_macro::test_pub]
async fn join_target_walk<Summary: Default + Send + 'static>(
    mut target_walk: state::ChangeStream<Summary>,
    source_changes: &[NodeChange],
    mut scope: Option<&mut SourceScope<'_>>,
    source_mounts: &[RelativePath],
    target_mounts: &mut Vec<RelativePath>,
    conflicting_mounts: &mut Vec<RelativePath>,
    (state_base, state_target): (&Arc<State>, &Arc<State>),
    rewalk: (&Arc<RepositoryContext>, Option<&RelativePath>),
    include_same: bool,
    link_settlement: LinkSettlement,
) -> Result<Joined, StateError> {
    let source_moves = relocated_indices(source_changes, |_| true);

    let mut joined = Joined::new(source_changes.len(), link_settlement);
    loop {
        let (target_change, at) = {
            let Some(target_change) = target_walk.next().await else {
                break;
            };
            let at = index_at(source_changes, target_change.path().as_str());
            if let Some(scope) = scope.as_deref_mut()
                && !scope.reports(&target_change, at)
            {
                continue;
            }
            if is_file_id_only_churn(&target_change) {
                joined.give_way_to_churn(source_changes, target_change, at);
                continue;
            }
            if change::is_link_replacement(&target_change) {
                if link_settlement.settles_rows() && links_alike(source_changes, &target_change) {
                    joined.relinked_alike.push(target_change.path().clone());
                }
                push_unique_path(target_mounts, target_change.path());
            }
            if let Some(to_type) = change::file_directory_replacement(&target_change) {
                joined
                    .target_replacements
                    .push((target_change.path().clone(), to_type));
            }
            if link_settlement == LinkSettlement::CarryingFolders
                && source_mounts
                    .iter()
                    .any(|mount| reaches_into(mount, &target_change))
            {
                joined.below_source_mounts.push(target_change.clone());
            }
            if let Some(mount) = source_mounts
                .iter()
                .find(|mount| is_below(mount, target_change.path()))
            {
                if changes_mode_alone(&target_change) {
                    continue;
                }
                push_unique_path(conflicting_mounts, mount);
            }
            let half_of_move = match target_change.action {
                FileAction::Delete => {
                    (at.is_ok()
                        || source_moves
                            .binary_search_by(|&index| {
                                relocation_source(&source_changes[index])
                                    .cmp(target_change.path().as_str())
                            })
                            .is_ok())
                        && state::changes_own_file(state_target, &target_change)
                }
                FileAction::Add => {
                    at.is_ok() && state::changes_own_file(state_base, &target_change)
                }
                _ => false,
            };
            if !half_of_move {
                (target_change, at)
            } else {
                let Some(moved) = state::whole_move(&target_change).await? else {
                    joined.set_aside.push((target_change, at));
                    continue;
                };
                match place_target_move(&mut joined, source_changes, target_change, at, moved) {
                    Some(placed) => placed,
                    None => continue,
                }
            }
        };
        joined
            .join(source_changes, target_change, at, include_same)
            .await?;
    }

    target_walk.finish().await?;
    if !joined.churn_met.is_empty() {
        Box::pin(joined.settle_churn_met()).await?;
    }
    if !joined.set_aside.is_empty() {
        Box::pin(join_set_aside(
            &mut joined,
            source_changes,
            rewalk,
            (state_base, state_target),
            include_same,
        ))
        .await?;
    }
    Ok(joined)
}

/// The target's change `target_change`, a half of the move `moved` of a file the source changed,
/// as the join takes it: a delete itself where the source changed both ends of the move, so neither
/// of its changes can follow it; `None` for a delete, which the target's moves take, as the walk
/// lists the moved path too where the source changed it and joins it there; else the move.
fn place_target_move(
    joined: &mut Joined,
    source_changes: &[NodeChange],
    target_change: NodeChange,
    at: Result<usize, usize>,
    mut moved: NodeChange,
) -> Option<(NodeChange, Result<usize, usize>)> {
    if target_change.action != FileAction::Delete {
        return Some((moved, at));
    }
    if at.is_ok() && index_at(source_changes, moved.path().as_str()).is_ok() {
        return Some((target_change, at));
    }
    moved.flags |= change::Flags::ToTarget;
    joined.target_moves.push(moved);
    None
}

/// Whether the extra walk of [`join_set_aside`] searches for the other half of `target_change`, a
/// half set aside that pairs with none of the others, the source's change at its path standing at
/// `at`. It searches for that of every delete, one the source makes too included, as the delete of
/// a moved file conflicts, and of an add unless the source adds a node at its path.
fn searches_other_half(
    source_changes: &[NodeChange],
    target_change: &NodeChange,
    at: Result<usize, usize>,
) -> bool {
    target_change.action == FileAction::Delete
        || at
            .ok()
            .and_then(|index| source_changes.get(index))
            .is_some_and(|source| source.action != FileAction::Add)
}

/// Joins the target's deletes and adds the join set aside ([`Joined::set_aside`]), each with the
/// index the source's change at its path has or would have: possible halves of moves of files the
/// source changed whose node ID the other tree didn't hold as the file, as where the target gave
/// the file another node ID. Each pairs by file ID with another of them, and else, where
/// [`searches_other_half`] says so, with the target's other half of the move ([`take_half`]) from
/// one more walk of the base against the target over `repository` and `path`, the diff's scope,
/// which stops once it found every half wanted. A pair joins as the move it makes
/// ([`place_target_move`]), a half nothing pairs with as it stands. Each half's locals end before
/// its join, so the future holds no half beside the join's.
///
/// An add against the source's add pairs only with a delete set aside, else joins as an add: the
/// extra walk doesn't search for its other half, also where the target moved its file onto the path
/// under another node ID. The extra walk covers the diff's scope alone, where the read of the node
/// ID it stands in for ([`state::whole_move`]) reads the whole tree: a half whose other half lies
/// outside `path` or the filter of `repository` pairs with nothing and joins as it stands. It takes
/// up to every change from the base to the target in that scope: in a merge, the target's changes
/// since the base; in a cherry-pick or a revert, whose base is the picked revision's parent or the
/// reverted revision, every change between that tree and the target, however far apart they lie.
///
/// Boxed by its caller, which only a 3-way diff that sets a half aside reaches.
#[lore_macro::test_pub]
async fn join_set_aside(
    joined: &mut Joined,
    source_changes: &[NodeChange],
    (repository, path): (&Arc<RepositoryContext>, Option<&RelativePath>),
    (state_base, state_target): (&Arc<State>, &Arc<State>),
    include_same: bool,
) -> Result<(), StateError> {
    check_cancelled()?;
    let set_aside = std::mem::take(&mut joined.set_aside);
    let mut moves = set_aside_moves(
        &set_aside,
        source_changes,
        (repository, path),
        (state_base, state_target),
    )
    .await?
    .into_iter();
    let mut halves = set_aside.into_iter().enumerate();
    loop {
        let (change, at) = {
            let Some((index, (change, at))) = halves.next() else {
                break;
            };
            check_cancelled()?;
            let moved = if moves
                .as_slice()
                .first()
                .is_some_and(|(half, _)| *half == index)
            {
                moves.next().map(|(_, moved)| moved)
            } else {
                None
            };
            let placed = match moved {
                Some(moved) => place_target_move(joined, source_changes, change, at, moved),
                None => Some((change, at)),
            };
            let Some(placed) = placed else {
                continue;
            };
            placed
        };
        joined
            .join(source_changes, change, at, include_same)
            .await?;
    }
    Ok(())
}

/// The move each half of `set_aside` makes with its other half, as [`join_set_aside`] pairs them,
/// with the index of the half, in the order of the halves, and none for a half nothing pairs with.
async fn set_aside_moves(
    set_aside: &[(NodeChange, Result<usize, usize>)],
    source_changes: &[NodeChange],
    (repository, path): (&Arc<RepositoryContext>, Option<&RelativePath>),
    (state_base, state_target): (&Arc<State>, &Arc<State>),
) -> Result<Vec<(usize, NodeChange)>, StateError> {
    let partners = set_aside_partners(set_aside);
    let searched = |(change, at): &(NodeChange, Result<usize, usize>)| {
        searches_other_half(source_changes, change, *at)
    };
    let unpaired: HashMap<Context, FileAction> = set_aside
        .iter()
        .zip(&partners)
        .filter(|(aside, partner)| partner.is_none() && searched(aside))
        .map(|((change, _), _)| {
            let wanted = if change.action == FileAction::Delete {
                FileAction::Add
            } else {
                FileAction::Delete
            };
            (change.move_identity(), wanted)
        })
        .collect();
    lore_debug!(
        "Joining {} target halves set aside, {} left to search for, the extra walk {}",
        set_aside.len(),
        unpaired.len(),
        if unpaired.is_empty() {
            "does not run"
        } else {
            "runs"
        }
    );
    let found = if unpaired.is_empty() {
        HashMap::new()
    } else {
        target_halves(repository, path, (state_base, state_target), &unpaired).await?
    };
    Ok(set_aside
        .iter()
        .zip(&partners)
        .enumerate()
        .filter_map(|(index, (aside, partner))| {
            let change = &aside.0;
            let other = match partner {
                Some(paired) => set_aside.get(*paired).map(|(half, _)| half),
                None if searched(aside) => found.get(&change.move_identity()),
                None => None,
            }?;
            let moved = match change.action {
                FileAction::Delete => state::paired_move(change, other),
                _ => state::paired_move(other, change),
            };
            Some((index, moved))
        })
        .collect())
}

/// The index of the change each of `set_aside`, the target's deletes and adds, pairs with among
/// them by file ID: a delete with the first add of its file ID, each once.
///
/// Kept apart from the pairing of a diff's adds and deletes into moves
/// ([`state::detect_and_coalesce_moves`]), which runs on every diff and rewrites the list in
/// place: a form shared with this one would add a list of partners to that path.
fn set_aside_partners(set_aside: &[(NodeChange, Result<usize, usize>)]) -> Vec<Option<usize>> {
    let mut deletes: HashMap<Context, usize> = HashMap::new();
    let mut partners: Vec<Option<usize>> = vec![None; set_aside.len()];
    for (index, (change, _)) in set_aside.iter().enumerate() {
        if change.action == FileAction::Delete {
            deletes.entry(change.move_identity()).or_insert(index);
        }
    }
    for (index, (change, _)) in set_aside.iter().enumerate() {
        if change.action != FileAction::Delete
            && let Some(delete) = deletes.remove(&change.move_identity())
        {
            partners[delete] = Some(index);
            partners[index] = Some(delete);
        }
    }
    partners
}

/// Keeps `change` in `found` where it is the target's change `unpaired` wants for its file ID, of
/// a file of the diff's own tree: for a wanted add, an add of the file, or a change putting it in
/// place of another file at a path, which a walk reports as kept there; for a wanted delete, a
/// delete of the file, or a change putting another file in its place.
fn take_half(
    found: &mut HashMap<Context, NodeChange>,
    unpaired: &HashMap<Context, FileAction>,
    change: &NodeChange,
    (state_base, state_target): (&Arc<State>, &Arc<State>),
) {
    let mut take = |identity: Context, half: FileAction| {
        if unpaired.get(&identity) == Some(&half) {
            found.entry(identity).or_insert_with(|| change.clone());
        }
    };
    match change.action {
        FileAction::Delete if state::changes_own_file(state_target, change) => {
            take(change.move_identity(), FileAction::Delete);
        }
        FileAction::Add if state::changes_own_file(state_base, change) => {
            take(change.move_identity(), FileAction::Add);
        }
        FileAction::Delete | FileAction::Add => {}
        _ if replaces_file(change, (state_base, state_target)) => {
            take(change.to.address.context, FileAction::Add);
            take(change.from.address.context, FileAction::Delete);
        }
        _ => {}
    }
}

/// Whether `change`, a change of the diff's own tree from `state_base` to `state_target`, puts
/// one file in place of another at a path, each with a file ID of its own.
fn replaces_file(
    change: &NodeChange,
    (state_base, state_target): (&Arc<State>, &Arc<State>),
) -> bool {
    replaces(change)
        && Arc::ptr_eq(&change.from.mapping.state, state_base)
        && change.from.mapping.node.is_valid_node_id()
        && Arc::ptr_eq(&change.to.mapping.state, state_target)
        && change.to.flags.contains(NodeFlags::File)
        && change.to.mapping.node.is_valid_node_id()
        && !change.to.address.context.is_zero()
}

/// The target's halves of the moves of the files `unpaired` wants, by file ID ([`take_half`]): from
/// a walk of the base against the target over `repository` and `path`, which reports links and
/// reads none of the repositories they mount, sends no filter-exclusion events, as the source's
/// walk over the same scope sent them, and stops once it found every one. A directory the target
/// deleted is one change, and the walk enters it only where a half wanted is a delete. It leaves
/// out what lies outside `path` or the filter of `repository`, and finds no half there.
async fn target_halves(
    repository: &Arc<RepositoryContext>,
    path: Option<&RelativePath>,
    (state_base, state_target): (&Arc<State>, &Arc<State>),
    unpaired: &HashMap<Context, FileAction>,
) -> Result<HashMap<Context, NodeChange>, StateError> {
    let (walk_repository, path) = (repository.clone(), path.cloned());
    let (base, target) = (state_base.clone(), state_target.clone());
    let deletes = if unpaired
        .values()
        .any(|wanted| *wanted == FileAction::Delete)
    {
        state::Deletes::Each
    } else {
        state::Deletes::Whole
    };
    let mut walk = state::ChangeStream::spawn_quiet(deletes, async move |changes| {
        state::diff_flagged(
            walk_repository.clone(),
            base,
            walk_repository,
            target,
            path,
            None,
            state::DiffFlags::ReportsLinkNodes,
            &changes,
            FilterMode::View,
        )
        .await
    });
    let mut found = HashMap::new();
    loop {
        let Some(change) = walk.next().await else {
            break;
        };
        #[cfg(feature = "test-util")]
        test_util::took_extra_walk_change(repository.id);
        take_half(&mut found, unpaired, &change, (state_base, state_target));
        if found.len() == unpaired.len() {
            walk.abandon().await;
            check_cancelled()?;
            return Ok(found);
        }
    }
    walk.finish().await?;
    check_cancelled()?;
    Ok(found)
}

/// Test points of the 3-way diff: the count of the changes its extra walk ([`target_halves`]) takes,
/// for each repository a test armed, and the number of source changes from which it walks the
/// target unscoped, for each repository a test set one.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use crate::lore::RepositoryId;

    /// The changes the extra walks of each armed repository took.
    static TAKEN: LazyLock<parking_lot::Mutex<HashMap<RepositoryId, u64>>> =
        LazyLock::new(Default::default);

    /// How many repositories [`TAKEN`] holds, read without its lock.
    static ARMED: AtomicUsize = AtomicUsize::new(0);

    /// Arms the count of the changes the extra walks of the 3-way diffs of `repository` take,
    /// from none.
    pub fn count_extra_walk_changes(repository: RepositoryId) {
        if TAKEN.lock().insert(repository, 0).is_none() {
            ARMED.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The changes the extra walks of `repository` took since [`count_extra_walk_changes`] armed
    /// the count, which this disarms; `None` where it wasn't armed.
    pub fn take_extra_walk_changes(repository: RepositoryId) -> Option<u64> {
        let taken = TAKEN.lock().remove(&repository);
        if taken.is_some() {
            ARMED.fetch_sub(1, Ordering::Relaxed);
        }
        taken
    }

    /// Counts a change the extra walk of a 3-way diff of `repository` took, where a test armed
    /// the count; returns at once where no test armed one.
    pub(crate) fn took_extra_walk_change(repository: RepositoryId) {
        if ARMED.load(Ordering::Relaxed) == 0 {
            return;
        }
        if let Some(taken) = TAKEN.lock().get_mut(&repository) {
            *taken += 1;
        }
    }

    /// For each repository a test set one, the number of source changes from which its 3-way
    /// diffs walk the target unscoped, in place of [`super::SOURCE_FILTER_THRESHOLD`].
    static THRESHOLDS: LazyLock<parking_lot::Mutex<HashMap<RepositoryId, usize>>> =
        LazyLock::new(Default::default);

    /// How many repositories [`THRESHOLDS`] holds, read without its lock.
    static THRESHOLDS_SET: AtomicUsize = AtomicUsize::new(0);

    /// Makes the 3-way diffs of `repository` walk the target unscoped from `threshold` source
    /// changes, in place of [`super::SOURCE_FILTER_THRESHOLD`], so a test makes a diff that wide
    /// with fewer changes.
    pub fn set_source_filter_threshold(repository: RepositoryId, threshold: usize) {
        if THRESHOLDS.lock().insert(repository, threshold).is_none() {
            THRESHOLDS_SET.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The threshold a test set for `repository`; `None` at once where no test set one.
    pub(crate) fn source_filter_threshold(repository: RepositoryId) -> Option<usize> {
        if THRESHOLDS_SET.load(Ordering::Relaxed) == 0 {
            return None;
        }
        THRESHOLDS.lock().get(&repository).copied()
    }
}

/// Whether `change` puts another file in place of its node, holding the content and the mode the
/// node held: a walk reports one where only the file ID differs, at the path the node stood
/// at or where a rename of a directory above it carried the node. In a 3-way diff it stands only
/// where [`drop_kept_file_ids`] keeps it and the other side made no change at the path.
fn is_file_id_only_churn(change: &NodeChange) -> bool {
    change.action != FileAction::Delete
        && (change.relocated_from().is_none() || is_carried(change))
        && change.from.address.context != change.to.address.context
        && !change.from.address.hash.is_zero()
        && change.from.address.hash == change.to.address.hash
        && !crate::util::fs::mode_changed(change.from.mode, change.to.mode)
}

/// The path a change leaves its node away from, and the empty path, which orders first, for a
/// change leaving its node where it stood.
fn relocation_source(change: &NodeChange) -> &str {
    change.relocated_from().map_or("", RelativePath::as_str)
}

/// The indices of the changes `select` picks among those of `changes` that leave their node at
/// another path, sorted by the path each leaves.
fn relocated_indices(changes: &[NodeChange], select: impl Fn(&NodeChange) -> bool) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..changes.len())
        .filter(|&index| changes[index].relocated_from().is_some() && select(&changes[index]))
        .collect();
    indices.sort_unstable_by(|&lhs, &rhs| {
        relocation_source(&changes[lhs]).cmp(relocation_source(&changes[rhs]))
    });
    indices
}

/// The index of the change standing at `path` among `changes`, sorted by path, or the index it
/// would stand at.
fn index_at(changes: &[NodeChange], path: &str) -> Result<usize, usize> {
    changes.binary_search_by(|change| change.path().as_str().cmp(path))
}

/// The indices of the changes in `changes`, sorted by path, that stand below `ancestor`.
fn indices_below(changes: &[NodeChange], ancestor: &str) -> std::ops::Range<usize> {
    let order = |change: &NodeChange| below_order(change.path().as_str(), ancestor);
    changes.partition_point(|change| order(change).is_lt())
        ..changes.partition_point(|change| order(change).is_le())
}

/// How `path` orders against the paths below `ancestor`, in the order of paths: `Less` where it
/// orders before every one of them, `Equal` where it is one, and `Greater` where it orders after.
fn below_order(path: &str, ancestor: &str) -> std::cmp::Ordering {
    let path = path.as_bytes();
    let (prefix, rest) = path.split_at(path.len().min(ancestor.len()));
    prefix.cmp(ancestor.as_bytes()).then_with(|| {
        rest.first()
            .map_or(std::cmp::Ordering::Less, |b| b.cmp(&b'/'))
    })
}

/// How `candidate` orders against `spelled` with the name at each range of `names`, in order,
/// replaced by the name given with it: bytes compared as `str` orders them.
#[lore_macro::test_pub]
fn cmp_respelled(
    candidate: &str,
    spelled: &str,
    names: &[(usize, usize, &str)],
) -> std::cmp::Ordering {
    let mut rest = candidate.as_bytes();
    let mut copied = 0;
    for &(start, end, name) in names {
        for piece in [&spelled[copied..start], name] {
            if let Some(order) = take_piece(&mut rest, piece) {
                return order;
            }
        }
        copied = end;
    }
    take_piece(&mut rest, &spelled[copied..]).unwrap_or(if rest.is_empty() {
        std::cmp::Ordering::Equal
    } else {
        std::cmp::Ordering::Greater
    })
}

/// Takes `piece` off the start of `rest` where `rest` starts with it, or answers how `rest`
/// orders against a string starting with `piece`.
fn take_piece(rest: &mut &[u8], piece: &str) -> Option<std::cmp::Ordering> {
    let piece = piece.as_bytes();
    let length = rest.len().min(piece.len());
    match rest[..length].cmp(&piece[..length]) {
        std::cmp::Ordering::Equal if rest.len() < piece.len() => Some(std::cmp::Ordering::Less),
        std::cmp::Ordering::Equal => {
            *rest = &rest[length..];
            None
        }
        order => Some(order),
    }
}

/// Whether `change` changes what a node other than a directory holds: a file's content or a link's
/// pin. A file's mode merges on its own, as [`change::merged_mode`] gives it.
fn edits(change: &NodeChange) -> bool {
    !change.to.flags.is_directory() && change.from.address.hash != change.to.address.hash
}

/// Whether the two sides' changes of one file or link both change what it holds, a file's content
/// or a link's pin, and leave it different, or both change what a link mounts and leave it at one
/// pin that [`settle_links_at_one_pin`] finds in conflict.
async fn edits_both(
    source: &NodeChange,
    target: &NodeChange,
    link_settlement: LinkSettlement,
) -> Result<bool, StateError> {
    if let Some(settled) = settle_links_at_one_pin(source, target, link_settlement).await? {
        return Ok(matches!(settled, AtPath::Conflict)
            && tokio::try_join!(remounts(source), remounts(target))? == (true, true));
    }
    let holds = NodeFlags::File | NodeFlags::Link;
    Ok(source.to.flags.intersects(holds)
        && target.to.flags.intersects(holds)
        && edits(source)
        && edits(target)
        && source.to.address.hash != target.to.address.hash)
}

/// Whether `change` leaves a link mounting other than what it left: another pin, or another node
/// of one pin.
async fn remounts(change: &NodeChange) -> Result<bool, StateError> {
    if !change.from.is_link() || change.from.address != change.to.address {
        return Ok(true);
    }
    let (from, to) = tokio::try_join!(change.from.get_node(), change.to.get_node())?;
    Ok(!from.mounts_same_source(&to))
}

/// The target's mounts, `target_mounts`, that win against the source's changes below them: those
/// below which the source changes only the modes of files, which give way to the mount
/// as to a delete. Adds to `conflicting_mounts` each mount below which the source changes anything
/// else.
fn won_mounts(
    target_mounts: &[RelativePath],
    source_changes: &[NodeChange],
    conflicting_mounts: &mut Vec<RelativePath>,
) -> Vec<RelativePath> {
    let mut won = Vec::new();
    for mount in target_mounts {
        let mut below = source_changes
            .iter()
            .filter(|change| is_below(mount, change.path()));
        let Some(first) = below.next() else {
            continue;
        };
        if changes_mode_alone(first) && below.all(changes_mode_alone) {
            won.push(mount.clone());
        } else {
            push_unique_path(conflicting_mounts, mount);
        }
    }
    won
}

/// Whether `target_change` puts a link where the source's change at its path puts a link to the
/// same repository, as [`puts_links_alike`] says.
fn links_alike(source_changes: &[NodeChange], target_change: &NodeChange) -> bool {
    index_at(source_changes, target_change.path().as_str())
        .is_ok_and(|index| puts_links_alike(&source_changes[index], target_change))
}

/// Whether `source` and `target` each put a link to one repository where no link stood.
fn puts_links_alike(source: &NodeChange, target: &NodeChange) -> bool {
    source.to.is_link()
        && target.to.is_link()
        && source.to.address.context == target.to.address.context
        && !source.from.is_link()
        && !target.from.is_link()
}

/// Whether `path` stands below one of `mounts`.
fn is_below_any(mounts: &[RelativePath], path: &RelativePath) -> bool {
    mounts.iter().any(|mount| is_below(mount, path))
}

/// Whether `change` changes a file's mode and nothing else: the file stays where it
/// stood, or where a rename of a directory above it carried it, with the content it held.
fn changes_mode_alone(change: &NodeChange) -> bool {
    change.action == FileAction::Keep && !edits(change) && change.changes_mode()
}

/// Whether `change` leaves another file, or nothing, where its node stood: the node was a file of
/// an identity, and what stands at the path after the change is not that file.
fn replaces(change: &NodeChange) -> bool {
    change.from.flags.contains(NodeFlags::File)
        && !change.from.address.context.is_zero()
        && change.from.address.context != change.to.address.context
}

/// Whether the two changes move one node from the same path.
fn moves_alike(source: &NodeChange, target: &NodeChange) -> bool {
    source
        .relocated_from()
        .is_some_and(|from| relocation_source(target) == from.as_str())
}

/// Whether the two changes, which move one node from one path, put it at one place in the merged
/// tree: one name in one directory, which the two spell as their sides do, ignoring case. The two
/// spellings are one where the renames of the directories above it agree.
fn moves_to_one_place(source: &NodeChange, target: &NodeChange) -> bool {
    source.path().as_lowercase_str() == target.path().as_lowercase_str()
        && source.path().name() == target.path().name()
}

/// Whether `target` holds, at its path, the node `source` takes from where it stood.
fn holds_node(target: &NodeChange, source: &NodeChange) -> bool {
    source.from.mapping.node.is_valid_node_id()
        && target.to.mapping.node == source.from.mapping.node
        && target.to.address.context == source.from.address.context
}

/// One of the two sides of a change.
#[derive(Clone, Copy)]
enum ChangeSide {
    From,
    To,
}

/// Puts the `side` side of `change` onto the target node `target` names, standing at `path` and
/// read through that side's repository, and marks the side as one in the target revision.
fn on_target(
    change: &mut NodeChange,
    side: ChangeSide,
    target: &change::NodeChangeState,
    path: &RelativePath,
) {
    let (state, in_target) = match side {
        ChangeSide::From => (&mut change.from, change::Flags::FromTarget),
        ChangeSide::To => (&mut change.to, change::Flags::ToTarget),
    };
    *state = change::NodeChangeState {
        mapping: state::NodeMapping {
            repository: state.mapping.repository.clone(),
            state: target.mapping.state.clone(),
            path: path.clone(),
            node: target.mapping.node,
        },
        ..target.clone()
    };
    change.flags |= in_target;
}

/// Puts `change`, the source's change of a node the target changed too, onto the target's node:
/// its `from` side where the target holds the node, its `to` side at `at`, holding what the
/// target's node holds where `takes_content` says, and the mode `mode` where the merge gives
/// one.
fn onto_target_node(
    change: &mut NodeChange,
    target: &NodeChange,
    at: &RelativePath,
    takes_content: bool,
    mode: Option<u16>,
) {
    on_target(change, ChangeSide::From, &target.to, target.path());
    if takes_content {
        on_target(change, ChangeSide::To, &target.to, at);
    } else {
        change.to.mapping.path = at.clone();
    }
    if let Some(mode) = mode {
        change.to.mode = mode;
    }
}

/// What settling a source change with the target's change of its node leaves of the source's.
enum Settled {
    /// The source's change stands, as the settling left it.
    Stands,
    /// The source's change gives way to the target's, with no conflict.
    GivesWay,
    /// The two conflict, and the pair is recorded as a conflict.
    Conflict,
}

/// Records `source` and `target` as a pair of changes that conflict, each keeping which revision
/// each of its sides is in.
fn push_conflict(
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
    mut source: NodeChange,
    mut target: NodeChange,
) {
    let sides = change::Flags::FromTarget | change::Flags::ToTarget;
    source.flags = (source.flags & sides) | change::Flags::Conflict;
    target.flags = (target.flags & sides) | change::Flags::Conflict;
    conflicts.push((source, target));
}

/// The mode [`change::merged_mode`] gives the file `source` and `target` both leave, and
/// whether it is another mode than `target` leaves it with.
fn mode_against_target(source: &NodeChange, target: &NodeChange) -> (Option<u16>, bool) {
    let mode = change::merged_mode(source, target);
    let differs = mode.is_some_and(|mode| crate::util::fs::mode_changed(mode, target.to.mode));
    (mode, differs)
}

/// What is left to apply of the source's move where the target made the same move: the source's
/// edit, as a change of the node where the target holds it, standing where the source's change
/// stands, with the mode the merge gives it. A remount of a link to another node of the pin the
/// target leaves it at is an edit where [`settle_links_at_one_pin`] finds the two in conflict.
/// `None` where the source left the node as it was or as the target holds it, or moved a
/// directory, unless `include_same` asks for the changes the two sides make alike.
async fn onto_target_move(
    source: &NodeChange,
    target: &NodeChange,
    include_same: bool,
    link_settlement: LinkSettlement,
) -> Result<Option<NodeChange>, StateError> {
    let edited = if edits(source) && source.to.address.hash != target.to.address.hash {
        true
    } else {
        matches!(
            settle_links_at_one_pin(source, target, link_settlement).await?,
            Some(AtPath::Conflict)
        ) && remounts(source).await?
    };
    let (mode, mode_differs) = mode_against_target(source, target);
    if !edited && !mode_differs && !include_same {
        return Ok(None);
    }
    let mut change = source.clone();
    change.action = FileAction::Keep;
    onto_target_node(&mut change, target, source.path(), !edited, mode);
    Ok(Some(change))
}

/// What becomes of the source's change of a path where the target's change stands at the same
/// path. `Stands` holds the change by value: a box would cost an allocation for each change that
/// stands.
#[allow(clippy::large_enum_variant)]
enum AtPath {
    /// The two conflict.
    Conflict,
    /// The source's change gives way to the target's, which leaves what the merge leaves there.
    GivesWay,
    /// The source's change stands, as this change.
    Stands(NodeChange),
}

/// Settles `source` with `target`, the target's change at the path `source` stands at. A change
/// that only replaces a file's ID ([`is_file_id_only_churn`]) gives way. A change of a file's
/// mode alone gives the mode to the file the other side's change leaves, and gives way to
/// a delete or a replacement of the file. Two changes that leave a link at one pin settle as
/// [`settle_links_at_one_pin`] settles them. Any other pair
/// conflicts where [`is_conflict`] says so, and leaves the file the mode [`change::merged_mode`]
/// gives it, on the target's node where the two leave one content, so the realize finds the file
/// holding it. A pair that leaves the path alike lets the source's change stand only for
/// `include_same`.
async fn settle_at_path(
    source: &NodeChange,
    target: &NodeChange,
    include_same: bool,
    link_settlement: LinkSettlement,
) -> Result<AtPath, StateError> {
    if is_file_id_only_churn(source) {
        return Ok(AtPath::GivesWay);
    }
    if let Some(settled) = settle_links_at_one_pin(source, target, link_settlement).await? {
        return Ok(settled);
    }
    let (mode, mode_differs) = mode_against_target(source, target);
    if changes_mode_alone(source) {
        let Some(mode) = mode.filter(|_| mode_differs || include_same) else {
            return Ok(AtPath::GivesWay);
        };
        let mut change = source.clone();
        onto_target_node(&mut change, target, target.path(), true, Some(mode));
        return Ok(AtPath::Stands(change));
    }
    if !changes_mode_alone(target) {
        if is_conflict(source, target, true).await? {
            return Ok(AtPath::Conflict);
        }
        if !mode_differs && !include_same {
            return Ok(AtPath::GivesWay);
        }
    }
    let mut change = source.clone();
    if mode.is_some() && source.to.address.hash == target.to.address.hash {
        onto_target_node(&mut change, target, source.path(), true, mode);
    } else if let Some(mode) = mode {
        change.to.mode = mode;
    }
    Ok(AtPath::Stands(change))
}

/// Settles `source` and `target` where each leaves a link at one pin. The source's gives way where
/// the two mount one source, and in any diff but a display, which leaves what each mounts to a
/// link merge where one runs. The two conflict otherwise. `None` for any other pair.
async fn settle_links_at_one_pin(
    source: &NodeChange,
    target: &NodeChange,
    link_settlement: LinkSettlement,
) -> Result<Option<AtPath>, StateError> {
    if !(source.to.is_link() && target.to.is_link() && source.to.address == target.to.address) {
        return Ok(None);
    }
    if link_settlement != LinkSettlement::Display {
        return Ok(Some(AtPath::GivesWay));
    }
    let (source_node, target_node) = tokio::try_join!(source.to.get_node(), target.to.get_node())?;
    Ok(Some(if source_node.mounts_same_source(&target_node) {
        AtPath::GivesWay
    } else {
        AtPath::Conflict
    }))
}

/// Whether `change` changes its node where it stands, at another path than the node stood at only
/// because a rename of a directory above the node changed the path, rather than moving the node.
fn is_carried(change: &NodeChange) -> bool {
    change.action == FileAction::Keep && change.relocated_from().is_some()
}

/// Settles `source`, a change that leaves its node at another path, with `target`, the target's
/// change of the node at the path the target holds it at. A source change that only replaces the
/// file's ID ([`is_file_id_only_churn`]) gives way. A delete or a replacement of the file wins
/// against a source change of its mode alone and conflicts with any other. An edit of a
/// file the source edits too conflicts, and a source change that leaves the content as it was takes
/// the target's. The file takes the mode [`change::merged_mode`] gives it.
async fn settle_with_target_change(
    source: &mut NodeChange,
    target: &NodeChange,
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
    link_settlement: LinkSettlement,
) -> Result<Settled, StateError> {
    if is_file_id_only_churn(source) {
        return Ok(Settled::GivesWay);
    }
    if target.action == FileAction::Delete || replaces(target) {
        if changes_mode_alone(source) {
            return Ok(Settled::GivesWay);
        }
        push_conflict(conflicts, source.clone(), target.clone());
        return Ok(Settled::Conflict);
    }
    if edits_both(source, target, link_settlement).await? {
        push_conflict(conflicts, source.clone(), target.clone());
        return Ok(Settled::Conflict);
    }
    let mode = change::merged_mode(source, target);
    if source.from.address.hash == source.to.address.hash {
        let at = source.to.mapping.path.clone();
        onto_target_node(source, target, &at, true, mode);
    } else if let Some(mode) = mode {
        source.to.mode = mode;
    }
    Ok(Settled::Stands)
}

/// Whether `change` renames a directory only in case.
fn renames_directory(change: &NodeChange) -> bool {
    change.action == FileAction::Move
        && change.to.flags.is_directory()
        && change.is_case_only_move()
}

/// The indices of the changes of `changes` that rename a directory only in case, sorted by the
/// folded path each renames, each with no conflict marked.
fn renames_by_folded_path(changes: &[NodeChange]) -> Vec<(usize, bool)> {
    in_folded_order(
        changes,
        (0..changes.len())
            .filter(|&index| renames_directory(&changes[index]))
            .map(|index| (index, false))
            .collect(),
        |&(index, _)| index,
    )
}

/// `order`, whose entries name changes of `changes` by the index `index` reads from each, sorted by
/// the folded path of the change each names.
fn in_folded_order<T>(
    changes: &[NodeChange],
    mut order: Vec<T>,
    index: impl Fn(&T) -> usize,
) -> Vec<T> {
    order.sort_unstable_by(|lhs, rhs| {
        changes[index(lhs)]
            .path()
            .as_lowercase_str()
            .cmp(changes[index(rhs)].path().as_lowercase_str())
    });
    order
}

/// Where among `renames`, indices among `changes` as [`renames_by_folded_path`] answers them, the
/// rename of the directory at `folded`, a path in folded form, stands.
fn rename_position(
    changes: &[NodeChange],
    renames: &[(usize, bool)],
    folded: &str,
) -> Option<usize> {
    renames
        .binary_search_by(|&(index, _)| changes[index].path().as_lowercase_str().cmp(folded))
        .ok()
}

/// The rename among `renames`, indices among `changes` as [`renames_by_folded_path`] answers them,
/// of the directory at `folded`, a path in folded form, with whether it conflicts.
fn rename_at<'a>(
    changes: &'a [NodeChange],
    renames: &[(usize, bool)],
    folded: &str,
) -> Option<(&'a NodeChange, bool)> {
    rename_position(changes, renames, folded).map(|at| (&changes[renames[at].0], renames[at].1))
}

/// Marks the rename of `changes[index]` among `renames` as one that conflicts, where it is one.
fn mark_rename_conflict(changes: &[NodeChange], renames: &mut [(usize, bool)], index: usize) {
    if let Some(at) = rename_position(changes, renames, changes[index].path().as_lowercase_str())
        && renames[at].0 == index
    {
        renames[at].1 = true;
    }
}

/// The spelling [`DirectoryRenames::spell`] gives a path.
#[derive(Clone, Copy)]
enum Spelling {
    /// The source's tree's: each directory the source renames as the source names it, and each
    /// one the target renames as the base does.
    Source,
    /// The target's tree's: each directory the target renames as the target names it, and each
    /// one the source renames as the base does.
    Target,
    /// The merged tree's: each directory a side renames as that side names it. A directory whose
    /// rename conflicts has no merged name.
    Merged,
}

/// A directory above a path whose rename conflicts, which leaves the path no merged spelling.
struct ConflictedRename;

/// The two sides' renames of directories, each of which changes only case: the source's as indices
/// among its changes and the target's as indices among its moves, each sorted by the folded path
/// it renames, with whether the rename conflicts. A path in any side's spelling folds to the
/// folded paths of the renames above it. Both sides renaming one directory to one name is one
/// rename that conflicts with neither, and names the directory so in every spelling.
struct DirectoryRenames {
    source: Vec<(usize, bool)>,
    target: Vec<(usize, bool)>,
    /// The renames both sides make alike that the join took as one, the target's changes, sorted
    /// by folded path.
    alike: Vec<NodeChange>,
    /// The indices of the target's changes that leave their node where it stood, sorted by folded
    /// path, where the source renames a directory.
    targets: Vec<usize>,
}

/// The renames of a pairing where neither side renames a directory.
static NO_RENAMES: DirectoryRenames = DirectoryRenames {
    source: Vec::new(),
    target: Vec::new(),
    alike: Vec::new(),
    targets: Vec::new(),
};

impl DirectoryRenames {
    /// The renames of `sources`, of `target_moves` and those both sides make alike, `alike`, none
    /// marked as conflicting, with `targets` in folded order where the source renames a
    /// directory, or `None` where neither side renames one.
    fn of(
        sources: &[NodeChange],
        targets: &[NodeChange],
        target_moves: &[NodeChange],
        mut alike: Vec<NodeChange>,
    ) -> Option<Box<Self>> {
        let source = renames_by_folded_path(sources);
        alike.sort_unstable_by(|lhs, rhs| {
            lhs.path()
                .as_lowercase_str()
                .cmp(rhs.path().as_lowercase_str())
        });
        let renames = DirectoryRenames {
            alike,
            targets: if source.is_empty() {
                Vec::new()
            } else {
                in_folded_order(targets, (0..targets.len()).collect(), |&index| index)
            },
            source,
            target: renames_by_folded_path(target_moves),
        };
        (!renames.is_empty()).then(|| Box::new(renames))
    }

    /// The positions among [`Self::targets`] of the target's changes, among `targets`, that stand
    /// below `ancestor`, a path in folded form.
    fn targets_below(&self, targets: &[NodeChange], ancestor: &str) -> std::ops::Range<usize> {
        let order =
            |&index: &usize| below_order(targets[index].path().as_lowercase_str(), ancestor);
        self.targets.partition_point(|index| order(index).is_lt())
            ..self.targets.partition_point(|index| order(index).is_le())
    }

    /// `path` with each directory above it that a side renames named as `spelling` names it,
    /// matched ignoring case at every level, or `None` where `path` names each so already. Fails
    /// with [`ConflictedRename`] only for [`Spelling::Merged`].
    ///
    /// At most one lookup in each side's renames per directory above `path`. Allocates only where
    /// a name changes, and takes the folded form `path` holds.
    fn spell(
        &self,
        sources: &[NodeChange],
        target_moves: &[NodeChange],
        path: &RelativePath,
        spelling: Spelling,
    ) -> Result<Option<RelativePath>, ConflictedRename> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut respelled: Option<String> = None;
        let mut copied = 0;
        let spelled = path.as_str();
        for (start, end, name) in self.names(sources, target_moves, path, spelling) {
            let name = name?;
            if name != &spelled[start..end] {
                let out = respelled.get_or_insert_with(|| String::with_capacity(spelled.len()));
                out.push_str(&spelled[copied..start]);
                out.push_str(name);
                copied = end;
            }
        }
        Ok(respelled.map(|mut out| {
            out.push_str(&spelled[copied..]);
            path.respelled(out)
        }))
    }

    /// Whether a directory above `path` has a rename that conflicts, which leaves `path` no merged
    /// spelling. Builds no path.
    fn conflicts_above(
        &self,
        sources: &[NodeChange],
        target_moves: &[NodeChange],
        path: &RelativePath,
    ) -> bool {
        !self.is_empty()
            && self
                .names(sources, target_moves, path, Spelling::Merged)
                .any(|(_, _, name)| name.is_err())
    }

    /// The index among `changes`, sorted by path, of the change standing at `path` as `spelling`
    /// spells it, or `None` where none stands there or `path` has no such spelling. Builds no
    /// path: the change's paths are compared with `path` and the names `spelling` gives the
    /// directories above it.
    fn find_spelled(
        &self,
        sources: &[NodeChange],
        target_moves: &[NodeChange],
        changes: &[NodeChange],
        path: &RelativePath,
        spelling: Spelling,
    ) -> Option<usize> {
        let spelled = path.as_str();
        let mut names: SmallVec<[(usize, usize, &str); 4]> = SmallVec::new();
        if !self.is_empty() {
            for (start, end, name) in self.names(sources, target_moves, path, spelling) {
                let name = name.ok()?;
                if name != &spelled[start..end] {
                    names.push((start, end, name));
                }
            }
        }
        if names.is_empty() {
            return index_at(changes, spelled).ok();
        }
        changes
            .binary_search_by(|change| cmp_respelled(change.path().as_str(), spelled, &names))
            .ok()
    }

    /// Whether neither side renames a directory.
    fn is_empty(&self) -> bool {
        self.source.is_empty() && self.target.is_empty() && self.alike.is_empty()
    }

    /// Each directory above `path` that a side renames: where its name stands in `path`, and the
    /// name `spelling` gives it.
    fn names<'a>(
        &'a self,
        sources: &'a [NodeChange],
        target_moves: &'a [NodeChange],
        path: &'a RelativePath,
        spelling: Spelling,
    ) -> impl Iterator<Item = (usize, usize, Result<&'a str, ConflictedRename>)> + 'a {
        let (spelled, folded) = (path.as_str(), path.as_lowercase_str());
        spelled
            .match_indices('/')
            .zip(folded.match_indices('/'))
            .scan(0, |start, ((end, _), (folded_end, _))| {
                let name_start = std::mem::replace(start, end + 1);
                Some((name_start, end, folded_end))
            })
            .filter_map(move |(start, end, folded_end)| {
                self.name(sources, target_moves, &folded[..folded_end], spelling)
                    .transpose()
                    .map(|name| (start, end, name))
            })
    }

    /// The name `spelling` gives the directory at `folded`, a path in folded form, where a side
    /// renames it.
    fn name<'a>(
        &'a self,
        sources: &'a [NodeChange],
        target_moves: &'a [NodeChange],
        folded: &str,
        spelling: Spelling,
    ) -> Result<Option<&'a str>, ConflictedRename> {
        if let Ok(at) = self
            .alike
            .binary_search_by(|rename| rename.path().as_lowercase_str().cmp(folded))
        {
            return Ok(Some(self.alike[at].path().name()));
        }
        let source = (sources, &self.source[..]);
        let target = (target_moves, &self.target[..]);
        let (own, other) = match spelling {
            Spelling::Source => (source, target),
            Spelling::Target => (target, source),
            Spelling::Merged => {
                return match (
                    rename_at(source.0, source.1, folded),
                    rename_at(target.0, target.1, folded),
                ) {
                    (Some((rename, false)), None) | (None, Some((rename, false))) => {
                        Ok(Some(rename.path().name()))
                    }
                    (Some((source, false)), Some((target, false)))
                        if source.path().name() == target.path().name() =>
                    {
                        Ok(Some(source.path().name()))
                    }
                    (None, None) => Ok(None),
                    _ => Err(ConflictedRename),
                };
            }
        };
        Ok(match rename_at(own.0, own.1, folded) {
            Some((rename, _)) => Some(rename.path().name()),
            None => rename_at(other.0, other.1, folded)
                .map(|(rename, _)| rename.from.mapping.path.name()),
        })
    }

    /// Marks the source's rename at `index` among `sources` as one that conflicts, where it is one.
    fn mark_source_conflict(&mut self, sources: &[NodeChange], index: usize) {
        mark_rename_conflict(sources, &mut self.source, index);
    }

    /// Marks the target's rename at `index` among `target_moves` as one that conflicts, where it
    /// is one.
    fn mark_target_conflict(&mut self, target_moves: &[NodeChange], index: usize) {
        mark_rename_conflict(target_moves, &mut self.target, index);
    }
}

/// The changes of a 3-way diff as the target's walk joins them to the source's by path.
#[lore_macro::test_pub]
struct Joined {
    /// The source's changes the join keeps.
    changes: Vec<NodeChange>,
    /// The pairs of changes that conflict, the source's first.
    conflicts: Vec<(NodeChange, NodeChange)>,
    /// The target's changes no source change stands with, which leave their node where it stood.
    target_changes: Vec<NodeChange>,
    /// The target's changes no source change stands with, which leave their node at another path.
    target_moves: Vec<NodeChange>,
    /// The target's renames of directories, each only in case, that the source makes alike.
    renamed_alike: Vec<NodeChange>,
    /// The target's replacements of a file with a directory and of a directory with a file, once
    /// for each change that walks one.
    target_replacements: Vec<Replacement>,
    /// The mounts both sides replaced with a link to one repository, where the links' rows settle
    /// them, once for each change that walks one.
    relinked_alike: Vec<RelativePath>,
    /// Whether a target change stood with each source change.
    source_consumed: Vec<bool>,
    /// The target's changes of a file's ID alone that met a source change of the file's ID alone,
    /// each with that change's index, for [`Self::settle_churn_met`].
    churn_met: Vec<(NodeChange, usize)>,
    /// What settles two links both sides put at one path.
    link_settlement: LinkSettlement,
    /// The target's changes at, below or out of the source's mounts, which
    /// [`LinkSettlement::CarryingFolders`] reads to carry a folder into a link.
    below_source_mounts: Vec<NodeChange>,
    /// The target's deletes of files the source changed or moved away from, and its adds at paths
    /// the source changed, each with the index the source's change at its path has or would have,
    /// that a read of the file's node ID in the other tree did not pair into a move, for
    /// [`join_set_aside`].
    set_aside: Vec<(NodeChange, Result<usize, usize>)>,
}

impl Joined {
    #[lore_macro::test_pub]
    fn new(source_count: usize, link_settlement: LinkSettlement) -> Self {
        Joined {
            changes: Vec::new(),
            conflicts: Vec::new(),
            target_changes: Vec::new(),
            target_moves: Vec::new(),
            renamed_alike: Vec::new(),
            target_replacements: Vec::new(),
            relinked_alike: Vec::new(),
            source_consumed: vec![false; source_count],
            churn_met: Vec::new(),
            link_settlement,
            below_source_mounts: Vec::new(),
            set_aside: Vec::new(),
        }
    }

    /// Marks the source's change at `at`, its index among `source_changes` by path, as given way to
    /// `target_change`, a change of a file's ID alone, where it changes the file's ID alone too,
    /// for [`Self::settle_churn_met`].
    fn give_way_to_churn(
        &mut self,
        source_changes: &[NodeChange],
        target_change: NodeChange,
        at: Result<usize, usize>,
    ) {
        if let Ok(index) = at
            && is_file_id_only_churn(&source_changes[index])
        {
            self.source_consumed[index] = true;
            self.churn_met.push((target_change, index));
        }
    }

    /// Lets each source change in [`Self::churn_met`] stand where the target's change it met is a
    /// file ID a merge kept ([`kept_file_ids`]). Boxed by its caller: a cold path.
    async fn settle_churn_met(&mut self) -> Result<(), StateError> {
        let met = std::mem::take(&mut self.churn_met);
        let kept = kept_file_ids(met.len(), |index| &met[index].0).await?;
        for (kept, (_, index)) in kept.into_iter().zip(met) {
            self.source_consumed[index] = !kept;
        }
        Ok(())
    }

    /// Joins `target_change` with the source's change at `at`, its index among `source_changes`
    /// by path. The same move on both sides conflicts only where both edit the file, and is kept
    /// in [`Self::renamed_alike`] where it renames a directory only in case. Where the links' rows
    /// settle them, two links to one repository put where no link stood give way to the
    /// target's. Any other pair settles as [`settle_at_path`] settles it. Marks `target_change`
    /// as a change on the target's revision.
    #[lore_macro::test_pub]
    async fn join(
        &mut self,
        source_changes: &[NodeChange],
        mut target_change: NodeChange,
        at: Result<usize, usize>,
        include_same: bool,
    ) -> Result<(), StateError> {
        target_change.flags |= change::Flags::ToTarget;
        let Ok(index) = at else {
            if target_change.relocated_from().is_some() {
                self.target_moves.push(target_change);
            } else {
                self.target_changes.push(target_change);
            }
            return Ok(());
        };
        self.source_consumed[index] = true;
        let source_change = &source_changes[index];
        if moves_alike(source_change, &target_change) {
            if edits_both(source_change, &target_change, self.link_settlement).await? {
                push_conflict(&mut self.conflicts, source_change.clone(), target_change);
                return Ok(());
            }
            if let Some(change) = onto_target_move(
                source_change,
                &target_change,
                include_same,
                self.link_settlement,
            )
            .await?
            {
                self.changes.push(change);
            }
            if renames_directory(&target_change) {
                self.renamed_alike.push(target_change);
            }
        } else if self.link_settlement.settles_rows()
            && puts_links_alike(source_change, &target_change)
        {
            // The link's row settles what differs between the two.
        } else {
            match settle_at_path(
                source_change,
                &target_change,
                include_same,
                self.link_settlement,
            )
            .await?
            {
                AtPath::Conflict => {
                    push_conflict(&mut self.conflicts, source_change.clone(), target_change);
                }
                AtPath::GivesWay => {}
                AtPath::Stands(change) => {
                    if self
                        .changes
                        .last()
                        .is_none_or(|last| last.path() != change.path())
                    {
                        self.changes.push(change);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Settles the source change at `index` with `target`, the target's change at the path a move put
/// one of the two at. A target change of the same node gives way to the source's. Any other
/// settles as [`settle_at_path`] settles it. Marks a source change that gives way in
/// `source_gone`.
async fn settle_moved(
    sources: &mut [NodeChange],
    source_gone: &mut [bool],
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
    index: usize,
    target: &NodeChange,
    include_same: bool,
    link_settlement: LinkSettlement,
) -> Result<(), StateError> {
    if source_gone[index] || holds_node(target, &sources[index]) {
        return Ok(());
    }
    match settle_at_path(&sources[index], target, include_same, link_settlement).await? {
        AtPath::Conflict => {
            push_conflict(conflicts, sources[index].clone(), target.clone());
            source_gone[index] = true;
        }
        AtPath::GivesWay => source_gone[index] = true,
        AtPath::Stands(change) => sources[index] = change,
    }
    Ok(())
}

/// Pairs what the two sides of a 3-way diff made of one node where either leaves it at another
/// path, which the join by path does not reach: a move, or a node below a directory a move renamed.
///
/// `sources` are the source's changes, `targets` the target's that leave their node where it
/// stood, `target_moves` the target's that leave it elsewhere, and `renamed_alike` the target's
/// renames of directories that the join took as one with the source's. None of the target's moves
/// is emitted, since the target holds them already. A change one side made to a node the other
/// moved follows the node:
///
/// - Where one side moves a file and the other edits it, the edit stands where the move put the
///   file, and a move that leaves the content as it was carries the other side's content.
/// - Where both sides change a file's content, where one side moves a node and the other deletes
///   or replaces it, and where the two move it to different paths, the pair conflicts. A change of
///   a file's mode conflicts with none: the file takes the mode [`change::merged_mode`]
///   gives it. Two moves of a node to one place in the merged tree are one move, however each side
///   spells the directories above it.
/// - The target's changes below a directory the source moves travel with the directory, and the
///   source's changes below one the target moves are put where the target put it. A walk reports a
///   directory as moved where a rename changes only its case; a directory moved to another name
///   reaches the diff as a delete and an add, and the files below it as moves.
/// - A change of a node below a directory such a rename moved is a change of the node where the
///   rename put it, not a move of it. It pairs with the other side's change of the node as an edit
///   does. A source change below the target's renames, and one that follows a target move, stands
///   where the merged tree holds the node: each directory above it named as the side that renames
///   it names it ([`DirectoryRenames`]).
/// - A change put at another path is checked against the other side's change at that path,
///   spelled as that side's tree spells it, as the join checks the two sides' changes at one path.
///
/// `target` is the target revision's tree and its repository, in which
/// [`MovePairing::take_directory_deletes_from_target`] looks up the node of each directory delete
/// it takes from the target.
#[allow(clippy::too_many_arguments)]
async fn pair_moved_nodes(
    sources: &mut Vec<NodeChange>,
    targets: &mut Vec<NodeChange>,
    target_moves: Vec<NodeChange>,
    renamed_alike: Vec<NodeChange>,
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
    target: (&Arc<RepositoryContext>, &Arc<State>),
    include_same: bool,
    link_settlement: LinkSettlement,
) -> Result<(), StateError> {
    if target_moves.is_empty()
        && renamed_alike.is_empty()
        && !sources
            .iter()
            .any(|change| change.relocated_from().is_some())
    {
        return Ok(());
    }
    let mut pairing = MovePairing::new(
        sources,
        targets,
        target_moves,
        renamed_alike,
        conflicts,
        include_same,
        link_settlement,
    );
    pairing.pair_source_moves().await?;
    pairing.carry_target_changes().await?;
    let mut retargeted = pairing.pair_target_moves().await?;
    pairing.take_directory_deletes_from_target(target).await?;
    pairing.follow_target_directory_moves(&mut retargeted);
    pairing.check_retargeted(retargeted).await?;
    pairing.finish();
    Ok(())
}

/// The two sides' changes [`pair_moved_nodes`] pairs, sorted by path, the target's moves, sorted by
/// the path each leaves, which of them a pairing has used up, whether the diff lists the changes
/// the two sides make alike, and the two sides' renames of directories, where either side renames
/// one. The renames are boxed, which keeps them out of the future of every diff that pairs moves.
struct MovePairing<'a> {
    sources: &'a mut Vec<NodeChange>,
    targets: &'a mut Vec<NodeChange>,
    target_moves: Vec<NodeChange>,
    conflicts: &'a mut Vec<(NodeChange, NodeChange)>,
    source_gone: Vec<bool>,
    target_gone: Vec<bool>,
    target_move_paired: Vec<bool>,
    include_same: bool,
    link_settlement: LinkSettlement,
    renames: Option<Box<DirectoryRenames>>,
}

impl<'a> MovePairing<'a> {
    fn new(
        sources: &'a mut Vec<NodeChange>,
        targets: &'a mut Vec<NodeChange>,
        mut target_moves: Vec<NodeChange>,
        renamed_alike: Vec<NodeChange>,
        conflicts: &'a mut Vec<(NodeChange, NodeChange)>,
        include_same: bool,
        link_settlement: LinkSettlement,
    ) -> Self {
        change::sort_by_path(sources);
        change::sort_by_path(targets);
        target_moves
            .sort_unstable_by(|lhs, rhs| relocation_source(lhs).cmp(relocation_source(rhs)));
        MovePairing {
            source_gone: vec![false; sources.len()],
            target_gone: vec![false; targets.len()],
            target_move_paired: vec![false; target_moves.len()],
            renames: DirectoryRenames::of(sources, targets, &target_moves, renamed_alike),
            sources,
            targets,
            target_moves,
            conflicts,
            include_same,
            link_settlement,
        }
    }

    /// The two sides' renames of directories.
    fn renames(&self) -> &DirectoryRenames {
        self.renames.as_deref().unwrap_or(&NO_RENAMES)
    }

    /// `path` spelled as `spelling` asks through the two sides' renames of directories, or `None`
    /// where it is spelled so already or has no merged spelling.
    fn spell(&self, path: &RelativePath, spelling: Spelling) -> Option<RelativePath> {
        self.renames()
            .spell(self.sources, &self.target_moves, path, spelling)
            .ok()
            .flatten()
    }

    /// Whether a directory above `path` has a rename that conflicts.
    fn conflicts_above(&self, path: &RelativePath) -> bool {
        self.renames()
            .conflicts_above(self.sources, &self.target_moves, path)
    }

    /// The index among `changes`, sorted by path, of the change at `path` as `spelling` spells it
    /// through the two sides' renames of directories, as [`DirectoryRenames::find_spelled`] finds
    /// it.
    fn find(
        &self,
        changes: &[NodeChange],
        path: &RelativePath,
        spelling: Spelling,
    ) -> Option<usize> {
        self.renames()
            .find_spelled(self.sources, &self.target_moves, changes, path, spelling)
    }

    /// Pairs each source change that leaves its node at another path with what the target made of
    /// the node at the path it stood at, and marks the renames of directories that conflict.
    ///
    /// - A target change of the node where it stood, or where a rename of a directory above it
    ///   carried it, settles with the source's as [`settle_with_target_change`] settles the two.
    ///   Where either stands below a directory whose rename conflicts, the two conflict instead,
    ///   as the merged tree spells the directory neither way.
    /// - A target move of the node elsewhere conflicts with a source move of it, unless the two
    ///   put it at one place in the merged tree: the same move on both sides, which settles as the
    ///   join settles it.
    /// - A source change a rename carried, against a target move, is left to
    ///   [`Self::pair_target_moves`].
    async fn pair_source_moves(&mut self) -> Result<(), StateError> {
        for index in 0..self.sources.len() {
            let from = relocation_source(&self.sources[index]);
            if from.is_empty() {
                continue;
            }
            let settled = if let Ok(other) = self
                .target_moves
                .binary_search_by(|target| relocation_source(target).cmp(from))
            {
                let (source, target) = (&self.sources[index], &self.target_moves[other]);
                if !is_carried(target) && is_carried(source) {
                    continue;
                }
                self.target_move_paired[other] = true;
                if is_carried(target) {
                    if self.conflicts_above(source.path()) || self.conflicts_above(target.path()) {
                        push_conflict(self.conflicts, source.clone(), target.clone());
                        Settled::Conflict
                    } else {
                        let target = &self.target_moves[other];
                        settle_with_target_change(
                            &mut self.sources[index],
                            target,
                            self.conflicts,
                            self.link_settlement,
                        )
                        .await?
                    }
                } else if moves_to_one_place(source, target) {
                    self.settle_same_move(index, other).await?
                } else {
                    push_conflict(self.conflicts, source.clone(), target.clone());
                    if let Some(renames) = self.renames.as_deref_mut() {
                        renames.mark_target_conflict(&self.target_moves, other);
                    }
                    Settled::Conflict
                }
            } else if let Ok(other) = index_at(self.targets, from) {
                self.target_gone[other] = true;
                settle_with_target_change(
                    &mut self.sources[index],
                    &self.targets[other],
                    self.conflicts,
                    self.link_settlement,
                )
                .await?
            } else {
                Settled::Stands
            };
            self.source_gone[index] = !matches!(settled, Settled::Stands);
            if matches!(settled, Settled::Conflict)
                && let Some(renames) = self.renames.as_deref_mut()
            {
                renames.mark_source_conflict(self.sources, index);
            }
        }
        Ok(())
    }

    /// Settles the source's change at `index` with the target's move at `other`, which put one node
    /// at one place in the merged tree, as the join settles a move both sides make: the two
    /// conflict where both edit the file, and otherwise what is left of the source's change is what
    /// [`onto_target_move`] leaves, standing where the source's change stands, so the source's
    /// changes keep their order by path, and the target's move's other half is taken up.
    async fn settle_same_move(
        &mut self,
        index: usize,
        other: usize,
    ) -> Result<Settled, StateError> {
        let (source, target) = (&self.sources[index], &self.target_moves[other]);
        if edits_both(source, target, self.link_settlement).await? {
            push_conflict(self.conflicts, source.clone(), target.clone());
            return Ok(Settled::Conflict);
        }
        let left =
            onto_target_move(source, target, self.include_same, self.link_settlement).await?;
        self.take_move_half(other);
        Ok(match left {
            Some(change) => {
                self.sources[index] = change;
                Settled::Stands
            }
            None => Settled::GivesWay,
        })
    }

    /// Takes up the target's change where the target's move at `index` put its node, the move's
    /// other half, which the target holds already.
    fn take_move_half(&mut self, index: usize) {
        if let Ok(half) = index_at(self.targets, self.target_moves[index].path().as_str()) {
            self.target_gone[half] = true;
        }
    }

    /// Puts each target change below a directory the source moves, found ignoring case, where the
    /// source's tree spells it, through the renames of both sides, and settles it with the source's
    /// change at that path as [`settle_moved`] does. The target's change is not emitted, since the
    /// target holds it, and is copied only where it lands on a source change.
    async fn carry_target_changes(&mut self) -> Result<(), StateError> {
        for index in 0..self.sources.len() {
            let source = &self.sources[index];
            if self.source_gone[index] || !source.to.flags.is_directory() {
                continue;
            }
            let Some(from) = source.relocated_from() else {
                continue;
            };
            let below = self
                .renames()
                .targets_below(self.targets, from.as_lowercase_str());
            for position in below {
                let other = self.renames().targets[position];
                if self.target_gone[other] {
                    continue;
                }
                self.target_gone[other] = true;
                let Some((at, target)) = self.landing(other) else {
                    continue;
                };
                settle_moved(
                    self.sources,
                    &mut self.source_gone,
                    self.conflicts,
                    at,
                    &target,
                    self.include_same,
                    self.link_settlement,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Where the target's change at `other` lands among the source's changes: the index of the
    /// source's change at the path the source's tree spells it at, and the target's change put
    /// there. `None` where the source changed nothing there.
    fn landing(&self, other: usize) -> Option<(usize, NodeChange)> {
        let target = &self.targets[other];
        let landed = self.spell(target.path(), Spelling::Source);
        let at = index_at(
            self.sources,
            landed.as_ref().unwrap_or(target.path()).as_str(),
        )
        .ok()?;
        let mut moved = target.clone();
        for side in [&mut moved.from, &mut moved.to] {
            let spelled = if side.mapping.path == *target.path() {
                landed.clone()
            } else {
                self.spell(&side.mapping.path, Spelling::Source)
            };
            if let Some(path) = spelled {
                side.mapping.path = path;
            }
        }
        Some((at, moved))
    }

    /// Pairs each target move the source did not make as well with the source's change of the
    /// node: at the path the node stood at, or where a rename of a directory above it carried it.
    /// Answers the indices of the source changes put at another path, which move once every pair
    /// is found, as finding one reads the sources by path.
    ///
    /// - A change that only replaces the file's ID ([`is_file_id_only_churn`]) gives way to the
    ///   move.
    /// - A delete, a replacement, and an edit of a file the target edits too conflict with the
    ///   move, a delete where the move put the node. The source's changes below a directory it
    ///   deletes wait for that conflict. A delete or a replacement of a file whose mode
    ///   alone the target changes, where a rename of a directory above it carried it, wins
    ///   instead, and follows to where the target holds the file.
    /// - Where the move leaves the content as it was, where the source's change gives the file
    ///   another mode, or where the diff lists the changes the two sides make alike, the
    ///   source's change follows the move, as [`Self::follow_destination`] says where to, or
    ///   conflicts with it. A change of a file that follows takes the content the move left where
    ///   it holds no edit of its own and is no other file, and the mode [`change::merged_mode`]
    ///   gives the file. The target's change where the move put the node, the move's other half,
    ///   goes with the change that follows.
    /// - Any other source change gives way to the move.
    async fn pair_target_moves(&mut self) -> Result<Vec<usize>, StateError> {
        if self.target_moves.is_empty() {
            return Ok(Vec::new());
        }
        let carried = relocated_indices(self.sources, is_carried);
        let mut followed = Vec::new();
        for index in 0..self.target_moves.len() {
            if self.target_move_paired[index] {
                continue;
            }
            let target = &self.target_moves[index];
            let from = relocation_source(target);
            let other = match index_at(self.sources, from) {
                Ok(other) if self.sources[other].relocated_from().is_none() => other,
                Ok(_) => continue,
                Err(_) => match carried
                    .binary_search_by(|&source| relocation_source(&self.sources[source]).cmp(from))
                {
                    Ok(found) => carried[found],
                    Err(_) => continue,
                },
            };
            let source = &self.sources[other];
            if self.source_gone[other] {
                continue;
            }
            if is_file_id_only_churn(source) {
                self.source_gone[other] = true;
            } else if (source.action == FileAction::Delete || replaces(source))
                && changes_mode_alone(target)
            {
                followed.push((other, index, target.path().clone()));
            } else if source.action == FileAction::Delete {
                let mut source = source.clone();
                on_target(&mut source, ChangeSide::From, &target.to, target.path());
                source.to.mapping.path = target.path().clone();
                push_conflict(self.conflicts, source, target.clone());
                let below = indices_below(self.sources, self.sources[other].path().as_str());
                self.source_gone[other] = true;
                self.source_gone[below].fill(true);
            } else if replaces(source) || edits_both(source, target, self.link_settlement).await? {
                push_conflict(self.conflicts, source.clone(), target.clone());
                self.source_gone[other] = true;
            } else if self.include_same
                || target.from.address.hash == target.to.address.hash
                || (source.changes_mode() && change::merged_mode(source, target).is_some())
            {
                if let Some(destination) = self.follow_destination(other, index) {
                    followed.push((other, index, destination));
                } else {
                    let (source, target) = (&self.sources[other], &self.target_moves[index]);
                    push_conflict(self.conflicts, source.clone(), target.clone());
                    self.source_gone[other] = true;
                }
            } else {
                self.source_gone[other] = true;
            }
        }
        Ok(followed
            .into_iter()
            .map(|(other, index, destination)| {
                let target = &self.target_moves[index];
                let source = &mut self.sources[other];
                let mode = change::merged_mode(source, target);
                let takes_content = !edits(source)
                    && !replaces(source)
                    && source.to.flags.contains(NodeFlags::File);
                onto_target_node(source, target, &destination, takes_content, mode);
                self.take_move_half(index);
                other
            })
            .collect())
    }

    /// Where the source change at `other` follows the target move at `index` to: the move's
    /// destination as the merged tree spells it. `None` where the two conflict instead: where the
    /// source changed the destination as well, with another change than this one, as an edit at
    /// both ends of a move does, and where the source's change or the destination stands below a
    /// directory whose rename conflicts, which leaves it no merged spelling.
    fn follow_destination(&self, other: usize, index: usize) -> Option<RelativePath> {
        let moved_to = self.target_moves[index].path();
        if self.conflicts_above(self.sources[other].path()) || self.conflicts_above(moved_to) {
            return None;
        }
        if self
            .find(self.sources, moved_to, Spelling::Source)
            .is_some_and(|at| at != other)
        {
            return None;
        }
        Some(
            self.spell(moved_to, Spelling::Merged)
                .unwrap_or_else(|| moved_to.clone()),
        )
    }

    /// Takes the `from` side of each directory the source deletes from `target`, the target's
    /// tree, which the working tree holds, where a pairing used up a target change below it, such
    /// as an edit of a file the source moves out of it. The side names the node `target` holds at
    /// the directory's path, in the revision that numbers it, as a directory the target deletes and
    /// adds again is another node. A directory `target` does not hold keeps its side. The pass of
    /// lookups is boxed once it finds such a delete, a cold path: few diffs hold one, and the rest
    /// allocate nothing.
    async fn take_directory_deletes_from_target(
        &mut self,
        (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    ) -> Result<(), StateError> {
        let Some(first) =
            (0..self.sources.len()).find(|&index| self.takes_delete_from_target(index))
        else {
            return Ok(());
        };
        Box::pin(async move {
            for index in first..self.sources.len() {
                if !self.takes_delete_from_target(index) {
                    continue;
                }
                let Some(held) = state
                    .locate_held_node_below_if_present(
                        repository.clone(),
                        ROOT_NODE,
                        self.sources[index].path().as_str(),
                    )
                    .await?
                else {
                    continue;
                };
                let source = &mut self.sources[index];
                let (node, (held_repository, held_state)) = held.into_parts();
                source.from.mapping.repository = held_repository;
                source.from.mapping.state = held_state;
                source.from.mapping.node = node;
                source.flags |= change::Flags::FromTarget;
            }
            Ok::<(), StateError>(())
        })
        .await
    }

    /// Whether the source change at `index` is a directory delete whose `from` side
    /// [`Self::take_directory_deletes_from_target`] takes from the target: one a pairing has not
    /// used up, with a target change below it a pairing has.
    fn takes_delete_from_target(&self, index: usize) -> bool {
        let source = &self.sources[index];
        source.action == FileAction::Delete
            && source.from.flags.is_directory()
            && !self.source_gone[index]
            && indices_below(self.targets, source.path().as_str())
                .any(|other| self.target_gone[other])
    }

    /// Spells both sides of each source change through both sides' renames of directories, where
    /// the target renames one, alone or alike with the source: the side the node stood at as the
    /// target's tree spells it, and the side it stands at as the merged tree does, where it has a
    /// merged spelling. Where the source renames no directory, the two spellings of one path are
    /// one, which is built once. Adds to `retargeted` the source changes whose own path that moves,
    /// and those below a directory whose rename conflicts, which the target's tree may spell
    /// otherwise.
    fn follow_target_directory_moves(&mut self, retargeted: &mut Vec<usize>) {
        if self.renames().target.is_empty() && self.renames().alike.is_empty() {
            return;
        }
        for index in 0..self.sources.len() {
            if self.source_gone[index] {
                continue;
            }
            let source = &self.sources[index];
            let from = self.spell(&source.from.mapping.path, Spelling::Target);
            let (to, waits) = if self.renames().source.is_empty()
                && source.to.mapping.path == source.from.mapping.path
            {
                (from.clone(), false)
            } else {
                match self.renames().spell(
                    self.sources,
                    &self.target_moves,
                    &source.to.mapping.path,
                    Spelling::Merged,
                ) {
                    Ok(to) => (to, false),
                    Err(ConflictedRename) => (None, true),
                }
            };
            let moved = if source.action == FileAction::Delete {
                from.is_some()
            } else {
                to.is_some() || waits
            };
            if moved {
                retargeted.push(index);
            }
            let source = &mut self.sources[index];
            if let Some(from) = from {
                source.from.mapping.path = from;
            }
            if let Some(to) = to {
                source.to.mapping.path = to;
            }
        }
    }

    /// Settles each source change put at another path with the target's change where the target's
    /// tree spells that path, as [`settle_moved`] does.
    async fn check_retargeted(&mut self, retargeted: Vec<usize>) -> Result<(), StateError> {
        for index in retargeted {
            if self.source_gone[index] {
                continue;
            }
            let Some(other) = self.target_at(index) else {
                continue;
            };
            if self.target_gone[other] {
                continue;
            }
            self.target_gone[other] = true;
            settle_moved(
                self.sources,
                &mut self.source_gone,
                self.conflicts,
                index,
                &self.targets[other],
                self.include_same,
                self.link_settlement,
            )
            .await?;
        }
        Ok(())
    }

    /// The index of the target's change, among those that leave their node where it stood, at the
    /// path of the source's change at `index` as the target's tree spells it.
    fn target_at(&self, index: usize) -> Option<usize> {
        self.find(self.targets, self.sources[index].path(), Spelling::Target)
    }

    /// Drops the changes a pairing used up.
    fn finish(self) {
        let mut index = 0;
        self.sources.retain(|_| {
            index += 1;
            !self.source_gone[index - 1]
        });
        let mut index = 0;
        self.targets.retain(|_| {
            index += 1;
            !self.target_gone[index - 1]
        });
    }
}

/// `Vec`-returning drain over streaming `diff3`. Exists so callers
/// that need the whole set materialised (filesystem diff, merge, capi,
/// CLI, legacy handlers) keep the historical `DiffResult` contract.
pub async fn diff3_collect(
    repository: Arc<RepositoryContext>,
    base: Hash,
    source: Hash,
    target: Hash,
    path: Option<RelativePath>,
    include_same: bool,
) -> Result<DiffResult, StateError> {
    let (summary, items) = crate::util::collect_stream::collect_stream_with_summary(|tx| {
        diff3(repository, base, source, target, path, include_same, tx)
    })
    .await?;
    Ok(diff_result_from_summary_and_items(
        summary,
        items,
        &mut Dropped,
    ))
}

/// [`diff3_collect`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub fn diff3_collect_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    base: Hash,
    source: Hash,
    target: Hash,
    path: Option<RelativePath>,
    include_same: bool,
) -> impl Future<Output = Result<DiffResult, StateError>> + Send + 'static {
    diff3_collect(repository, base, source, target, path, include_same)
}

/// Keeps none of the changes it is extended with: what a collected 3-way diff keeps of the source
/// side of each conflict its auto-resolve resolved, for a caller that reads none of them.
pub(crate) struct Dropped;

impl Extend<NodeChange> for Dropped {
    fn extend<T: IntoIterator<Item = NodeChange>>(&mut self, _changes: T) {}
}

/// Re-assemble a `DiffResult` from a drained streaming `diff3` output, each
/// auto-resolved conflict as the change it resolves to, its source-side change
/// added to `resolved_sources` in the order of the changes. Used by both
/// `revision::diff3_collect` and `branch::diff3_collect` after
/// `collect_stream_with_summary` returns.
pub(crate) fn diff_result_from_summary_and_items(
    summary: Diff3Summary,
    items: Vec<DiffItem>,
    resolved_sources: &mut impl Extend<NodeChange>,
) -> DiffResult {
    let mut diff = DiffResult {
        base: summary.base,
        source: summary.source,
        target: summary.target,
        ..DiffResult::default()
    };
    for item in items {
        match item {
            DiffItem::Change(c) => diff.changes.push(c),
            DiffItem::Conflict(pair) => diff.conflicts.push(*pair),
            DiffItem::CarriedFolder(carried) => diff.carried_folders.push(*carried),
            DiffItem::Resolved(pair) => {
                let (source, resolved) = *pair;
                resolved_sources.extend(Some(source));
                diff.changes.push(resolved);
            }
        }
    }
    diff
}

/// Whether the last change the source side made to the file of `source_conflict` was merged into
/// the target side: the revision that made it is in the history of the last revision the target
/// side merged the file from.
///
/// Numbers alone cannot answer. A revision is numbered above its parents, so one numbered above
/// the merged revision is not in its history, but revisions committed on diverged histories of
/// one branch have the same numbers without either holding the other.
#[lore_macro::test_pub]
async fn is_last_change_merged(
    source_conflict: NodeChange,
    source_branch: BranchId,
    target_conflict: NodeChange,
    target_branch: BranchId,
    state_branch_point: Arc<State>,
    deletions: &deletions::Deletions,
    merged: &MergedHistories,
) -> Result<bool, StateError> {
    lore_debug!(
        "{} find last modified source revision",
        source_conflict.path().as_str()
    );
    let (last_source_modified_revision, last_source_modified_revision_number) =
        find_last_modified_revision(&source_conflict, state_branch_point.clone(), deletions)
            .await?;
    lore_debug!(
        "{} last modified source {} revision {} -> {}",
        source_conflict.path().as_str(),
        source_branch,
        last_source_modified_revision,
        last_source_modified_revision_number,
    );

    lore_debug!(
        "{} find last merged source {} -> target {} revision",
        source_conflict.path().as_str(),
        source_branch,
        target_branch,
    );
    if let Some((last_merged_from_source_revision, last_merged_from_source_revision_number)) =
        find_last_merged_revision(
            &target_conflict,
            source_branch,
            target_branch,
            state_branch_point.clone(),
            deletions,
        )
        .await?
    {
        lore_debug!(
            "{} last merged from source {} into target {} revision {} -> {}",
            source_conflict.path().as_str(),
            source_branch,
            target_branch,
            last_merged_from_source_revision,
            last_merged_from_source_revision_number,
        );

        if last_source_modified_revision_number <= last_merged_from_source_revision_number
            && merged
                .holds(
                    &target_conflict.to.mapping.repository,
                    last_merged_from_source_revision,
                    last_source_modified_revision,
                )
                .await?
        {
            lore_debug!(
                "Final change check for {} is MERGED - last source merged revision {}, last source modified revision {}",
                source_conflict.path().as_str(),
                last_merged_from_source_revision_number,
                last_source_modified_revision_number,
            );
            Ok(true)
        } else {
            lore_debug!(
                "Final change merge check for {} is UNMERGED - last source merged revision {}, last source modified revision {}",
                source_conflict.path().as_str(),
                last_merged_from_source_revision_number,
                last_source_modified_revision_number,
            );
            Ok(false)
        }
    } else {
        lore_debug!(
            "Final change merge check for {} is UNMERGED - no merged revision found",
            source_conflict.path().as_str()
        );
        Ok(false)
    }
}

/// The revision of the side of `change` that last modified its file, and its number.
///
/// A file the side deleted was last modified by the revision that deleted it, found on the side's
/// history line ([`deletions::Deletions::last_held`]) down to `state_branch_point`. Where the line
/// holds the file in no revision from there up, the branch point answers.
///
/// A live file is answered by [`last_modified::last_modified_revision_given`]: a delta that fails
/// to read counts as not changing the file, and a file metadata block that fails to read answers
/// the side's own revision.
async fn find_last_modified_revision(
    change: &NodeChange,
    state_branch_point: Arc<State>,
    deletions: &deletions::Deletions,
) -> Result<(Hash, u64), StateError> {
    if !change.to.mapping.node.is_valid_node_id() {
        let bound = state_branch_point.revision_number();
        let last_held = deletions.last_held(
            &change.to.mapping.repository,
            &change.to.mapping.state,
            change.path().as_str(),
        )?;
        if let Some(last_held) = last_held
            && last_held.held_number >= bound
        {
            lore_debug!(
                "Last modified {} in revision {} - {}, which deleted it",
                change.path().as_str(),
                last_held.removed_in,
                last_held.removed_in_number
            );
            return Ok((last_held.removed_in, last_held.removed_in_number));
        }

        lore_debug!(
            "Did not find node {} last modified, using branch point revision {} - {}",
            change.path().as_str(),
            state_branch_point.revision(),
            state_branch_point.revision_number()
        );

        return Ok((
            state_branch_point.revision(),
            state_branch_point.revision_number(),
        ));
    };

    let state = &change.to.mapping.state;
    let here = match state
        .node_change(change.to.mapping.repository.clone(), change.to.mapping.node)
        .await
    {
        Ok(Some(delta)) => last_modified::Here::of(&delta),
        _ => last_modified::Here::Unchanged,
    };
    let Some(revision) = last_change_of_node(change, here).await else {
        lore_warn!(
            "Failed to deserialize file metadata block when searching history for {}",
            change.path().as_str()
        );
        return Ok((state.revision(), state.revision_number()));
    };
    if revision == state.revision() {
        return Ok((revision, state.revision_number()));
    }
    let Ok(state_modified) =
        State::deserialize(change.to.mapping.repository.clone(), revision).await
    else {
        lore_warn!(
            "Failed to deserialize last modified state when searching history for {}",
            change.path().as_str()
        );
        return Ok((state.revision(), state.revision_number()));
    };
    lore_debug!(
        "{} found last modified revision {} -> {}",
        change.path().as_str(),
        state_modified.revision_number(),
        state_modified.revision()
    );
    Ok((state_modified.revision(), state_modified.revision_number()))
}

/// The revision that last changed the node `change` leaves on its side, as
/// [`last_modified::last_modified_revision_given`] finds it from `here`, what the side's delta
/// records for the node; `None` where the side's file history cannot be read.
async fn last_change_of_node(change: &NodeChange, here: last_modified::Here) -> Option<Hash> {
    let side = &change.to.mapping;
    last_modified::last_modified_revision_given(&side.repository, &side.state, side.node, here)
        .await
        .ok()
        .map(|last| last.revision)
}

/// Drops from `changes` each change of a file's ID alone that [`kept_file_ids`] finds a merge kept.
/// Only the reads are boxed: a cold path, run only where a side replaced a file's ID.
async fn drop_kept_file_ids(changes: &mut Vec<NodeChange>) -> Result<(), StateError> {
    if !changes.iter().any(is_file_id_only_churn) {
        return Ok(());
    }
    let kept = Box::pin(kept_file_ids(changes.len(), |index| &changes[index])).await?;
    let mut kept = kept.into_iter();
    changes.retain(|_| !kept.next().unwrap_or(false));
    Ok(())
}

/// For each of the `count` changes `change_at` gives, whether it changes a file's ID alone and the
/// revision that last changed the side's file is in the history of the revision it starts from.
#[lore_macro::test_pub]
async fn kept_file_ids<'a>(
    count: usize,
    change_at: impl Fn(usize) -> &'a NodeChange,
) -> Result<Vec<bool>, StateError> {
    let mut kept = vec![false; count];
    let mut churn: Vec<usize> = (0..count)
        .filter(|&index| is_file_id_only_churn(change_at(index)))
        .collect();
    churn.sort_unstable_by_key(|&index| change_at(index).to.mapping.node);
    let mut answers: HashMap<(Hash, Hash), bool> = HashMap::new();
    let mut bases: Vec<BaseHistory> = Vec::new();
    let mut changed = ChangedNodes::default();
    let mut resident = ResidentBlock::default();
    let mut unreadable = 0usize;
    let cancellation = CancellationCheck::current();
    for index in churn {
        cancellation.check()?;
        let change = change_at(index);
        let side = &change.to.mapping;
        let here = changed.of(side).await?;
        if here == last_modified::Here::Unchanged {
            resident
                .of(&side.repository, &side.state, side.node)
                .await
                .ok();
        }
        let revision = if let Some(revision) = last_change_of_node(change, here).await {
            revision
        } else {
            unreadable += 1;
            side.state.revision()
        };
        if revision.is_zero() {
            continue;
        }
        let base = &change.from.mapping;
        let history = if let Some(found) = bases
            .iter()
            .position(|history| history.revision == base.state.revision())
        {
            found
        } else {
            bases.push(BaseHistory::new(
                base.repository.clone(),
                &base.state,
                cancellation.clone(),
            ));
            bases.len() - 1
        };
        let key = (base.state.revision(), revision);
        kept[index] = if let Some(&answer) = answers.get(&key) {
            answer
        } else {
            let answer = held_before_replacement(change, revision, &mut changed).await
                || bases[history].holds(revision).await?;
            answers.insert(key, answer);
            answer
        };
    }
    drop(resident);
    if unreadable > 0 {
        lore_warn!(
            "Failed to read the file history of {unreadable} files whose file ID alone changed; \
             they count as changed"
        );
    }
    Ok(kept)
}

/// The states of revisions a caller reads more than once, each read from the store once and held
/// while the caller holds them.
#[lore_macro::test_pub]
#[derive(Default)]
pub(crate) struct HeldStates(HashMap<Hash, Arc<State>>);

impl HeldStates {
    /// The state of `revision`, read where it isn't held.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn get<'a>(
        &'a mut self,
        repository: &'a Arc<RepositoryContext>,
        revision: Hash,
    ) -> impl Future<Output = Result<Arc<State>, StateError>> + Send + 'a {
        async move {
            if let Some(state) = self.0.get(&revision) {
                return Ok(state.clone());
            }
            let state = State::deserialize(repository.clone(), revision).await?;
            self.0.insert(revision, state.clone());
            Ok(state)
        }
    }

    /// The states of two distinct `revisions`, as [`get`](Self::get) answers each, with the reads
    /// of those not held in flight at once.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn get_both<'a>(
        &'a mut self,
        repository: &'a Arc<RepositoryContext>,
        revisions: [Hash; 2],
    ) -> impl Future<Output = [Result<Arc<State>, StateError>; 2]> + Send + 'a {
        async move {
            let read = |revision: Hash| {
                let held = self.0.get(&revision).cloned();
                async move {
                    match held {
                        Some(state) => Ok(state),
                        None => State::deserialize(repository.clone(), revision).await,
                    }
                }
            };
            let (first, second) = tokio::join!(read(revisions[0]), read(revisions[1]));
            for (revision, result) in revisions.iter().zip([&first, &second]) {
                if let Ok(state) = result {
                    self.0.entry(*revision).or_insert_with(|| state.clone());
                }
            }
            [first, second]
        }
    }

    /// Drops every state held.
    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// How many states are held.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// What the questions of one diff read: the nodes each revision's delta changes
/// ([`last_modified::DeltaNodes`]), and the revisions and blocks [`held_before_replacement`] reads.
#[lore_macro::test_pub]
#[derive(Default)]
struct ChangedNodes {
    deltas: Vec<(Hash, last_modified::DeltaNodes)>,
    states: HeldStates,
    base_block: ResidentBlock,
    held_block: ResidentBlock,
}

/// The file metadata block last read of one revision, held for the reads after it, which come in
/// node order: a state keeps a block only while something holds it.
#[lore_macro::test_pub]
#[derive(Default)]
struct ResidentBlock(Option<(Hash, usize, Arc<NodeFileMetadataBlock>)>);

impl ResidentBlock {
    /// The block of `state` that holds `node`, read where it is not the block held.
    async fn of(
        &mut self,
        repository: &Arc<RepositoryContext>,
        state: &State,
        node: NodeID,
    ) -> Result<Arc<NodeFileMetadataBlock>, StateError> {
        let index = NodeFileMetadataBlock::index(node);
        if let Some((revision, held_at, block)) = &self.0
            && *revision == state.revision()
            && *held_at == index
        {
            return Ok(block.clone());
        }
        let block = state.block_file_metadata(repository.clone(), index).await?;
        self.0 = Some((state.revision(), index, block.clone()));
        Ok(block)
    }
}

impl ChangedNodes {
    /// What the delta of the revision of `mapping` records for its node.
    async fn of(
        &mut self,
        mapping: &state::NodeMapping,
    ) -> Result<last_modified::Here, StateError> {
        let revision = mapping.state.revision();
        let at = if let Some(found) = self.deltas.iter().position(|(held, _)| *held == revision) {
            found
        } else {
            let delta = last_modified::DeltaNodes::of(&mapping.repository, &mapping.state).await?;
            self.deltas.push((revision, delta));
            self.deltas.len() - 1
        };
        Ok(self.deltas[at].1.here(mapping.node))
    }
}

/// The most revisions [`held_before_replacement`] steps back from the one that added the base's
/// file to find the base's line holding the file it replaced.
#[lore_macro::test_pub]
const REPLACED_LOOKBACK: usize = 16;

/// Whether the base's line held the side's file at its path before adding its own, with a file
/// history naming `revision`, which is then in the base's history; `false` defers to the walk.
#[lore_macro::test_pub]
async fn held_before_replacement(
    change: &NodeChange,
    revision: Hash,
    changed: &mut ChangedNodes,
) -> bool {
    let base = &change.from.mapping;
    let repository = &base.repository;
    let added = match changed.of(base).await {
        Ok(last_modified::Here::Changed { added: true }) => base.state.revision(),
        Ok(last_modified::Here::Unchanged) => {
            let Ok(block) = changed
                .base_block
                .of(repository, &base.state, base.node)
                .await
            else {
                return false;
            };
            let history = block.node(NodeFileMetadata::index(base.node));
            if !added_without_merge(history.action[0], history.flags[0]) {
                return false;
            }
            history.revision[0]
        }
        _ => return false,
    };
    let Ok(added) = changed.states.get(repository, added).await else {
        return false;
    };
    let mut below = added.parent_self();
    for _ in 0..REPLACED_LOOKBACK {
        if below.is_zero() {
            return false;
        }
        let Ok(state) = changed.states.get(repository, below).await else {
            return false;
        };
        let found = match state
            .locate_node(repository.clone(), base.path.as_str())
            .await
        {
            Ok(found) if found.is_valid() => found,
            Ok(_) => {
                below = state.parent_self();
                continue;
            }
            Err(err) if err.is_node_not_found() => {
                below = state.parent_self();
                continue;
            }
            Err(_) => return false,
        };
        let Some(node) = found.own_node() else {
            return false;
        };
        return held_names(changed, &state, base, node, change, revision).await;
    }
    false
}

/// Whether the file at `node` of `state` is the side's file of `change`, and `revision` is `state`
/// where its delta changed the file, or a revision its file history names.
#[lore_macro::test_pub]
async fn held_names(
    changed: &mut ChangedNodes,
    state: &Arc<State>,
    base: &state::NodeMapping,
    node: NodeID,
    change: &NodeChange,
    revision: Hash,
) -> bool {
    let repository = &base.repository;
    let Ok(held) = state.node(repository.clone(), node).await else {
        return false;
    };
    if held.address.context != change.to.address.context {
        return false;
    }
    if revision == state.revision() {
        let mapping = state::NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: base.path.clone(),
            node,
        };
        if matches!(
            changed.of(&mapping).await,
            Ok(last_modified::Here::Changed { .. })
        ) {
            return true;
        }
    }
    let Ok(block) = changed.held_block.of(repository, state, node).await else {
        return false;
    };
    block
        .read()
        .node(NodeFileMetadata::index(node))
        .revision
        .contains(&revision)
}

/// The histories of the revisions a 3-way diff finds merged, each kept across the diff's conflicts,
/// which mostly name the same few merges.
#[lore_macro::test_pub]
#[derive(Default)]
struct MergedHistories(parking_lot::Mutex<HashMap<(RepositoryId, Hash), BaseHistory>>);

impl MergedHistories {
    /// Whether `revision` is `merged` or in its history.
    #[lore_macro::test_pub]
    async fn holds(
        &self,
        repository: &Arc<RepositoryContext>,
        merged: Hash,
        revision: Hash,
    ) -> Result<bool, StateError> {
        if merged == revision {
            return Ok(true);
        }
        // Taken out for the walk rather than locked over it: a conflict that asks about the same
        // merge meanwhile walks a history of its own.
        let key = (repository.id, merged);
        let kept = self.0.lock().remove(&key);
        let mut history = if let Some(history) = kept {
            history
        } else {
            let state = State::deserialize(repository.clone(), merged).await?;
            BaseHistory::new(repository.clone(), &state, CancellationCheck::current())
        };
        let holds = history.holds(revision).await?;
        self.0.lock().insert(key, history);
        Ok(holds)
    }
}

/// The history of a 3-way diff's base, walked through both parents as far as [`Self::holds`] asks
/// and kept across the diff's questions, unlike [`branch::search_common_ancestor_from_merges`].
#[lore_macro::test_pub]
struct BaseHistory {
    repository: Arc<RepositoryContext>,
    /// The cancellation of the call the diff serves.
    cancellation: CancellationCheck,
    revision: Hash,
    number: u64,
    reached: HashSet<Hash>,
    unread_parents: BinaryHeap<(u64, Hash, Hash)>,
}

impl BaseHistory {
    #[lore_macro::test_pub]
    fn new(
        repository: Arc<RepositoryContext>,
        state_base: &State,
        cancellation: CancellationCheck,
    ) -> Self {
        let revision = state_base.revision();
        let number = state_base.revision_number();
        BaseHistory {
            repository,
            cancellation,
            revision,
            number,
            reached: HashSet::from([revision]),
            unread_parents: BinaryHeap::from([(
                number,
                state_base.parent_self(),
                state_base.parent_other(),
            )]),
        }
    }

    /// Whether `revision` is the base or reached from it through either parent. A revision numbers
    /// one above its higher parent: the walk stops once none left to read numbers above `revision`.
    #[lore_macro::test_pub]
    async fn holds(&mut self, revision: Hash) -> Result<bool, StateError> {
        if self.reached.contains(&revision) {
            return Ok(true);
        }
        let number = self.read(revision).await?.revision_number;
        if number > self.number {
            return Ok(false);
        }
        loop {
            self.cancellation.check()?;
            let Some(&(above, _, _)) = self.unread_parents.peek() else {
                return Ok(false);
            };
            if above <= number {
                return Ok(false);
            }
            let Some((_, parent_self, parent_other)) = self.unread_parents.pop() else {
                return Ok(false);
            };
            for parent in [parent_self, parent_other] {
                if parent.is_zero() || self.reached.contains(&parent) {
                    continue;
                }
                let state = self.read(parent).await?;
                self.reached.insert(parent);
                self.unread_parents
                    .push((state.revision_number, state.parent[0], state.parent[1]));
            }
            if self.reached.contains(&revision) {
                return Ok(true);
            }
        }
    }

    /// The state data of `revision`: its number and its parents, without the rest of a [`State`].
    async fn read(&self, revision: Hash) -> Result<StateData, StateError> {
        find::pointed_state(&self.repository, revision, ReadOptions::default())
            .await
            .forward_any::<StateError>("reading a revision of the base's history")?
            .ok_or_else(|| StateError::internal("a revision of the base's history is missing"))
    }
}

/// Finds the last revision of `source_branch` that the target branch merged the file of `change`
/// from, walking the file's history back from the target side of `change` to the branch point.
///
/// Each step reads the earlier revision's history at the node ID the history records for the file
/// there, as a revision need not number the file as its first parent does. The walk ends at a
/// revision that [adds the file without a merge](added_without_merge), the start revision included.
///
/// A file the target side deleted is found on its history line through `deletions`: the walk
/// starts at the revision that deleted it, at the node the file had before. There is no merged
/// revision where the line holds the file in no revision down to the branch point.
#[lore_macro::test_pub]
async fn find_last_merged_revision(
    change: &NodeChange,
    source_branch: BranchId,
    target_branch: BranchId,
    state_branch_point: Arc<State>,
    deletions: &deletions::Deletions,
) -> Result<Option<(Hash, u64)>, StateError> {
    let (state_start, mut node_current) = if change.to.mapping.node.is_valid_node_id() {
        (change.to.mapping.state.clone(), change.to.mapping.node)
    } else {
        let repository = change.to.mapping.repository.clone();
        let Some(last_held) = deletions.last_held(
            &repository,
            &change.to.mapping.state,
            change.path().as_str(),
        )?
        else {
            lore_debug!(
                "Did not find node {} last modified, no merged revision",
                change.path().as_str()
            );
            return Ok(None);
        };
        lore_debug!(
            "Using {} deleting revision {} - {} as last merged start revision",
            change.path().as_str(),
            last_held.removed_in,
            last_held.removed_in_number
        );
        (
            State::deserialize(repository, last_held.removed_in).await?,
            last_held.node,
        )
    };

    // Now walk the history for the file from the target branch LATEST revision and
    // see if we arrive on source branch along any merge, and if that target revision
    // is later than the last modified revision we identified from the source branch file history
    let repository = change.to.mapping.repository.clone();
    if node_current.is_valid_node_id()
        && let Some(delta) = if change.to.mapping.node.is_valid_node_id() {
            state_start
                .node_change(repository.clone(), node_current)
                .await?
        } else {
            state_start
                .node_deletion(repository.clone(), node_current)
                .await?
        }
        && added_without_merge(delta.action, delta.flags)
    {
        return Ok(None);
    }
    let mut state_current = state_start.clone();
    let cancellation = CancellationCheck::current();
    while state_current.revision_number() > state_branch_point.revision_number()
        && node_current.is_valid_node_id()
    {
        cancellation.check()?;
        let node_index = NodeFileMetadataBlock::index(node_current);
        if let Ok(block) = state_current
            .block_file_metadata(repository.clone(), node_index)
            .await
        {
            let node = block.node(NodeFileMetadata::index(node_current));
            if !node.revision[1].is_zero() {
                // TODO(mjansson): Follow merges from other branches bounded by revision number
                // to also catch merges that happen through other branches
                lore_debug!(
                    "{} branch {} revision {} node {} history is a merge, {:?} check if other parent {} is from branch {}",
                    change.path().as_str(),
                    target_branch,
                    state_current.revision(),
                    node_current,
                    node,
                    node.revision[1],
                    source_branch
                );
                if let Ok(state_other) =
                    state::State::deserialize(repository.clone(), node.revision[1]).await
                {
                    if let Ok(state_metadata) =
                        state_other.revision_metadata(repository.clone()).await
                    {
                        if state_metadata.branch == source_branch {
                            lore_debug!(
                                "{} revision merged from branch {} revision {} -> {}",
                                change.path().as_str(),
                                source_branch,
                                state_other.revision(),
                                state_other.revision_number()
                            );
                            return Ok(Some((
                                state_other.revision(),
                                state_other.revision_number(),
                            )));
                        } else {
                            lore_debug!(
                                "{} revision {} -> {} is NOT a merge from branch {}",
                                change.path().as_str(),
                                state_other.revision(),
                                state_other.revision_number(),
                                source_branch,
                            );
                        }
                    } else {
                        lore_warn!("Failed to deserialize other parent state metadata");
                    }
                } else {
                    lore_warn!(
                        "Failed to deserialize other parent state {}",
                        node.revision[1]
                    );
                }
            } else {
                lore_debug!(
                    "{} revision {} node history {:?} is not a merge, continue search in branch node history {}",
                    change.path().as_str(),
                    state_current.revision_number(),
                    node,
                    node.revision[0]
                );
            }

            if added_without_merge(node.action[0], node.flags[0]) {
                break;
            }

            if let Ok(state_previous) =
                state::State::deserialize(repository.clone(), node.revision[0]).await
            {
                if state_previous.revision_number() < state_branch_point.revision_number() {
                    lore_debug!(
                        "{} stop iterating revisions, reached revision {} < branch point modified revision {}",
                        change.path().as_str(),
                        state_previous.revision_number(),
                        state_branch_point.revision_number()
                    );
                    break;
                } else {
                    lore_debug!(
                        "{} step to revision {} -> {}",
                        change.path().as_str(),
                        state_previous.revision_number(),
                        state_previous.revision()
                    );
                    state_current = state_previous;
                    node_current = node.node[0];
                }
            } else {
                lore_warn!("Failed to deserialize state when walking source branch file history");
                break;
            }
        } else {
            lore_warn!(
                "Failed to deserialize file metadata block when walking source branch file history"
            );
            break;
        }
    }

    Ok(None)
}

/// Whether `action` and `flags` record a file added in its revision without a merge, which leaves
/// no history of the file before that revision: a node reused for the file can hold the history of
/// the file that had it before, in a revision whose commit kept it.
pub(crate) fn added_without_merge(action: u16, flags: u16) -> bool {
    action == FileAction::Add as u16 && flags & change::Flags::Merge.bits() == 0
}

/// Walks the tree at `revision`. With `include_last_revision`, attributes each entry to the
/// revision that last changed it
/// ([`TreePath::last_revision`](crate::state::TreePath::last_revision)).
pub async fn tree(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    path: RelativePath,
    max_depth: usize,
    include_last_revision: bool,
) -> Result<TreeWalk, StateError> {
    lore_debug!(
        "Gathering tree in repository {} revision: {} path: {}",
        repository.id,
        revision,
        path.as_str()
    );
    let state = State::deserialize(repository.clone(), revision).await?;
    gather_tree_paths(state, repository, path, max_depth, include_last_revision).await
}

/// [`tree`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub extern "C" fn tree_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    path: RelativePath,
    max_depth: usize,
    include_last_revision: bool,
) -> impl Future<Output = Result<TreeWalk, StateError>> + Send + 'static {
    tree(repository, revision, path, max_depth, include_last_revision)
}

/// What a revision specifier names on a branch.
/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreRevisionResolveTarget {
    /// A revision by its number on the branch.
    Number = 1,
    /// The latest revision of the branch.
    Latest = 2,
    /// A revision by its whole hash signature, taken on the branch.
    Signature = 3,
}

/// Information about a revision being resolved on a branch.
///
/// Reported before the lookup runs, since finding a revision by number can walk
/// a long stretch of history. A specifier that names no branch resolves to
/// itself and reports nothing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionResolveEventData {
    /// Repository identifier in which repository
    pub repository: RepositoryId,
    /// Identifier of the branch on which resolution is being done
    pub branch: BranchId,
    /// What the specifier names on the branch
    pub target: LoreRevisionResolveTarget,
    /// The revision number being resolved, zero unless `target` is `Number`
    pub revision_number: u64,
    /// The revision being resolved, zero unless `target` is `Signature`
    pub revision: Hash,
    /// Resolving using remote data
    pub remote: u8,
    /// Resolving using local data
    pub local: u8,
}

#[derive(Default)]
pub enum ResolveSearchLocation {
    #[default]
    RemoteOrLocal,
    Remote,
    Local,
}

/// Reduces a fallible result to an optional value, propagating the failures
/// `propagate` selects only when `backup_source` cannot answer in its place.
///
/// `backup_source` is a latest another source has already produced. A usable one
/// means the resolution can still succeed without this result, so every failure
/// here but a cancel becomes `Ok(None)` and the caller falls through to that
/// source. With no usable `backup_source` this result is the last one that can
/// answer, and a failure `propagate` selects has to reach the caller rather than
/// arrive as a missing revision.
///
/// A zero `backup_source` counts as none, leaving this result as the sole
/// answer.
#[track_caller]
fn absent_unless_sole_source<T, Source: ErrorSet + FfiError>(
    result: Result<T, Source>,
    backup_source: Option<Hash>,
    propagate: impl FnOnce(&Source) -> bool,
    context: &str,
) -> Result<Option<T>, StateError> {
    if backup_source.is_some_and(|hash| !hash.is_zero()) {
        return absent_unless(result, |err| err.ffi_code() == Cancelled::FFI_CODE, context);
    }
    absent_unless(result, propagate, context)
}

/// A revision resolved from a specifier, with the branch it is taken on.
pub struct ResolvedRevision {
    /// The revision the specifier resolved to.
    pub revision: Hash,
    /// The branch [`Self::revision`] is taken on: the branch the specifier named
    /// where the revision is the one that branch was created at, and the branch
    /// the revision itself records otherwise.
    pub branch: BranchId,
}

/// The branch `revision` records, which is the branch it was committed on.
async fn recorded_branch(
    repository: Arc<RepositoryContext>,
    revision: Hash,
) -> Result<BranchId, StateError> {
    let read = State::deserialize(repository.clone(), revision)
        .await?
        .recorded_branch(repository);
    read.await
}

/// The branch `revision` is taken on, given the branch a specifier named and the
/// metadata that branch resolved to.
///
/// A revision records the branch it was committed on, which answers for every
/// revision a branch holds but one: the revision the branch was created at
/// belongs to the branch that was branched from, being the last one the two
/// share. Naming a branch is what picks that revision's other side, and it is
/// answered from the branch's own metadata, so it is taken first and costs no
/// read of the revision.
pub(crate) async fn resolved_branch(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    named: Option<(BranchId, Hash)>,
) -> Result<BranchId, StateError> {
    if let Some((branch, branch_metadata)) = named {
        let metadata = if branch_metadata.is_zero() {
            branch::metadata(repository.clone(), branch).await
        } else {
            branch::load_metadata(repository.clone(), branch_metadata).await
        }
        .forward::<StateError>("loading branch metadata")?;

        if branch::stack(&metadata)
            .first()
            .is_some_and(|branch_point| branch_point.revision == revision)
        {
            return Ok(branch);
        }
    }

    // A revision taken from a cached revision list carries no metadata blob to
    // read a branch from, which is ordinary rather than damage, so the branch a
    // specifier named answers where the revision cannot answer for itself.
    Ok(absent_unless::<_, _, StateError>(
        recorded_branch(repository, revision).await,
        StateError::is_slow_down,
        "reading the branch a revision records",
    )?
    .unwrap_or_else(|| named.map_or_default(|(branch, _)| branch)))
}

/// True when `signature` is a complete revision hash signature.
fn is_hash_signature(signature: &str) -> bool {
    signature.len() == HASH_STRING_LENGTH && signature.chars().all(|c| c.is_ascii_hexdigit())
}

/// True when `signature` is a revision number rather than a hash signature.
///
/// A signature of the full hash length is a hash even when it is all digits:
/// the two forms only overlap at that one length, and a hash is what a caller
/// pasting 64 characters means.
fn is_revision_number(signature: &str) -> bool {
    !signature.is_empty()
        && signature.len() != HASH_STRING_LENGTH
        && signature.chars().all(|c| c.is_ascii_digit())
}

/// The failure for a specifier that names neither a complete hash signature nor
/// a revision number.
///
/// Hex digits alone make a hash signature of the wrong length, which is a form
/// that is not supported rather than a revision that could not be found:
/// reporting it as missing would send the caller looking for a revision they
/// never named.
fn unresolvable(signature: &str, original_input: &str) -> StateError {
    if !signature.is_empty() && signature.chars().all(|c| c.is_ascii_hexdigit()) {
        lore_debug!("Partial revision hash signature {signature:?} is not supported");
        return NotSupported {
            operation: format!(
                "partial revision hash signature {signature:?} - give the whole \
                 {HASH_STRING_LENGTH} character signature, a revision number, or \
                 <branch>@<revision number>"
            ),
        }
        .into();
    }

    lore_debug!("Malformed revision specifier {signature:?}");
    RevisionNotFound {
        revision: original_input.to_string(),
    }
    .into()
}

/// The branch this instance is on.
async fn current_anchor_branch(
    repository: &Arc<RepositoryContext>,
) -> Result<BranchId, StateError> {
    let (_current_revision, current_branch) = crate::instance::load_current_anchor(repository)
        .await
        .forward::<StateError>("Failed deserializing anchor")?;
    Ok(current_branch)
}

/// Reads a revision number [`is_revision_number`] has already accepted,
/// reporting one too large to hold as a revision that was not found.
fn parse_revision_number(signature: &str, original_input: &str) -> Result<u64, StateError> {
    signature.parse::<u64>().map_err(|err| {
        lore_debug!("Invalid revision number {signature:?}: {err}");
        StateError::from(RevisionNotFound {
            revision: original_input.to_string(),
        })
    })
}

/// Reads a hash signature [`is_hash_signature`] has already accepted.
fn parse_hash_signature(signature: &str, original_input: &str) -> Result<Hash, StateError> {
    Hash::from_str(signature).map_err(|err| {
        lore_debug!("Malformed revision signature {signature:?}: {err}");
        StateError::from(RevisionNotFound {
            revision: original_input.to_string(),
        })
    })
}

/// What the part of a `[branch]@<target>` specifier after the `@` names.
enum BranchTarget {
    /// The branch's latest revision.
    Latest,
    /// A revision by its number on the branch.
    Number(u64),
    /// A revision by its whole hash signature, taken on the branch.
    Signature(Hash),
}

/// What the part of `[branch]@<target>` after the `@` names.
///
/// Read before the branch it belongs to is looked up, since it is a property of
/// the input alone: a specifier that can never resolve is refused without
/// spending a store or remote round trip on the branch first, and names the
/// part of itself that is wrong.
fn branch_target(suffix: &str, original_input: &str) -> Result<BranchTarget, StateError> {
    if suffix.eq_ignore_ascii_case("LATEST") || suffix.eq_ignore_ascii_case("HEAD") {
        Ok(BranchTarget::Latest)
    } else if is_revision_number(suffix) {
        Ok(BranchTarget::Number(parse_revision_number(
            suffix,
            original_input,
        )?))
    } else if is_hash_signature(suffix) {
        Ok(BranchTarget::Signature(parse_hash_signature(
            suffix,
            original_input,
        )?))
    } else {
        Err(unresolvable(suffix, original_input))
    }
}

/// The latests a lookup on `branch` can anchor on, as `(remote, local)`.
///
/// A remote that is throttled or can't be reached answers no latest, which the local latest covers.
/// A remote that refuses the caller fails the lookup, and so does a cancel of the call.
async fn branch_latests(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    should_search_remote: bool,
    should_search_local: bool,
) -> Result<(Option<Hash>, Option<Hash>), StateError> {
    let remote_latest = if should_search_remote
        && let Some(remote) = absent_unless_refused::<_, _, StateError>(
            repository.remote_unless_cancelled().await,
            "connecting to the remote",
        )? {
        absent_unless_refused::<_, _, StateError>(
            branch::load_remote_latest(remote, repository.id, branch).await,
            "loading remote branch latest",
        )?
    } else {
        None
    };

    let local_latest = if should_search_local {
        // The remote latest stands in for this one: a lookup answers from it
        // alone when the local one is absent.
        absent_unless_sole_source(
            branch::load_latest(repository.clone(), branch).await,
            remote_latest,
            slowed_or_cancelled,
            "loading branch latest",
        )?
    } else {
        None
    };

    Ok((remote_latest, local_latest))
}

/// The latest revision of `branch`, zero when neither side has one.
///
/// The two sides only disagree between syncs. A remote that is ahead and
/// convergent has revisions this instance has not seen yet and answers for
/// both; anything else keeps the local one, which is the revision the working
/// tree was realized against, also where the two can't be compared. A cancelled
/// comparison fails the lookup.
async fn branch_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    should_search_remote: bool,
    should_search_local: bool,
) -> Result<Hash, StateError> {
    event::LoreEvent::RevisionResolve(LoreRevisionResolveEventData {
        repository: repository.id,
        branch,
        target: LoreRevisionResolveTarget::Latest,
        revision_number: 0,
        revision: Hash::default(),
        remote: should_search_remote.into(),
        local: should_search_local.into(),
    })
    .send();

    let (remote_latest, local_latest) = branch_latests(
        repository.clone(),
        branch,
        should_search_remote,
        should_search_local,
    )
    .await?;

    let local = local_latest.filter(|head| !head.is_zero());
    let remote = remote_latest.filter(|head| !head.is_zero());
    Ok(match (local, remote) {
        (Some(local), Some(remote)) if local == remote => local,
        (Some(local), Some(remote)) => {
            match find_branch_point(repository.clone(), remote, local).await {
                Ok((_branch_point, remote_history, local_history)) => {
                    if local_history.is_empty() && !remote_history.is_empty() {
                        lore_debug!(
                            "Remote latest {remote} is ahead of local latest {local} and convergent, using remote"
                        );
                        remote
                    } else {
                        local
                    }
                }
                Err(err) if err.is_cancelled() => {
                    return Err(err).forward_any::<StateError>(
                        "finding the branch point of the local and remote latest",
                    );
                }
                Err(err) => {
                    lore_debug!(
                        "Failed to find branch point between local {local} and remote {remote}, falling back to local: {err}"
                    );
                    local
                }
            }
        }
        (Some(local), None) => local,
        (None, Some(remote)) => remote,
        (None, None) => Hash::default(),
    })
}

/// The revision numbered `revision_number` on `branch`, zero when the branch
/// has no such revision.
///
/// The remote answers from its revision list where it can, since that costs one
/// request against a walk of every revision in between, as [`find::listed_number`]
/// reads it. A refusal of the caller there fails the resolution. Where the list
/// does not answer, the remote latest and then the local latest anchor that walk.
///
/// Numbering starts at one, so zero names no revision and is refused before any
/// lookup rather than after walking the whole history to find nothing.
async fn resolve_revision_number(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision_number: u64,
    should_search_remote: bool,
    should_search_local: bool,
) -> Result<Hash, StateError> {
    if revision_number == 0 {
        lore_debug!("Revision number 0 names no revision");
        return Ok(Hash::default());
    }

    let (remote_latest, local_latest) = branch_latests(
        repository.clone(),
        branch,
        should_search_remote,
        should_search_local,
    )
    .await?;

    let mut revision = Hash::default();

    if should_search_remote
        && let Some(listed) = find::listed_number(&repository, branch, revision_number)
            .await
            .forward::<StateError>("asking the remote for the revision by number")?
    {
        revision = listed;
    }

    if revision.is_zero()
        && let Some(head) = remote_latest
    {
        // The local latest stands in for this search: the local-anchored
        // attempt below runs next. A zero one cannot — a search anchored on it
        // finds nothing.
        let found = absent_unless_sole_source(
            find::revision_by_number(repository.clone(), branch, head, revision_number).await,
            local_latest,
            slowed_or_cancelled,
            "finding revision by number",
        )?;
        if let Some(found_revision) = found {
            revision = found_revision;
        }
    }
    if revision.is_zero()
        && let Some(head) = local_latest
        && let Some(found_revision) = absent_unless::<_, _, StateError>(
            find::revision_by_number(repository.clone(), branch, head, revision_number).await,
            slowed_or_cancelled,
            "finding revision by number",
        )?
    {
        revision = found_revision;
    }

    Ok(revision)
}

/// Resolves a revision specifier to the revision it names.
///
/// See [`resolve_in_branch`] for the specifier forms. This reads nothing of the
/// revision itself, so a caller that only needs the revision does not pay for
/// the branch it is taken on.
pub(crate) async fn resolve(
    repository: Arc<RepositoryContext>,
    signature: impl AsRef<str>,
    search_location: ResolveSearchLocation,
) -> Result<Hash, StateError> {
    resolve_revision(
        repository,
        signature,
        ImpliedBranch::Current,
        search_location,
    )
    .await
    .map(|(revision, _named_branch)| revision)
}

/// Boxed version of [`resolve`] for cross-crate use.
pub fn resolve_boxed(
    repository: Arc<RepositoryContext>,
    signature: &str,
    search_location: ResolveSearchLocation,
) -> crate::BoxFuture<'_, Result<Hash, StateError>> {
    Box::pin(resolve(repository, signature, search_location))
}

/// Resolves a revision specifier to the revision it names and the branch it is
/// taken on.
///
/// A revision is named by its whole hash signature, by `[branch]@<number>`, by
/// `[branch]@LATEST`, or by `<branch>@<hash>`, each taking an optional
/// `~<count>` suffix walking that many parent revisions (a bare `~` walks one).
/// The `@` is optional, a target given without it applying to the branch the
/// instance is on. Partial signatures are not resolved, which is what leaves a
/// number free to be read as a revision number.
///
/// A revision identifies the branch it was created on. A branch point can also
/// identify the child branch by naming that child branch.
pub async fn resolve_in_branch(
    repository: Arc<RepositoryContext>,
    signature: impl AsRef<str>,
    search_location: ResolveSearchLocation,
) -> Result<ResolvedRevision, StateError> {
    let (revision, named_branch) = resolve_revision(
        repository.clone(),
        signature,
        ImpliedBranch::Current,
        search_location,
    )
    .await?;

    // Taken for the revision reached rather than the one named, since a `~<count>`
    // walk can cross the branch point into the branch this one was created from.
    let branch = resolved_branch(repository, revision, named_branch).await?;

    Ok(ResolvedRevision { revision, branch })
}

/// The branch a revision specifier that names no branch is taken on.
#[derive(Clone, Copy, Debug)]
#[lore_macro::test_pub]
pub(crate) enum ImpliedBranch {
    /// The branch the instance is on.
    Current,
    /// The given branch.
    Given(BranchId),
    /// The repository's default branch, which is read only for a specifier that names no
    /// branch.
    Default,
}

/// The revision a specifier names, and the branch it named to find it in.
///
/// See [`resolve_in_branch`] for the specifier forms. A target given without a
/// branch is taken on `implied_branch`. The branch is reported as named rather
/// than as the revision is taken on, which reads the revision.
///
/// The read of [`ImpliedBranch::Default`] is boxed: a cold path, taken only by
/// another repository's specifier that names no branch.
#[lore_macro::test_pub]
pub(crate) async fn resolve_revision(
    repository: Arc<RepositoryContext>,
    signature: impl AsRef<str>,
    implied_branch: ImpliedBranch,
    search_location: ResolveSearchLocation,
) -> Result<(Hash, Option<(BranchId, Hash)>), StateError> {
    let original_input = signature.as_ref();
    let mut revision;
    // The branch the specifier named, with the metadata it resolved to, which
    // answers for the revision it was created at.
    let mut named_branch = None;

    let (signature, offset) = if let Some(split) = original_input.split_once("~") {
        let prefix = split.0;
        let suffix = split.1;
        if suffix.is_empty() {
            (prefix, Some(1))
        } else {
            let offset: u64 = suffix.parse::<u64>().map_err(|err| {
                lore_debug!("Malformed revision offset {suffix:?}: {err}");
                StateError::from(RevisionNotFound {
                    revision: original_input.to_string(),
                })
            })?;

            (prefix, Some(offset))
        }
    } else {
        (original_input, None)
    };

    lore_debug!("Resolving signature {signature}, offset {offset:?}");

    let (should_search_remote, should_search_local) = match search_location {
        ResolveSearchLocation::RemoteOrLocal => (true, true),
        ResolveSearchLocation::Remote => (true, false),
        ResolveSearchLocation::Local => (false, true),
    };

    if is_hash_signature(signature) {
        revision = parse_hash_signature(signature, original_input)?;
        lore_debug!("Resolved direct hash signature: {revision}");
    } else {
        // An empty prefix names no branch, which is what makes the `@`
        // optional: no branch reads as a target, so a specifier carrying one
        // and a specifier carrying none cannot be confused.
        let (prefix, suffix) = signature.split_once("@").unwrap_or(("", signature));
        let target = branch_target(suffix, original_input)?;

        lore_debug!("Resolving branch {prefix} signature {signature}");
        let (branch, branch_metadata) = if prefix.is_empty() {
            let branch =
                match implied_branch {
                    ImpliedBranch::Current => current_anchor_branch(&repository).await?,
                    ImpliedBranch::Given(branch) => branch,
                    ImpliedBranch::Default => Box::pin(repository::default_branch(&repository))
                        .await
                        .forward::<StateError>("reading the repository's default branch")?,
                };
            (branch, Hash::default())
        } else {
            let branch_status = branch::resolve(repository.clone(), prefix)
                .await
                .map_matched_err("Invalid branch specifier", |m| match m {
                    branch::MatchedBranchError::BranchNotFound(_) => {
                        StateError::from(RevisionNotFound {
                            revision: original_input.to_string(),
                        })
                    }
                    other => other.forward::<StateError>("resolving branch for revision"),
                })?;
            (branch_status.id, branch_status.metadata)
        };
        named_branch = Some((branch, branch_metadata));

        match target {
            BranchTarget::Latest => {
                revision = branch_latest(
                    repository.clone(),
                    branch,
                    should_search_remote,
                    should_search_local,
                )
                .await?;
            }
            BranchTarget::Number(revision_number) => {
                event::LoreEvent::RevisionResolve(LoreRevisionResolveEventData {
                    repository: repository.id,
                    branch,
                    target: LoreRevisionResolveTarget::Number,
                    revision_number,
                    revision: Hash::default(),
                    remote: should_search_remote.into(),
                    local: should_search_local.into(),
                })
                .send();
                revision = resolve_revision_number(
                    repository.clone(),
                    branch,
                    revision_number,
                    should_search_remote,
                    should_search_local,
                )
                .await?;
            }
            BranchTarget::Signature(signature) => {
                event::LoreEvent::RevisionResolve(LoreRevisionResolveEventData {
                    repository: repository.id,
                    branch,
                    target: LoreRevisionResolveTarget::Signature,
                    revision_number: 0,
                    revision: signature,
                    remote: should_search_remote.into(),
                    local: should_search_local.into(),
                })
                .send();

                revision = signature;
            }
        }

        if !revision.is_zero() {
            lore_debug!("Resolved to branch {branch} revision {revision}");
        }
    }

    if revision.is_zero() {
        return Err(RevisionNotFound {
            revision: original_input.to_string(),
        }
        .into());
    }

    if let Some(offset) = offset {
        let mut counter = offset;
        let cancellation = CancellationCheck::current();
        while counter > 0 {
            cancellation.check()?;
            let state = State::deserialize(repository.clone(), revision).await?;
            let parent = state.parent_self();

            if parent.is_zero() {
                return Err(RevisionNotFound {
                    revision: original_input.to_string(),
                }
                .into());
            }

            revision = parent;
            counter -= 1;
        }
    }

    Ok((revision, named_branch))
}
