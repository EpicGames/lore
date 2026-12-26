// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use futures::future::Either;
use lore_base::cancellation::NoCancel;
use lore_base::cancellation::no_cancel;
use lore_error_set::prelude::*;
use smallvec::SmallVec;

use crate::errors::*;
use crate::event::LoreEvent;
use crate::file::node_outside_links;
use crate::file::parent_outside_links;
use crate::file::stage::is_path_under_layer_mask;
use crate::file::stage::route_layer_paths;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::fs::filesystem_provider::CaseLookup;
use crate::fs::filesystem_provider::DirectoryEntry;
use crate::fs::filesystem_provider::FileInfo;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::with_read_operation;
use crate::interface::LoreArray;
use crate::interface::LoreNodeType;
use crate::interface::LoreString;
use crate::layer;
use crate::link::LinkedStagedContent;
use crate::link::SharedByPin;
use crate::link::group_by;
use crate::link::mounts_holding_changes;
use crate::link::open_shared_linked_state;
use crate::link::settle_linked_staged_state;
use crate::link::shares_mounted_node;
use crate::link::sharing_mounts;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_trace;
use crate::lore_warn;
use crate::node::INVALID_NODE;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeExtFlags;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::NodeLink;
use crate::node::ROOT_NODE;
use crate::node::SiblingCycleGuard;
use crate::path::emit_path_ignore;
use crate::repository::RepositoryContext;
use crate::repository::is_reserved_node_name;
use crate::runtime::check_cancelled;
use crate::stage::DirectoryChildren;
use crate::stage::KnownChild;
use crate::stage::LoreFileStageBeginEventData;
use crate::stage::LoreFileStageCountData;
use crate::stage::LoreFileStageEndEventData;
use crate::stage::NameHashIndex;
use crate::stage::StageStats;
use crate::stage::claim_child;
use crate::stage::directory_children;
use crate::stage::find_from_listing;
use crate::state::Clear;
use crate::state::Ext;
use crate::state::LinkReference;
use crate::state::Mark;
use crate::state::NameChange;
use crate::state::OwnFlags;
use crate::state::Return;
use crate::state::ReturnOptions;
use crate::state::State;
use crate::state::StateNodeChildrenIterator;
use crate::state::os_diff::holds_tree_spelling;
use crate::state::recorded_time_matches;
use crate::util::path::RelativePath;

#[error_set]
pub enum DirtyError {
    Cancelled,
    LinkPinsDiverge,
    AddressNotFound,
    InvalidArguments,
    InvalidNodeHierarchy,
    InvalidPath,
    LinkNotFound,
    NodeNotFound,
    NotFound,
    Oversized,
    RevisionNotFound,
    WriteRequired,
    Disconnected,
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

#[derive(Default)]
pub struct DirtyStats {
    pub modify_count: std::sync::atomic::AtomicU64,
    pub add_count: std::sync::atomic::AtomicU64,
    pub delete_count: std::sync::atomic::AtomicU64,
    /// How many stale marks a walk checking records cleared ([`check_dirty`]).
    pub clear_count: std::sync::atomic::AtomicU64,
    /// How many paths ran through a node that is no directory, which the walk did not mark.
    through_count: std::sync::atomic::AtomicU64,
    /// What the first of them was, as [`skip_through_no_directory`] words it.
    through_first: std::sync::OnceLock<String>,
}

/// Mark files as dirty in the staged state. Action is determined by checking filesystem existence
/// and current revision state:
/// - File on disk + in revision = Modify
/// - File on disk + not in revision = Add (creates node)
/// - Not on disk + in revision = Delete (recurses for directories)
/// - Not on disk + not in revision + Dirty+Add in staged = Remove node (reverted add)
/// - Not on disk + not in revision + not in staged = Ignore
///
/// Respects ignore and view filters (same as stage).
pub async fn dirty(
    repository: Arc<RepositoryContext>,
    paths: LoreArray<LoreString>,
) -> Result<Hash, DirtyError> {
    let relative_paths = relative_user_paths(&repository, &paths).await?;
    dirty_relative_paths(repository, relative_paths).await
}

/// [`dirty`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn dirty_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<Hash, DirtyError>> + Send + 'static {
    dirty(repository, paths)
}

/// Mark files as dirty in the staged state as [`dirty`] does, except a file both the working tree
/// and the current revision hold: it is marked modified only where its size or mode differs from
/// that revision, its modified time from its modified-time record, or its name as the file system
/// spells it from the name the trees hold it by, and a file that matches has its dirty mark
/// cleared, unless it is staged or marked moved, or lies below a link mount whose node another
/// mount of the same repository exposes. No content is read, so a file with no record, or one a
/// provider holding its state serves, is marked.
///
/// Where the instance's staged tree is left holding nothing staged or dirty, with no merge,
/// cherry-pick or revert in progress, its staged anchor is deleted and the call answers the current
/// revision.
pub async fn check_dirty(
    repository: Arc<RepositoryContext>,
    paths: LoreArray<LoreString>,
) -> Result<Hash, DirtyError> {
    let relative_paths = relative_user_paths(&repository, &paths).await?;
    with_read_operation(repository.file_system(), async |operation| {
        let marked = mark_paths_in_operation::<RecordCheck>(
            &operation,
            repository.clone(),
            relative_paths,
            None,
        )
        .await?;
        if let Some(staged) = &marked.changed
            && !staged.is_merge_or_cherry_pick_or_revert()
            && !staged
                .node_has_staged_or_dirty_children(repository.clone(), ROOT_NODE)
                .await
                .forward::<DirtyError>("Failed to read the staged tree's root")?
        {
            crate::instance::delete_staged_anchor(&repository)
                .await
                .forward::<DirtyError>("Failed to delete staged anchor")?;
            return Ok(marked.current_revision);
        }
        marked.anchored(&repository).await
    })
    .await
}

/// [`check_dirty`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn check_dirty_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<Hash, DirtyError>> + Send + 'static {
    check_dirty(repository, paths)
}

/// `paths`, each relative to the root of `repository`. A path that does not land inside the
/// repository is reported ignored and left out.
async fn relative_user_paths(
    repository: &RepositoryContext,
    paths: &LoreArray<LoreString>,
) -> Result<Vec<RelativePath>, DirtyError> {
    let mut relative_paths: Vec<RelativePath> = Vec::with_capacity(paths.as_slice().len());
    for path in paths.as_slice().iter() {
        if let Ok(rp) = RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        {
            relative_paths.push(rp);
        } else {
            emit_path_ignore(path.as_str()).await;
            lore_trace!("Ignoring invalid path: {path}");
        }
    }
    Ok(relative_paths)
}

/// Apply dirty markers for already-resolved relative paths. Skips the
/// absolute → relative conversion needed by [`dirty`]'s public API so
/// callers that already work with `RelativePath` (e.g. `commit_impl`
/// replaying tracked paths against a freshly committed revision) can hand
/// them in directly.
///
/// Wraps [`dirty_relative_paths_in_operation`] with the instance anchor I/O, under the one
/// filesystem operation the walk reads the working tree through and finalizes as having
/// changed nothing, the markers it leaves being state alone.
pub(crate) async fn dirty_relative_paths(
    repository: Arc<RepositoryContext>,
    paths: Vec<RelativePath>,
) -> Result<Hash, DirtyError> {
    with_read_operation(repository.file_system(), async |operation| {
        dirty_relative_paths_in_operation(&operation, repository, paths, None).await
    })
    .await
}

/// What a commit marks dirty again past it beside the dirty paths it replays: the moves it left
/// out, each node the revision holds where the staged tree did, with the dirty marks it carried,
/// each node marked deleted beside a node marked added under its name, and the adds to make again:
/// those beside, and the staged adds it left out below a directory that went back.
pub(crate) struct CarriedMarks {
    pub moves: Vec<MovedNode>,
    pub marks: Vec<(NodeID, NodeFlags)>,
    pub deleted: Vec<DeletedNode>,
    pub added: Vec<AddedNode>,
}

impl CarriedMarks {
    /// Whether it carries nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.moves.is_empty()
            && self.marks.is_empty()
            && self.deleted.is_empty()
            && self.added.is_empty()
    }
}

/// A node to mark dirty as deleted again at `path`, a path from the root of the tree marked, beside
/// the node an [`AddedNode`] adds under its name there ([`delete_carried`]).
#[lore_macro::test_pub]
pub(crate) struct DeletedNode {
    pub node: NodeID,
    pub directory: bool,
    pub path: RelativePath,
}

/// A node to add again at `path`, a path from the root of the tree marked, marked dirty as added:
/// a staged add a commit left out, as the directory holding it went back to its committed place,
/// or a node marked added beside one marked deleted under its name ([`add_carried`]). A copy is
/// staged as an add, so it comes back as one.
#[lore_macro::test_pub]
pub(crate) struct AddedNode {
    pub path: RelativePath,
    pub directory: bool,
}

/// A node of kind `node_type` to mark dirty as moved again to `path`, a path from the root of the
/// tree marked; `below_deleted` where a node marked dirty as deleted and not staged held it there,
/// so its path runs through that node rather than one added beside it ([`mark_moved_again`]).
#[lore_macro::test_pub]
pub(crate) struct MovedNode {
    pub node: NodeID,
    pub node_type: LoreNodeType,
    pub path: RelativePath,
    pub below_deleted: bool,
}

/// [`dirty_relative_paths`] against `operation`, which covers the parent's whole working tree
/// and every layer and link mounted in it, so one call reads through one operation however many
/// trees it marks. For a caller that already holds one.
///
/// What `carried` holds is marked in the parent's tree first ([`replay_carried`]), and saved with
/// the paths' marks in one save: a path replayed first would add a node at the path a move then
/// takes its node to. The path of each move that cannot be marked again is replayed with the
/// paths, and the path of a node a move marked again replaced is not.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
pub(crate) fn dirty_relative_paths_in_operation<'a>(
    operation: &'a Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    paths: Vec<RelativePath>,
    carried: Option<&'a CarriedMarks>,
) -> impl Future<Output = Result<Hash, DirtyError>> + Send + 'a {
    mark_paths_in_operation::<MarkEvery>(operation, repository.clone(), paths, carried)
        .then(move |marked| async move { marked?.anchored(&repository).await })
}

/// What [`mark_paths_in_operation`] left of an instance's staged tree.
struct Marked {
    /// The staged tree's signature.
    signature: Hash,
    /// The revision the instance is on.
    current_revision: Hash,
    /// The staged tree, where its signature differs from the current revision's and from the one
    /// the instance had staged: only such a tree is anchored.
    changed: Option<Arc<State>>,
    /// Keeps the call from taking a cancel until the staged anchor is written or dropped.
    _stored_to_its_end: NoCancel,
}

impl Marked {
    /// Anchors the staged tree where it changed, and answers its signature.
    async fn anchored(self, repository: &Arc<RepositoryContext>) -> Result<Hash, DirtyError> {
        if self.changed.is_some() {
            crate::instance::store_staged_anchor(repository, self.signature)
                .await
                .forward::<DirtyError>("Failed to serialize staged anchor")?;
        }
        Ok(self.signature)
    }
}

/// [`dirty_relative_paths_in_operation`] settling each file both the working tree and the current
/// revision hold by `C`, leaving the staged anchor to the caller.
///
/// What it marks in the parent's tree it holds in memory, and a cancel stops it at a check before
/// it is anchored: before each path and each layer it marks, in the walks, and once they all end.
/// A stop leaves the staged anchor as it was, and the staged pin of each layer not yet stored
/// ([`dirty_into_layer`]). Once it answers, the call takes no cancel until the answer is dropped,
/// which the caller does once it wrote or dropped the staged anchor.
async fn mark_paths_in_operation<C: FileCheck>(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    mut paths: Vec<RelativePath>,
    carried: Option<&CarriedMarks>,
) -> Result<Marked, DirtyError> {
    let moves = carried.map_or(&[][..], |carried| &carried.moves[..]);
    // The walk reaches a node by name hash, which folds case, so a path through the repository's
    // own directory is dropped here rather than resolved to a node a revision holds by that name.
    let mut index = 0;
    while index < paths.len() {
        if paths[index].as_str().split('/').any(is_reserved_node_name) {
            let path = paths.remove(index);
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignore dot directory {}", path.as_str());
        } else {
            index += 1;
        }
    }

    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<DirtyError>("Failed to deserialize revision state")?;
    let current_revision = state_current.revision();
    let state_staged = match state_staged {
        Some(state_staged) => state_staged,
        None if !moves.is_empty() || carried.is_some_and(|carried| !carried.added.is_empty()) => {
            staged_apart(&repository, current_revision).await?
        }
        None => state_current.clone(),
    };
    let staged_revision = state_staged.revision();
    let (skipped, mut replaced, changed) = match carried {
        Some(carried) if !carried.is_empty() => {
            Box::pin(replay_carried(
                &repository,
                &state_current,
                &state_staged,
                carried,
            ))
            .await?
        }
        _ => (Vec::new(), Vec::new(), false),
    };
    if !replaced.is_empty() {
        replaced.sort_unstable_by(|one, other| one.as_str().cmp(other.as_str()));
        paths.retain(|path| {
            replaced
                .binary_search_by(|held| held.as_str().cmp(path.as_str()))
                .is_err()
        });
    }
    paths.extend(skipped.into_iter().map(|moved| moved.path.clone()));

    let layers = layer::list(repository.clone())
        .await
        .forward::<DirtyError>("Failed to list layers")?;
    let (parent_paths, layer_jobs) = route_layer_paths(&layers, paths);

    let mask = (!layers.is_empty()).then(|| Arc::new(layer::mount_paths(&layers)));

    let signature = dirty_relative_paths_in_masked::<C>(
        operation,
        repository.clone(),
        state_current,
        state_staged.clone(),
        parent_paths,
        mask,
    )
    .await?;
    let signature = if changed && signature == staged_revision {
        Box::pin(serialize_staged(
            &repository,
            &state_staged,
            current_revision,
        )?)
        .await
        .forward::<DirtyError>("Failed to serialize staged revision state")?
    } else {
        signature
    };

    for (layer_index, remains) in layer_jobs {
        check_cancelled()?;
        dirty_into_layer::<C>(
            operation,
            repository.clone(),
            &layers[layer_index],
            &remains,
        )
        .await?;
    }

    check_cancelled()?;
    // Current is never anchored as staged, and matching either input state
    // means nothing was dirtied.
    let changed =
        (signature != current_revision && signature != staged_revision).then_some(state_staged);
    Ok(Marked {
        signature,
        current_revision,
        changed,
        _stored_to_its_end: no_cancel(),
    })
}

/// Marks again in `state_staged`, staged on `state_current`, what a commit carries past it beside
/// the paths it replays, and answers the moves it skipped, the paths of those that replaced a
/// node, and whether it changed the tree. The moves come first ([`mark_moved_again`]), then the
/// marks, each on its node as it was ([`mark_carried`]), before the deletions and the adds make or
/// free a node whose slot a mark could meet ([`delete_carried`], [`add_carried`]), and last the
/// moves below a deletion carried beside an add, which then reach the added node, with the adds
/// below such a deletion ([`mark_moved_later`]). Boxed by its caller, once for a commit.
async fn replay_carried<'a>(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    carried: &'a CarriedMarks,
) -> Result<(Vec<&'a MovedNode>, Vec<&'a RelativePath>, bool), DirtyError> {
    let mut pairs: Vec<&RelativePath> = carried
        .deleted
        .iter()
        .map(|deleted| &deleted.path)
        .collect();
    pairs.sort_unstable_by(|one, other| one.as_str().cmp(other.as_str()));
    let mut again = if carried.moves.is_empty() {
        MovedAgain::default()
    } else {
        mark_moved_again(
            repository,
            state_current,
            state_staged,
            &carried.moves,
            &pairs,
        )
        .await?
    };
    let marked = !carried.marks.is_empty()
        && mark_carried(repository, state_staged, &carried.marks, &again.skipped).await?;
    let deleted = !carried.deleted.is_empty()
        && delete_carried(repository, state_current, state_staged, &carried.deleted).await?;
    let (held_back, now): (Vec<&AddedNode>, Vec<&AddedNode>) = carried
        .added
        .iter()
        .partition(|added| runs_below_any(&added.path, &pairs));
    let mut added = !now.is_empty() && add_carried(repository, state_staged, &now).await?;
    if !again.later.is_empty() || !held_back.is_empty() {
        added |= mark_moved_later(
            repository,
            state_current,
            state_staged,
            &mut again,
            held_back,
        )
        .await?;
    }
    warn_moves_not_kept(&again.skipped);
    let changed = carried.moves.len() > again.skipped.len() || marked || deleted || added;
    Ok((again.skipped, again.replaced, changed))
}

/// Marks each of `deleted` deleted again in `state_staged`, staged on `state_current`, where it
/// holds the node with its kind, as a move marks the node it replaces ([`mark_replaced_deleted`]):
/// a commit carries past it a node marked deleted beside one marked added under its name, whose add
/// follows. The tree is the one the commit left, which stages nothing, so one walk marking
/// deletions takes every node. Answers whether it marked any.
async fn delete_carried(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    deleted: &[DeletedNode],
) -> Result<bool, DirtyError> {
    let walk = DirtyWalk::marking_deletions(
        repository.clone(),
        state_current.clone(),
        state_staged.clone(),
    );
    let mut name = String::new();
    let mut any = false;
    for deleted in deleted {
        let node_type = if deleted.directory {
            LoreNodeType::Directory
        } else {
            LoreNodeType::File
        };
        let Some(record) = state_staged
            .held_node(repository, deleted.node, node_type)
            .await
            .forward::<DirtyError>("Failed to read a node to mark deleted again")?
        else {
            continue;
        };
        let returned = if Replaced::of(deleted.node, &record).moved {
            Box::pin(returned_beside(&walk, deleted.node)).await?
        } else {
            None
        };
        let path = returned.as_ref().unwrap_or(&deleted.path);
        let states = repository.filter.exclusion_states(path);
        dirty_delete(&walk, deleted.node, path, states, &mut name, false).await?;
        any = true;
    }
    Ok(any)
}

/// Adds each of `added` to `state` again, marked dirty as added and not staged, parents first, as a
/// commit carries past it a staged add it left out below a directory that went back, or a node
/// marked added beside one marked deleted under its name. One whose parent `state` holds as no
/// directory is passed over. Nothing of the working tree is read. Answers whether it added any.
async fn add_carried(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    added: &[&AddedNode],
) -> Result<bool, DirtyError> {
    let mut any = false;
    for added in added {
        let Some(parent) = state
            .locate_node(repository.clone(), added.path.parent().unwrap_or(""))
            .await
            .ok()
            .and_then(|found| found.own_node())
        else {
            continue;
        };
        if !state
            .is_live_directory(repository, parent)
            .await
            .forward::<DirtyError>("Failed to read the parent of an add carried past a commit")?
        {
            continue;
        }
        let name = added.path.name();
        let node = Node {
            flags: if added.directory {
                NodeFlags::NoFlags.bits()
            } else {
                NodeFlags::File.bits()
            },
            name_hash: crate::hash::hash_string(name),
            ..Default::default()
        };
        let node_id = state
            .node_add(repository.clone(), parent, node, name)
            .await
            .forward::<DirtyError>("Failed to add again an add carried past a commit")?;
        state
            .node_mark(
                repository,
                node_id,
                Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true),
            )
            .await
            .forward::<DirtyError>("Failed to mark an add carried past a commit")?;
        any = true;
    }
    Ok(any)
}

/// A staged tree of its own on top of `current_revision`, for moves to be marked in: a walk that
/// shares one State for the current and the staged tree reads a node moved in it at its new path
/// in both. Boxed: only a walk with moves to mark takes it.
async fn staged_apart(
    repository: &Arc<RepositoryContext>,
    current_revision: Hash,
) -> Result<Arc<State>, DirtyError> {
    Box::pin(State::deserialize(repository.clone(), current_revision))
        .await
        .forward::<DirtyError>("Failed to deserialize revision state")
}

/// Each `remain` names a path below the layer's mount, which the layer draws from the same offset
/// below its source. The subtree is named by its node in each of the layer's trees, so the walk
/// carries the mount path alone and the layer's own spelling never leaves this function.
///
/// A staged tree left holding nothing, as a cleared mark or a discarded add can leave it, is stored
/// as no staged revision ([`layer::store_staged_or_clear`]). A dry run stores nothing.
///
/// A cancel stops it before each path it marks, in the walk, and once more before it stores the
/// layer's staged tree, which leaves the layer as it was. The store takes no cancel, a stretch
/// bounded by the blocks of the layer's staged tree the marks changed.
async fn dirty_into_layer<C: FileCheck>(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    layer: &layer::Layer,
    remains: &[RelativePath],
) -> Result<(), DirtyError> {
    let mount_path = RelativePath::new_from_initial_path(&layer.target_path)
        .forward_with::<DirtyError, _>(|| {
            format!("Invalid layer target path {}", layer.target_path)
        })?;
    let source_path = RelativePath::new_from_initial_path(&layer.source_path)
        .forward_with::<DirtyError, _>(|| {
            format!("Invalid layer source path {}", layer.source_path)
        })?;

    let layer_state = layer
        .deserialize_current_and_staged(repository.clone())
        .await
        .forward::<DirtyError>("Failed to deserialize layer state")?;

    let current_revision = layer_state.state_current.revision();

    let mut walk = CheckedWalk::<C>::new(
        DirtyWalk::new(
            operation.clone(),
            layer_state.repository.clone(),
            layer_state.state_current.clone(),
            layer_state.state_staged.clone(),
            Arc::new(DirtyStats::default()),
            None,
        )
        .await?,
    );
    walk.walk.mount = Some(Box::new(Mount {
        at: mount_path.clone(),
        source: source_path.clone(),
    }));
    let source_root = dirty_nodes_below(
        &walk,
        DirtyNodes {
            current: ROOT_NODE,
            staged: ROOT_NODE,
        },
        &source_path,
    )
    .await;

    for remain in remains {
        check_cancelled()?;
        let path = mount_path.join(remain.as_str());
        dirty_named_path(&walk, source_root, remain, &path).await?;
    }
    repin_dirty_links(&walk).await?;

    let stats = &walk.stats;
    let state_staged = &walk.state_staged;
    warn_through_no_directory(stats);

    // A staged state never hashes equal to the committed current, so pinning an unmutated layer
    // pins a staged revision with nothing in it, which makes `commit` abort with `NothingStaged`
    // after the parent has already committed.
    if !state_staged.is_dirty() {
        lore_debug!("No dirty markers for layer at {}", layer.target_path);
        return Ok(());
    }

    state_staged.reparent_onto(current_revision);

    if execution_context().globals().dry_run() {
        return Ok(());
    }
    let token = repository
        .try_write_token()
        .expect("dirty requires write access");
    check_cancelled()?;
    let _stored_to_its_end = no_cancel();
    let signature = layer::store_staged_or_clear(repository.clone(), token, layer, &layer_state)
        .await
        .forward::<DirtyError>("Failed to store layer staged state")?;

    lore_debug!(
        "Dirtied {} paths in layer at {}, {} marks cleared, staged {signature}",
        stats.modify_count.load(Ordering::Relaxed)
            + stats.add_count.load(Ordering::Relaxed)
            + stats.delete_count.load(Ordering::Relaxed),
        layer.target_path,
        stats.clear_count.load(Ordering::Relaxed)
    );

    Ok(())
}

/// Apply dirty markers against explicit states, reading and writing no
/// anchors. Pass a clone of `state_current` as `state_staged` when nothing is
/// staged yet. Returns `state_staged`'s own revision when no path produced a
/// marker.
///
/// Reads the working tree through one filesystem operation, finalized as having changed
/// nothing, the markers it leaves being state alone.
#[cfg(feature = "test-util")]
#[lore_macro::test_pub]
pub(crate) async fn dirty_relative_paths_in(
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    state_staged: Arc<State>,
    paths: Vec<RelativePath>,
) -> Result<Hash, DirtyError> {
    with_read_operation(repository.file_system(), async |operation| {
        dirty_relative_paths_in_masked::<MarkEvery>(
            &operation,
            repository,
            state_current,
            state_staged,
            paths,
            None,
        )
        .await
    })
    .await
}

/// [`dirty_relative_paths_in`] with the layer mount subtrees the parent walk must not descend
/// into, so layer content is never enqueued as parent nodes, against `operation`, the one the
/// call reads the working tree through, settling each file both the working tree and the current
/// revision hold by `C`.
async fn dirty_relative_paths_in_masked<C: FileCheck>(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    state_staged: Arc<State>,
    paths: Vec<RelativePath>,
    mask: Option<Arc<Vec<String>>>,
) -> Result<Hash, DirtyError> {
    dirty_drawn_paths_in::<C>(
        operation,
        repository,
        state_current,
        state_staged,
        (&RelativePath::default(), &RelativePath::default()),
        &paths
            .into_iter()
            .map(|path| (path.clone(), path))
            .collect::<Vec<_>>(),
        mask,
    )
    .await
}

/// [`dirty_relative_paths_in_masked`] for a tree drawn from `source_path` to `mount_path`, each of
/// `paths` pairing the names below `source_path` with the working-tree path that holds them.
///
/// Each file both the working tree and the current revision hold is settled by `C`. A path
/// running through a node that is no directory is left unmarked, with one warning
/// ([`warn_through_no_directory`]).
pub(crate) async fn dirty_drawn_paths_in<C: FileCheck>(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    state_staged: Arc<State>,
    (mount_path, source_path): (&RelativePath, &RelativePath),
    paths: &[(RelativePath, RelativePath)],
    mask: Option<Arc<Vec<String>>>,
) -> Result<Hash, DirtyError> {
    let current_revision = state_current.revision();

    let mut walk = CheckedWalk::<C>::new(
        DirtyWalk::new(
            operation.clone(),
            repository.clone(),
            state_current,
            state_staged,
            Arc::new(DirtyStats::default()),
            mask,
        )
        .await?,
    );
    if !mount_path.is_empty() || !source_path.is_empty() {
        walk.walk.mount = Some(Box::new(Mount {
            at: mount_path.clone(),
            source: source_path.clone(),
        }));
    }
    let root = DirtyNodes {
        current: ROOT_NODE,
        staged: ROOT_NODE,
    };
    let source_root = dirty_nodes_below(&walk, root, source_path).await;

    for (names, path) in paths {
        check_cancelled()?;
        dirty_named_path(&walk, source_root, names, path).await?;
    }
    repin_dirty_links(&walk).await?;

    let state_staged = &walk.state_staged;
    let stats = &walk.stats;
    warn_through_no_directory(stats);
    let modify = stats.modify_count.load(Ordering::Relaxed);
    let add = stats.add_count.load(Ordering::Relaxed);
    let delete = stats.delete_count.load(Ordering::Relaxed);
    let clear = stats.clear_count.load(Ordering::Relaxed);

    lore_debug!(
        "Dirtied {} paths: {modify} modified, {add} added, {delete} deleted, {clear} marks cleared",
        modify + add + delete
    );

    if modify + add + delete + clear == 0 {
        return Ok(state_staged.revision());
    }

    state_staged.reparent_onto(current_revision);

    let token = repository
        .try_write_token()
        .expect("dirty requires write access");
    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<DirtyError>("Failed to serialize staged revision state")?;

    Ok(signature)
}

/// The trees a dirty walk marks and what every step of it shares.
///
/// A walk starts where a path was resolved once, and reaches every node below from the one
/// above, so nothing after that reads a path against a tree. The paths it carries are therefore
/// the working-tree paths the filesystem and the filter answer for, whatever the tree being
/// marked spells them as — which is what a layer drawn from somewhere other than its mount
/// needs.
#[lore_macro::test_pub]
pub(crate) struct DirtyWalk {
    /// The operation the whole call reads the working tree through. A layer's or link's walk
    /// marks its own trees while its paths and its filesystem are the parent's, so this is the
    /// parent's operation whatever `repository` names. `None` for a walk that marks deletions
    /// alone, which reads nothing of the working tree ([`Self::marking_deletions`]).
    operation: Option<Arc<InstanceReadOperationImpl>>,
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    state_staged: Arc<State>,
    stats: Arc<DirtyStats>,
    mask: Option<Arc<Vec<String>>>,
    link_references: Vec<LinkReference>,
    /// Where a layer's or link's walk mounts its tree, `None` for the instance's own, whose paths
    /// the walk spells as the tree holds them.
    mount: Option<Box<Mount>>,
}

/// A [`DirtyWalk`] that settles each file both the working tree and the current revision hold by
/// its check, with the walks of the links it enters.
#[lore_macro::test_pub]
struct CheckedWalk<C> {
    walk: DirtyWalk,
    linked: Arc<LinkedWalks<C>>,
    check: C,
}

impl<C: FileCheck> CheckedWalk<C> {
    /// `walk`, as a call starts it, settling files by `C`'s default check.
    #[lore_macro::test_pub]
    fn new(walk: DirtyWalk) -> Self {
        CheckedWalk {
            walk,
            linked: Default::default(),
            check: C::default(),
        }
    }
}

impl<C> std::ops::Deref for CheckedWalk<C> {
    type Target = DirtyWalk;

    fn deref(&self) -> &DirtyWalk {
        &self.walk
    }
}

/// The walks of the links a tree holds, which the walks of every mount of that tree share.
struct LinkedWalks<C> {
    /// The trees each linked repository's mounts share, by repository.
    trees: SharedByPin<RepositoryId, LinkedTrees<C>>,
    /// The walk of each mount, by its link row.
    mounts: parking_lot::Mutex<Vec<(LinkReference, Arc<CheckedWalk<C>>)>>,
}

impl<C> Default for LinkedWalks<C> {
    fn default() -> Self {
        LinkedWalks {
            trees: SharedByPin::default(),
            mounts: parking_lot::Mutex::default(),
        }
    }
}

/// The trees the walks of every mount of one linked repository mark.
#[derive(Clone)]
struct LinkedTrees<C> {
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    state_staged: Arc<State>,
    linked: Arc<LinkedWalks<C>>,
}

impl<C> LinkedTrees<C> {
    /// The pins of the mounts that share these trees: the staged tree's revision and the revision
    /// it is staged on.
    fn pins(&self) -> [Hash; 2] {
        [
            self.state_staged.revision(),
            self.state_staged.committed_revision(),
        ]
    }
}

/// Where a layer's or link's walk mounts its tree: the path the walk spells for the node its paths
/// start below, and that node's path in the tree.
#[lore_macro::test_pub]
struct Mount {
    at: RelativePath,
    source: RelativePath,
}

impl DirtyWalk {
    /// A walk marking `state_staged` against `state_current`, which it holds as the staged tree's
    /// base ([`State::hold_base`]), so a node's return to its committed place reads it once.
    #[lore_macro::test_pub]
    async fn new(
        operation: Arc<InstanceReadOperationImpl>,
        repository: Arc<RepositoryContext>,
        state_current: Arc<State>,
        state_staged: Arc<State>,
        stats: Arc<DirtyStats>,
        mask: Option<Arc<Vec<String>>>,
    ) -> Result<Self, DirtyError> {
        let link_references = state_staged
            .link_list(repository.clone())
            .await
            .forward::<DirtyError>("Failed to read link registry")?;
        if !Arc::ptr_eq(&state_staged, &state_current) {
            state_staged.hold_base(state_current.clone());
        }
        Ok(DirtyWalk {
            operation: Some(operation),
            repository,
            state_current,
            state_staged,
            stats,
            mask,
            link_references,
            mount: None,
        })
    }

    /// A walk marking deletions alone in `state_staged` against `state_current`, as
    /// [`dirty_delete`] marks them: it reads nothing of the working tree, so it takes no
    /// operation, which would freeze a virtual filesystem, and no link registry.
    fn marking_deletions(
        repository: Arc<RepositoryContext>,
        state_current: Arc<State>,
        state_staged: Arc<State>,
    ) -> Self {
        if !Arc::ptr_eq(&state_staged, &state_current) {
            state_staged.hold_base(state_current.clone());
        }
        DirtyWalk {
            operation: None,
            repository,
            state_current,
            state_staged,
            stats: Arc::new(DirtyStats::default()),
            mask: None,
            link_references: Vec::new(),
            mount: None,
        }
    }

    /// The operation the walk reads the working tree through, which a walk marking deletions alone
    /// lacks.
    fn operation(&self) -> Result<&Arc<InstanceReadOperationImpl>, DirtyError> {
        self.operation
            .as_ref()
            .ok_or_else(|| DirtyError::internal("A walk marking deletions read the working tree"))
    }

    fn link_reference(&self, node: NodeID) -> Option<&LinkReference> {
        self.link_references
            .iter()
            .find(|reference| reference.local_node() == node)
    }
}

/// The node a path names in each tree, `INVALID_NODE` where a tree holds none.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) struct DirtyNodes {
    current: NodeID,
    staged: NodeID,
}

impl DirtyNodes {
    /// The child `name_hash` names in each of these, for a walk stepping into a directory.
    /// Named by hash because a listing carries one per entry.
    ///
    /// A staged tree with nothing staged in it shares its storage with the current one, so both
    /// sides answer alike and the lookup is taken once.
    async fn child(self, walk: &DirtyWalk, name_hash: u64) -> Self {
        let current = subnode(
            &walk.state_current,
            &walk.repository,
            self.current,
            name_hash,
        )
        .await;
        if self.current == self.staged && Arc::ptr_eq(&walk.state_current, &walk.state_staged) {
            return DirtyNodes {
                current,
                staged: current,
            };
        }
        let staged = if self.staged.is_valid_or_root_node_id() {
            walk.state_staged
                .find_live_subnode(walk.repository.clone(), self.staged, name_hash)
                .await
                .map_or(INVALID_NODE, |(found, _)| found)
        } else {
            INVALID_NODE
        };
        DirtyNodes { current, staged }
    }
}

/// The child of `parent` named by `name_hash`, or `INVALID_NODE` where it holds none.
async fn subnode(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    parent: NodeID,
    name_hash: u64,
) -> NodeID {
    if !parent.is_valid_or_root_node_id() {
        return INVALID_NODE;
    }
    state
        .find_subnode(repository.clone(), parent, name_hash)
        .await
        .unwrap_or(INVALID_NODE)
}

/// The node `names` reaches from `base` in each tree, walking down from where a caller resolved
/// the base. An empty `names` is the base itself.
async fn dirty_nodes_below(walk: &DirtyWalk, base: DirtyNodes, names: &RelativePath) -> DirtyNodes {
    let mut nodes = base;
    let mut remaining = names.clone();
    while !remaining.is_empty() {
        let name_hash = crate::hash::hash_string(remaining.pop_root());
        nodes = nodes.child(walk, name_hash).await;
    }
    nodes
}

async fn staged_node(walk: &DirtyWalk, nodes: DirtyNodes) -> Option<Node> {
    if !nodes.staged.is_valid_or_root_node_id() {
        return None;
    }
    walk.state_staged
        .node(walk.repository.clone(), nodes.staged)
        .await
        .ok()
}

/// Marks `path`, which `names` reaches from `base`.
///
/// The filter is asked about the path once it is resolved, entering each link on the way: as what
/// the working tree holds there, else as the node the staged tree holds, a link as a directory, and
/// as a directory where neither holds anything. A path the trees track is past the ignore slot. A
/// path the working tree lacks is asked about as a deletion, which asks the view where the walk is
/// forced too ([`FilterMode::absence`]). Where the filter leaves out what the working tree holds
/// and the trees hold a node of the other kind, that node is asked about as what it is
/// ([`dirty_replaced_node`]). A path the filter leaves out whatever it holds is answered
/// before the working tree is read where the trees do not track it. A path the operation cannot
/// describe is an error and not an absent path: reading it as absent would mark a file that is
/// there as deleted.
#[lore_macro::test_pub]
async fn dirty_named_path<C: FileCheck>(
    walk: &CheckedWalk<C>,
    base: DirtyNodes,
    names: &RelativePath,
    path: &RelativePath,
) -> Result<(), DirtyError> {
    let filter = &walk.repository.filter;
    let force = execution_context().globals().force();
    let parent = filter.parent_exclusion_states(path);
    let pruned = !force && filter.excludes_any_kind(parent, path, FilterMode::Full);
    dirty_resolved_path(walk, base, names, path, parent, force, pruned).await
}

/// [`dirty_named_path`] past the answer its parent gives, `parent` being the filter verdict at the
/// parent, `force` whether the walk is forced past the filter, and `pruned` whether the filter
/// leaves out the path whatever it holds.
async fn dirty_resolved_path<C: FileCheck>(
    walk: &CheckedWalk<C>,
    base: DirtyNodes,
    names: &RelativePath,
    path: &RelativePath,
    parent: FilterStates,
    force: bool,
    pruned: bool,
) -> Result<(), DirtyError> {
    let mut nodes = base;
    let mut remaining = names.clone();
    let mut beside = false;
    while !remaining.is_empty() {
        let name_hash = crate::hash::hash_string(remaining.pop_root());
        nodes = nodes.child(walk, name_hash).await;
        if !beside
            && walk.mount.is_none()
            && walk.operation.is_some()
            && nodes.staged.is_valid_node_id()
        {
            beside = spelled_beside_tree(walk, nodes.staged, path, &remaining).await?;
        }
        if !remaining.is_empty()
            && let Some(&reference) = walk.link_reference(nodes.staged)
            && let Some(link) = staged_node(walk, nodes).await
        {
            let depth = path.as_str().split('/').count() - remaining.as_str().split('/').count();
            let at = leading_names(path.as_str(), depth);
            let (linked, base) = linked_walk(walk, reference, link.linked_node(), at).await?;
            return Box::pin(dirty_resolved_path(
                &linked, base, &remaining, path, parent, force, pruned,
            ))
            .await;
        }
    }

    if beside && nodes.staged.is_valid_node_id() {
        return Box::pin(scan_named_beside(walk, path)).await;
    }

    if pruned && !tracks(walk, nodes, None).await? {
        walk.repository
            .filter
            .emit_excludes_any_kind(parent, path, FilterMode::Full);
        lore_trace!("Path excluded by filter: {}", path.as_str());
        return Ok(());
    }

    // A block of its own, so the future marking the path does not hold the staged node beside it.
    let marking = {
        let info = walk
            .operation()?
            .file_info(path)
            .await
            .forward_any::<DirtyError>("Failed to describe a path in the working tree")?;
        let staged = staged_node(walk, nodes).await;
        let is_directory = if info.exists() {
            info.is_dir()
        } else {
            Node::asked_as_directory(staged.as_ref())
        };
        let (states, excluded) = if !force {
            let (states, mut reason, asks) = walk.repository.filter.child_untracked_reason(
                parent,
                path,
                is_directory,
                FilterMode::TRACKED,
            );
            if asks && tracks(walk, nodes, Some(is_directory)).await? {
                reason = walk.repository.filter.tracked_reason(
                    states,
                    path,
                    is_directory,
                    FilterMode::TRACKED,
                );
            }
            (states, Filter::emit(path, reason))
        } else if info.exists() {
            walk.repository.filter.child_emit_unless_forced(
                true,
                FilterMode::View,
                parent,
                path,
                is_directory,
                FilterMode::TRACKED,
            )
        } else {
            walk.repository.filter.child_emit_excludes(
                parent,
                path,
                is_directory,
                FilterMode::TRACKED.absence(true),
            )
        };
        let staged_parent = StagedParent::below(base.staged, names.parent().unwrap_or_default());
        if excluded {
            lore_trace!("Path excluded by filter: {}", path.as_str());
            if !info.exists() || !holds_any(nodes) {
                return Ok(());
            }
            Either::Right(Box::pin(dirty_replaced_node(
                walk,
                (nodes, staged),
                staged_parent,
                path,
                is_directory,
                parent,
            )))
        } else {
            Either::Left(dirty_path(
                walk,
                nodes,
                staged,
                staged_parent,
                path,
                info,
                states,
            ))
        }
    };
    marking.await.map(drop)
}

/// Whether the last component of `path` before `remaining`, the components of a path of the
/// working tree a walk with no mount has yet to resolve, which `node` of the staged tree stands
/// for, is spelled other than the node's name while the working tree holds the node's spelling
/// beside it ([`holds_tree_spelling`]). Compares the name, which copies nothing, and reads the
/// directory holding the component only where it is spelled otherwise.
async fn spelled_beside_tree(
    walk: &DirtyWalk,
    node: NodeID,
    path: &RelativePath,
    remaining: &RelativePath,
) -> Result<bool, DirtyError> {
    let resolved = match remaining.len() {
        0 => path.as_str(),
        rest => &path.as_str()[..path.len() - rest - 1],
    };
    let (parent, name) = resolved.rsplit_once('/').unwrap_or(("", resolved));
    if walk
        .state_staged
        .node_name_is(walk.repository.clone(), node, name)
        .await
        .forward::<DirtyError>("Failed to read the name of a node")?
    {
        return Ok(false);
    }
    Box::pin(holds_tree_spelling(
        walk.operation()?,
        &walk.state_staged,
        &walk.repository,
        node,
        parent,
        name,
    ))
    .await
    .forward::<DirtyError>("Failed to read the spellings of a path")
}

/// Marks `path`, a path a caller names in another spelling than the tree's while the working
/// tree holds the tree's spelling beside it, as a status scan of the path marks it: what the
/// other spelling holds below the tracked node, the tracked entry left as it is. Reading the
/// content where marking alone reads none, only for such a path. The scan reads the directory
/// holding the component spelled otherwise for the spellings it holds once more, as a status scan
/// of the path does, so the directory is read twice: only such a path pays the second read.
///
/// A cold path, boxed by its caller: only a named path in another spelling reaches it.
async fn scan_named_beside(walk: &DirtyWalk, path: &RelativePath) -> Result<(), DirtyError> {
    let mut changes = crate::state::diff_filesystem_queuing(
        walk.operation()?,
        crate::fs::filesystem_provider::FilesystemDiffTree {
            repository: walk.repository.clone(),
            state: walk.state_staged.clone(),
        },
        crate::fs::filesystem_provider::FilesystemDiffTree {
            repository: walk.repository.clone(),
            state: walk.state_current.clone(),
        },
        Some(path.clone()),
        FilterMode::Full,
        crate::fs::filesystem_provider::FilesystemDiffIntent::MarkDirty,
        Arc::new(Vec::new()),
        None,
    )
    .await
    .forward::<DirtyError>("Failed to scan a path in another spelling")?;
    while changes.next().await.is_some() {}
    changes
        .finish()
        .await
        .forward::<DirtyError>("Failed to scan a path in another spelling")?;
    Ok(())
}

/// Whether either tree holds a node where `nodes` names one.
fn holds_any(nodes: DirtyNodes) -> bool {
    nodes.current.is_valid_node_id() || nodes.staged.is_valid_node_id()
}

/// Marks the node `nodes` names at `path` as one the working tree lacks, where the filter leaves
/// out what the working tree holds there, a directory where `is_directory` says, and the node is
/// of the other kind: the node is asked about as what it is, by the view alone, as a child the
/// working tree lacks is ([`absent_child_states`]), `states` being the verdict at the directory
/// `parent` reaches. `staged` is the node `nodes` names in the staged tree, as the caller read it.
/// A node of the current revision the staged tree holds elsewhere, as a dirty move leaves it, is
/// no replaced node ([`held_elsewhere`]). Answers false, as [`dirty_path`] does for a path it adds
/// nothing for.
///
/// A cold path, which its callers box: a walk meets it only for an entry the filter leaves out
/// where the trees hold a node.
async fn dirty_replaced_node<C: FileCheck>(
    walk: &CheckedWalk<C>,
    (nodes, staged): (DirtyNodes, Option<Node>),
    parent: StagedParent<'_>,
    path: &RelativePath,
    is_directory: bool,
    states: FilterStates,
) -> Result<bool, DirtyError> {
    let replaced = match staged {
        Some(node) => node,
        None if nodes.current.is_valid_node_id() => {
            let current = walk
                .state_current
                .node(walk.repository.clone(), nodes.current)
                .await
                .forward::<DirtyError>("Failed to read the node a type change replaced")?;
            if !nodes.staged.is_valid_or_root_node_id()
                && held_elsewhere(walk, nodes.current, current.node_type()).await?
            {
                return Ok(false);
            }
            current
        }
        None => return Ok(false),
    };
    if Node::asked_as_directory(Some(&replaced)) == is_directory {
        return Ok(false);
    }
    let Some(replaced_states) = absent_child_states(walk, states, path, &replaced) else {
        return Ok(false);
    };
    dirty_path(
        walk,
        nodes,
        staged,
        parent,
        path,
        FileInfo::NotExist,
        replaced_states,
    )
    .await
}

/// Whether the trees track what `nodes` names as a directory where `is_directory` says, or as either
/// kind where it is `None`: the current revision tracks all it holds, and the staged tree what it
/// stages or holds from the revision it was built on, wherever it has since moved it
/// ([`State::tracks`]). An add or a copy only marked dirty is not tracked.
async fn tracks(
    walk: &DirtyWalk,
    nodes: DirtyNodes,
    is_directory: Option<bool>,
) -> Result<bool, DirtyError> {
    let as_asked = |directory: bool| is_directory.is_none_or(|asked| asked == directory);
    if nodes.current.is_valid_node_id() {
        if is_directory.is_none() {
            return Ok(true);
        }
        if let Ok(current) = walk
            .state_current
            .node(walk.repository.clone(), nodes.current)
            .await
            && as_asked(Node::asked_as_directory(Some(&current)))
        {
            return Ok(true);
        }
    }
    let Some(staged) = staged_node(walk, nodes).await else {
        return Ok(false);
    };
    let flags = NodeFlags::from_bits_retain(staged.flags);
    if !as_asked(!flags.contains(NodeFlags::File)) {
        return Ok(false);
    }
    walk.state_staged
        .tracks(&walk.repository, nodes.staged, flags)
        .await
        .forward::<DirtyError>("Failed to read the revision the staged tree was built on")
}

/// The walk marking the trees of the link `reference` names, pinned at `pin` and mounted at `at`,
/// opened once per call and mount path, and the nodes it starts from.
async fn linked_walk<C: FileCheck>(
    walk: &CheckedWalk<C>,
    reference: LinkReference,
    pin: NodeLink,
    at: &str,
) -> Result<(Arc<CheckedWalk<C>>, DirtyNodes), DirtyError> {
    let cached = walk
        .linked
        .mounts
        .lock()
        .iter()
        .find(|(linked, walk)| {
            linked.local_node() == reference.local_node()
                && walk
                    .mount
                    .as_ref()
                    .is_some_and(|mount| mount.at.as_str() == at)
        })
        .map(|(_, linked)| linked.clone());
    let linked = if let Some(linked) = cached {
        linked
    } else {
        let linked = Arc::new(Box::pin(open_linked_walk(walk, &reference, pin, at)).await?);
        walk.linked.mounts.lock().push((reference, linked.clone()));
        linked
    };

    let base = DirtyNodes {
        current: pin.node,
        staged: pin.node,
    };
    Ok((linked, base))
}

/// The walk marking the trees of the link `reference` names, pinned at `pin` and mounted at `at`,
/// opened for [`linked_walk`] with the check `walk`'s check gives it ([`FileCheck::linked`]).
/// Boxed there, as each link opens one walk a call.
async fn open_linked_walk<C: FileCheck>(
    walk: &CheckedWalk<C>,
    reference: &LinkReference,
    pin: NodeLink,
    at: &str,
) -> Result<CheckedWalk<C>, DirtyError> {
    let trees = walk
        .linked
        .trees
        .get_or_open(
            (pin.repository, pin.revision),
            LinkedTrees::pins,
            || async {
                let staged = open_shared_linked_state(
                    &walk.repository,
                    &walk.state_staged,
                    pin.repository,
                    pin.revision,
                )
                .await
                .forward::<DirtyError>("Failed to deserialize linked staged state")?;
                open_linked_trees(walk, pin.repository, staged).await
            },
            || async {
                let (_, staged) = pin
                    .open(&walk.repository)
                    .await
                    .forward::<DirtyError>("Failed to deserialize linked staged state")?;
                open_linked_trees(walk, pin.repository, staged).await
            },
        )
        .await?;
    let check = walk.check.linked(walk, reference, trees.pins()).await?;
    let LinkedTrees {
        repository,
        state_current,
        state_staged,
        linked,
    } = trees;
    let source = state_staged
        .node_path_below(repository.clone(), pin.node, ROOT_NODE)
        .await
        .forward::<DirtyError>("Failed to read the path a link mounts")?
        .unwrap_or_default();
    let mut walk_linked = DirtyWalk::new(
        walk.operation()?.clone(),
        repository,
        state_current,
        state_staged,
        walk.stats.clone(),
        None,
    )
    .await?;
    walk_linked.mount = Some(Box::new(Mount {
        at: RelativePath::new_from_clean_parts(at, ""),
        source,
    }));
    Ok(CheckedWalk {
        walk: walk_linked,
        linked,
        check,
    })
}

/// The trees the mounts of `linked` marking `state_staged` mark, with the revision it is staged on.
async fn open_linked_trees<C>(
    walk: &DirtyWalk,
    linked: RepositoryId,
    state_staged: Arc<State>,
) -> Result<LinkedTrees<C>, DirtyError> {
    let repository = walk.repository.to_link_context(linked).await;
    let committed = state_staged.committed_revision();
    let state_current = if committed == state_staged.revision() {
        state_staged.clone()
    } else {
        State::deserialize(repository.clone(), committed)
            .await
            .forward::<DirtyError>("Failed to deserialize linked state")?
    };
    Ok(LinkedTrees {
        repository,
        state_current,
        state_staged,
        linked: Arc::default(),
    })
}

/// Pin the mounts of each repository the walk marked inside to its linked staged state, innermost
/// first, or to its committed revision where that state holds nothing staged or dirty and has no
/// merge, cherry-pick or revert in progress.
async fn repin_dirty_links<C: FileCheck>(walk: &CheckedWalk<C>) -> Result<(), DirtyError> {
    let mounts = std::mem::take(&mut *walk.linked.mounts.lock());
    if mounts.is_empty() {
        return Ok(());
    }
    let token = walk
        .repository
        .try_write_token()
        .expect("dirty requires write access");
    for (_, mounts) in group_by(mounts, |(reference, linked)| {
        (
            reference.repository,
            Arc::as_ptr(&linked.state_staged) as usize,
        )
    }) {
        let (reference, linked) = &mounts[0];
        // Every mount's walk marks the one tree its repository's mounts share.
        Box::pin(repin_dirty_links(linked)).await?;

        if !linked.state_staged.is_dirty() {
            continue;
        }

        let holding = mounts_holding_changes(
            (&walk.repository, &walk.state_staged),
            (&linked.repository, &linked.state_staged),
            &mounts
                .iter()
                .map(|(reference, _)| reference.local_node())
                .collect::<Vec<_>>(),
        )
        .await
        .forward::<DirtyError>("Failed to read the mounts the walk marked")?;
        settle_linked_staged_state(
            &walk.state_staged,
            walk.repository.clone(),
            sharing_mounts(&linked.state_staged, &holding),
            reference.branch,
            &(linked.repository.clone(), linked.state_staged.clone()),
            LinkedStagedContent::of(&linked.state_staged, &linked.repository).await,
            token,
        )
        .await
        .forward::<DirtyError>("Failed to update link pin")?;
    }
    Ok(())
}

/// Where the staged directory a path is a child of is reached from.
///
/// A walk descending a directory holds that directory's node and names nothing further. A path a
/// caller names outright has ancestors nothing has visited, so `names` reaches from the node the
/// walk starts at down to the path's parent.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) struct StagedParent<'a> {
    base: NodeID,
    names: Option<&'a str>,
}

impl<'a> StagedParent<'a> {
    /// The directory node a walk is descending, which the staged tree already holds.
    fn node(base: NodeID) -> Self {
        StagedParent { base, names: None }
    }

    /// The node `names` reaches from `base`, for a path a caller named outright.
    fn below(base: NodeID, names: &'a str) -> Self {
        StagedParent {
            base,
            names: Some(names),
        }
    }

    /// Whether the path is one a caller named, spelled as the caller spelled it rather than as the
    /// file system holds it.
    fn named(self) -> bool {
        self.names.is_some()
    }

    /// The directory node, creating the ones that lead to it where the staged tree lacks them, or
    /// the node that is no directory they would lead through ([`ParentChain::Through`]).
    ///
    /// Asked for only where something is added below it, so a path that turns out to need no
    /// marker leaves no directory behind.
    async fn resolve(self, walk: &DirtyWalk) -> Result<ParentChain, DirtyError> {
        match self.names.filter(|names| !names.is_empty()) {
            Some(names) => {
                ensure_dirty_parent_dirs(&walk.repository, &walk.state_staged, self.base, names)
                    .await
            }
            None => Ok(ParentChain::Reached(self.base)),
        }
    }
}

/// Replaces `file`, the node a dirty add's chain of directories stops at with `below` of its names
/// below it, with a directory: the walk adds what the working tree holds at `path`, below the
/// file's path, so the working tree holds a directory there. The file is marked as one the working
/// tree lacks ([`dirty_delete_node`]) and a directory added beside it, as [`dirty_path_beside`]
/// does for an entry of another kind, with the rest of the chain below it. A link, which a walk
/// enters rather than adds below, is left as [`ParentChain::Through`] says. Boxed by its callers,
/// as only a type change takes it.
async fn replace_file_on_chain(
    walk: &DirtyWalk,
    file: NodeID,
    below: usize,
    path: &RelativePath,
) -> Result<ParentChain, DirtyError> {
    let parent = {
        let node = walk
            .state_staged
            .node(walk.repository.clone(), file)
            .await
            .forward::<DirtyError>("Failed to read a file on the chain of a dirty add")?;
        if !node.is_file() {
            return Ok(ParentChain::Through { node: file, below });
        }
        node.parent
    };
    let directory_path = path.parent().unwrap_or_default();
    let file_path = RelativePath::new_from_clean_parts(
        leading_names(
            directory_path,
            names_in(directory_path).saturating_sub(below),
        ),
        "",
    );
    lore_trace!("Dirty delete of a file a directory replaced: {file_path}");
    dirty_delete_node(
        walk,
        file,
        &file_path,
        false,
        FilterStates::ROOT,
        &mut String::new(),
    )
    .await?;
    let directory = dirty_add_directory(walk, parent, file_path.name(), file_path.as_str()).await?;
    ensure_dirty_parent_dirs(
        &walk.repository,
        &walk.state_staged,
        directory,
        trailing_names(directory_path, below),
    )
    .await
}

/// Counts `path`, a working-tree path, as a path the walk leaves unmarked, as it runs through a
/// node of the staged tree that is no directory, with `below` of its names below that node
/// ([`ParentChain::Through`]), and words the first such path, naming both by their working-tree
/// paths, for the one warning the walk ends with ([`warn_through_no_directory`]).
fn skip_through_no_directory(walk: &DirtyWalk, path: &RelativePath, below: usize) {
    if walk.stats.through_count.fetch_add(1, Ordering::Relaxed) > 0 {
        return;
    }
    let at = path
        .as_str()
        .rsplitn(below + 1, '/')
        .last()
        .unwrap_or_default();
    let _ = walk
        .stats
        .through_first
        .set(format!("Cannot mark {path} dirty: {at} is not a directory"));
}

/// Warns once of the paths a walk left unmarked, as each runs through a node that is no
/// directory, naming the first and counting the rest ([`skip_through_no_directory`]).
fn warn_through_no_directory(stats: &DirtyStats) {
    let skipped = stats.through_count.load(Ordering::Relaxed);
    match (skipped, stats.through_first.get()) {
        (1, Some(first)) => lore_warn!("{first}"),
        (2, Some(first)) => {
            lore_warn!("{first}; 1 more path through a node that is not a directory is not marked");
        }
        (_, Some(first)) => lore_warn!(
            "{first}; {} more paths through a node that is not a directory are not marked",
            skipped - 1
        ),
        _ => {}
    }
}

/// The staged node of a directory on disk the walk is about to descend, adding it where the
/// staged tree holds none.
///
/// `None` where the trees the walk marks do not reach it. The staged tree is derived from the
/// current one, so a directory the current revision holds and the staged tree does not was
/// dropped from it.
async fn dirty_directory_node(
    walk: &DirtyWalk,
    nodes: DirtyNodes,
    parent: StagedParent<'_>,
    in_current_revision: bool,
    relative_path: &RelativePath,
) -> Result<Option<NodeID>, DirtyError> {
    if nodes.staged.is_valid_or_root_node_id() {
        return Ok(Some(nodes.staged));
    }
    if in_current_revision {
        lore_trace!(
            "Dirty directory is not held by the staged tree, not recursed: {}",
            relative_path.as_str()
        );
        return Ok(None);
    }

    let mut chain = parent.resolve(walk).await?;
    if let ParentChain::Through { node, below } = chain {
        chain = Box::pin(replace_file_on_chain(walk, node, below, relative_path)).await?;
    }
    let parent = match chain {
        ParentChain::Reached(parent) => parent,
        ParentChain::Through { below, .. } => {
            skip_through_no_directory(walk, relative_path, below + 1);
            return Ok(None);
        }
    };
    dirty_add_directory(walk, parent, relative_path.name(), relative_path.as_str())
        .await
        .map(Some)
}

/// Process a single path and determine the dirty action.
///
/// `nodes` names the path in each tree and `parent` reaches the staged directory it is a child
/// of, both established by the caller. `relative_path` is the working tree's path, which the
/// walk's operation answers for, while the trees marked can be a layer's.
///
/// `staged` is the node `nodes` names in the staged tree, and `info` what the working tree holds at
/// `relative_path`, as the caller read them. A file the staged tree marks moved and not staged is
/// marked modified as well, keeping its move ([`content_change`]). A file the walk's check matches
/// is settled by it only where the file system spells its name as the trees hold it
/// ([`spelled_as_held`]).
///
/// `states` is the filter verdict the caller reached for `relative_path`, which
/// the recursions below inherit instead of folding the path again per node.
///
/// Answers whether it added a node to the staged directory `parent` reaches, prepending it there.
#[allow(clippy::too_many_arguments)]
async fn dirty_path<C: FileCheck>(
    walk: &CheckedWalk<C>,
    nodes: DirtyNodes,
    staged: Option<Node>,
    parent: StagedParent<'_>,
    relative_path: &RelativePath,
    info: FileInfo,
    states: FilterStates,
) -> Result<bool, DirtyError> {
    let DirtyWalk {
        repository,
        state_staged,
        mask,
        ..
    } = &walk.walk;

    if let Some(mask) = mask.as_deref()
        && is_path_under_layer_mask(relative_path.as_str(), mask)
    {
        lore_trace!("Path inside layer mount, not a parent path: {relative_path}");
        return Ok(false);
    }

    let (exists_on_disk, is_dir) = (info.exists(), info.is_dir());

    if let Some(&reference) = walk.link_reference(nodes.staged)
        && let Some(link) = staged
    {
        if !exists_on_disk {
            lore_trace!("Link mount absent from the working tree, not marked: {relative_path}");
            return Ok(false);
        }
        let (linked, base) =
            linked_walk(walk, reference, link.linked_node(), relative_path.as_str()).await?;
        Box::pin(dirty_path(
            &linked,
            base,
            staged_node(&linked, base).await,
            StagedParent::node(base.staged),
            relative_path,
            info,
            states,
        ))
        .await?;
        return Ok(false);
    }

    if exists_on_disk && staged.is_some_and(|node| !holds_name_for(&node, is_dir)) {
        return Box::pin(dirty_path_beside(
            walk,
            nodes,
            staged,
            parent,
            relative_path,
            info,
            states,
        ))
        .await;
    }

    let marks = StagedMarks::of(staged);
    let nodes = if nodes.current.is_valid_node_id() && !nodes.staged.is_valid_or_root_node_id() {
        Box::pin(apart_from_moved_away(walk, nodes)).await?
    } else {
        apart_from_moved(nodes, marks.moved)
    };
    let staged_node = nodes
        .staged
        .is_valid_or_root_node_id()
        .then_some(nodes.staged);
    let staged_pending_add = marks.added;

    // A pending add is never committed, but when the staged tree has no anchor
    // yet it shares storage with `state_current` and resolves there too; exclude
    // it so re-dirtying that node (e.g. recursing a dirtied committed parent)
    // keeps it an add rather than a modify.
    let in_current_revision = !staged_pending_add && nodes.current.is_valid_or_root_node_id();

    if exists_on_disk && is_dir {
        let moved_here = !nodes.current.is_valid_or_root_node_id() && marks.moved_directory;
        // A new directory is itself an add; mark it so an empty one is tracked
        // even though the child recursion finds no files to anchor it.
        let Some(staged_node) =
            dirty_directory_node(walk, nodes, parent, in_current_revision, relative_path).await?
        else {
            return Ok(false);
        };
        let added = !nodes.staged.is_valid_or_root_node_id();
        // Directory on disk -> recurse children
        lore_trace!("Dirty directory recurse: {}", relative_path.as_str());
        dirty_directory(
            walk,
            DirtyNodes {
                current: nodes.current,
                staged: staged_node,
            },
            parent,
            relative_path,
            (states, moved_here),
        )
        .await?;
        return Ok(added);
    } else if exists_on_disk && in_current_revision {
        let action = marks.change;
        if walk
            .check
            .matches(walk, nodes.current, relative_path, &info)
            .await?
            && spelled_as_held(walk, nodes, relative_path, parent).await?
        {
            walk.check.matched(walk, nodes, marks, parent).await?;
            return Ok(false);
        }

        // File on disk + in revision -> Modify
        lore_trace!("Dirty modify: {}", relative_path.as_str());
        mark_modified(walk, staged_node.unwrap_or(nodes.current), action).await?;
    } else if exists_on_disk {
        // Skip when already tracked so a repeated dirty doesn't duplicate the node.
        if let Some(staged_node) = staged_node {
            if marks.moved_file {
                lore_trace!("Dirty modify of a move: {}", relative_path.as_str());
                mark_modified(
                    walk,
                    staged_node,
                    NodeFlags::DirtyModify | NodeFlags::DirtyMove,
                )
                .await?;
            }
        } else {
            lore_trace!("Dirty add: {}", relative_path.as_str());
            let mut chain = parent.resolve(walk).await?;
            if let ParentChain::Through { node, below } = chain {
                chain = Box::pin(replace_file_on_chain(walk, node, below, relative_path)).await?;
            }
            match chain {
                ParentChain::Reached(parent) => {
                    dirty_add(walk, parent, relative_path.name()).await?;
                    return Ok(true);
                }
                ParentChain::Through { below, .. } => {
                    skip_through_no_directory(walk, relative_path, below + 1);
                }
            }
        }
    } else if in_current_revision {
        // Not on disk + in revision -> Delete
        lore_trace!("Dirty delete: {}", relative_path.as_str());
        dirty_delete(
            walk,
            staged_node.unwrap_or(nodes.current),
            relative_path,
            states,
            &mut String::new(),
            true,
        )
        .await?;
    } else if let Some(staged_node) = staged_node {
        // Not on disk + not in revision at this path + exists in staged tree: a reverted add, or a
        // node the revision holds at another path, which a dirty move took here.
        let (dirty_add, added, parent, is_directory, flags) = state_staged
            .node(repository.clone(), staged_node)
            .await
            .forward::<DirtyError>("Failed to get staged node")
            .map(|node| {
                (
                    node.reverts_as_add(),
                    node.is_added(),
                    node.parent,
                    node.is_directory(),
                    node.flags,
                )
            })?;
        if dirty_add {
            lore_trace!(
                "Dirty reverted add, discarding node: {}",
                relative_path.as_str()
            );
            let added = Added {
                node: staged_node,
                parent,
                is_directory,
                flags,
            };
            discard_dirty_add(walk, added, true, &mut String::new()).await?;
        } else if !added {
            lore_trace!("Dirty delete of a moved node: {}", relative_path.as_str());
            dirty_delete(
                walk,
                staged_node,
                relative_path,
                states,
                &mut String::new(),
                false,
            )
            .await?;
        } else {
            lore_trace!(
                "Dirty ignore (not on disk, not in revision): {}",
                relative_path.as_str()
            );
        }
    } else {
        // Not on disk + not in revision + not in staged -> Ignore
        lore_trace!(
            "Dirty ignore (not on disk, not in revision): {}",
            relative_path.as_str()
        );
    }

    Ok(false)
}

/// What [`dirty_path`] reads of the staged node at its path, taken before the walk awaits anything,
/// so the node is not held across the awaits.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) struct StagedMarks {
    /// Marked dirty as moved.
    moved: bool,
    /// Marked dirty as added.
    added: bool,
    /// A directory marked dirty as moved and not staged.
    moved_directory: bool,
    /// A file marked dirty as moved and not staged.
    moved_file: bool,
    /// The dirty action a change to its content marks ([`content_change`]).
    change: NodeFlags,
    /// Marked dirty and not staged.
    dirty: bool,
}

impl StagedMarks {
    fn of(staged: Option<Node>) -> Self {
        let unstaged_move = staged.filter(|node| node.is_dirty_move() && !node.is_staged());
        StagedMarks {
            moved: staged.is_some_and(|node| node.is_dirty_move()),
            added: staged.is_some_and(|node| node.is_dirty_add()),
            moved_directory: unstaged_move.is_some_and(|node| node.is_directory()),
            moved_file: unstaged_move.is_some_and(|node| node.is_file()),
            change: content_change(staged),
            dirty: staged.is_some_and(|node| node.is_dirty() && !node.is_staged()),
        }
    }
}

/// Whether `staged`, the node the staged tree holds at a path whose working-tree entry is a
/// directory where `is_dir`, holds the path's name for that entry: not where it is staged for
/// deletion, or of the other kind, a link counting as either.
fn holds_name_for(staged: &Node, is_dir: bool) -> bool {
    !staged.is_staged_delete() && (staged.is_link() || staged.is_file() != is_dir)
}

/// Whether [`dirty_path`] of an entry the working tree holds, a directory where `is_dir`, marks
/// `staged`, the staged node at its path, deleted before it adds the entry beside it
/// ([`dirty_path_beside`]): a node of the other kind not staged for deletion, which the mark may
/// free where it was only marked added.
fn deletes_beside(staged: &Node, is_dir: bool) -> bool {
    !staged.is_staged_delete() && !holds_name_for(staged, is_dir)
}

/// [`dirty_path`] of an entry the working tree holds where the staged tree's node `nodes` names,
/// `staged`, does not hold the name for it ([`holds_name_for`]): the entry is added beside that
/// node, as a stage adds a node of another kind beside it, and lookups take it
/// ([`State::find_live_subnode`]). A node of the other kind not staged for deletion is marked
/// deleted first, as the working tree no longer holds it ([`deletes_beside`]). Boxed by its
/// caller, as only such an entry takes it. Answers whether it added the entry's node, as
/// [`dirty_path`] does.
#[allow(clippy::too_many_arguments)]
async fn dirty_path_beside<C: FileCheck>(
    walk: &CheckedWalk<C>,
    nodes: DirtyNodes,
    staged: Option<Node>,
    parent: StagedParent<'_>,
    relative_path: &RelativePath,
    info: FileInfo,
    states: FilterStates,
) -> Result<bool, DirtyError> {
    if staged.is_some_and(|node| !node.is_staged_delete()) {
        lore_trace!("Dirty delete of a node of another kind: {relative_path}");
        dirty_delete(
            walk,
            nodes.staged,
            relative_path,
            states,
            &mut String::new(),
            false,
        )
        .await?;
    }
    let apart = DirtyNodes {
        current: INVALID_NODE,
        staged: INVALID_NODE,
    };
    dirty_path(walk, apart, None, parent, relative_path, info, states).await
}

/// The dirty action that marks a change to the content of the file the staged tree holds as
/// `staged`: modified, and moved as well where it is marked moved and not staged, the move
/// standing beside the edit. A staged action stands beside the mark ([`State::node_mark`]).
fn content_change(staged: Option<Node>) -> NodeFlags {
    match staged {
        Some(node) if node.is_dirty_move() && !node.is_staged() => {
            NodeFlags::DirtyModify | NodeFlags::DirtyMove
        }
        _ => NodeFlags::DirtyModify,
    }
}

/// Marks `node` dirty with `action`, a change to its content, counting it as a modification.
async fn mark_modified(
    walk: &DirtyWalk,
    node: NodeID,
    action: NodeFlags,
) -> Result<(), DirtyError> {
    walk.state_staged
        .node_mark(
            &walk.repository,
            node,
            Mark::dirty(action, Ext::Set(NodeExtFlags::NoFlags), true),
        )
        .await
        .forward::<DirtyError>("Failed to mark node as dirty")?;
    walk.stats.modify_count.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// `nodes` with no node of the current revision where the staged tree holds a node marked dirty as
/// moved there (`moved`) and the revision holds another: the moved node carries its change, as it
/// does where the revision holds nothing at its new path, and the other node is no part of it.
fn apart_from_moved(nodes: DirtyNodes, moved: bool) -> DirtyNodes {
    if moved && nodes.current != nodes.staged {
        DirtyNodes {
            current: INVALID_NODE,
            staged: nodes.staged,
        }
    } else {
        nodes
    }
}

/// `nodes`, which name no node of the staged tree, with no node of the current revision where the
/// staged tree holds the revision's node elsewhere, moved away ([`held_elsewhere`]): the path is
/// new to the staged tree, and what the working tree holds there is no change of the moved node.
/// Boxed by its caller, which takes it only for such a path.
async fn apart_from_moved_away(
    walk: &DirtyWalk,
    nodes: DirtyNodes,
) -> Result<DirtyNodes, DirtyError> {
    let node_type = walk
        .state_current
        .node(walk.repository.clone(), nodes.current)
        .await
        .forward::<DirtyError>("Failed to read the current revision's node at a path")?
        .node_type();
    if held_elsewhere(walk, nodes.current, node_type).await? {
        Ok(DirtyNodes {
            current: INVALID_NODE,
            staged: INVALID_NODE,
        })
    } else {
        Ok(nodes)
    }
}

/// How a dirty walk settles a file both the working tree and the current revision hold: whether
/// the file matches the revision, which leaves it unmarked, what a match does, and the check of the
/// walk of each link the walk enters. A walk is generic over its check, so its futures hold only
/// what its own check reads.
#[lore_macro::test_pub]
pub(crate) trait FileCheck: Copy + Default + Send + Sync + 'static {
    /// Whether the file at `path`, which `info` describes, holds what the current revision's node
    /// `current` holds.
    fn matches(
        self,
        walk: &DirtyWalk,
        current: NodeID,
        path: &RelativePath,
        info: &FileInfo,
    ) -> impl Future<Output = Result<bool, DirtyError>> + Send;

    /// What a match does to the nodes `nodes` names, the staged one carrying `marks`, at a path
    /// `parent` reaches: nothing.
    fn matched(
        self,
        _walk: &DirtyWalk,
        _nodes: DirtyNodes,
        _marks: StagedMarks,
        _parent: StagedParent<'_>,
    ) -> impl Future<Output = Result<(), DirtyError>> + Send {
        async { Ok(()) }
    }

    /// The check of the walk `walk` opens for the link `reference` names, whose trees the mounts
    /// pinning `pins` share: this one.
    fn linked(
        self,
        _walk: &DirtyWalk,
        _reference: &LinkReference,
        _pins: [Hash; 2],
    ) -> impl Future<Output = Result<Self, DirtyError>> + Send {
        async move { Ok(self) }
    }
}

/// A check no file matches: the walk marks every file both trees hold modified.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Default)]
pub(crate) struct MarkEvery;

impl FileCheck for MarkEvery {
    /// Not an `async fn`, which would hold its arguments in every walk step's state.
    #[allow(clippy::manual_async_fn)]
    fn matches(
        self,
        _walk: &DirtyWalk,
        _current: NodeID,
        _path: &RelativePath,
        _info: &FileInfo,
    ) -> impl Future<Output = Result<bool, DirtyError>> + Send {
        async { Ok(false) }
    }
}

/// A check matching a file whose size and mode match the current revision's and whose modified
/// time matches its modified-time record. Its content is never read, so a file with no record, or
/// one a provider holding its state serves, is marked. A match clears the file's dirty mark,
/// unless the file is staged or marked moved, or the walk keeps marks.
#[derive(Clone, Copy, Default)]
struct RecordCheck {
    /// Whether a file matching its record keeps its mark: another mount of the linked repository,
    /// pinning a revision the walk's staged tree is or is staged on, exposes the node this walk's
    /// mount exposes, so the mark may stand for an edit below that mount.
    keeps_marks: bool,
}

impl FileCheck for RecordCheck {
    async fn matches(
        self,
        walk: &DirtyWalk,
        current: NodeID,
        path: &RelativePath,
        info: &FileInfo,
    ) -> Result<bool, DirtyError> {
        if walk.operation()?.holds_state() {
            return Ok(false);
        }
        let sized = current_file(walk, current, info)
            .await?
            .is_some_and(|node| node.size == info.size());
        Ok(sized && recorded_time_matches(&walk.repository, path, info.mtime()).await)
    }

    /// Clears the mark of a file marked dirty, neither staged nor marked moved, that the staged
    /// tree holds at the place the current revision holds it, unless the walk keeps marks
    /// ([`clear_mark`]).
    async fn matched(
        self,
        walk: &DirtyWalk,
        nodes: DirtyNodes,
        marks: StagedMarks,
        parent: StagedParent<'_>,
    ) -> Result<(), DirtyError> {
        if !self.keeps_marks && marks.dirty && !marks.moved && nodes.staged == nodes.current {
            clear_mark(walk, nodes.staged, parent).await?;
        }
        Ok(())
    }

    /// Keeps marks where another mount of the linked repository pinning one of `pins` exposes the
    /// node the link's mount exposes, and below a walk that keeps them.
    async fn linked(
        self,
        walk: &DirtyWalk,
        reference: &LinkReference,
        pins: [Hash; 2],
    ) -> Result<Self, DirtyError> {
        if self.keeps_marks {
            return Ok(self);
        }
        let keeps_marks = shares_mounted_node(
            &walk.repository,
            &walk.state_staged,
            &walk.link_references,
            *reference,
            &pins,
        )
        .await
        .forward::<DirtyError>("Failed to read the mounts of a link")?;
        Ok(RecordCheck { keeps_marks })
    }
}

/// A check matching a file whose content matches the current revision's, as `status --scan`
/// compares it, where the modified-time records speak for the current revision.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Default)]
pub(crate) struct ContentCheck;

impl FileCheck for ContentCheck {
    /// The comparison is boxed: inline, its future would be held by every step of the walk.
    async fn matches(
        self,
        walk: &DirtyWalk,
        current: NodeID,
        path: &RelativePath,
        info: &FileInfo,
    ) -> Result<bool, DirtyError> {
        let Some(node) = current_file(walk, current, info).await? else {
            return Ok(false);
        };
        let modification = Box::pin(crate::state::file_modified_against_node(
            walk.repository.clone(),
            &node,
            info.mtime(),
            info.size(),
            path,
            true,
            walk.operation()?,
            &lore_storage::ContentHashes::default(),
        ))
        .await
        .forward::<DirtyError>("Failed to compare a file to the current revision")?;
        Ok(!modification.is_modified())
    }
}

/// The current revision's node `current`, where it is a file and the file `info` describes has
/// its mode.
async fn current_file(
    walk: &DirtyWalk,
    current: NodeID,
    info: &FileInfo,
) -> Result<Option<Node>, DirtyError> {
    let node = walk
        .state_current
        .node(walk.repository.clone(), current)
        .await
        .forward::<DirtyError>("Failed to get current node")?;
    Ok((node.is_file() && !info.mode_differs_from(node.mode)).then_some(node))
}

/// Whether the working tree holds the file at `path` under the name the staged tree holds the node
/// `nodes` names by, or the current revision where the staged tree holds none, so a rename marked
/// in the staged tree stands for the spelling. A path a walk reached through a directory listing
/// is spelled as the file system holds it, and so is a path a caller named where a path names only
/// the entry spelled as it ([`CaseLookup::OnMiss`]), the file having been found at it. Any other
/// path a caller named is spelled as the caller spelled it, so the file system is asked whether it
/// holds that spelling, and its directory read for the spelling it holds where it holds another or
/// declines to say. Both questions are boxed: only those paths ask them, and inline the provider's
/// answer, 1568 bytes through SWFS's listing, would be held by every step of the walk.
async fn spelled_as_held(
    walk: &DirtyWalk,
    nodes: DirtyNodes,
    path: &RelativePath,
    parent: StagedParent<'_>,
) -> Result<bool, DirtyError> {
    let (tree, node) = if nodes.staged.is_valid_node_id() {
        (&walk.state_staged, nodes.staged)
    } else {
        (&walk.state_current, nodes.current)
    };
    let held = tree
        .node_name_is(walk.repository.clone(), node, path.name())
        .await
        .forward::<DirtyError>("Failed to read the name of a node")?;
    if !parent.named() {
        return Ok(held);
    }
    let operation = walk.operation()?;
    if operation.case_lookup() == CaseLookup::OnMiss {
        return Ok(held);
    }
    match Box::pin(operation.holds_name_exactly(path)).await {
        Some(true) => return Ok(held),
        Some(false) if held => return Ok(false),
        _ => {}
    }
    let directory = RelativePath::new_from_clean_parts(path.parent().unwrap_or_default(), "");
    let spellings = Box::pin(operation.names_folding_to(&directory, path.name()))
        .await
        .unwrap_or_default();
    let [spelling] = spellings.as_slice() else {
        return Ok(false);
    };
    tree.node_name_is(walk.repository.clone(), node, spelling)
        .await
        .forward::<DirtyError>("Failed to read the name of a node")
}

/// Clears the dirty mark of the staged tree's `node`, a file found matching the current revision
/// at the place the current revision holds it, and counts it so the walk stores the staged
/// tree. `node` is neither staged nor marked moved: a staged or moved node carries an action its
/// content does not settle.
///
/// A file a caller named has the marks above it cleared with its own, where nothing below keeps
/// them. A file a directory's listing reached has its own cleared alone, and the walk clears the
/// directory's once its entries are done ([`dirty_directory`]), so a directory of N cleared files
/// has its children read once rather than once per file.
async fn clear_mark(
    walk: &DirtyWalk,
    node: NodeID,
    parent: StagedParent<'_>,
) -> Result<(), DirtyError> {
    let state = &walk.state_staged;
    if parent.named() {
        state
            .node_clear(&walk.repository, node, Clear::Dirty)
            .await
            .forward::<DirtyError>("Failed to clear a stale dirty mark")?;
    } else {
        let block = state
            .block(walk.repository.clone(), NodeBlock::index(node))
            .await
            .forward::<DirtyError>("Failed to read the block of a stale dirty mark")?;
        state.node_clear_own(&block, node, OwnFlags::Dirty);
    }
    walk.stats.clear_count.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Mark a node as Dirty+Delete, recursing into directory children.
///
/// View-filtered descendants are pruned (not marked): a dirty-delete directory whose contents the
/// view excludes, such as `Templates` under `!/Templates/` and `/Templates/*`, must not re-mark its
/// filtered subtree as deleted. The children the view excludes are skipped, forced or not: the
/// working tree lacks what the view excludes without its having been deleted. The non-emitting
/// `child_excludes_tree` is used so a large pruned subtree does not produce a `FilterExclude` event
/// per node. The ignore slot is not asked: every descendant is a node the tree holds, which is past
/// it.
///
/// A node below marked dirty as added or copied and not staged leaves the tree
/// ([`discard_dirty_add`]); a staged one stays staged, marked dirty alone. A node `lore dirty move`
/// took away from the place the current revision holds it at goes back there to be marked deleted,
/// where that place is free, and the view filters its children at that place; where another node
/// holds it, the node keeps its move, for the commit to return it once the place frees
/// ([`State::node_return_unstaged_move`]). `name` is a buffer the walk keeps across nodes.
///
/// A directory below, and with `absent` the node itself, that the view does not create for itself
/// ([`Filter::creates_directory`]) stands in the working tree only for what is placed below
/// it, so it is marked only where something below it is.
async fn dirty_delete(
    walk: &DirtyWalk,
    node_id: NodeID,
    path: &RelativePath,
    states: FilterStates,
    name: &mut String,
    absent: bool,
) -> Result<(), DirtyError> {
    if let (_, Some(below)) = dirty_delete_node(walk, node_id, path, absent, states, name).await? {
        dirty_delete_below(walk, below, path, states, name).await?;
    }
    Ok(())
}

/// A directory [`dirty_delete_node`] marked deleted, or left to mark once something below it is,
/// whose children its walk marks next: the directory, its first child, its path where it went back
/// to the place the current revision holds it at, and whether it is still to mark.
struct DeletedDirectory {
    directory: NodeID,
    first_child: NodeID,
    returned_to: Option<RelativePath>,
    deferred: bool,
}

/// [`dirty_delete`] of `node_id`, which stands at `path`, without its children: answers whether the
/// node is marked, or was already, and the directory to walk below where it holds children to mark.
///
/// Where the working tree lacks the node (`absent`) and the view, which answers `states` there,
/// does not create it for itself ([`Filter::creates_directory`]), a directory is not marked,
/// and one holding children is answered deferred, for its walk to mark once it marks something
/// below it, unless the view hides everything below it ([`Filter::view_hides_below`]), so nothing
/// below it can be marked and its children aren't read. `states` is read only where `absent`.
async fn dirty_delete_node(
    walk: &DirtyWalk,
    node_id: NodeID,
    path: &RelativePath,
    absent: bool,
    states: FilterStates,
    name: &mut String,
) -> Result<(bool, Option<DeletedDirectory>), DirtyError> {
    let DirtyWalk {
        repository,
        state_staged: state,
        state_current: current,
        stats,
        ..
    } = walk;
    let (added, first_child, moved, is_directory) = {
        let node = state
            .node(repository.clone(), node_id)
            .await
            .forward::<DirtyError>("Failed deserializing state node block")?;
        if node.is_dirty_delete() {
            return Ok((true, None));
        }
        let added = (node.reverts_as_add() && !node.is_staged()).then_some(Added {
            node: node_id,
            parent: node.parent,
            is_directory: node.is_directory(),
            flags: node.flags,
        });
        let first_child = if node.is_directory() {
            node.child()
        } else {
            None
        };
        (
            added,
            first_child,
            node.is_dirty_move() && !node.is_staged(),
            node.is_directory(),
        )
    };
    if let Some(added) = added {
        // Boxed: only a reverted add takes it.
        Box::pin(discard_dirty_add(walk, added, false, name)).await?;
        return Ok((false, None));
    }
    if !moved
        && is_directory
        && absent
        && !repository
            .filter
            .creates_directory(states, path, first_child.is_none())
    {
        if repository.filter.view_hides_below(states, path) {
            return Ok((false, None));
        }
        return Ok((
            false,
            first_child.map(|first_child| DeletedDirectory {
                directory: node_id,
                first_child,
                returned_to: None,
                deferred: true,
            }),
        ));
    }

    lore_trace!("Dirty delete of node {} ({})", node_id, path.as_str());

    // Boxed: only a node a dirty move took from the place the current revision holds it at goes
    // back, and inline the return would sit in the future of every node the walk marks.
    let returned = if moved {
        Box::pin(state.node_return_removed_move(repository, current, node_id, name))
            .await
            .forward::<DirtyError>("Failed to return a moved node marked deleted")?
    } else {
        state
            .node_mark(repository, node_id, Mark::DIRTY_DELETE)
            .await
            .forward::<DirtyError>("Failed to mark node as dirty delete")?;
        Return::Stays
    };
    match returned {
        Return::Gone => return Ok((false, None)),
        Return::Stays | Return::Back => {
            stats.delete_count.fetch_add(1, Ordering::Relaxed);
        }
        Return::Held | Return::Parked | Return::Displaced => {}
    }
    let Some(first_child) = first_child else {
        return Ok((true, None));
    };
    let returned_to = match returned {
        Return::Back => Box::pin(returned_path(walk, node_id)).await?,
        _ => None,
    };
    Ok((
        true,
        Some(DeletedDirectory {
            directory: node_id,
            first_child,
            returned_to,
            deferred: false,
        }),
    ))
}

/// Marks the children of `deleted` deleted as [`dirty_delete`] does, each the view keeps, the
/// directory standing at `path`, where the view answers `states`, unless it went back elsewhere,
/// and then a deferred directory where it marked a child. Answers whether the directory is marked.
/// Only a directory below takes another box. Fails with `Cancelled`, before it reads the
/// directory's children, once the call is cancelled.
fn dirty_delete_below<'a>(
    walk: &'a DirtyWalk,
    deleted: DeletedDirectory,
    path: &'a RelativePath,
    states: FilterStates,
    name: &'a mut String,
) -> std::pin::Pin<Box<dyn Future<Output = Result<bool, DirtyError>> + Send + 'a>> {
    Box::pin(async move {
        check_cancelled()?;
        let DirtyWalk {
            repository,
            state_staged: state,
            ..
        } = walk;
        let (path, states) = match &deleted.returned_to {
            Some(returned) => (returned, repository.filter.exclusion_states(returned)),
            None => (path, states),
        };
        let mut child_node_iter = Some(deleted.first_child);
        let mut cycle = SiblingCycleGuard::new(deleted.directory);
        let mut marked = false;
        while let Some(child_node_id) = child_node_iter {
            let child_node = state
                .node(repository.clone(), child_node_id)
                .await
                .forward::<DirtyError>("Failed deserializing state node block")?;
            child_node
                .walk_step(child_node_id, deleted.directory, &mut cycle)
                .forward::<DirtyError>("Invalid node hierarchy in dirty delete walk")?;
            child_node_iter = child_node.sibling();

            let child_path = {
                let Some(child_name) = state
                    .node_name_ref_or_skip(repository.clone(), child_node_id)
                    .await
                    .forward::<DirtyError>("Failed to get child name")?
                else {
                    continue;
                };
                path.join(&*child_name)
            };

            let (child_states, excluded) = repository.filter.child_excludes_tree(
                states,
                &child_path,
                child_node.is_directory(),
                FilterMode::View,
            );
            if excluded {
                lore_trace!(
                    "Dirty delete skipping filtered child: {}",
                    child_path.as_str()
                );
                continue;
            }
            marked |=
                match dirty_delete_node(walk, child_node_id, &child_path, true, child_states, name)
                    .await?
                {
                    (_, Some(below)) => {
                        dirty_delete_below(walk, below, &child_path, child_states, name).await?
                    }
                    (child_marked, None) => child_marked,
                };
        }
        if !deleted.deferred {
            return Ok(true);
        }
        if marked {
            lore_trace!("Dirty delete of node {} ({})", deleted.directory, path);
            state
                .node_mark(repository, deleted.directory, Mark::DIRTY_DELETE)
                .await
                .forward::<DirtyError>("Failed to mark node as dirty delete")?;
            walk.stats.delete_count.fetch_add(1, Ordering::Relaxed);
        }
        Ok(marked)
    })
}

/// The path the walk spells for `node`, which went back to the place the current revision holds
/// it at ([`spelled_as_walked`]). `None` where the node lies outside the walk's mount, or the tree
/// holds it nowhere.
async fn returned_path(walk: &DirtyWalk, node: NodeID) -> Result<Option<RelativePath>, DirtyError> {
    let Some(tree) = walk
        .state_staged
        .node_path_below(walk.repository.clone(), node, ROOT_NODE)
        .await
        .forward::<DirtyError>("Failed to read the path of a node that went back")?
    else {
        return Ok(None);
    };
    Ok(spelled_as_walked(walk.mount.as_deref(), tree.as_str()))
}

/// The path a walk mounted at `mount` spells for the node the staged tree holds at `tree`: the
/// tree's path as it stands for the instance's own tree, and below the mount where it lies below
/// its source. `None` where it lies outside the source. The source's names compare without ASCII
/// case.
#[lore_macro::test_pub]
fn spelled_as_walked(mount: Option<&Mount>, tree: &str) -> Option<RelativePath> {
    let (at, source) = mount.map_or(("", ""), |mount| (mount.at.as_str(), mount.source.as_str()));
    let below = if source.is_empty() {
        tree
    } else {
        let below = tree.get(source.len()..)?;
        if !tree[..source.len()].eq_ignore_ascii_case(source) {
            return None;
        }
        match below.strip_prefix('/') {
            Some(below) => below,
            None if below.is_empty() => below,
            None => return None,
        }
    };
    Some(RelativePath::new_from_clean_parts(at, below))
}

/// The first `count` names of `path`, without a separator after them.
fn leading_names(path: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    path.match_indices('/')
        .nth(count - 1)
        .map_or(path, |(at, _)| &path[..at])
}

/// A node the working tree no longer holds that leaves the tree as a reverted add, as
/// [`discard_dirty_add`] takes it: one marked dirty as added or copied and not staged, and a staged
/// add [`dirty_path`] finds so ([`Node::reverts_as_add`]). Its ID, its parent, whether it is a
/// directory, and its flags.
struct Added {
    node: NodeID,
    parent: NodeID,
    is_directory: bool,
    flags: u16,
}

/// Discards `added`, a node marked dirty as added that the working tree no longer holds, with its
/// subtree, and where `clear_above`, the marks above it nothing else needs. A directory's
/// committed nodes leave first ([`leave_added_directory`]), where it holds one
/// ([`holds_committed_below`]); one that holds a node that cannot leave yet stays, marked as it is,
/// for the commit to return the node and drop the directory. `name` is a buffer the walk keeps
/// across nodes.
async fn discard_dirty_add(
    walk: &DirtyWalk,
    added: Added,
    clear_above: bool,
    name: &mut String,
) -> Result<(), DirtyError> {
    let DirtyWalk {
        repository,
        state_staged: state,
        stats,
        ..
    } = walk;
    if added.is_directory
        && holds_committed_below(walk, added.node).await?
        && !Box::pin(leave_added_directory(walk, added.node, name)).await?
    {
        return Ok(());
    }
    crate::state::node_discard_fused(state.clone(), repository.clone(), added.node)
        .await
        .forward::<DirtyError>("Failed to discard reverted dirty add node")?;
    if clear_above {
        crate::state::clear_propagation(state, repository, added.parent, added.flags)
            .await
            .forward::<DirtyError>("Failed to clear the marks above a reverted add")?;
    }
    stats.delete_count.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Most directories marked added that [`leave_added_directory`]'s worklist holds on the stack.
const ADDED_ON_STACK: usize = 8;

/// Whether `directory`, a directory marked dirty as added, holds a node neither added nor staged,
/// below it or below a directory marked added in it, which [`leave_added_directory`] takes out
/// before the discard. Read from the children's records alone, its worklist on the stack, so a
/// subtree all added costs no allocation.
async fn holds_committed_below(walk: &DirtyWalk, directory: NodeID) -> Result<bool, DirtyError> {
    let mut added: SmallVec<[NodeID; ADDED_ON_STACK]> = SmallVec::from_elem(directory, 1);
    while let Some(below) = added.pop() {
        let mut children = StateNodeChildrenIterator::new(
            walk.state_staged.clone(),
            walk.repository.clone(),
            below,
        )
        .await
        .forward::<DirtyError>("Failed to read the children of a reverted add")?;
        while let Some((child, record)) = children
            .next()
            .await
            .forward::<DirtyError>("Failed to read a node below a reverted add")?
        {
            if record.is_added() {
                if record.is_directory() {
                    added.push(child);
                }
            } else if !record.is_staged() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Takes each committed node out of `directory`, a directory marked dirty as added that the
/// working tree no longer holds, before its discard, and answers whether every one left.
/// A node `lore dirty move` took there goes back to the place the current revision holds it at, to
/// be marked deleted there as [`dirty_delete`] marks it, as the working tree holds it nowhere
/// ([`State::node_return_unstaged_move`]). One another node not staged holds that place for stays
/// with its move, which the commit returns once the place frees, and keeps the directory. One a
/// staged node keeps out, one the current revision does not hold, such as a copy, and one staged,
/// which only a directory staged as added holds, leave the tree with the directory, as a commit of
/// the directory gone takes them. A worklist of the directories marked added below, so the walk
/// takes no recursion.
async fn leave_added_directory(
    walk: &DirtyWalk,
    directory: NodeID,
    name: &mut String,
) -> Result<bool, DirtyError> {
    let DirtyWalk {
        repository,
        state_staged: state,
        state_current: current,
        ..
    } = walk;
    let mut added: SmallVec<[NodeID; ADDED_ON_STACK]> = SmallVec::from_elem(directory, 1);
    let mut left = true;
    while let Some(below) = added.pop() {
        let children = state
            .node_children(repository.clone(), below)
            .await
            .forward::<DirtyError>("Failed to read the children of a reverted add")?;
        for child in children {
            let record = state
                .node(repository.clone(), child)
                .await
                .forward::<DirtyError>("Failed to read a node below a reverted add")?;
            if record.is_added() {
                if record.is_directory() {
                    added.push(child);
                }
                continue;
            }
            if record.is_staged() {
                continue;
            }
            let (returned, _) = state
                .node_return_unstaged_move(
                    repository,
                    current.revision(),
                    child,
                    name,
                    ReturnOptions::default(),
                )
                .await
                .forward::<DirtyError>("Failed to return a node below a reverted add")?;
            match returned {
                Return::Back => {}
                Return::Held | Return::Parked => {
                    left = false;
                    continue;
                }
                Return::Stays | Return::Displaced | Return::Gone => continue,
            }
            let Some(child_path) = returned_path(walk, child).await? else {
                continue;
            };
            let states = repository.filter.exclusion_states(&child_path);
            dirty_delete(walk, child, &child_path, states, name, false).await?;
        }
    }
    Ok(left)
}

/// [`leave_added_directory`] of `directory`, a directory of `staged` marked dirty as added that
/// the working tree no longer holds, staged on `current`, through a walk marking deletions alone:
/// a removal another walk found takes the committed nodes out as `lore file dirty` takes them.
pub(crate) async fn leave_removed_added_directory(
    repository: &Arc<RepositoryContext>,
    current: &Arc<State>,
    staged: &Arc<State>,
    directory: NodeID,
) -> Result<bool, DirtyError> {
    let walk = DirtyWalk::marking_deletions(repository.clone(), current.clone(), staged.clone());
    let mut name = String::new();
    leave_added_directory(&walk, directory, &mut name).await
}

/// Add a new file node named `name` under `parent_staged` with Dirty+Add.
async fn dirty_add(walk: &DirtyWalk, parent_staged: NodeID, name: &str) -> Result<(), DirtyError> {
    let node = Node {
        flags: NodeFlags::File.bits(),
        name_hash: crate::hash::hash_string(name),
        ..Default::default()
    };

    let node_id = walk
        .state_staged
        .node_add(walk.repository.clone(), parent_staged, node, name)
        .await
        .forward::<DirtyError>("Failed to add dirty node")?;

    // Mark with propagation so reused committed ancestors are marked up to root,
    // not left clean under a dirty child where a non-scan status walk prunes them.
    walk.state_staged
        .node_mark(
            &walk.repository,
            node_id,
            Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true),
        )
        .await
        .forward::<DirtyError>("Failed to mark dirty add and propagate to parents")?;

    walk.stats.add_count.fetch_add(1, Ordering::Relaxed);

    Ok(())
}

/// Mark a new (untracked) directory node named `name` under `parent_staged` as Dirty+Add in the
/// staged tree, answering with the node it added. Mirrors `dirty_add` for the directory case so a
/// brand-new EMPTY directory is tracked even when the child recursion finds no files to anchor it.
async fn dirty_add_directory(
    walk: &DirtyWalk,
    parent_staged: NodeID,
    name: &str,
    relative_path: &str,
) -> Result<NodeID, DirtyError> {
    lore_trace!("Dirty add directory: {relative_path}");

    let node = Node {
        name_hash: crate::hash::hash_string(name),
        ..Default::default()
    };
    let new_id = walk
        .state_staged
        .node_add(walk.repository.clone(), parent_staged, node, name)
        .await
        .forward::<DirtyError>("Failed to add dirty directory node")?;

    walk.state_staged
        .node_mark(
            &walk.repository,
            new_id,
            Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true),
        )
        .await
        .forward::<DirtyError>("Failed to mark dirty add directory and propagate to parents")?;

    walk.stats.add_count.fetch_add(1, Ordering::Relaxed);
    Ok(new_id)
}

/// Walk the names below `base` and create the missing directory nodes, answering the final node.
/// Existing directories are reused; missing ones are created as dirty adds, as a scan creates
/// them ([`ensure_scan_dir_chain`](crate::state::os_diff::ensure_scan_dir_chain)), so they appear
/// in the state tree as the untracked content they are and the ignore rules still apply to them.
///
/// Reaches only where a walk starts: every node below one it has visited is a child of a node it
/// holds. The caller is responsible for checking the full path against ignore filters. A find
/// that fails other than for a missing name returns its error, adding nothing for that name.
///
/// The scan's chain walks the same way but adds each directory with `DirtyAdd` in its record,
/// marks only the first one's parent, and checks every name it adds before adding any; this marks
/// each directory `DirtyAdd` after its add, climbing from it, and leaves the reserved names to the
/// walk's entry and the other checks to the add.
///
/// Stops, adding nothing, at a node that is no directory, where the first name missing would be
/// added below it, as on a path through a file, which holds no child to find, or where the path
/// ends there ([`ParentChain::Through`]). A node staged for deletion holds no name: a directory is
/// added beside it, and lookups take that one ([`State::find_live_subnode`]).
#[lore_macro::test_pub]
async fn ensure_dirty_parent_dirs(
    repository: &Arc<RepositoryContext>,
    state: &State,
    base: NodeID,
    parent_path: &str,
) -> Result<ParentChain, DirtyError> {
    let mut current_node = base;
    let mut added = false;

    // Split by hand: a `split('/')` iterator held across the awaits below costs this future 56
    // bytes more than the rest of the path does.
    let mut rest = parent_path;
    while !rest.is_empty() {
        let (segment, tail) = rest.split_once('/').unwrap_or((rest, ""));
        rest = tail;
        if segment.is_empty() {
            continue;
        }
        let name_hash = crate::hash::hash_string(segment);
        // Only a name the directory lacks is added: a find that failed otherwise, as on a block
        // that did not load, says nothing of the name, and the add checks none. A node staged for
        // deletion holds no name, and the directory is added beside it.
        match state
            .find_live_subnode(repository.clone(), current_node, name_hash)
            .await
        {
            Ok((child_id, false)) => {
                current_node = child_id;
                continue;
            }
            Err(error) if !error.is_node_not_found() => {
                return Err(error)
                    .forward::<DirtyError>("finding a parent directory of a dirty add");
            }
            Ok((_, true)) | Err(_) => {}
        }
        if !added
            && !state
                .node(repository.clone(), current_node)
                .await
                .forward::<DirtyError>("Failed to read a parent directory of a dirty add")?
                .is_directory()
        {
            return Ok(ParentChain::Through {
                node: current_node,
                below: names_in(rest) + 1,
            });
        }
        added = true;
        // A directory node carries no File or Link flag. Mark it with
        // propagation so reused committed ancestors are marked up to root.
        // A dirty add, not a bare dirty mark: the tree does not track a
        // directory it creates here.
        let dir_node = Node {
            name_hash,
            ..Default::default()
        };
        let new_id = state
            .node_add(repository.clone(), current_node, dir_node, segment)
            .await
            .forward::<DirtyError>("Failed to create parent directory for dirty add")?;
        state
            .node_mark(
                repository,
                new_id,
                Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true),
            )
            .await
            .forward::<DirtyError>("Failed to mark created parent directory dirty")?;
        current_node = new_id;
    }

    if !added
        && !state
            .node(repository.clone(), current_node)
            .await
            .forward::<DirtyError>("Failed to read the parent directory of a dirty add")?
            .is_directory()
    {
        return Ok(ParentChain::Through {
            node: current_node,
            below: 0,
        });
    }
    Ok(ParentChain::Reached(current_node))
}

/// How many names `path` holds.
fn names_in(path: &str) -> usize {
    path.split('/').filter(|name| !name.is_empty()).count()
}

/// The last `count` names of `path`, without a separator before them.
fn trailing_names(path: &str, count: usize) -> &str {
    if count == 0 {
        return "";
    }
    path.rmatch_indices('/')
        .nth(count - 1)
        .map_or(path, |(at, _)| &path[at + 1..])
}

/// Where [`ensure_dirty_parent_dirs`] took a path.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParentChain {
    /// To the directory node its last name reaches.
    Reached(NodeID),
    /// To `node`, which is no directory, below which its first missing name would be added, or
    /// which its last name reaches, with how many of its names lie `below` that node.
    Through { node: NodeID, below: usize },
}

/// The dirty mark of a move of `node`: an add where it is added, and otherwise a move, beside the
/// modification of a file marked modified and not staged.
fn dirty_move_mark(node: &Node) -> NodeFlags {
    if node.is_added() {
        NodeFlags::DirtyAdd
    } else if node.is_file() && node.is_dirty_modify() && !node.is_staged() {
        NodeFlags::DirtyMove | NodeFlags::DirtyModify
    } else {
        NodeFlags::DirtyMove
    }
}

/// Marks every node below the moved directory `parent_node` dirty as moved, by the rules of
/// `mark_children_moved` in `file/stage.rs`: a node marked added stays an addition, a node deleted
/// is left as it is, unless the moved directory was deleted itself (`undelete`). Any other node is
/// marked moved below an added directory too, as only a move of its own put it there, so a commit
/// returns it rather than discarding it with the directory; a file marked modified stays modified
/// as well ([`dirty_move_mark`]). One walk of the subtree ([`State::node_mark_subtree`]), boxed by
/// this function, as only a directory's move takes it.
async fn mark_children_dirty_moved(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent_node: NodeID,
    undelete: bool,
) -> Result<(), crate::state::StateError> {
    Box::pin(
        state.node_mark_subtree(repository, parent_node, |_, child| {
            (undelete || !child.is_deleted()).then(|| {
                Mark::dirty(
                    dirty_move_mark(child),
                    Ext::Set(NodeExtFlags::NoFlags),
                    false,
                )
            })
        }),
    )
    .await
}

/// Most entries of a working tree's directory whose children a dirty walk finds by a search of
/// each tree's chain, and most children the working tree lacks there whose staged side it finds so:
/// a few searches cost less than a listing, and allocate nothing. Past either, the walk lists the
/// directory once.
#[lore_macro::test_pub]
const SEARCHED_CHILDREN: usize = 8;

/// Recursively process a directory, marking each child as dirty based on filesystem state.
///
/// `nodes` names the directory in each tree, and every child is reached from it rather than
/// resolved from `dir_path`, which is the working-tree path the filter and the listing answer for.
///
/// `states` is the filter verdict for `dir_path`, which each child steps from. `moved_here` says
/// whether the staged directory is one `lore dirty move` moved to `dir_path`, not staged, where the
/// current revision holds none, which holds its committed children.
///
/// Each entry of the working tree's directory takes its child in each tree from one listing of
/// the directory in each tree ([`ListedChildren`]), or by a search of each tree's chain where the
/// directory holds no more than [`SEARCHED_CHILDREN`] entries.
///
/// The entries name everything the working tree holds here, so the pass that follows settles
/// which of the current revision's children are deletes from those names, rather than by reading
/// the working tree a second time. The names count ahead of the filter, a child the filter leaves
/// out standing on disk all the same, but for a node of the other kind, which such an entry marks
/// as one the working tree lacks ([`dirty_replaced_node`]). A child the staged tree holds
/// elsewhere is no delete ([`held_elsewhere`]). Where `moved_here`, the children the working tree
/// lacks are marked after that pass ([`mark_moved_children_absent`]).
///
/// No slot of the staged listing's chain is freed while its mark lives: an entry whose staged
/// node the walk marks deleted before adding the entry beside it ([`deletes_beside`]), or whose
/// replaced node it marks, drops the mark first, as the mark may free a node only marked added.
///
/// Where the walk cleared a mark while in the directory, the directory's mark is settled last,
/// as `parent` says it was reached ([`settle_directory`]). Fails with `Cancelled`, before it lists
/// the directory, once the call is cancelled.
#[lore_macro::test_pub]
fn dirty_directory<'a, C: FileCheck>(
    walk: &'a CheckedWalk<C>,
    nodes: DirtyNodes,
    parent: StagedParent<'a>,
    dir_path: &'a RelativePath,
    (states, moved_here): (FilterStates, bool),
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), DirtyError>> + Send + 'a>> {
    Box::pin(async move {
        check_cancelled()?;
        let cleared = walk.stats.clear_count.load(Ordering::Relaxed);
        let entries = directory_entries(walk, dir_path).await?;
        let mut listed = if entries.len() > SEARCHED_CHILDREN {
            Some(ListedChildren::list(walk, nodes).await?)
        } else {
            None
        };

        let force = execution_context().globals().force();
        for entry in &entries {
            let child_path = dir_path.push_into_buf(&entry.name).freeze();

            // Looked up before the filter is asked: a node the tree tracks as the kind the entry is
            // is past the ignore slot. The trees are searched only where the filter would drop it.
            let child_nodes = match listed.as_mut() {
                Some(listed) => listed.child(walk, &entries, entry.name_hash).await?,
                None => nodes.child(walk, entry.name_hash).await,
            };
            let is_directory = entry.info.is_dir();
            let mut tracked = None;
            let (child_states, excluded) = if force {
                walk.repository.filter.child_emit_unless_forced(
                    true,
                    FilterMode::View,
                    states,
                    &child_path,
                    is_directory,
                    FilterMode::TRACKED,
                )
            } else {
                let (child_states, mut reason, asks) = walk
                    .repository
                    .filter
                    .child_untracked_reason(states, &child_path, is_directory, FilterMode::TRACKED);
                if asks {
                    let answer = tracks(walk, child_nodes, Some(is_directory)).await?;
                    tracked = Some(answer);
                    if answer {
                        reason = walk.repository.filter.tracked_reason(
                            child_states,
                            &child_path,
                            is_directory,
                            FilterMode::TRACKED,
                        );
                    }
                }
                (child_states, Filter::emit(&child_path, reason))
            };
            if excluded {
                let replaced = holds_any(child_nodes)
                    && !match tracked {
                        Some(tracked) => tracked,
                        None => tracks(walk, child_nodes, Some(is_directory)).await?,
                    };
                if replaced {
                    if let Some(listed) = listed.as_mut() {
                        listed.staged.drop_mark();
                    }
                    let staged = staged_node(walk, child_nodes).await;
                    Box::pin(dirty_replaced_node(
                        walk,
                        (child_nodes, staged),
                        StagedParent::node(nodes.staged),
                        &child_path,
                        is_directory,
                        states,
                    ))
                    .await?;
                }
                continue;
            }

            let staged = staged_node(walk, child_nodes).await;
            if let Some(listed) = listed.as_mut()
                && staged.is_some_and(|node| deletes_beside(&node, is_directory))
            {
                listed.staged.drop_mark();
            }
            if dirty_path(
                walk,
                child_nodes,
                staged,
                StagedParent::node(nodes.staged),
                &child_path,
                entry.info,
                child_states,
            )
            .await?
                && let Some(listed) = listed.as_mut()
            {
                listed.staged.count_own_add();
            }
        }

        match listed.as_mut() {
            Some(listed) => dirty_unclaimed(walk, nodes, dir_path, states, listed).await?,
            None => dirty_unnamed(walk, nodes, dir_path, states, &entries).await?,
        }
        if moved_here {
            let mut present: Vec<u64> = entries.iter().map(|entry| entry.name_hash).collect();
            present.sort_unstable();
            Box::pin(mark_moved_children_absent(
                walk,
                nodes.staged,
                (dir_path, &present),
                states,
            ))
            .await?;
        }
        if walk.stats.clear_count.load(Ordering::Relaxed) != cleared {
            settle_directory(walk, nodes.staged, parent).await?;
        }
        Ok(())
    })
}

/// Clears the dirty mark of the staged tree's directory `dir`, in which the walk cleared a mark,
/// where nothing below keeps it. A directory the walk reached through its parent's listing, whose
/// parent node is the one `parent` names, has its own cleared alone, unless it carries an action
/// of its own, and its parent's settle climbs on, so a directory of N such directories has its
/// children read once rather than once per directory. Any other, a directory a caller named, a
/// link's mount or the root, has the marks above it cleared with its own, where nothing below
/// keeps them, the root's own aside ([`State::node_clear`]).
async fn settle_directory(
    walk: &DirtyWalk,
    dir: NodeID,
    parent: StagedParent<'_>,
) -> Result<(), DirtyError> {
    let state = &walk.state_staged;
    let node = state
        .node(walk.repository.clone(), dir)
        .await
        .forward::<DirtyError>("Failed to read a directory")?;
    if parent.named() || dir == ROOT_NODE || node.parent != parent.base {
        return state
            .node_clear(&walk.repository, dir, Clear::Vacated)
            .await
            .forward::<DirtyError>("Failed to clear the mark of a directory");
    }
    if node.flags & NodeFlags::DirtyBits.bits() != NodeFlags::Dirty.bits()
        || state
            .node_has_dirty_children(walk.repository.clone(), dir)
            .await
            .forward::<DirtyError>("Failed to read the children of a directory")?
    {
        return Ok(());
    }
    let block = state
        .block(walk.repository.clone(), NodeBlock::index(dir))
        .await
        .forward::<DirtyError>("Failed to read the block of a directory")?;
    state.node_clear_own(&block, dir, OwnFlags::Dirty);
    Ok(())
}

/// Marks the children of the current directory `nodes` names that no entry of the working tree's
/// directory `dir_path` claimed in `listed`, the listings the entries took their children from.
/// Each one's staged side comes from the staged listing alone, a child not staged for deletion
/// taken before one that is ([`live_in_listing`]): no entry carries its name hash, so no node the
/// walk added does. The staged listing's mark is dropped first, since the pass may discard a child
/// ([`DirectoryChildren::drop_mark`]).
async fn dirty_unclaimed<C: FileCheck>(
    walk: &CheckedWalk<C>,
    nodes: DirtyNodes,
    dir_path: &RelativePath,
    states: FilterStates,
    listed: &mut ListedChildren,
) -> Result<(), DirtyError> {
    listed.staged.drop_mark();
    let Some(current) = listed.current() else {
        return Ok(());
    };
    for (child, name_hash) in current.unclaimed_by_name_hash() {
        let carrying = listed.staged.carrying(name_hash);
        let found = carrying.clone().next().unwrap_or(INVALID_NODE);
        let staged = live_in_listing(walk, carrying, found).await?;
        dirty_absent_child(walk, nodes.staged, dir_path, states, child, staged).await?;
    }
    Ok(())
}

/// Marks the children of the current directory `nodes` names that no entry of `entries`, the
/// working tree's directory `dir_path`, carries the name hash of, where the walk listed neither
/// tree: from a listing of the current directory, with each one's staged side found by a search
/// of the staged chain, or from a listing of the staged directory for more than
/// [`SEARCHED_CHILDREN`] of them, a child not marked deleted taken before one that is
/// ([`State::find_live_subnode`], [`live_in_listing`]).
async fn dirty_unnamed<C: FileCheck>(
    walk: &CheckedWalk<C>,
    nodes: DirtyNodes,
    dir_path: &RelativePath,
    states: FilterStates,
    entries: &[DirectoryEntry],
) -> Result<(), DirtyError> {
    if !nodes.current.is_valid_or_root_node_id() {
        return Ok(());
    }
    let Some((mut absent, _)) =
        directory_children(&walk.repository, &walk.state_current, nodes.current)
            .await
            .forward::<DirtyError>("Failed to list the current directory's children")?
    else {
        return Ok(());
    };
    absent.retain(|&(_, name_hash)| entries.iter().all(|entry| entry.name_hash != name_hash));
    let staged = if absent.len() > SEARCHED_CHILDREN {
        let listed = directory_children(&walk.repository, &walk.state_staged, nodes.staged)
            .await
            .forward::<DirtyError>("Failed to list the staged directory's children")?
            .map_or_else(Vec::new, |(listed, _)| listed);
        Some(NameHashIndex::new(listed))
    } else {
        None
    };
    for &(child, name_hash) in &absent {
        let staged = match &staged {
            Some(listed) => {
                let carrying = listed.carrying(name_hash);
                let found = carrying.clone().next().unwrap_or(INVALID_NODE);
                live_in_listing(walk, carrying, found).await?
            }
            None if nodes.staged.is_valid_or_root_node_id() => walk
                .state_staged
                .find_live_subnode(walk.repository.clone(), nodes.staged, name_hash)
                .await
                .map_or(INVALID_NODE, |(found, _)| found),
            None => INVALID_NODE,
        };
        dirty_absent_child(walk, nodes.staged, dir_path, states, child, staged).await?;
    }
    Ok(())
}

/// Marks `child`, a child of the current directory that the working tree lacks below `dir_path`,
/// whose verdict is `states`, with `staged` the child of the staged directory `parent` carrying
/// its name: deleted, unless the filter leaves it out or the staged tree holds it elsewhere
/// ([`held_elsewhere`]).
///
/// A function of its own, so the child's path sits in the directory's future only while it runs.
/// The child's node is read in a block of its own, so the future holds only its type across the
/// marking.
async fn dirty_absent_child<C: FileCheck>(
    walk: &CheckedWalk<C>,
    parent: NodeID,
    dir_path: &RelativePath,
    states: FilterStates,
    child: NodeID,
    staged: NodeID,
) -> Result<(), DirtyError> {
    let (child_rel, child_states, node_type) = {
        let Some((current, child_name)) = walk
            .state_current
            .node_and_name_or_skip(walk.repository.clone(), child)
            .await
            .forward::<DirtyError>("Failed to get child name")?
        else {
            return Ok(());
        };
        let child_rel = dir_path.push_into_buf(&child_name).freeze();
        drop(child_name);
        let Some(child_states) = absent_child_states(walk, states, &child_rel, &current) else {
            return Ok(());
        };
        (child_rel, child_states, current.node_type())
    };
    if !staged.is_valid_or_root_node_id() && held_elsewhere(walk, child, node_type).await? {
        return Ok(());
    }
    let child_nodes = DirtyNodes {
        current: child,
        staged,
    };
    dirty_path(
        walk,
        child_nodes,
        staged_node(walk, child_nodes).await,
        StagedParent::node(parent),
        &child_rel,
        FileInfo::NotExist,
        child_states,
    )
    .await
    .map(drop)
}

/// The entries of the working tree's directory `dir_path`, leaving out the repository's own
/// directory.
async fn directory_entries(
    walk: &DirtyWalk,
    dir_path: &RelativePath,
) -> Result<Vec<DirectoryEntry>, DirtyError> {
    let mut listing = walk
        .operation()?
        .read_directory(dir_path)
        .await
        .forward_with::<DirtyError, _>(|| format!("Failed to read directory {dir_path}"))?;
    let mut entries = Vec::new();
    while let Some(entry) = listing.next().await {
        let entry = entry.forward::<DirtyError>("Failed to read directory entry")?;
        if !is_reserved_node_name(&entry.name) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// What the current tree holds of a directory a dirty walk descends.
enum CurrentChildren {
    /// The staged directory, in the one State the trees share, which answers for both.
    Shared,
    /// The directory's children, listed once.
    Listed(DirectoryChildren),
    /// No directory.
    Absent,
}

/// The children of a directory a dirty walk descends, listed once in each tree, from which each
/// entry of the working tree's directory takes its child by name hash ([`find_from_listing`]).
struct ListedChildren {
    /// The staged directory's children, with the mark of the chain their listing began from.
    staged: DirectoryChildren,
    /// The staged directory.
    staged_directory: NodeID,
    current: CurrentChildren,
}

impl ListedChildren {
    /// The children of the directory `nodes` names, in each tree, the staged one holding it. A node
    /// that is not a directory, a link included, lists none.
    async fn list(walk: &DirtyWalk, nodes: DirtyNodes) -> Result<Self, DirtyError> {
        let staged = match directory_children(&walk.repository, &walk.state_staged, nodes.staged)
            .await
            .forward::<DirtyError>("Failed to list the staged directory's children")?
        {
            Some((listed, mark)) => DirectoryChildren::new(listed, Some(mark)),
            None => DirectoryChildren::new(Vec::new(), None),
        };
        let current = if nodes.current == nodes.staged
            && Arc::ptr_eq(&walk.state_current, &walk.state_staged)
        {
            CurrentChildren::Shared
        } else if nodes.current.is_valid_or_root_node_id() {
            let listed = directory_children(&walk.repository, &walk.state_current, nodes.current)
                .await
                .forward::<DirtyError>("Failed to list the current directory's children")?
                .map_or_else(Vec::new, |(listed, _)| listed);
            CurrentChildren::Listed(DirectoryChildren::new(listed, None))
        } else {
            CurrentChildren::Absent
        };
        Ok(Self {
            staged,
            staged_directory: nodes.staged,
            current,
        })
    }

    /// The child the entry of `entries` carrying `name_hash` names in each tree, as
    /// [`DirtyNodes::child`] finds it.
    async fn child(
        &mut self,
        walk: &DirtyWalk,
        entries: &[DirectoryEntry],
        name_hash: u64,
    ) -> Result<DirtyNodes, DirtyError> {
        let found =
            match find_from_listing(&mut self.staged, &walk.state_staged, entries, name_hash) {
                KnownChild::Resolved(found) => found,
                KnownChild::Unresolved => claim_child(
                    &walk.repository,
                    &walk.state_staged,
                    self.staged_directory,
                    &mut self.staged,
                    name_hash,
                )
                .await
                .forward_any::<DirtyError>("Failed to search the staged directory's children")?,
            };
        let (found, start) = found.map_or((INVALID_NODE, None), |found| (found.node, found.start));
        let start = start.unwrap_or_else(|| self.staged.start_of(name_hash));
        let carrying = self.staged.carrying_from(start, name_hash);
        let staged = live_in_listing(walk, carrying, found).await?;
        let current = match &mut self.current {
            CurrentChildren::Shared => staged,
            CurrentChildren::Listed(children) => {
                match find_from_listing(children, &walk.state_current, entries, name_hash) {
                    KnownChild::Resolved(Some(found)) => found.node,
                    KnownChild::Resolved(None) | KnownChild::Unresolved => INVALID_NODE,
                }
            }
            CurrentChildren::Absent => INVALID_NODE,
        };
        Ok(DirtyNodes { current, staged })
    }

    /// The current directory's children, which the staged listing holds where the trees share
    /// their State; `None` where the current tree holds no directory.
    fn current(&self) -> Option<&DirectoryChildren> {
        match &self.current {
            CurrentChildren::Shared => Some(&self.staged),
            CurrentChildren::Listed(children) => Some(children),
            CurrentChildren::Absent => None,
        }
    }
}

/// [`State::live_among`] of the staged tree.
async fn live_in_listing(
    walk: &DirtyWalk,
    carrying: impl Iterator<Item = NodeID> + Clone,
    found: NodeID,
) -> Result<NodeID, DirtyError> {
    walk.state_staged
        .live_among(&walk.repository, carrying, found)
        .await
        .forward::<DirtyError>("Failed to read a staged child of a listed name")
}

/// Marks each child of `directory`, a directory `lore dirty move` moved to `dir_path`, that the
/// working tree lacks there, its name hash not among `present`, as a walk marks a child the
/// current revision holds and the working tree lacks; one staged for deletion is left as it is.
/// Boxed by its caller, which takes it only for such a directory.
async fn mark_moved_children_absent<C: FileCheck>(
    walk: &CheckedWalk<C>,
    directory: NodeID,
    (dir_path, present): (&RelativePath, &[u64]),
    states: FilterStates,
) -> Result<(), DirtyError> {
    let children = walk
        .state_staged
        .node_children(walk.repository.clone(), directory)
        .await
        .forward::<DirtyError>("Failed to get directory children")?;
    for child_id in children {
        let Some((staged, child_name)) = walk
            .state_staged
            .node_and_name_or_skip(walk.repository.clone(), child_id)
            .await
            .forward::<DirtyError>("Failed to get child name")?
        else {
            continue;
        };
        if staged.is_staged_delete() || present.binary_search(&staged.name_hash).is_ok() {
            continue;
        }
        let child_rel = dir_path.push_into_buf(&child_name).freeze();
        drop(child_name);
        let Some(child_states) = absent_child_states(walk, states, &child_rel, &staged) else {
            continue;
        };
        let current = if held_in_current(walk, child_id, staged.node_type()).await? {
            child_id
        } else {
            INVALID_NODE
        };
        let child_nodes = DirtyNodes {
            current,
            staged: child_id,
        };
        dirty_path(
            walk,
            child_nodes,
            Some(staged),
            StagedParent::node(directory),
            &child_rel,
            FileInfo::NotExist,
            child_states,
        )
        .await?;
    }
    Ok(())
}

/// Whether the current revision holds `node`, of `node_type`.
async fn held_in_current(
    walk: &DirtyWalk,
    node: NodeID,
    node_type: LoreNodeType,
) -> Result<bool, DirtyError> {
    walk.state_current
        .holds_node(&walk.repository, node, node_type)
        .await
        .forward::<DirtyError>("Failed to read a node the current revision may hold")
}

/// Whether the staged tree holds `node`, of `node_type`, a child of the current revision's
/// directory a walk reads that the working tree and the staged directory lack by its name: moved
/// or renamed elsewhere, not deleted.
async fn held_elsewhere(
    walk: &DirtyWalk,
    node: NodeID,
    node_type: LoreNodeType,
) -> Result<bool, DirtyError> {
    walk.state_staged
        .holds_node(&walk.repository, node, node_type)
        .await
        .forward::<DirtyError>("Failed to read a node the staged tree may hold elsewhere")
}

/// The view's verdict a child the working tree lacks carries into its marking, the current
/// revision holding it as `current`, or `None` where the view leaves it out, forced or not: the
/// working tree lacks what the view excludes without its having been deleted. The ignore file has
/// no say over a deletion.
fn absent_child_states(
    walk: &DirtyWalk,
    states: FilterStates,
    path: &RelativePath,
    current: &Node,
) -> Option<FilterStates> {
    let (child_states, out_of_view) = walk.repository.filter.child_excludes_tree(
        states,
        path,
        !current.is_file(),
        FilterMode::View,
    );
    (!out_of_view).then_some(child_states)
}

/// Mark a file as dirty-moved. Relocates the node in the staged tree from source to destination.
/// No filesystem checks — fully caller-trusted.
/// Propagates Dirty to both source parent (child removed) and destination parent (child added).
/// A live node the destination holds is marked deleted, with what it holds, and the moved node
/// stands beside it under the same name ([`replaced_by_move`], [`mark_replaced_deleted`]); a move
/// that would leave it live there is refused ([`refuse_kept`]).
pub async fn dirty_move(
    repository: Arc<RepositoryContext>,
    from_path: String,
    to_path: String,
) -> Result<Hash, DirtyError> {
    let from_path =
        RelativePath::new_from_user_path(repository.require_path()?, from_path.as_str())
            .forward_with::<DirtyError, _>(|| format!("Invalid path {from_path}"))?;
    let to_path = RelativePath::new_from_user_path(repository.require_path()?, to_path.as_str())
        .forward_with::<DirtyError, _>(|| format!("Invalid path {to_path}"))?;

    if from_path.as_str() == to_path.as_str() {
        return Err(DirtyError::internal("Cannot move a path to itself"));
    }
    // Lookups ignore case, so `A` to `a/b` moves a node below itself as well.
    if to_path.is_below_ignore_case(&from_path) {
        return Err(InvalidArguments {
            reason: "Cannot move a path into itself".into(),
        }
        .into());
    }

    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<DirtyError>("Failed to deserialize revision state")?;
    let current_revision = state_current.revision();
    let state = state_staged.unwrap_or_else(|| state_current.clone());

    let from_node = node_outside_links(&state, &repository, from_path.as_str())
        .await
        .forward_with::<DirtyError, _>(|| format!("looking up the source {from_path}"))?;
    let to_parent_id = parent_outside_links(&state, &repository, &to_path)
        .await
        .forward_with::<DirtyError, _>(|| format!("looking up the parent of {to_path}"))?;
    let to_parent_id = destination_parent(&repository, &state, &to_path, to_parent_id).await?;

    let to_name = to_path.name();
    let replaced = replaced_by_move(&repository, &state, to_parent_id, &to_path, from_node).await?;
    let name = if from_path.name() != to_name {
        NameChange::Rename(to_name)
    } else {
        NameChange::Keep
    };
    mark_moved(
        &repository,
        &state,
        current_revision,
        from_node,
        to_parent_id,
        name,
    )
    .await?;
    if let Some(replaced) = replaced {
        let walk =
            DirtyWalk::marking_deletions(repository.clone(), state_current.clone(), state.clone());
        Box::pin(replace_or_refuse(&walk, replaced, &to_path)).await?;
    }

    save_staged(&repository, &state, current_revision).await
}

/// [`dirty_move`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn dirty_move_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    from_path: String,
    to_path: String,
) -> impl Future<Output = Result<Hash, DirtyError>> + Send + 'static {
    dirty_move(repository, from_path, to_path)
}

/// Marks `replaced` deleted as [`mark_replaced_deleted`] does, and refuses the move to `to_path`
/// where that leaves it live ([`refuse_kept`]). Boxed by its caller, as only a move onto a held
/// name takes it.
async fn replace_or_refuse(
    walk: &DirtyWalk,
    replaced: Replaced,
    to_path: &RelativePath,
) -> Result<(), DirtyError> {
    mark_replaced_deleted(walk, replaced, to_path).await?;
    if replaced.may_stay {
        return refuse_kept(walk, replaced, to_path).await;
    }
    Ok(())
}

/// Refuses the move to `to_path` where `replaced`, the node it replaces, stands live once marked,
/// beside the moved node under one name, so the staged tree is not saved. It refuses a move onto a
/// directory a dirty move put there whose committed parent now lies inside it, or onto a node one
/// put there whose committed parent is no live directory, and onto a directory only marked added
/// holding a committed node whose committed place another unstaged node holds: none can leave the
/// name. `lore stage move` takes such a move.
async fn refuse_kept(
    walk: &DirtyWalk,
    replaced: Replaced,
    to_path: &RelativePath,
) -> Result<(), DirtyError> {
    let node_type = if replaced.directory {
        LoreNodeType::Directory
    } else {
        LoreNodeType::File
    };
    let kept = walk
        .state_staged
        .held_node(&walk.repository, replaced.node, node_type)
        .await
        .forward::<DirtyError>("Failed to read the node a move replaces")?
        .is_some_and(|record| !record.is_deleted());
    if kept {
        return Err(DirtyError::internal(format!(
            "Cannot mark the move to {to_path} dirty: the node it replaces there, or one inside \
             it, cannot go back to its committed path to be marked deleted. Stage the move \
             instead, with lore stage move"
        )));
    }
    Ok(())
}

/// A live node a move replaces, as [`replaced_by_move`] finds it.
#[derive(Clone, Copy)]
struct Replaced {
    node: NodeID,
    /// Whether it holds a staged change, of its own or below it.
    staged: bool,
    /// Whether it is marked dirty as moved and not staged, so it goes back to its committed place
    /// to be marked deleted there ([`returned_beside`]).
    moved: bool,
    /// Whether it is a directory; otherwise a file, as a link's mount is refused
    /// ([`replaced_by_move`]).
    directory: bool,
    /// Whether its marking may leave it live ([`refuse_kept`]): it is marked dirty as moved, or
    /// is a directory leaving as a reverted add, and is not staged.
    may_stay: bool,
}

impl Replaced {
    fn of(node: NodeID, record: &Node) -> Self {
        let moved = record.is_dirty_move() && !record.is_staged();
        let directory = record.is_directory();
        Replaced {
            node,
            staged: record.is_staged(),
            moved,
            directory,
            may_stay: moved || (directory && record.reverts_as_add() && !record.is_staged()),
        }
    }
}

/// The live node a move of `node` to `to_path`, whose directory is `parent`, replaces: the one
/// [`held_at`] answers there, other than `node` itself, as a rename of the case alone finds. `None`
/// where no node holds the name or only a deleted one does. A link's mount is refused, as `lore
/// stage move` refuses a move onto one.
async fn replaced_by_move(
    repository: &Arc<RepositoryContext>,
    state: &State,
    parent: NodeID,
    to_path: &RelativePath,
    node: NodeID,
) -> Result<Option<Replaced>, DirtyError> {
    let name_hash = crate::hash::hash_string(to_path.name());
    let Some((found, held)) = held_at(repository, state, (parent, name_hash), node).await? else {
        return Ok(None);
    };
    if held.is_link() {
        return Err(NotSupported {
            operation: format!("Moving a path onto a link's mount, at {to_path}"),
        }
        .into());
    }
    Ok((!held.is_deleted()).then(|| Replaced::of(found, &held)))
}

/// The node `parent` of `state` holds under `name_hash`, with its record, where it is not `except`:
/// the one [`State::find_live_subnode_if_present`] answers, which is not marked deleted wherever
/// the directory holds such a node. The lookup tells a node staged for deletion only, so the record
/// is read to tell any node marked deleted. `None` where the directory holds no node of the name.
async fn held_at(
    repository: &Arc<RepositoryContext>,
    state: &State,
    (parent, name_hash): (NodeID, u64),
    except: NodeID,
) -> Result<Option<(NodeID, Node)>, DirtyError> {
    let found = match state
        .find_live_subnode_if_present(repository.clone(), parent, name_hash)
        .await
        .forward::<DirtyError>("Failed to look up a destination")?
    {
        Some((found, _)) if found != except => found,
        _ => return Ok(None),
    };
    let held = state
        .node(repository.clone(), found)
        .await
        .forward::<DirtyError>("Failed to read the node a destination holds")?;
    Ok(Some((found, held)))
}

/// Marks `replaced`, the node the move to `to_path` replaces, deleted as a dirty mark of a path the
/// working tree no longer holds marks it ([`dirty_delete`]), with its subtree. One `lore dirty
/// move` put there goes back to its committed place to be marked deleted there, beside a node that
/// holds that place where one does, as no other place holds it ([`returned_beside`]). Taken once
/// the moved node stands at `to_path`: a directory moved onto the one holding it was below it
/// until then. `walk` marks deletions alone, reading nothing of the working tree
/// ([`DirtyWalk::marking_deletions`]). `lore dirty move` takes it boxed, as only a move onto a
/// held name takes it, and a commit's replay inside the box it takes once ([`replay_carried`]).
///
/// One that is staged, by a change of its own or one below it, is staged for deletion instead,
/// with its subtree, by the stage's own deletion ([`crate::stage::stage_delete`]), as `lore stage
/// move` stages the node it replaces. This is the one exception to a dirty mark leaving a staged
/// change standing: the move replaced the node on disk, and a dirty deletion beside the staged
/// change would leave two live nodes under one name.
async fn mark_replaced_deleted(
    walk: &DirtyWalk,
    replaced: Replaced,
    to_path: &RelativePath,
) -> Result<(), DirtyError> {
    if replaced.staged {
        return stage_replaced(&walk.repository, &walk.state_staged, replaced.node, to_path).await;
    }
    let returned = if replaced.moved {
        Box::pin(returned_beside(walk, replaced.node)).await?
    } else {
        None
    };
    let path = returned.as_ref().unwrap_or(to_path);
    let states = walk.repository.filter.exclusion_states(path);
    dirty_delete(walk, replaced.node, path, states, &mut String::new(), false).await
}

/// Stages the deletion of `replaced`, which a move to `to_path` replaces, with its subtree, as one
/// stage of one path, between the events that open and close a stage.
async fn stage_replaced(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    replaced: NodeID,
    to_path: &RelativePath,
) -> Result<(), DirtyError> {
    LoreEvent::FileStageBegin(LoreFileStageBeginEventData { path_count: 1 }).send();
    let stats = Arc::new(StageStats::default());
    crate::stage::stage_delete(
        repository.clone(),
        state.clone(),
        to_path.clone(),
        replaced,
        NodeFlags::NoFlags,
        stats.clone(),
        None,
    )
    .await
    .forward_any::<DirtyError>("Failed to stage the deletion of a node a move replaces")?;
    let count = LoreFileStageCountData::new(stats);
    LoreEvent::FileStageEnd(LoreFileStageEndEventData { count }).send();
    Ok(())
}

/// Returns `node`, which a move replaces, marked dirty as moved and not staged, to the place the
/// current revision holds it at, beside a node holding that place where one does, and answers the
/// path the walk spells for it there ([`returned_path`]); `None` where it stays. Boxed by its
/// caller, as only a moved node a move replaces takes it.
async fn returned_beside(
    walk: &DirtyWalk,
    node: NodeID,
) -> Result<Option<RelativePath>, DirtyError> {
    let options = ReturnOptions {
        beside: true,
        ..ReturnOptions::default()
    };
    let (returned, _) = walk
        .state_staged
        .node_return_unstaged_move(
            &walk.repository,
            walk.state_current.revision(),
            node,
            &mut String::new(),
            options,
        )
        .await
        .forward::<DirtyError>("Failed to return the node a move replaces")?;
    match returned {
        Return::Back => returned_path(walk, node).await,
        _ => Ok(None),
    }
}

/// The directory a move or a copy to `to_path` lands in, where `found` is the node a lookup of its
/// parent path found: that node where it is a directory not staged for deletion, a directory added
/// beside one staged for deletion, as the dirty walk adds one ([`ensure_dirty_parent_dirs`]), and
/// refused where the parent is no directory.
async fn destination_parent(
    repository: &Arc<RepositoryContext>,
    state: &State,
    to_path: &RelativePath,
    found: NodeID,
) -> Result<NodeID, DirtyError> {
    let node = state
        .node(repository.clone(), found)
        .await
        .forward::<DirtyError>("Failed to read the parent of a move's destination")?;
    if node.is_directory() && !node.is_staged_delete() {
        return Ok(found);
    }
    let refused = || {
        DirtyError::from(InvalidArguments {
            reason: format!("the parent of {to_path} is not a directory"),
        })
    };
    if !node.is_staged_delete() {
        return Err(refused());
    }
    let parent_path = to_path.parent().unwrap_or_default();
    match ensure_dirty_parent_dirs(repository, state, ROOT_NODE, parent_path).await? {
        ParentChain::Reached(parent) => Ok(parent),
        ParentChain::Through { .. } => Err(refused()),
    }
}

/// Fails as [`InvalidArguments`] where `parent` of `state` holds a node of `name_hash`, the folded
/// name of `to_path`, not marked deleted ([`held_at`]): a copy lands on no name the directory
/// holds, in any spelling.
async fn refuse_held_destination(
    repository: &Arc<RepositoryContext>,
    state: &State,
    to_path: &RelativePath,
    (parent, name_hash): (NodeID, u64),
) -> Result<(), DirtyError> {
    match held_at(repository, state, (parent, name_hash), INVALID_NODE).await? {
        Some((_, held)) if !held.is_deleted() => Err(InvalidArguments {
            reason: format!("{to_path} is already tracked, in this or another spelling"),
        }
        .into()),
        _ => Ok(()),
    }
}

/// Marks each of `moves` dirty as moved again in `state_staged`, which holds each node where
/// `state_current`, the revision it is staged on, does; answers those it did not mark. `moves`
/// come in the order a walk of the tree they came from left them, each with its path in that tree,
/// so in their reverse each directory a path runs through is marked before the nodes below it.
/// Each node first takes a name of its own ([`State::node_park`]), so no path runs through a node
/// yet to be marked. A directory on a path the tree lacks is added, marked dirty as added.
///
/// A move that cannot be marked is skipped: one the tree no longer holds with its kind, such as
/// one a staged change displaced, and one whose path runs through or ends below something other
/// than a live directory, or ends inside the node's own subtree, which then takes its committed
/// name again. The caller warns of them once ([`warn_moves_not_kept`]); the path replay marks
/// what the working tree holds at their paths. Every node is checked before any is marked, as a
/// directory added on a path may take a slot such a node left.
///
/// A move onto a path another node holds marks that node deleted, as `lore dirty move` does
/// ([`mark_moved_to`]); answered beside the skipped moves are the paths of such moves, which the
/// moved node now stands for.
///
/// A move whose path runs below one of `pairs`, sorted, the paths of the deletions a commit carries
/// beside an add under their name, is left parked for [`mark_moved_later`] unless a deleted node
/// held it ([`MovedNode::below_deleted`]): until the add is made, the name there resolves to the
/// node to be marked deleted, where only such a move belongs.
#[lore_macro::test_pub]
async fn mark_moved_again<'a>(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    moves: &'a [MovedNode],
    pairs: &[&RelativePath],
) -> Result<MovedAgain<'a>, DirtyError> {
    let mut held = Vec::with_capacity(moves.len());
    for moved in moves {
        let holds = state_staged
            .holds_node(repository, moved.node, moved.node_type)
            .await
            .forward::<DirtyError>("Failed to read a node to mark moved")?;
        if holds {
            state_staged
                .node_park(repository, moved.node)
                .await
                .forward::<DirtyError>("Failed to rename a node to mark moved")?;
        }
        held.push(holds);
    }
    let walk = DirtyWalk::marking_deletions(
        repository.clone(),
        state_current.clone(),
        state_staged.clone(),
    );
    let mut again = MovedAgain::default();
    for (moved, held) in moves.iter().zip(held).rev() {
        if !held {
            lore_debug!("Move to {} not marked again", moved.path);
            again.skipped.push(moved);
        } else if !moved.below_deleted && runs_below_any(&moved.path, pairs) {
            again.later.push(moved);
        } else {
            mark_or_unpark(&walk, moved, &mut again).await?;
        }
    }
    Ok(again)
}

/// What [`mark_moved_again`] did with the moves it was given: those it skipped, the paths of those
/// that replaced a node, and those it left parked, in the order to mark them.
#[lore_macro::test_pub]
#[derive(Default)]
pub(crate) struct MovedAgain<'a> {
    pub skipped: Vec<&'a MovedNode>,
    pub replaced: Vec<&'a RelativePath>,
    pub later: Vec<&'a MovedNode>,
}

/// Marks the moves [`mark_moved_again`] left parked in `again`, once the adds beside the deletions
/// they run below are made, so their paths reach the added nodes, as [`mark_moved_again`] marks
/// the others, and makes `held_back`, the adds below such a deletion, as [`add_carried`] does: an
/// add a move's path runs below before that move, the others once every move is marked, as one
/// may lie below a moved node. Answers whether it added any.
async fn mark_moved_later<'a>(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    again: &mut MovedAgain<'a>,
    mut held_back: Vec<&AddedNode>,
) -> Result<bool, DirtyError> {
    let walk = DirtyWalk::marking_deletions(
        repository.clone(),
        state_current.clone(),
        state_staged.clone(),
    );
    let mut added = false;
    for moved in std::mem::take(&mut again.later) {
        let on_path: Vec<&AddedNode> = held_back
            .extract_if(.., |held| runs_below(&moved.path, &held.path))
            .collect();
        added |= !on_path.is_empty() && add_carried(repository, state_staged, &on_path).await?;
        mark_or_unpark(&walk, moved, again).await?;
    }
    added |= !held_back.is_empty() && add_carried(repository, state_staged, &held_back).await?;
    Ok(added)
}

/// Marks `moved`, which [`mark_moved_again`] parked, moved again ([`mark_moved_to`]), or gives it
/// its committed name again and adds it to the skipped moves of `again`.
async fn mark_or_unpark<'a>(
    walk: &DirtyWalk,
    moved: &'a MovedNode,
    again: &mut MovedAgain<'a>,
) -> Result<(), DirtyError> {
    if mark_moved_to(walk, moved, &mut again.replaced).await? {
        return Ok(());
    }
    Box::pin(unpark(
        &walk.repository,
        &walk.state_current,
        &walk.state_staged,
        moved.node,
    ))
    .await?;
    lore_debug!("Move to {} not marked again", moved.path);
    again.skipped.push(moved);
    Ok(())
}

/// Whether `path` runs below `ancestor`, as spelled.
fn runs_below(path: &RelativePath, ancestor: &RelativePath) -> bool {
    path.below(ancestor).is_some_and(|rest| !rest.is_empty())
}

/// Whether `path` runs below one of `pairs`, sorted by their spelling.
fn runs_below_any(path: &RelativePath, pairs: &[&RelativePath]) -> bool {
    let path = path.as_str();
    !pairs.is_empty()
        && path.match_indices('/').any(|(at, _)| {
            pairs
                .binary_search_by(|pair| pair.as_str().cmp(&path[..at]))
                .is_ok()
        })
}

/// Warns once of `skipped`, the moves a commit could not mark again past it, naming how many and
/// one of them.
#[lore_macro::test_pub]
fn warn_moves_not_kept(skipped: &[&MovedNode]) {
    match skipped {
        [] => {}
        [moved] => lore_warn!(
            "The move to {}, marked dirty and not staged, is not kept past the commit; its path is \
             marked dirty as the working tree holds it",
            moved.path
        ),
        [.., moved] => lore_warn!(
            "{} moves marked dirty and not staged are not kept past the commit, the move to {} \
             among them; their paths are marked dirty as the working tree holds them",
            skipped.len(),
            moved.path
        ),
    }
}

/// Marks each node of `marks` in `state_staged` with the dirty marks it carries, where the tree
/// holds it and it is none of `skipped`, moves that could not be marked again; answers whether it
/// marked any. A move mark goes where a move marked again put one, as on a node below a directory
/// whose move the commit left out; elsewhere the revision took the move, so the node keeps its
/// other marks alone.
async fn mark_carried(
    repository: &Arc<RepositoryContext>,
    state_staged: &State,
    marks: &[(NodeID, NodeFlags)],
    skipped: &[&MovedNode],
) -> Result<bool, DirtyError> {
    let move_bit = NodeFlags::DirtyMove & NodeFlags::ActionBits;
    let mut marked = false;
    for &(node, flags) in marks {
        if skipped.iter().any(|moved| moved.node == node)
            || !state_staged
                .holds_node(repository, node, flags.node_type())
                .await
                .forward::<DirtyError>("Failed to read a node to mark dirty again")?
        {
            continue;
        }
        let moved_again = state_staged
            .node(repository.clone(), node)
            .await
            .forward::<DirtyError>("Failed to read a node to mark dirty again")?
            .is_dirty_move();
        let mut carried = (flags & NodeFlags::DirtyBits) - move_bit;
        if moved_again {
            carried |= move_bit;
        }
        if !carried.intersects(NodeFlags::ActionBits) {
            continue;
        }
        let own = Mark::dirty(carried, Ext::Set(NodeExtFlags::NoFlags), false);
        state_staged
            .node_mark(repository, node, own)
            .await
            .forward::<DirtyError>("Failed to mark a node dirty again")?;
        marked = true;
    }
    Ok(marked)
}

/// Gives `node`, which [`mark_moved_again`] renamed and did not mark, the name `state_current`
/// holds it by again. Boxed by its caller, as only a skipped move takes it.
async fn unpark(
    repository: &Arc<RepositoryContext>,
    state_current: &State,
    state_staged: &State,
    node: NodeID,
) -> Result<(), DirtyError> {
    let name = state_current
        .node_name_clone(repository.clone(), node)
        .await
        .forward::<DirtyError>("Failed to read the committed name of a node")?;
    state_staged
        .node_rename(repository.clone(), node, NameChange::Rename(&name))
        .await
        .forward::<DirtyError>("Failed to rename a node back to its committed name")
}

/// Marks `moved`, which [`mark_moved_again`] renamed, dirty as moved again to its path in the
/// staged tree of `walk`, a walk marking deletions alone, adding the directories on it the tree
/// lacks; answers `false`, having moved nothing, where the path runs through or ends below
/// something other than a live directory, ends inside the node's own subtree, or ends at a link's
/// mount. A directory's path through the name it waits under runs into its own subtree, which is
/// answered before anything is added. A live node holding the path is marked deleted as `lore
/// dirty move` marks it ([`mark_replaced_deleted`]), and the path joins `replaced`.
async fn mark_moved_to<'a>(
    walk: &DirtyWalk,
    moved: &'a MovedNode,
    replaced: &mut Vec<&'a RelativePath>,
) -> Result<bool, DirtyError> {
    let DirtyWalk {
        repository,
        state_current,
        state_staged,
        ..
    } = walk;
    let is_directory = moved.node_type == LoreNodeType::Directory;
    let parent_path = moved.path.parent().unwrap_or_default();
    if is_directory
        && parent_path
            .split('/')
            .any(|name| crate::state::names_parked(moved.node, name))
    {
        return Ok(false);
    }
    let ParentChain::Reached(parent) =
        ensure_dirty_parent_dirs(repository, state_staged, ROOT_NODE, parent_path).await?
    else {
        return Ok(false);
    };
    if !state_staged
        .can_take(repository, parent, (moved.node, is_directory))
        .await
        .forward::<DirtyError>("Failed to read the directory to mark a node moved into")?
    {
        return Ok(false);
    }
    let occupant =
        match replaced_by_move(repository, state_staged, parent, &moved.path, moved.node).await {
            Ok(occupant) => occupant,
            Err(error) if error.is_not_supported() => return Ok(false),
            Err(error) => return Err(error),
        };
    let name = NameChange::Rename(moved.path.name());
    let base = state_current.revision();
    mark_moved(repository, state_staged, base, moved.node, parent, name).await?;
    if let Some(occupant) = occupant {
        mark_replaced_deleted(walk, occupant, &moved.path).await?;
        replaced.push(&moved.path);
    }
    Ok(true)
}

/// Moves `node` to its new name, as `name` says, under `parent`, and marks the move dirty: the
/// node, as [`dirty_move_mark`] marks it, its subtree, and both directories with their ancestors.
///
/// A node holding staged content, a staged change of its own or a node staged in its own right
/// below it, takes the move staged, as `lore stage move` records it: the commit takes it where the
/// staged tree holds it, and the destination and its ancestors are staged with it, as a stage
/// there stages them, a directory marked dirty as added becoming a staged add and one marked dirty
/// as moved taking its whole move staged ([`crate::file::stage::stage_promoted_moves`]). A
/// deletion staged on the node stands. Such a directory's move is staged whole, with each node
/// below it that moves with it alone ([`crate::file::stage::stage_directory_move`]), against
/// `base`, the revision `state` is staged on. A directory holding no staged content first loses a
/// bare staged bit, which would read its dirty move as staged.
async fn mark_moved(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    base: Hash,
    node: NodeID,
    parent: NodeID,
    name: NameChange<'_>,
) -> Result<(), DirtyError> {
    let (is_directory, deleted, dirty_own, staged) = {
        let record = state
            .node(repository.clone(), node)
            .await
            .forward::<DirtyError>("Failed deserializing state node block")?;
        let dirty_own = Mark::dirty(
            dirty_move_mark(&record),
            Ext::Set(NodeExtFlags::NoFlags),
            true,
        );
        let (is_directory, deleted) = (record.is_directory(), record.is_deleted());
        let staged = (record.is_staged() && !record.is_staged_delete())
            .then(|| Box::pin(moves_staged(repository, state, node, record)));
        (is_directory, deleted, dirty_own, staged)
    };
    let staged = match staged {
        Some(staged) => staged.await?,
        None => None,
    };
    let own = match staged {
        Some((staged, dirty, _)) => Mark::staged_and_dirty(staged, dirty),
        None => dirty_own,
    };
    let left = state
        .node_move(repository.clone(), node, parent, name, own)
        .await
        .forward::<DirtyError>("Failed to move the node")?;
    state
        .node_mark_destination(repository, parent, own)
        .await
        .forward::<DirtyError>("Failed to mark node as dirty move")?;

    if is_directory {
        mark_children_dirty_moved(repository, state, node, deleted)
            .await
            .forward::<DirtyError>("Failed to mark children as dirty moved")?;
        if staged.is_some_and(|(_, _, by_content)| by_content) {
            Box::pin(stage_moved_directory(repository, state, base, node)).await?;
        }
    }
    if staged.is_some() && state.holds_promoted_moves() {
        Box::pin(crate::file::stage::stage_promoted_moves(
            repository, base, state,
        ))
        .await
        .forward_any::<DirtyError>("Failed to stage the move of a directory moved into")?;
    }

    state
        .node_mark_left(
            repository,
            (left, parent),
            Mark::dirty(NodeFlags::Dirty, Ext::Keep, false),
        )
        .await
        .forward::<DirtyError>("Failed to propagate dirty to source parent")
}

/// The staged and dirty flags a move of `node`, which `record` holds staged and not for deletion,
/// takes where it holds staged content, as [`State::staged_move_flags`] gives them, and whether a
/// node staged in its own right below a directory with a bare staged bit, rather than a staged
/// change of the directory's own, makes it so. `None` otherwise, a bare bit nothing below the
/// directory needs cleared first. Boxed by its caller, which takes it only for a staged node.
async fn moves_staged(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node: NodeID,
    record: Node,
) -> Result<Option<(NodeFlags, NodeFlags, bool)>, DirtyError> {
    let own = (NodeFlags::ActionBits | NodeFlags::MergeBits).bits();
    if record.flags & own != 0 || record.is_link() || !record.is_directory() {
        let (staged, dirty) = State::staged_move_flags(&record);
        return Ok(Some((staged, dirty, false)));
    }
    if state
        .holds_staged_content(repository.clone(), node)
        .await
        .forward::<DirtyError>("Failed to read the nodes below a moved directory")?
    {
        return Ok(Some((NodeFlags::StagedMove, NodeFlags::DirtyMove, true)));
    }
    state
        .node_clear(repository, node, Clear::Staged)
        .await
        .forward::<DirtyError>("Failed to clear the staged bit of a moved directory")?;
    Ok(None)
}

/// Stages the move of `directory`, which a dirty move took and a staged node below it stages, as a
/// stage inside it does ([`crate::file::stage::stage_directory_move`]), against `base`. Boxed by
/// its caller, as only a move of a directory holding staged content takes it.
async fn stage_moved_directory(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    base: Hash,
    directory: NodeID,
) -> Result<(), DirtyError> {
    crate::file::stage::stage_directory_move(repository, base, state, directory, &mut String::new())
        .await
        .forward_any::<DirtyError>("Failed to stage the move of a directory holding staged content")
}

/// Saves `state` as the staged tree on top of `current_revision`, storing the staged anchor
/// where it differs from that revision; answers its signature.
///
/// A call cancelled before it starts fails with `Cancelled` and stores nothing. From there it takes
/// no cancel, a stretch bounded by the blocks of the staged tree the marks changed.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn save_staged<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a Arc<State>,
    current_revision: Hash,
) -> impl Future<Output = Result<Hash, DirtyError>> + 'a {
    async move {
        check_cancelled()?;
        let _stored_to_its_end = no_cancel();
        let signature = serialize_staged(repository, state, current_revision)?
            .await
            .forward::<DirtyError>("Failed to serialize staged revision state")?;

        if signature != current_revision {
            crate::instance::store_staged_anchor(repository, signature)
                .await
                .forward::<DirtyError>("Failed to serialize staged anchor")?;
        }

        Ok(signature)
    }
}

/// Makes `state` the staged tree on top of `current_revision`, and answers the future that
/// serializes it, so a caller awaits the save alone.
fn serialize_staged<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a Arc<State>,
    current_revision: Hash,
) -> Result<impl Future<Output = Result<Hash, crate::state::StateError>> + Send + 'a, DirtyError> {
    state.reparent_onto(current_revision);
    let token = repository
        .try_write_token()
        .ok_or_else(|| DirtyError::internal("Marking dirty requires write access"))?;
    Ok(state.serialize(repository.clone(), token))
}

/// Mark a file as dirty-copied. Creates a new destination node with Dirty+Copy.
/// Source node is unchanged. No filesystem checks — fully caller-trusted. Fails as
/// [`InvalidArguments`] where the destination's directory holds its name, in any spelling, not
/// marked deleted ([`refuse_held_destination`]).
pub async fn dirty_copy(
    repository: Arc<RepositoryContext>,
    from_path: String,
    to_path: String,
) -> Result<Hash, DirtyError> {
    let from_path =
        RelativePath::new_from_user_path(repository.require_path()?, from_path.as_str())
            .forward_with::<DirtyError, _>(|| format!("Invalid path {from_path}"))?;
    let to_path = RelativePath::new_from_user_path(repository.require_path()?, to_path.as_str())
        .forward_with::<DirtyError, _>(|| format!("Invalid path {to_path}"))?;

    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<DirtyError>("Failed to deserialize revision state")?;
    let current_revision = state_current.revision();
    let state = state_staged.unwrap_or_else(|| state_current.clone());

    node_outside_links(&state, &repository, from_path.as_str())
        .await
        .forward_with::<DirtyError, _>(|| format!("looking up the source {from_path}"))?;

    let to_name = to_path.name();
    let to_parent_id = parent_outside_links(&state, &repository, &to_path)
        .await
        .forward_with::<DirtyError, _>(|| format!("looking up the parent of {to_path}"))?;
    let to_parent_id = destination_parent(&repository, &state, &to_path, to_parent_id).await?;
    let name_hash = crate::hash::hash_string(to_name);
    refuse_held_destination(&repository, &state, &to_path, (to_parent_id, name_hash)).await?;

    // Create destination node with Dirty+Copy
    let node = Node {
        flags: (NodeFlags::File | NodeFlags::DirtyCopy).bits(),
        name_hash,
        ..Default::default()
    };

    let _node_id = state
        .node_add(repository.clone(), to_parent_id, node, to_name)
        .await
        .forward::<DirtyError>("Failed to add copy destination node")?;

    // Propagate dirty to destination parent
    state
        .node_mark(
            &repository,
            to_parent_id,
            Mark::dirty(NodeFlags::Dirty, Ext::Keep, false),
        )
        .await
        .forward::<DirtyError>("Failed to propagate dirty to destination parent")?;

    save_staged(&repository, &state, current_revision).await
}

/// [`dirty_copy`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn dirty_copy_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    from_path: String,
    to_path: String,
) -> impl Future<Output = Result<Hash, DirtyError>> + Send + 'static {
    dirty_copy(repository, from_path, to_path)
}
