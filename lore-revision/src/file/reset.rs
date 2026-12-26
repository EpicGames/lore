// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::branch;
use crate::errors::*;
use crate::event;
use crate::file::stage::route_layer_paths;
use crate::file::unstage;
use crate::file::unstage::UnstageOptions;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::fs::filesystem_provider::CaseLookup;
use crate::fs::filesystem_provider::DirectoryListing;
use crate::fs::filesystem_provider::FsError;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::create_empty_directory;
use crate::fs::filesystem_provider::with_read_operation;
use crate::fs::filesystem_provider::with_write_operation;
use crate::hash::hash_string;
use crate::hash::hash_string_bytes;
use crate::interface::LoreArray;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::layer;
use crate::link;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore_debug;
use crate::lore_limit_drain_tasks;
use crate::lore_trace;
use crate::node;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::node::SiblingCycleGuard;
use crate::path::resolve_user_paths;
use crate::progress::DEFAULT_WORK_CHANNEL_CAPACITY;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::repository::TEMP_FILE_EXTENSION;
use crate::repository::is_reserved_node_name;
use crate::revision;
use crate::revision::sync::KeptRename;
use crate::revision::sync::KeptRenames;
use crate::revision::sync::SyncRealizeStats;
use crate::runtime::CancellationCheck;
use crate::runtime::check_cancelled;
use crate::runtime::execution_context;
use crate::runtime::no_cancel;
use crate::state;
use crate::state::Clear;
use crate::state::FoundNode;
use crate::state::LinkReference;
use crate::state::State;
use crate::state::os_diff::ListedEntry;
use crate::state::os_diff::ListedSpellings;
use crate::util;
use crate::util::path::RelativePath;

/// Data for the event emitted when a reset operation begins.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileResetBeginEventData {
    /// Number of paths requested for reset.
    pub path_count: usize,
}

/// Running counts of items processed during a reset operation.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileResetCountData {
    /// Number of directories that were reset.
    pub directory_reset_count: u64,
    /// Number of directories that were deleted.
    pub directory_delete_count: u64,
    /// Number of files that were reset.
    pub file_reset_count: u64,
    /// Number of files that were deleted.
    pub file_delete_count: u64,
}

/// Data for the progress event emitted periodically during a reset operation.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileResetProgressEventData {
    /// Current counts of items processed.
    pub count: LoreFileResetCountData,
}

/// Data for the event emitted when a reset operation completes.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileResetEndEventData {
    /// Final counts of items processed.
    pub count: LoreFileResetCountData,
}

/// Data for the event emitted for each file affected by a reset operation.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileResetFileEventData {
    /// Path of the file.
    pub path: LoreString,
    /// Action applied to the file.
    pub action: LoreFileAction,
    /// Previous path of the file, when it was moved.
    pub from_path: LoreString,
}

#[error_set]
pub enum ResetError {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    InvalidPath,
    RevisionNotFound,
    BranchNotFound,
    AddressNotFound,
    InvalidNodeHierarchy,
    LinkNotFound,
    NodeNotFound,
    NotFound,
    Oversized,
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

const RESET_DIRECTORY_MAX: usize = 10_000;
pub const RESET_FILE_MAX: usize = 10_000;
pub const RESET_FILE_DISCOVERY: usize = 100;

/// A link registry a reset read.
type LinkRegistry = Arc<Vec<LinkReference>>;

pub struct ResetStats {
    directory_reset_count: AtomicU64,
    directory_delete_count: AtomicU64,
    file_reset_count: AtomicU64,
    file_delete_count: AtomicU64,

    file_inflight: Arc<Semaphore>,
    file_inflight_count: AtomicU64,
    directory_inflight: AtomicU64,

    /// The mount of each layer, which the reset leaves to the layer: it deletes around a mount,
    /// and renames to the revision's spelling no entry a mount is at or below, nor, in the parent's
    /// walk, one below a mount.
    layer_mounts: Vec<RelativePath>,

    /// The dirty adds the walks drop, discarded once every walk has drained, each with the
    /// directories marked dirty as added it leaves empty.
    discards: state::WalkDiscards,

    /// The entries held in another case than the revision's that the walks reset where they stand,
    /// their rename to its spelling left undone.
    kept_spellings: KeptRenames,

    /// In a dry run, which renames nothing, each entry the walks report moving to the revision's
    /// spelling: the path the working tree holds it at, and the path the move is reported to.
    dry_run_moves: parking_lot::RwLock<Vec<(RelativePath, RelativePath)>>,

    /// The paths the reset names, in the working tree.
    named: Vec<RelativePath>,

    /// The link registry of each staged state the walks read one from.
    registries: ReadOnce<Arc<State>, LinkRegistry>,

    /// The revision each linked staged state is built on, as a walk to a target revision holds it.
    staged_bases: ReadOnce<(Arc<State>, Hash), Option<Arc<StagedBase>>>,

    /// For each link of a staged state, whether a mount the reset doesn't name shares its node
    /// ([`shared_with_an_unnamed_mount`]).
    shared_with_unnamed: ReadOnce<(Arc<State>, NodeID), bool>,
}

/// A value read once per reset for each key: a reader of a key another is reading waits for it.
struct ReadOnce<K, V>(parking_lot::Mutex<Vec<(K, Arc<tokio::sync::OnceCell<V>>)>>);

impl<K, V> Default for ReadOnce<K, V> {
    fn default() -> Self {
        Self(parking_lot::Mutex::default())
    }
}

impl<K, V: Clone> ReadOnce<K, V> {
    /// The value of the key `is_key` matches, which `read` reads where none is held, under `key`.
    async fn get<F: Future<Output = Result<V, ResetError>>>(
        &self,
        is_key: impl Fn(&K) -> bool,
        key: impl FnOnce() -> K,
        read: impl FnOnce() -> F,
    ) -> Result<V, ResetError> {
        let cell = {
            let mut held = self.0.lock();
            if let Some((_, cell)) = held.iter().find(|(held, _)| is_key(held)) {
                cell.clone()
            } else {
                let cell = Arc::default();
                held.push((key(), Arc::clone(&cell)));
                cell
            }
        };
        cell.get_or_try_init(read).await.cloned()
    }
}

impl Default for ResetStats {
    fn default() -> Self {
        Self {
            directory_reset_count: AtomicU64::new(0),
            directory_delete_count: AtomicU64::new(0),
            file_reset_count: AtomicU64::new(0),
            file_delete_count: AtomicU64::new(0),
            file_inflight: Arc::new(Semaphore::new(RESET_FILE_DISCOVERY)),
            file_inflight_count: AtomicU64::new(0),
            directory_inflight: AtomicU64::new(0),
            layer_mounts: Vec::new(),
            discards: state::WalkDiscards::emptying_adds(),
            kept_spellings: KeptRenames::default(),
            dry_run_moves: parking_lot::RwLock::default(),
            named: Vec::new(),
            registries: ReadOnce::default(),
            staged_bases: ReadOnce::default(),
            shared_with_unnamed: ReadOnce::default(),
        }
    }
}

impl ResetStats {
    /// The revision `linked_staged`, a staged state of `repository`, is built on, as a walk to
    /// `target` holds it ([`StagedBase::of`]), read once per reset.
    async fn staged_base(
        &self,
        linked_staged: &Arc<State>,
        target: &Arc<State>,
        repository: &Arc<RepositoryContext>,
    ) -> Result<Option<Arc<StagedBase>>, ResetError> {
        let revision = target.revision();
        self.staged_bases
            .get(
                |(held, to)| Arc::ptr_eq(held, linked_staged) && *to == revision,
                || (linked_staged.clone(), revision),
                || async {
                    let built_on = linked_staged.committed_revision();
                    if built_on == revision {
                        return Ok(None);
                    }
                    let base = State::deserialize(repository.clone(), built_on)
                        .await
                        .forward::<ResetError>("Failed to deserialize revision state")?;
                    StagedBase::of(target, &base, repository).await
                },
            )
            .await
    }

    /// The link registry of `state`, a staged state of `repository`, read once per reset.
    async fn link_registry(
        &self,
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
    ) -> Result<LinkRegistry, ResetError> {
        self.registries
            .get(
                |held| Arc::ptr_eq(held, state),
                || state.clone(),
                || async {
                    Ok(Arc::new(
                        state
                            .link_list(repository.clone())
                            .await
                            .forward::<ResetError>("Failed to read the link registry")?,
                    ))
                },
            )
            .await
    }

    /// The path the reset reports what the working tree holds at `relative_path` at: below the
    /// deepest entry a dry run reports moving ([`Self::dry_run_moves`]), spelled as the move would
    /// leave it, and otherwise `relative_path`.
    fn reported(&self, relative_path: &RelativePath) -> RelativePath {
        let moves = self.dry_run_moves.read();
        let moved = moves
            .iter()
            .rev()
            .find_map(|(held, reported)| Some((reported, relative_path.below(held)?)));
        match moved {
            Some((reported, "")) => reported.clone(),
            Some((reported, below)) => reported.join(below),
            None => relative_path.clone(),
        }
    }

    /// The tally a removed path counts against, the two being reported apart.
    fn delete_count(&self, is_directory: bool) -> &AtomicU64 {
        if is_directory {
            &self.directory_delete_count
        } else {
            &self.file_delete_count
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ResetOptions {
    /// Delete what the target revision's view-filtered tree does not hold, whatever the
    /// ignore file says, but for nested repositories
    pub purge: bool,
    /// Single node, no recursion
    pub single_node: bool,
}

/// Which side of a merge a reset to the last merge point restores.
///
/// A merge revision holds the content its conflicts were resolved with, so the side that lost
/// a resolution survives only as one of the merge's two parents. `Resolved` is zero so a
/// caller that names no side restores the merge revision itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ResetMergeSide {
    /// Default, restore the merge revision, whichever side its conflicts were resolved with
    #[default]
    Resolved = 0,
    /// Restore `parent[0]`, the content the branch being reset held going into the merge ("mine")
    ParentSelf = 1,
    /// Restore `parent[1]`, the content the merged branch brought in ("theirs")
    ParentOther = 2,
}

impl ResetMergeSide {
    pub fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::ParentSelf,
            2 => Self::ParentOther,
            _ => Self::Resolved,
        }
    }
}

/// Shared context passed through reset walk functions.
#[derive(Clone)]
struct ResetContext {
    operation: Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    state_target: Arc<State>,
    state_staged: Arc<State>,
    /// The revision `state_staged` is built on, where `state_target` is another revision and so
    /// numbers its nodes apart: the walk finds each path's node in `state_staged` at the id this
    /// revision holds the path at, where the staged tree holds it at the path too. `None` where
    /// `state_target` is that revision, and below a directory the staged tree holds no node for,
    /// where the walk reads the staged tree no more.
    staged_base: Option<Arc<StagedBase>>,
    options: ResetOptions,
    stats: Arc<ResetStats>,
    /// The links the walk crosses, with the staged state each shares with the other mounts of its
    /// repository, settled into the staged tree the walk started from ([`store_staged_tree`]).
    tracker: Arc<link::LinkTracker>,
    file_tx: mpsc::Sender<ResetFileWorkItem>,
}

/// The revision a staged tree is built on, as a walk to another revision reads it, with the count
/// of its node blocks, past which it holds no node.
#[derive(Clone)]
struct StagedBase {
    state: Arc<State>,
    block_count: usize,
}

impl StagedBase {
    /// `state_base`, the revision a staged tree is built on, as a walk to `state_target` holds it
    /// in [`ResetContext::staged_base`]: `None` where the target is that revision.
    async fn of(
        state_target: &State,
        state_base: &Arc<State>,
        repository: &Arc<RepositoryContext>,
    ) -> Result<Option<Arc<Self>>, ResetError> {
        if state_target.revision() == state_base.revision() {
            return Ok(None);
        }
        let block_count = state_base
            .tree(repository.clone())
            .await
            .forward::<ResetError>("Reading the tree of the staged tree's base")?
            .block_count as usize;
        Ok(Some(Arc::new(Self {
            state: state_base.clone(),
            block_count,
        })))
    }
}

/// The node the staged tree holds where a walk found a node of the target, with its marks.
#[derive(Clone, Copy)]
struct StagedNode {
    id: NodeID,
    staged: bool,
    dirty: bool,
}

/// The node the staged tree holds at `id`, where it stands below `parent` under `name_hash`, the
/// place the walk found a node of the target at; `None` where it stands elsewhere, as a node the
/// staged tree moved does.
async fn staged_node_placed(
    state_staged: &State,
    repository: &Arc<RepositoryContext>,
    id: NodeID,
    parent: NodeID,
    name_hash: u64,
) -> Result<Option<StagedNode>, ResetError> {
    let block = state_staged
        .block(repository.clone(), NodeBlock::index(id))
        .await
        .forward::<ResetError>("Reading the staged node")?;
    let node = block.node(Node::index(id));
    Ok(
        (!node.is_discarded() && node.parent == parent && node.name_hash == name_hash).then(|| {
            StagedNode {
                id,
                staged: node.is_staged(),
                dirty: node.is_dirty(),
            }
        }),
    )
}

/// What walking every path a reset names needs.
struct ResetWalk {
    operation: Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    /// The revision the instance is on, which `state_staged` is built on.
    state_current: Arc<State>,
    state_staged: Arc<State>,
    /// Each path the reset names, in the working tree and in the trees, with the tree it is reset
    /// to. The two paths differ only for an entry a dry run reports moving to the second.
    paths: Vec<(RelativePath, RelativePath, Arc<State>)>,
    layer_walks: Vec<ResetLayerWalk>,
    options: ResetOptions,
    stats: Arc<ResetStats>,
    tracker: Arc<link::LinkTracker>,
    file_tx: mpsc::Sender<ResetFileWorkItem>,
}

/// Walk each path in turn, handing every file it reaches to the consumer, and discard the dirty
/// adds the walks dropped, also after a failure.
async fn reset_walk_each_path(walk: ResetWalk) -> Option<ResetError> {
    let failure = reset_walk_paths(&walk).await;
    let discarded = walk
        .stats
        .discards
        .apply()
        .await
        .forward::<ResetError>("Discarding the dirty adds the reset dropped")
        .err();
    failure.or(discarded)
}

/// Walk each path in turn, reporting the first failure, having stopped at it: the paths after one
/// are left alone rather than half-applied. A path that does not name anything inside the
/// repository is reported ignored and skipped.
async fn reset_walk_paths(walk: &ResetWalk) -> Option<ResetError> {
    for (relative_path, state_path, state_target) in walk.paths.iter() {
        if let Err(cancelled) = check_cancelled() {
            return Some(cancelled.into());
        }
        let walked =
            reset_walk_path_to(walk, state_target.clone(), relative_path, state_path).await;

        if let Err(err) = walked {
            return wrap_path_error(&walk.operation, relative_path, err)
                .await
                .err();
        }
    }

    for layer in walk.layer_walks.iter() {
        if let Err(cancelled) = check_cancelled() {
            return Some(cancelled.into());
        }
        if let Err(err) = clear_for_directory(&walk.operation, &walk.stats, &layer.mount).await {
            return wrap_path_error(&walk.operation, &layer.mount, err)
                .await
                .err();
        }
        for (mount_path, state_path) in layer.paths.iter() {
            if let Err(cancelled) = check_cancelled() {
                return Some(cancelled.into());
            }
            let walked = reset_walk_path(
                ResetContext {
                    operation: walk.operation.clone(),
                    repository: layer.state.repository.clone(),
                    state_target: layer.state.state_current.clone(),
                    state_staged: layer.state.state_staged.clone(),
                    staged_base: None,
                    options: walk.options,
                    stats: walk.stats.clone(),
                    tracker: layer.tracker.clone(),
                    file_tx: walk.file_tx.clone(),
                },
                mount_path.clone(),
                state_path.clone(),
                mount_path.as_str() == layer.mount.as_str(),
            )
            .await;

            if let Err(err) = walked {
                return wrap_path_error(&walk.operation, mount_path, err)
                    .await
                    .err();
            }
        }
    }

    None
}

/// Walks `relative_path` of `walk` against `state_target`, which holds it at `state_path`.
async fn reset_walk_path_to(
    walk: &ResetWalk,
    state_target: Arc<State>,
    relative_path: &RelativePath,
    state_path: &RelativePath,
) -> Result<(), ResetError> {
    let staged_base = StagedBase::of(&state_target, &walk.state_current, &walk.repository).await?;
    reset_walk_path(
        ResetContext {
            operation: walk.operation.clone(),
            repository: walk.repository.clone(),
            state_target,
            state_staged: walk.state_staged.clone(),
            staged_base,
            options: walk.options,
            stats: walk.stats.clone(),
            tracker: walk.tracker.clone(),
            file_tx: walk.file_tx.clone(),
        },
        relative_path.clone(),
        state_path.clone(),
        relative_path.as_str() != state_path.as_str(),
    )
    .await
}

/// Clears the way for the directory a walk resets at `directory_path` ([`clear_for_directory`]),
/// taking the spelling the working tree holds it in where the stat missed and `missed` pairs one
/// with `node` ([`respell_missed`]), and answers whether no directory stands there.
async fn clear_directory_path(
    operation: &InstanceWriteOperationImpl,
    stats: &Arc<ResetStats>,
    repository: &RepositoryContext,
    missed: Option<&MissedSpellings>,
    directory_path: &mut RelativePath,
    node: &Node,
) -> Result<bool, ResetError> {
    if directory_path.is_empty() || !clear_for_directory(operation, stats, directory_path).await? {
        return Ok(false);
    }
    if let Some(missed) = missed
        && let Some((held, _)) = Box::pin(respell_missed(
            operation,
            stats,
            repository,
            missed,
            directory_path,
            node,
        ))
        .await
    {
        *directory_path = held;
        return Ok(false);
    }
    Ok(true)
}

/// Deletes what stands at `path` where it is no directory, so the walk can put a directory back
/// there, as a reset deletes a directory standing where it restores a file, and answers whether
/// no directory stands there now: the stat of `path` missed, or found something else. The delete is
/// boxed: a walk meets it only where the working tree replaced a directory.
async fn clear_for_directory(
    operation: &InstanceWriteOperationImpl,
    stats: &Arc<ResetStats>,
    path: &RelativePath,
) -> Result<bool, ResetError> {
    match operation.file_info(path).await {
        Ok(info) if info.exists() && !info.is_dir() => {
            Box::pin(reset_delete_path(operation, stats, path, false, false)).await?;
            Ok(true)
        }
        Ok(info) => Ok(!info.exists()),
        Err(_) => Ok(false),
    }
}

fn count_data(stats: &ResetStats) -> LoreFileResetCountData {
    LoreFileResetCountData {
        directory_reset_count: stats.directory_reset_count.load(Ordering::Relaxed),
        directory_delete_count: stats.directory_delete_count.load(Ordering::Relaxed),
        file_reset_count: stats.file_reset_count.load(Ordering::Relaxed),
        file_delete_count: stats.file_delete_count.load(Ordering::Relaxed),
    }
}

/// A routed layer's states, its mount, and its paths paired as (on disk under the mount, in the
/// layer's tree under `source_path`).
#[derive(Clone)]
struct ResetLayerWalk {
    layer: layer::Layer,
    state: Arc<layer::LayerState>,
    mount: RelativePath,
    paths: Vec<(RelativePath, RelativePath)>,
    /// The links the walk crosses, settled into the layer's staged state.
    tracker: Arc<link::LinkTracker>,
}

/// The mount of each of `layers`.
fn layer_mounts(layers: &[layer::Layer]) -> Result<Vec<RelativePath>, ResetError> {
    layers
        .iter()
        .map(|layer| {
            RelativePath::new_from_initial_path(&layer.target_path).forward_with::<ResetError, _>(
                || format!("Invalid layer target path {}", layer.target_path),
            )
        })
        .collect()
}

/// The walk of each layer of `layers` that `layer_jobs` routes paths to, with the layer's states
/// read. It checks for a cancel before each layer.
async fn resolve_layer_walks(
    repository: Arc<RepositoryContext>,
    layers: &[layer::Layer],
    layer_jobs: &[(usize, Vec<RelativePath>)],
) -> Result<Vec<ResetLayerWalk>, ResetError> {
    let mut walks = Vec::with_capacity(layer_jobs.len());
    for (layer_index, remains) in layer_jobs {
        check_cancelled()?;
        let layer = &layers[*layer_index];

        let mount_path = RelativePath::new_from_initial_path(&layer.target_path)
            .forward_with::<ResetError, _>(|| {
                format!("Invalid layer target path {}", layer.target_path)
            })?;
        let source_path = RelativePath::new_from_initial_path(&layer.source_path)
            .forward_with::<ResetError, _>(|| {
                format!("Invalid layer source path {}", layer.source_path)
            })?;

        let state = layer
            .deserialize_current_and_staged(repository.clone())
            .await
            .forward::<ResetError>("Failed to deserialize layer state")?;

        let paths = remains
            .iter()
            .map(|remain| {
                (
                    mount_path.join(remain.as_str()),
                    source_path.join(remain.as_str()),
                )
            })
            .collect();
        walks.push(ResetLayerWalk {
            layer: layer.clone(),
            state: Arc::new(state),
            mount: mount_path,
            paths,
            tracker: link::LinkTracker::new(),
        });
    }
    Ok(walks)
}

async fn store_layer_walk_states(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    walks: &[ResetLayerWalk],
) -> Result<(), ResetError> {
    if execution_context().globals().dry_run() {
        return Ok(());
    }

    for walk in walks {
        settle_tracked_links(
            &walk.state.repository,
            token,
            (&walk.state.state_current, &walk.state.state_staged),
            &walk.tracker,
        )
        .await?;
        // An untouched staged state means the walk found nothing to clear, so the layer's
        // existing pin still describes work this reset did not address.
        if !walk.state.state_staged.is_dirty() {
            continue;
        }

        layer::store_staged_or_clear(repository.clone(), token, &walk.layer, &walk.state)
            .await
            .forward::<ResetError>("Failed to store layer staged state")?;
    }

    Ok(())
}

/// Per-file work item handed from the directory walker (producer) to the
/// realize loop (consumer). The walker has already done filter and staged
/// checks; the consumer only does the per-file realize work, gated by
/// the `file_inflight` semaphore.
struct ResetFileWorkItem {
    repository: Arc<RepositoryContext>,
    relative_path: RelativePath,
    /// Whether the walk renamed the file to the spelling the revision holds.
    respelled: bool,
    node: Node,
    /// The entries of the file's directory, which a miss of its spelling reads
    /// ([`CaseLookup::OnMiss`]).
    missed: Option<Arc<MissedSpellings>>,
}

/// Resets one or more files to a specified revision, optionally purging untracked files.
///
/// A cancel of the call stops it before each layer whose states it reads
/// ([`resolve_layer_walks`]), as it looks for a file of the target in place of a layer's mount
/// ([`files_over_mounts`], [`refuse_files_over_mounts`]), before each path, and each staged
/// directory, node and link, it reads to find the staged content below the paths
/// ([`refuse_staged_content`]), as it lists the staged links and before it puts back the staged
/// link changes below the paths ([`reset_staged_links_under_paths`]), as it finds and undoes the
/// dirty moves below them ([`walk_paths_returning_moves`]), at the checks of the walk and its
/// consumer, and once the walk has drained, whatever the walk answered; stopped there, it
/// stores no staged changes, so those of the instance and of its layers stay as they were but for
/// the staged link changes put back, and the working tree is left part reset; a reset to the
/// current revision stopped there stores the modified-time records of the files it wrote, which
/// takes a time that grows with those files and can include a short wait for the file system's
/// clock. Each directory whose removal it had started, such as an untracked one a purge removes, is
/// removed to its end, so the size of those directories bounds the time the stop takes. Once the
/// walk has drained it takes no cancel until it returns, the modified-time records it stores after
/// the filesystem operation ends included: storing the staged changes of the instance and of each
/// layer, and those records, grows with the staged changes it changed and the layers.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileResetBegin`](crate::interface::LoreEvent::FileResetBegin) | Emitted when reset starts, includes path count |
/// | [`LoreEvent::FileResetProgress`](crate::interface::LoreEvent::FileResetProgress) | Emitted periodically during file reset with progress counts |
/// | [`LoreEvent::FileResetEnd`](crate::interface::LoreEvent::FileResetEnd) | Emitted when reset completes |
/// | [`LoreEvent::FileResetFile`](crate::interface::LoreEvent::FileResetFile) | Emitted for each file that was reset |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file materialized |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by filters |
pub async fn reset(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    revision: LoreString,
    options: ResetOptions,
) -> Result<(), ResetError> {
    let relative_paths = resolve_user_paths(&repository, &paths).await?;

    let layers = layer::list(repository.clone())
        .await
        .forward::<ResetError>("Failed to list layers")?;
    let (parent_paths, layer_jobs) = route_layer_paths(&layers, relative_paths.clone());

    // A revision spec names a revision of this repository, which says nothing about which
    // revision of a layer to restore. Silently substituting the layer's pin would reset a
    // path to something other than what was asked for.
    if !revision.is_empty()
        && let Some((layer_index, _)) = layer_jobs.first()
    {
        return Err(InvalidArguments {
            reason: format!(
                "Unable to reset a path in layer {} to an explicit revision",
                layers[*layer_index].target_path
            ),
        }
        .into());
    }

    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<ResetError>("Failed to deserialize revision state")?;
    let state_current_revision = state_current.revision();

    let state_target = if revision.is_empty() {
        state_current.clone()
    } else {
        let revision_spec = revision.to_string();
        let resolved = revision::resolve(
            repository.clone(),
            revision.as_str(),
            execution_context().globals().search_location(),
        )
        .await
        .map_err(|err| {
            forward_refusal_or_cancel(err, "resolving the target revision", |err| {
                ResetError::RevisionNotFound(
                    RevisionNotFound {
                        revision: revision_spec,
                    }
                    .chain_err_from(err, "target revision not found"),
                )
            })
        })?;
        state::State::deserialize(repository.clone(), resolved)
            .await
            .forward::<ResetError>("Failed to deserialize revision state")?
    };

    let layer_walks = resolve_layer_walks(repository.clone(), &layers, &layer_jobs).await?;
    let layer_mounts = layer_mounts(&layers)?;
    // Before the link prelude, which stores the staged links it resets, so a refusal changes
    // nothing.
    if !layer_mounts.is_empty() {
        Box::pin(refuse_files_over_mounts_before_reset(
            &repository,
            &state_target,
            &parent_paths,
            &layer_walks,
            &layer_mounts,
            options.single_node,
        ))
        .await?;
    }
    let tracker = link::LinkTracker::new();
    if let Some(state_staged) = &state_staged {
        for path in &parent_paths {
            refuse_staged_content(&tracker, (&repository, state_staged), path, path).await?;
        }
    }
    for walk in &layer_walks {
        for (mount_path, state_path) in &walk.paths {
            refuse_staged_content(
                &walk.tracker,
                (&walk.state.repository, &walk.state.state_staged),
                mount_path,
                state_path,
            )
            .await?;
        }
    }

    let reset_links = reset_staged_links_under_paths(
        repository.clone(),
        token,
        &relative_paths,
        &state_current,
        state_staged.as_ref().unwrap_or(&state_current),
    )
    .await?;
    // A prelude that reset a link leaves the staged tree, and the states tracked in it, behind.
    let (state_staged, tracker) = match reset_links {
        None => (state_staged, tracker),
        Some(_) => (
            State::deserialize_current_and_staged(repository.clone())
                .await
                .forward::<ResetError>("Failed to deserialize revision state")?
                .1,
            link::LinkTracker::new(),
        ),
    };
    let state_staged = state_staged.unwrap_or_else(|| state_current.clone());
    let stats = Arc::new(ResetStats {
        layer_mounts,
        named: relative_paths,
        ..Default::default()
    });

    event::LoreEvent::FileResetBegin(LoreFileResetBeginEventData {
        path_count: paths.len(),
    })
    .send();

    // Staged link nodes are reset by the prelude above, before the walk runs;
    // count them here so the summary reflects the work done. Links are
    // directory-shaped nodes, so they count as directories like the walk does.
    stats
        .directory_reset_count
        .fetch_add(reset_links.unwrap_or_default() as u64, Ordering::Relaxed);
    let outer_stats = stats.clone();
    let producer_repository = repository.clone();
    let producer_stats = stats.clone();
    let outer_state_current = state_current.clone();
    let outer_state_staged = state_staged.clone();
    let producer_layer_walks = layer_walks.clone();
    let producer_tracker = tracker.clone();

    let target_revision = state_target.revision();
    let modified_times = Arc::new(crate::state::RecordedModifiedTimes::default());
    // One operation covers the whole reset: it resolves the case each path is held in and
    // writes every file, and one opened per file would freeze a filesystem per file.
    let result = with_write_operation(&repository, token, async |operation| {
        let paths = walk_paths_returning_moves(
            &operation,
            &repository,
            &stats,
            (&state_current, &state_staged),
            parent_paths
                .into_iter()
                .map(|path| (path, state_target.clone()))
                .collect(),
        )
        .await?;
        let producer_operation = operation.clone();
        let walked = run_reset_pipeline(operation.clone(), stats.clone(), |file_tx| async move {
            reset_walk_each_path(ResetWalk {
                operation: producer_operation,
                repository: producer_repository,
                state_current,
                state_staged,
                paths,
                layer_walks: producer_layer_walks,
                options,
                stats: producer_stats,
                tracker: producer_tracker,
                file_tx,
            })
            .await
        })
        .await;
        modified_times.absorb(operation.take_modified_times());
        check_cancelled()?;
        let tail = no_cancel();
        // Within the operation: an SWFS instance serves links from what is stored when the
        // operation finalizes.
        store_staged_tree(
            &repository,
            token,
            (&outer_state_current, &outer_state_staged),
            &tracker,
        )
        .await?;
        store_layer_walk_states(repository.clone(), token, &layer_walks).await?;
        walked.map(|()| tail)
    })
    .await;

    crate::fs::realize::report_kept_renames(&outer_stats.kept_spellings);
    let counts = count_data(&outer_stats);
    lore_debug!(
        "Reset complete: {} reset ({} directories, {} files), {} deleted ({} directories, {} files)",
        counts.directory_reset_count + counts.file_reset_count,
        counts.directory_reset_count,
        counts.file_reset_count,
        counts.directory_delete_count + counts.file_delete_count,
        counts.directory_delete_count,
        counts.file_delete_count,
    );

    event::LoreEvent::FileResetEnd(LoreFileResetEndEventData { count: counts }).send();

    // Only a reset to the revision the working copy is on leaves files holding what that
    // revision addresses; a reset to any other revision states nothing about it.
    if target_revision == state_current_revision {
        modified_times.store(repository.clone()).await;
    } else {
        modified_times.discard();
    }

    result.map(drop)
}

/// [`reset`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn reset_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    revision: LoreString,
    options: ResetOptions,
) -> impl Future<Output = Result<(), ResetError>> + Send + '_ {
    reset(repository, token, paths, revision, options)
}

/// Settles the links `tracker` holds the walks changed into `state_staged`, staged on
/// `state_current` ([`link::drain_link_tracker_unstaging`]).
async fn settle_tracked_links(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    (state_current, state_staged): (&Arc<State>, &Arc<State>),
    tracker: &link::LinkTracker,
) -> Result<(), ResetError> {
    tracker.mark_changed_states();
    if !tracker.has_modifications() {
        return Ok(());
    }
    link::drain_link_tracker_unstaging(
        repository.clone(),
        token,
        state_staged.clone(),
        tracker,
        state_current,
    )
    .await
    .forward::<ResetError>("Settling the links the reset changed")
}

/// Settles the links `tracker` holds the walks changed into `state_staged` ([`settle_tracked_links`])
/// and stores it where a reset changed it, as the staged anchor, or deletes the anchor where
/// nothing staged or dirty is left. A dry run stores nothing, though its walk cleared marks.
async fn store_staged_tree(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    (state_current, state_staged): (&Arc<State>, &Arc<State>),
    tracker: &link::LinkTracker,
) -> Result<(), ResetError> {
    if execution_context().globals().dry_run() {
        return Ok(());
    }
    settle_tracked_links(repository, token, (state_current, state_staged), tracker).await?;
    if !state_staged.is_dirty() {
        return Ok(());
    }
    if !state_staged
        .node_has_staged_or_dirty_children(repository.clone(), ROOT_NODE)
        .await
        .forward::<ResetError>("Failed deserializing state node block")?
    {
        return crate::instance::delete_staged_anchor(repository)
            .await
            .forward::<ResetError>("Failed deserializing state node block");
    }
    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<ResetError>("Failed deserializing state node block")?;
    crate::instance::store_staged_anchor(repository, signature)
        .await
        .forward::<ResetError>("Failed deserializing state node block")
}

/// Resets files to the state they were in at the last merged revision on a branch.
///
/// `branch` is a branch the current branch was created from, directly or through other branches,
/// or one created from the current branch the same way. The search for its last merge into the
/// current branch stops at the branch point between the two. Any other branch, the current one
/// included, and a current revision older than that branch point, fail with invalid arguments,
/// and a stack that records the branch point as zero fails as the branch not found.
///
/// Older is by revision number. On a revision numbered at or past the branch point whose history
/// doesn't hold it, as on a line of the current branch that left that branch's history before
/// the branch point, the reset goes on as on any other such revision.
///
/// `merge_side` picks which side of that merge to restore, which matters only where the merge
/// held a conflict: the merge revision holds what the conflict was resolved with, and the other
/// side survives only as a parent of it. Where no merge from the branch is found the branch
/// point is restored whatever `merge_side` names, the branch having contributed nothing else.
///
/// A cancel of the call stops it before each path it resolves the last merge for and at the checks
/// of the history it walks ([`last_merged_targets`]), as it looks for a file of the revision it
/// resets a path to in place of a layer's mount, before each path, and each staged directory, node
/// and link, it reads to find the staged content below the paths ([`refuse_staged_content`]), as it
/// finds and undoes the dirty moves below them ([`walk_paths_returning_moves`]), at the checks of
/// the walk and of its consumer, and once the walk has drained, whatever the walk answered; stopped
/// there, it stores no staged changes and the working tree is left part reset. Each directory whose
/// removal it had started, such as an untracked one a purge removes, is removed to its end, so the
/// size of those directories bounds the time the stop takes. Once the walk has drained it takes no
/// cancel: storing the staged changes grows with the staged changes it changed.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileResetBegin`](crate::interface::LoreEvent::FileResetBegin) | Emitted when reset starts |
/// | [`LoreEvent::FileResetProgress`](crate::interface::LoreEvent::FileResetProgress) | Emitted periodically during file reset |
/// | [`LoreEvent::FileResetEnd`](crate::interface::LoreEvent::FileResetEnd) | Emitted when reset completes |
/// | [`LoreEvent::FileResetFile`](crate::interface::LoreEvent::FileResetFile) | Emitted for each file that was reset |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file materialized |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by filters |
pub async fn reset_to_last_merged(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    branch: LoreString,
    merge_side: ResetMergeSide,
    options: ResetOptions,
) -> Result<(), ResetError> {
    if branch.is_empty() {
        lore_debug!("Cannot reset to last merged without a branch");
        return Err(BranchNotFound {
            branch: String::new(),
        }
        .into());
    }

    let paths = resolve_user_paths(&repository, &paths).await?;

    let (state_current, state_staged, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<ResetError>("Failed to deserialize revision state")?;
    let state_staged = state_staged.unwrap_or_else(|| state_current.clone());

    let branch_name = branch.to_string();
    let branch = branch::resolve(repository.clone(), branch.as_str())
        .await
        .map_err(|err| {
            forward_refusal_or_cancel(err, "resolving branch for last-merged reset", |err| {
                ResetError::BranchNotFound(
                    BranchNotFound {
                        branch: branch_name.clone(),
                    }
                    .chain_err_from(err, "branch for last-merged reset not found"),
                )
            })
        })?;

    let branch_current = current_branch;
    if branch.id == branch_current {
        return Err(InvalidArguments {
            reason: format!(
                "{branch_name} is the current branch: name the branch whose last merge to reset to"
            ),
        }
        .into());
    }

    let Some(branch_point) = merge_search_bound(&repository, branch_current, branch.id).await?
    else {
        return Err(InvalidArguments {
            reason: format!(
                "neither {branch_name} nor the current branch was created from the other"
            ),
        }
        .into());
    };
    if branch_point.is_zero() {
        return Err(BranchNotFound {
            branch: branch_name.clone(),
        }
        .into());
    }
    let state_branch_point = State::deserialize(repository.clone(), branch_point)
        .await
        .forward::<ResetError>("Failed to deserialize revision state")?;
    if state_branch_point.revision_number() > state_current.revision_number() {
        return Err(InvalidArguments {
            reason: format!(
                "the current revision is older than the branch point {branch_point} between \
                 {branch_name} and the current branch"
            ),
        }
        .into());
    }

    lore_debug!(
        "Found branch point {branch_point} from branch {branch:?} for current branch {branch_current}"
    );

    let stats = Arc::new(ResetStats {
        layer_mounts: layer_mounts(
            &layer::list(repository.clone())
                .await
                .forward::<ResetError>("Failed to list layers")?,
        )?,
        named: paths.clone(),
        ..Default::default()
    });

    event::LoreEvent::FileResetBegin(LoreFileResetBeginEventData {
        path_count: paths.len(),
    })
    .send();

    let outer_stats = stats.clone();
    let outer_state_current = state_current.clone();
    let outer_state_staged = state_staged.clone();
    let producer_repository = repository.clone();
    let producer_stats = stats.clone();
    let tracker = link::LinkTracker::new();
    let producer_tracker = tracker.clone();
    let branch_id = branch.id;

    let modified_times = Arc::new(crate::state::RecordedModifiedTimes::default());
    // One operation covers the whole reset, as it does for a reset to a named revision.
    let result = with_write_operation(&repository, token, async |operation| {
        let paths = Box::pin(last_merged_targets(
            &operation,
            &repository,
            LastMerge {
                state_current: state_current.clone(),
                branch: branch_id,
                state_branch_point,
                merge_side,
            },
            paths,
            &stats.layer_mounts,
            options.single_node,
        ))
        .await?;
        for (path, _) in &paths {
            if let Some(link) =
                refuse_staged_content(&tracker, (&repository, &state_staged), path, path).await?
            {
                return Err(staged_node_refusal(&link));
            }
        }
        let paths = walk_paths_returning_moves(
            &operation,
            &repository,
            &stats,
            (&state_current, &state_staged),
            paths,
        )
        .await?;
        let producer_operation = operation.clone();
        let walked = run_reset_pipeline(operation.clone(), stats.clone(), |file_tx| async move {
            reset_walk_each_path(ResetWalk {
                operation: producer_operation,
                repository: producer_repository,
                state_current,
                state_staged,
                paths,
                layer_walks: Vec::new(),
                options,
                stats: producer_stats,
                tracker: producer_tracker,
                file_tx,
            })
            .await
        })
        .await;
        modified_times.absorb(operation.take_modified_times());
        check_cancelled()?;
        let tail = no_cancel();
        // Within the operation, as for a reset to a named revision.
        store_staged_tree(
            &repository,
            token,
            (&outer_state_current, &outer_state_staged),
            &tracker,
        )
        .await?;
        walked.map(|()| tail)
    })
    .await;

    crate::fs::realize::report_kept_renames(&outer_stats.kept_spellings);
    event::LoreEvent::FileResetEnd(LoreFileResetEndEventData {
        count: count_data(&outer_stats),
    })
    .send();

    result.map(drop)
}

/// [`reset_to_last_merged`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn reset_to_last_merged_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    branch: LoreString,
    merge_side: ResetMergeSide,
    options: ResetOptions,
) -> impl Future<Output = Result<(), ResetError>> + Send + '_ {
    reset_to_last_merged(repository, token, paths, branch, merge_side, options)
}

/// Resets the staged link nodes under `paths`, paths of the working tree, by delegating them to
/// `unstage`, which holds the add/remove/pin-change rollbacks. Answers `None` where no staged link
/// is under `paths`, and otherwise the number reset that the caller can read, which the reset
/// summary counts. The staged links are listed from `state_current` and `state_staged`.
///
/// Checks for a cancel before each row of the link registries it lists
/// ([`link::list_staged_node_paths`]) and once before the unstage, and takes none from there to its
/// end: the unstage writes the links' content at their mounts before it stores the staged tree that
/// drops their changes, and the two disagree until it has. The stretch grows with the link changes
/// put back.
async fn reset_staged_links_under_paths(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: &[RelativePath],
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
) -> Result<Option<usize>, ResetError> {
    let staged_links =
        link::list_staged_node_paths(state_current, state_staged, repository.clone())
            .await
            .map_err(|err| {
                forward_refusal_or_cancel(err, "listing staged link nodes", |err| {
                    ResetError::internal_with_context(err, "listing staged link nodes")
                })
            })?;
    let reset_all = paths.iter().any(RelativePath::is_empty);
    let (matched, repositories): (Vec<_>, Vec<_>) = staged_links
        .into_iter()
        .filter(|(link, _)| reset_all || paths.iter().any(|path| path.covers_ignore_case(link)))
        .unzip();
    if matched.is_empty() {
        return Ok(None);
    }

    check_cancelled()?;
    let _put_back = no_cancel();
    Box::pin(unstage::unstage_paths(
        repository,
        token,
        matched,
        UnstageOptions {
            discard_local: true,
            ..Default::default()
        },
    ))
    .await
    .forward::<ResetError>("Failed to reset staged link nodes")?;

    Ok(Some(
        repositories.iter().filter(|&&id| !link::denied(id)).count(),
    ))
}

/// Undoes each move marked by `lore file dirty move` and not staged that the staged tree's diff
/// below one of `paths` holds, of the node itself or of a directory above it, before the walk: the
/// node goes back where the current revision holds it, what the working tree holds at its path
/// moves there with it, and its marks are cleared, a directory's once the walk clears what moved
/// with it. Answers the paths to walk, each with the tree it is reset to: `paths`, and the path of
/// each move undone that none of them covers, reset to the tree of the first by name of the paths
/// it was found below, so the order of `paths` changes nothing, with the path the working tree
/// holds it at, which differs only in a dry run, which reports each move and changes nothing.
///
/// The caller has refused a path holding staged content already ([`refuse_staged_content`]), so a
/// refused reset changes nothing. The diff of a path reports one of two nodes holding its name,
/// so a node moved beside one marked deleted there is read apart ([`beside_deleted`]). A move
/// waits while the working tree holds something at its committed path, and goes back once a move
/// undone before it frees the path; where none frees it, the move stays.
///
/// It changes nothing before it undoes the first move, and checks for a cancel before each path it
/// lists the changes below, each staged node it reads to find the moves, and each move it undoes.
async fn walk_paths_returning_moves(
    operation: &InstanceWriteOperationImpl,
    repository: &Arc<RepositoryContext>,
    stats: &ResetStats,
    (state_current, state_staged): (&Arc<State>, &Arc<State>),
    paths: Vec<(RelativePath, Arc<State>)>,
) -> Result<Vec<(RelativePath, RelativePath, Arc<State>)>, ResetError> {
    let mut walked: Vec<_> = paths
        .iter()
        .map(|(path, state_target)| (path.clone(), path.clone(), state_target.clone()))
        .collect();
    if Arc::ptr_eq(state_staged, state_current) {
        return Ok(walked);
    }
    let mut moved = Vec::new();
    for (at, (path, _)) in paths.iter().enumerate() {
        check_cancelled()?;
        // The diff below a mount reads the linked repository, which may refuse the caller, and
        // holds no move of this tree.
        if at_or_below_a_mount(state_staged, repository, path).await? {
            continue;
        }
        let changes = state::diff_collect(
            repository.clone(),
            state_current.clone(),
            repository.clone(),
            state_staged.clone(),
            (!path.is_empty()).then(|| path.clone()),
            FilterMode::CHANGES,
        )
        .await
        .forward::<ResetError>("Listing the changes below a path the reset names")?;
        for change in changes {
            if Arc::ptr_eq(&change.to.mapping.state, state_staged) {
                moved.push((change.to.mapping.node, at));
            }
            if Arc::ptr_eq(&change.from.mapping.state, state_current) {
                moved.push((change.from.mapping.node, at));
            }
        }
        if let Ok(found) = state_staged
            .locate_node(repository.clone(), path.as_str())
            .await
            && let Some(node) = found.own_node()
            && let Ok(Beside::Moved(beside)) = beside_deleted(
                state_staged,
                repository,
                (node, hash_string(path.name())),
                path,
            )
            .await
        {
            moved.push((beside, at));
        }
    }

    let mut name = String::new();
    let mut visited = std::collections::HashSet::new();
    let mut found = std::collections::BTreeMap::<NodeID, Vec<usize>>::new();
    for (mut id, at) in moved {
        while id.is_valid_node_id() && visited.insert((id, at)) {
            check_cancelled()?;
            let node = state_staged
                .node(repository.clone(), id)
                .await
                .forward::<ResetError>("Reading a staged node")?;
            if node.is_dirty_move()
                && !node.is_staged()
                && state_staged
                    .at_base_place(repository, state_current.revision(), (id, &node), &mut name)
                    .await
                    .forward::<ResetError>("Reading where the current revision holds a node")?
                    == Some(false)
            {
                found.entry(id).or_default().push(at);
            }
            id = node.parent;
        }
    }

    let mut pending: Vec<_> = found.into_iter().collect();
    loop {
        let mut progressed = false;
        let mut waiting = Vec::new();
        for (id, found_by) in pending {
            check_cancelled()?;
            let targets: Vec<&State> = found_by.iter().map(|&at| &*paths[at].1).collect();
            match Box::pin(return_dirty_move(
                operation,
                repository,
                stats,
                (state_current, state_staged, &targets),
                id,
                &mut name,
            ))
            .await?
            {
                Returned::Back(held, path) => {
                    progressed = true;
                    if !paths
                        .iter()
                        .any(|(named, _)| mount_at_or_below(named, &path))
                        && let Some(&first) =
                            found_by.iter().min_by_key(|&&at| paths[at].0.as_str())
                    {
                        walked.push((held, path, paths[first].1.clone()));
                    }
                }
                Returned::Waits => waiting.push((id, found_by)),
                Returned::Stays => {}
            }
        }
        if waiting.is_empty() || !progressed {
            return Ok(walked);
        }
        pending = waiting;
    }
}

/// Whether `path` names a mount of `state_staged`, a staged tree of `repository`, or a path below
/// one, where the tree holds nothing of its own.
async fn at_or_below_a_mount(
    state_staged: &State,
    repository: &Arc<RepositoryContext>,
    path: &RelativePath,
) -> Result<bool, ResetError> {
    if path.is_empty() {
        return Ok(false);
    }
    let stop = state_staged
        .find_to_link::<true>(repository, ROOT_NODE, path.as_str(), true)
        .await
        .forward::<ResetError>("Finding the path in the staged tree")?;
    Ok(matches!(stop.at, state::Stop::Link(_)))
}

/// What [`return_dirty_move`] did with a move.
enum Returned {
    /// It went back to the second path, from the first where the working tree holds it.
    Back(RelativePath, RelativePath),
    /// Its committed path is taken in the working tree, which a move undone after may free.
    Waits,
    /// It stays.
    Stays,
}

/// Undoes the move of `id` as [`walk_paths_returning_moves`] describes, moving the working tree's
/// entry first and putting it back where the staged tree's half fails. A move stays where its
/// committed parent is marked deleted, where the staged tree holds another node at its place, and
/// where one of `targets`, the trees the paths that found it are reset to, is another revision than
/// `state_current` and holds its path in the staged tree, which the walk resets. A dry run reports
/// the move and changes nothing, and the walk reports what it finds at the move's path in the
/// working tree at its committed path ([`ResetStats::reported`]). It checks for a cancel before
/// each of `targets`.
async fn return_dirty_move(
    operation: &InstanceWriteOperationImpl,
    repository: &Arc<RepositoryContext>,
    stats: &ResetStats,
    (state_current, state_staged, targets): (&Arc<State>, &Arc<State>, &[&State]),
    id: NodeID,
    name: &mut String,
) -> Result<Returned, ResetError> {
    let Some(from) = state_staged
        .node_path_below(repository.clone(), id, ROOT_NODE)
        .await
        .forward::<ResetError>("Reading the path of a staged node")?
    else {
        return Ok(Returned::Stays);
    };
    for state_target in targets {
        check_cancelled()?;
        if state_target.revision() != state_current.revision()
            && state_target
                .locate_node(repository.clone(), from.as_str())
                .await
                .is_ok()
        {
            return Ok(Returned::Stays);
        }
    }
    let committed = state_current
        .node(repository.clone(), id)
        .await
        .forward::<ResetError>("Reading a committed node")?;
    let committed_name = state_current
        .node_name_clone(repository.clone(), id)
        .await
        .forward::<ResetError>("Reading a committed name")?;
    let parent_deleted = state_staged
        .node(repository.clone(), committed.parent)
        .await
        .forward::<ResetError>("Reading a staged node")?
        .is_deleted();
    let Some(parent) = state_staged
        .node_path_below(repository.clone(), committed.parent, ROOT_NODE)
        .await
        .forward::<ResetError>("Reading the path of a staged node")?
        .filter(|_| !parent_deleted)
    else {
        return Ok(Returned::Stays);
    };
    let to = parent.join(&committed_name);
    if !operation
        .file_info(&to)
        .await
        .is_ok_and(|info| !info.exists())
        && operation.names_one_entry(&from, &to).await.ok() != Some(Some(true))
    {
        return Ok(Returned::Waits);
    }
    if execution_context().globals().dry_run() {
        send_move(&to, &from);
        stats.dry_run_moves.write().push((from.clone(), to.clone()));
        return Ok(Returned::Back(from, to));
    }

    let (left, is_directory) = state_staged
        .node(repository.clone(), id)
        .await
        .forward::<ResetError>("Reading a staged node")
        .map(|node| (node.parent, node.is_directory()))?;
    move_entry(operation, &from, &to).await?;
    let back = state_staged
        .node_return_unstaged_move(
            repository,
            state_current.revision(),
            id,
            name,
            state::ReturnOptions::default(),
        )
        .await;
    if !matches!(back, Ok((state::Return::Back, _))) {
        move_entry(operation, &to, &from).await?;
        return Ok(match back.forward::<ResetError>("Moving a node back")?.0 {
            state::Return::Held => Returned::Waits,
            _ => Returned::Stays,
        });
    }
    let clear = if is_directory {
        Clear::Vacated
    } else {
        Clear::Dirty
    };
    state_staged
        .node_clear(repository, id, clear)
        .await
        .forward::<ResetError>("Failed to clear the dirty flags")?;
    state_staged
        .node_clear(repository, left, Clear::Vacated)
        .await
        .forward::<ResetError>("Failed to clear the dirty flags")?;
    send_move(&to, &from);
    Ok(Returned::Back(to.clone(), to))
}

/// Moves what the working tree holds at `from` to `to`, creating the directories `to` lands in
/// where they are missing ([`InstanceWriteOperationImpl::rename_creating_parent`]); nothing where it
/// holds nothing at `from`, which leaves the walk to restore `to`.
async fn move_entry(
    operation: &InstanceWriteOperationImpl,
    from: &RelativePath,
    to: &RelativePath,
) -> Result<(), ResetError> {
    if !operation
        .file_info(from)
        .await
        .is_ok_and(|info| info.exists())
    {
        return Ok(());
    }
    operation
        .rename_creating_parent(from, to)
        .await
        .forward::<ResetError>("Moving a moved node back")
}

/// Names in `err` whether the working tree holds the path it failed on, which separates a path
/// the user misspelled from one the reset could not apply.
async fn wrap_path_error(
    operation: &InstanceReadOperationImpl,
    relative_path: &RelativePath,
    err: ResetError,
) -> Result<(), ResetError> {
    let existence = if operation
        .file_info(relative_path)
        .await
        .is_ok_and(|info| info.exists())
    {
        "an existing"
    } else {
        "a non-existent"
    };
    Err::<(), ResetError>(err).forward_with::<ResetError, _>(|| {
        format!("Failed resetting {existence} path: {relative_path}")
    })
}

/// The point each path of a reset is taken back to: the last merge from `branch` into the branch
/// the instance is on, whose tree `state_current` is, after the branch point between the two,
/// whose tree `state_branch_point` is.
struct LastMerge {
    state_current: Arc<State>,
    branch: BranchId,
    state_branch_point: Arc<State>,
    merge_side: ResetMergeSide,
}

/// The branch point between `current` and `merged`, where the search for the last merge from
/// `merged` into `current` stops: the revision of `merged` that `current`, or a branch it was
/// created from, was created at, or the revision of `current` that `merged`, or a branch it was
/// created from, was created at. `None` where neither branch was created from the other, and a
/// zero revision where the stack names the branch without a revision, as an older branch record
/// can. These are the first two cases of `branch::find_shared_branch_point`,
/// reading the stack of `merged` only where that of `current` doesn't name it.
async fn merge_search_bound(
    repository: &Arc<RepositoryContext>,
    current: BranchId,
    merged: BranchId,
) -> Result<Option<Hash>, ResetError> {
    for (branch, created_from) in [(current, merged), (merged, current)] {
        let metadata = branch::metadata(repository.clone(), branch)
            .await
            .forward::<ResetError>("Failed to load branch metadata")?;
        if let Some(point) = branch::stack(&metadata)
            .into_iter()
            .find(|point| point.branch == created_from)
        {
            return Ok(Some(point.revision));
        }
    }
    Ok(None)
}

/// Each of `paths` with the tree [`resolve_last_merged_target`] resets it to, all resolved, and
/// refused as [`refuse_files_over_mounts`] refuses them, before the reset changes anything. A path
/// whose tree cannot be resolved fails the reset, named as a walk's failure names it. It checks
/// for a cancel before it resolves each path.
async fn last_merged_targets(
    operation: &InstanceWriteOperationImpl,
    repository: &Arc<RepositoryContext>,
    last_merge: LastMerge,
    paths: Vec<RelativePath>,
    layer_mounts: &[RelativePath],
    single_node: bool,
) -> Result<Vec<(RelativePath, Arc<State>)>, ResetError> {
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        check_cancelled()?;
        match resolve_last_merged_target(
            repository.clone(),
            last_merge.state_current.clone(),
            last_merge.branch,
            &last_merge.state_branch_point,
            last_merge.merge_side,
            &path,
        )
        .await
        {
            Ok(state) => targets.push((path, state)),
            Err(err) => wrap_path_error(operation, &path, err).await?,
        }
    }
    let mut hits = Vec::new();
    for (path, state) in &targets {
        files_over_mounts(
            &mut hits,
            repository,
            state,
            path,
            path,
            layer_mounts,
            single_node,
        )
        .await?;
    }
    refuse_files_over_mounts(operation, &hits).await?;
    Ok(targets)
}

async fn resolve_last_merged_target(
    repository: Arc<RepositoryContext>,
    state_current: Arc<State>,
    branch_id: BranchId,
    state_branch_point: &Arc<State>,
    merge_side: ResetMergeSide,
    relative_path: &RelativePath,
) -> Result<Arc<State>, ResetError> {
    let branch_point = state_branch_point.revision();
    let mut state_start = state_current;
    let found = absent_unless_refused::<_, _, ResetError>(
        state_start
            .locate_node(repository.clone(), relative_path.as_str())
            .await,
        "finding the node",
    )?
    .unwrap_or_default();
    if !found.is_valid() {
        lore_debug!("Find state where node exist: {relative_path}");
        let revision = state_start.revision();
        if revision != branch_point {
            let parent = state_start.parent_self();
            if let Some(state) = absent_unless_refused::<_, _, ResetError>(
                find_start_state(
                    repository.clone(),
                    parent,
                    state_branch_point,
                    relative_path,
                )
                .await,
                "finding the last revision holding the node",
            )? {
                state_start = state;
                lore_debug!(
                    "Found revision where node exist: {relative_path} in {} -> {}",
                    state_start.revision(),
                    state_start.revision_number()
                );
            } else {
                state_start = state_branch_point.clone();
                lore_debug!(
                    "Found NO revision where node exist: {relative_path} use branch point revision {} -> {}",
                    state_start.revision(),
                    state_start.revision_number()
                );
            }
        }
    }

    let mut state_target = state_start.clone();
    if state_start.revision() != branch_point {
        if let Some(state_merge) = absent_unless::<_, _, ResetError>(
            find_merge_state(
                repository.clone(),
                state_start,
                state_branch_point.clone(),
                branch_id,
                relative_path,
            )
            .await,
            |err| refused_or_cancelled(err) || err.is_not_supported(),
            "finding the last merge from the branch",
        )? {
            lore_debug!(
                "Found revision where node was merged from branch: {relative_path} in merge revision {} -> {}",
                state_merge.revision(),
                state_merge.revision_number()
            );
            // A merge revision holds the content its conflicts were resolved with, so a side
            // that lost a resolution survives only as one of the merge's parents: `parent[0]`
            // is the branch the merge was made on and `parent[1]` is the branch it merged in.
            let parent = match merge_side {
                ResetMergeSide::Resolved => None,
                ResetMergeSide::ParentSelf => Some(state_merge.parent_self()),
                ResetMergeSide::ParentOther => Some(state_merge.parent_other()),
            };

            state_target = state_merge.clone();
            if let Some(parent) = parent {
                if parent.is_zero() {
                    return Err(RevisionNotFound {
                        revision: format!("{merge_side:?} of merge {}", state_merge.revision()),
                    }
                    .into());
                }
                state_target = state::State::deserialize(repository.clone(), parent)
                    .await
                    .forward::<ResetError>("Failed to deserialize merge parent state")?;
            }

            lore_debug!(
                "Resetting {relative_path} to {merge_side:?} of that merge, revision {} -> {}",
                state_target.revision(),
                state_target.revision_number()
            );
        } else {
            state_target = state_branch_point.clone();
            lore_debug!(
                "Found NO revision where node was merged from branch: {relative_path} use branch point revision {} -> {}",
                state_target.revision(),
                state_target.revision_number()
            );
        }
    }

    Ok(state_target)
}

/// Sets up the producer/consumer pipeline used by both `reset` and
/// `reset_to_last_merged`. The caller-supplied `producer` does the per-path
/// driving and pushes file work items into `file_tx`. The consumer drains the
/// channel and runs `reset_file_realize` for each item, gated by the
/// `file_inflight` semaphore. A ticker emits progress events at 1Hz until
/// both halves complete.
async fn run_reset_pipeline<P, Fut>(
    operation: Arc<InstanceWriteOperationImpl>,
    stats: Arc<ResetStats>,
    producer: P,
) -> Result<(), ResetError>
where
    P: FnOnce(mpsc::Sender<ResetFileWorkItem>) -> Fut,
    Fut: Future<Output = Option<ResetError>> + Send,
{
    let (file_tx, file_rx) = mpsc::channel::<ResetFileWorkItem>(DEFAULT_WORK_CHANNEL_CAPACITY);

    let consumer_stats = stats.clone();
    let mut consumer =
        lore_spawn!(async move { reset_file_consume(operation, file_rx, consumer_stats).await });

    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));

    let producer_future = producer(file_tx);
    tokio::pin!(producer_future);

    let mut producer_failure: Option<ResetError> = None;
    let mut producer_done = false;
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                event::LoreEvent::FileResetProgress(LoreFileResetProgressEventData {
                    count: count_data(&stats),
                })
                .send();
            },
            failure = &mut producer_future, if !producer_done => {
                producer_failure = failure;
                producer_done = true;
            },
            consumer_result = &mut consumer, if producer_done => {
                let consumer_result = consumer_result
                    .internal("Consumer task failed")
                    .map_err(ResetError::from)?;
                if let Some(err) = producer_failure {
                    return Err(err);
                }
                return consumer_result;
            }
        }
    }
}

fn last_merged_inside_link(relative_path: &RelativePath) -> ResetError {
    NotSupported {
        operation: format!(
            "Resetting {relative_path} inside a link to its last merge from a branch"
        ),
    }
    .into()
}

/// The newest revision that holds `relative_path`, from `parent` back through first parents.
/// The walk ends at the first revision numbered at or below `state_branch_point`, which is the
/// branch point where these first parents hold it, and fails where that revision lacks the path
/// too.
async fn find_start_state(
    repository: Arc<RepositoryContext>,
    parent: Hash,
    state_branch_point: &State,
    relative_path: &RelativePath,
) -> Result<Arc<State>, ResetError> {
    let mut parent = parent;
    while !parent.is_zero() {
        check_cancelled()?;
        let state_parent = state::State::deserialize(repository.clone(), parent)
            .await
            .forward::<ResetError>("Failed to deserialize revision state")?;

        let found = absent_unless_refused::<_, _, ResetError>(
            state_parent
                .locate_node(repository.clone(), relative_path.as_str())
                .await,
            "finding the node",
        )?
        .unwrap_or_default();
        if found.is_valid() {
            return Ok(state_parent);
        }

        if state_parent.revision_number() <= state_branch_point.revision_number() {
            return Err(ResetError::internal("Failed to find node"));
        }

        let state = state_parent;
        parent = state.parent_self();
    }

    Err(ResetError::internal("Failed to find node"))
}

async fn find_merge_state(
    repository: Arc<RepositoryContext>,
    state_start: Arc<State>,
    state_end: Arc<State>,
    branch: BranchId,
    relative_path: &RelativePath,
) -> Result<Arc<State>, ResetError> {
    let mut state = state_start;
    while state.revision_number() > state_end.revision_number() {
        check_cancelled()?;
        lore_debug!(
            "Check if revision {} -> {} is a merge from branch {}: merge {} parents are {} and {}",
            state.revision(),
            state.revision_number(),
            branch,
            state.is_merge(),
            state.parent_self(),
            state.parent_other()
        );
        let node_id = match state
            .locate_node(repository.clone(), relative_path.as_str())
            .await
        {
            Ok(found) => match found.own_node() {
                Some(node_id) => Ok(node_id),
                None => return Err(last_merged_inside_link(relative_path)),
            },
            Err(err) => Err(forward_refusal_or(err, "finding the node", |err| {
                ResetError::internal_with_context(err, "Failed to find node")
            })),
        };

        if !state.parent_other().is_zero()
            && let Some(state_merged) = absent_unless_refused::<_, _, ResetError>(
                state::State::deserialize(repository.clone(), state.parent_other()).await,
                "reading the merged-in parent",
            )?
            && absent_unless_refused::<_, _, ResetError>(
                state_merged.recorded_branch(repository.clone()).await,
                "reading the merged-in parent's branch",
            )? == Some(branch)
        {
            return Ok(state);
        }

        let node_id = node_id?;

        // File metadata
        let metadata_node_id = node::node_to_file_metadata(node_id);
        let metadata_block_index = node::NodeFileMetadataBlock::index(metadata_node_id);
        let metadata_node_index = node::NodeFileMetadata::index(metadata_node_id);

        let metadata_block = state
            .block_file_metadata(repository.clone(), metadata_block_index)
            .await
            .forward::<ResetError>("Failed to deserialize metadata block")?;

        let parent = {
            let metadata_block_reader = metadata_block.read();
            let metadata_node = metadata_block_reader.node(metadata_node_index);

            metadata_node.revision[0]
        };

        state = state::State::deserialize(repository.clone(), parent)
            .await
            .forward::<ResetError>("Failed to deserialize revision state")?;

        lore_debug!(
            "File log found last modified in revision {} -> {}",
            parent,
            state.revision_number()
        );
    }

    Err(ResetError::internal("Failed to find revision"))
}

/// Boxed `reset_walk_directory` future with an explicit `Send` bound. Async
/// recursion needs this indirection so the spawned `JoinSet` work units
/// (which require `Send + 'static`) can await the recursive call.
fn reset_walk_directory_recurse(
    ctx: ResetContext,
    directory_path: RelativePath,
    node: Node,
    node_id: NodeID,
    staged_id: Option<NodeID>,
    states: FilterStates,
    missed: Option<Arc<MissedSpellings>>,
) -> Pin<Box<dyn Future<Output = Result<(), ResetError>> + Send>> {
    Box::pin(reset_walk_directory(
        ctx,
        directory_path,
        node,
        node_id,
        staged_id,
        states,
        missed,
    ))
}

/// Drive the directory walk for a single user-supplied path.
///
/// For the repository root path this walks every child of `ROOT_NODE` through
/// the directory-inflight bounded scheme; any other path goes to
/// [`reset_walk_named_path`]. Files end up on the `file_tx` channel for the
/// consumer; directories recurse via the same scheme.
///
/// `state_path` names the path in `state_target` and `state_staged`, `relative_path` names
/// it on disk. The two differ only for a layer mounted somewhere other than the path it
/// occupies in its own repository. Only the entry lookup needs `state_path`: the walk
/// proceeds by node id from there and builds every path below it from `relative_path`.
/// `at_mount` says `relative_path` keeps its own spelling: the mount of a layer, or an entry a dry
/// run reports moving to `state_path`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn reset_walk_path(
    ctx: ResetContext,
    mut relative_path: RelativePath,
    mut state_path: RelativePath,
    at_mount: bool,
) -> impl Future<Output = Result<(), ResetError>> {
    async move {
        lore_debug!(
            "Reset path: {}/{} to revision {} -> {}",
            ctx.repository.path_for_display(),
            relative_path.as_str(),
            ctx.state_target.revision(),
            ctx.state_target.revision_number()
        );

        if !relative_path.is_empty() {
            match util::fs::filesystem_path(&ctx.operation, "", &relative_path, None).await {
                // The case the filesystem reports is the case the state holds too, unless the
                // two paths were already distinct.
                Ok(resolved) if state_path.as_str() == relative_path.as_str() => {
                    state_path = resolved.clone();
                    relative_path = resolved;
                }
                Ok(resolved) => relative_path = resolved,
                Err(_) => {}
            }
        }

        if relative_path.is_empty() {
            if ctx.options.single_node {
                return Ok(());
            }

            lore_debug!("Resetting the repository from root");

            let node = ctx
                .state_target
                .node(ctx.repository.clone(), ROOT_NODE)
                .await
                .forward::<ResetError>("Failed to find node")?;

            return reset_walk_directory(
                ctx,
                relative_path,
                node,
                ROOT_NODE,
                Some(ROOT_NODE),
                FilterStates::ROOT,
                None,
            )
            .await;
        }

        reset_walk_named_path(ctx, relative_path, state_path, at_mount).await
    }
}

/// Resolves a path below the root to a node and walks it through `reset_walk_node`, or settles
/// a path the target revision does not hold against the staged state and the working tree.
///
/// The node is reset in the spelling the revision holds its name in, taking the entry the
/// working tree holds it in as [`ListedSpellings::claim`] pairs them, except at the mount of a
/// layer, as `at_mount` says, which keeps the mount's spelling.
///
/// Its own future: inline, what it holds across its lookups would be reserved in the root
/// walk's state of [`reset_walk_path`].
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn reset_walk_named_path(
    ctx: ResetContext,
    mut relative_path: RelativePath,
    state_path: RelativePath,
    at_mount: bool,
) -> impl Future<Output = Result<(), ResetError>> {
    let ResetContext {
        operation,
        repository,
        state_target,
        state_staged,
        staged_base,
        options,
        stats,
        tracker,
        file_tx,
    } = ctx;
    async move {
        let parent_states = repository.filter.parent_exclusion_states(&relative_path);

        let found = state_target
            .locate_held_node_below(repository.clone(), ROOT_NODE, state_path.as_str())
            .await;

        match found {
            Ok(held) => {
                let (node_id, (target_repository, target_state_current)) = held.into_parts();
                let node = target_state_current
                    .node(target_repository.clone(), node_id)
                    .await
                    .forward::<ResetError>("Failed to find node")?;

                let (current_state_staged, staged_base, place) =
                    if !Arc::ptr_eq(&target_state_current, &state_target) {
                        refuse_staged(&state_staged, &repository, &state_path, &relative_path)
                            .await?;
                        Box::pin(linked_staged_place(
                            (&repository, &state_staged),
                            &state_target,
                            (&target_repository, &target_state_current),
                            (&state_path, node_id, node.parent),
                            (&stats, &tracker),
                        ))
                        .await?
                    } else {
                        let place = match &staged_base {
                            None => Some((node_id, node.parent)),
                            Some(staged_base) => {
                                base_node_at(&staged_base.state, &repository, &state_path).await?
                            }
                        };
                        (state_staged.clone(), staged_base, place)
                    };
                let staged = match place {
                    Some((id, parent)) => {
                        staged_node_placed(
                            &current_state_staged,
                            &target_repository,
                            id,
                            parent,
                            node.name_hash,
                        )
                        .await?
                    }
                    None => None,
                };
                if staged.is_none() {
                    refuse_staged(&state_staged, &repository, &state_path, &relative_path).await?;
                }
                let node_name = if at_mount {
                    relative_path.name().to_string()
                } else {
                    target_state_current
                        .node_name_clone(target_repository.clone(), node_id)
                        .await
                        .forward::<ResetError>("Failed to get node name")?
                };
                if relative_path.name() != node_name {
                    relative_path =
                        Box::pin(path_held_for(&operation, &relative_path, &node_name, &node))
                            .await;
                }

                let beside = match staged {
                    Some(staged) => {
                        beside_deleted(
                            &current_state_staged,
                            &target_repository,
                            (staged.id, node.name_hash),
                            &relative_path,
                        )
                        .await?
                    }
                    None => Beside::Nothing,
                };
                if matches!(beside, Beside::Moved(_)) {
                    lore_trace!(
                        "Reset leaves {} deleted, as a move took its place",
                        relative_path.as_str()
                    );
                    return Ok(());
                }

                reset_walk_node(
                    ResetContext {
                        operation: operation.clone(),
                        repository: target_repository.clone(),
                        state_target: target_state_current,
                        state_staged: current_state_staged.clone(),
                        staged_base,
                        options,
                        stats: stats.clone(),
                        tracker: tracker.clone(),
                        file_tx,
                    },
                    relative_path,
                    node_name,
                    node_id,
                    staged,
                    node,
                    parent_states,
                    None,
                )
                .await?;

                if let Beside::Replaced(replacement) = beside {
                    stats.discards.queue(
                        current_state_staged,
                        target_repository,
                        vec![replacement],
                    );
                }
                Ok(())
            }
            // A path inside a linked repository the caller cannot read holds nothing to reset.
            Err(e) if is_refusal(&e) => Ok(()),
            Err(e) if e.is_node_not_found() => {
                // A path absent from the target revision is one of: a file committed
                // in the current revision but added after the target (delete it so the
                // working tree matches the target, unless the view excludes it, which
                // only --purge deletes), a pending dirty-add, an untracked file (keep
                // on disk unless --purge, discarding add tracking), or the destination of a
                // dirty move the reset did not undo (keep as it is). Inside a link, its node is
                // the linked staged state's.
                let mut delete_path = options.purge;
                if let Some((staged_id, (staged_repository, held_state))) =
                    Box::pin(staged_node_at(
                        (&repository, &state_staged),
                        &state_target,
                        &state_path,
                        (&stats, &tracker),
                    ))
                    .await?
                {
                    // The flags alone, so the record is not held across the awaits below.
                    let (dirty_add, dirty_move, link, is_directory_or_link) = held_state
                        .node(staged_repository.clone(), staged_id)
                        .await
                        .forward::<ResetError>("Failed to find staged node")
                        .map(|node| {
                            (
                                node.is_dirty_add(),
                                node.is_dirty_move(),
                                node.is_link(),
                                node.is_directory_or_link(),
                            )
                        })?;

                    if dry_run_unstaged_link(link) {
                        return Ok(());
                    }
                    refuse_staged_node(&held_state, &staged_repository, staged_id, &relative_path)
                        .await?;

                    if dirty_move && !dirty_add {
                        lore_trace!(
                            "Reset leaves {}, the destination of a move it does not undo",
                            relative_path.as_str()
                        );
                        return Ok(());
                    }
                    if dirty_add {
                        lore_trace!(
                            "Reset dirty add {}, discarding staged node and keeping the file",
                            relative_path.as_str()
                        );
                        stats
                            .discards
                            .queue(held_state, staged_repository, vec![staged_id]);
                    } else if !delete_path {
                        let (_, excluded) = repository.filter.child_emit_unless_forced(
                            execution_context().globals().force(),
                            FilterMode::empty(),
                            parent_states,
                            &relative_path,
                            is_directory_or_link,
                            FilterMode::View,
                        );
                        delete_path = !excluded;
                    }
                }

                if delete_path {
                    Box::pin(purge_path(&operation, &stats, &repository, &relative_path)).await?;
                }

                Ok(())
            }
            Err(err) => Err(err).forward::<ResetError>("Failed to find node"),
        }
    }
}

/// The node `staged_base`, the revision a staged tree is built on, holds at `state_path` in its own
/// tree, with its parent: the place [`staged_node_placed`] looks for it in the staged tree, which
/// shares its node ids. `None` where it holds no node there.
async fn base_node_at(
    staged_base: &State,
    repository: &Arc<RepositoryContext>,
    state_path: &RelativePath,
) -> Result<Option<(NodeID, NodeID)>, ResetError> {
    let stop = staged_base
        .find_to_link::<true>(repository, ROOT_NODE, state_path.as_str(), false)
        .await
        .forward::<ResetError>("Finding the path in the staged tree's base")?;
    if !matches!(stop.at, state::Stop::End) {
        return Ok(None);
    }
    let parent = staged_base
        .node(repository.clone(), stop.node)
        .await
        .forward::<ResetError>("Reading a node of the staged tree's base")?
        .parent;
    Ok(Some((stop.node, parent)))
}

/// The node `state_staged` holds at `state_path`, with the repository and state numbering it:
/// below a link, the state `tracker` shares between the mounts of its repository, so the reset
/// settles what it changes there. `None` below a link whose node another mount the reset doesn't
/// name exposes ([`shared_with_an_unnamed_mount`]).
async fn staged_node_at(
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    state_current: &Arc<State>,
    state_path: &RelativePath,
    (stats, tracker): (&ResetStats, &link::LinkTracker),
) -> Result<Option<(NodeID, link::LinkedState)>, ResetError> {
    let chain = link::resolve_tracked_link_chain(
        state::NodeMapping::root(repository.clone(), state_staged.clone()),
        state_current.clone(),
        state_path.clone(),
        tracker,
    )
    .await
    .forward::<ResetError>("Resolving the links a path of the staged tree crosses")?;
    let innermost = chain.innermost;
    let children = chain
        .levels
        .iter()
        .skip(1)
        .map(|level| &level.state)
        .chain([&innermost.state]);
    for (level, child) in chain.levels.iter().zip(children) {
        if shared_with_an_unnamed_mount(
            (&level.repository, &level.state),
            (level.link_node_id, &level.mount),
            child,
            stats,
        )
        .await?
        {
            return Ok(None);
        }
    }
    let found = match innermost
        .state
        .locate_node_below(
            innermost.repository.clone(),
            innermost.node,
            chain.remainder_path.as_str(),
        )
        .await
    {
        Ok(found) => found,
        Err(err) if err.is_node_not_found() => return Ok(None),
        Err(err) => return Err(err).forward::<ResetError>("Failed to find staged node"),
    };
    Ok(found
        .own_node()
        .filter(NodeIDExt::is_valid_node_id)
        .map(|id| (id, (innermost.repository, innermost.state))))
}

/// The staged side a walk of `node_id`, a node of `target` inside a link, reads: the linked
/// staged state holding `state_path` ([`staged_node_at`]), its base where that isn't `target`, and
/// the node's place there; `target` itself where no staged state of the repository holds it.
async fn linked_staged_place(
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    state_current: &Arc<State>,
    (target_repository, target): (&Arc<RepositoryContext>, &Arc<State>),
    (state_path, node_id, parent): (&RelativePath, NodeID, NodeID),
    (stats, tracker): (&ResetStats, &link::LinkTracker),
) -> Result<
    (
        Arc<State>,
        Option<Arc<StagedBase>>,
        Option<(NodeID, NodeID)>,
    ),
    ResetError,
> {
    let held = staged_node_at(
        (repository, state_staged),
        state_current,
        state_path,
        (stats, tracker),
    )
    .await?
    .filter(|(_, (held_repository, held_state))| {
        held_repository.id == target_repository.id && !Arc::ptr_eq(held_state, state_staged)
    });
    let Some((staged_id, (_, linked_staged))) = held else {
        return Ok((target.clone(), None, Some((node_id, parent))));
    };
    let staged_base = stats
        .staged_base(&linked_staged, target, target_repository)
        .await?;
    if staged_base.is_none() {
        return Ok((linked_staged, None, Some((node_id, parent))));
    }
    let staged_parent = linked_staged
        .node(target_repository.clone(), staged_id)
        .await
        .forward::<ResetError>("Failed to find staged node")?
        .parent;
    Ok((linked_staged, staged_base, Some((staged_id, staged_parent))))
}

/// Refuses `state_path`, which the working tree holds at `relative_path`, where the staged tree
/// holds it as staged, found by its path through the staged tree's own links
/// ([`refuse_staged_node`]): inside a link, the staged revision can number its nodes other than the
/// target's pin.
async fn refuse_staged(
    state_staged: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    state_path: &RelativePath,
    relative_path: &RelativePath,
) -> Result<(), ResetError> {
    let held = match state_staged
        .locate_held_node_below(repository.clone(), ROOT_NODE, state_path.as_str())
        .await
    {
        Ok(held) => held,
        Err(err) if err.is_node_not_found() || is_refusal(&err) => return Ok(()),
        Err(err) => return Err(err).forward::<ResetError>("Failed to find staged node"),
    };
    refuse_staged_node(held.state(), held.repository(), held.id(), relative_path).await
}

/// Whether the reset passes over a staged node it meets, a link where `link`: in a dry run,
/// [`reset_staged_links_under_paths`] unstaged that link without storing it, so the link is still
/// staged here.
fn dry_run_unstaged_link(link: bool) -> bool {
    link && execution_context().globals().dry_run()
}

/// The refusal of a reset that would discard the staged change at `path`.
fn staged_node_refusal(path: &RelativePath) -> ResetError {
    InvalidArguments {
        reason: format!(
            "Failed to reset staged node {path}: unstage it first with \"lore unstage {path}\", or \
             commit it"
        ),
    }
    .into()
}

/// Refuses a reset of `relative_path`, which `state_staged`, the staged tree of `repository`, holds
/// at `state_path`, where it would discard staged content, inside the links below it too
/// ([`link::staged_content_below`]). Where it finds none, it answers the mount of the first staged
/// link at or below it that the walk does not leave out ([`link::walk_skips`]), such as a link
/// staged for its own change alone. A path the staged tree does not hold, or holds in a linked
/// repository the caller cannot read, holds none, nor does a file the walk leaves out. It checks
/// for a cancel before it reads the staged tree.
async fn refuse_staged_content(
    tracker: &link::LinkTracker,
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    relative_path: &RelativePath,
    state_path: &RelativePath,
) -> Result<Option<RelativePath>, ResetError> {
    check_cancelled()?;
    let content = if state_path.is_empty() {
        link::staged_content_below(
            tracker,
            (repository, state_staged),
            (ROOT_NODE, relative_path),
            0,
        )
        .await
    } else {
        let held = match state_staged
            .locate_held_node_below_if_present(repository.clone(), ROOT_NODE, state_path.as_str())
            .await
        {
            Ok(Some(held)) => held,
            Ok(None) => return Ok(None),
            Err(err) if is_refusal(&err) => return Ok(None),
            Err(err) => return Err(err).forward::<ResetError>("Failed to find staged node"),
        };
        let node = held
            .read()
            .await
            .forward::<ResetError>("Failed to find staged node")?;
        if node.is_link() {
            let content = link::staged_content_in_link(
                tracker,
                (held.repository(), held.state()),
                held.id(),
                relative_path,
                0,
            )
            .await;
            if matches!(content, Ok(None))
                && node.is_staged()
                && !link::walk_skips(held.repository(), relative_path, true)
            {
                return Ok(Some(relative_path.clone()));
            }
            content
        } else if node.is_directory() {
            link::staged_content_below(
                tracker,
                (held.repository(), held.state()),
                (held.id(), relative_path),
                0,
            )
            .await
        } else if link::walk_skips(held.repository(), relative_path, false) {
            return Ok(None);
        } else {
            return refuse_staged_node(held.state(), held.repository(), held.id(), relative_path)
                .await
                .map(|()| None);
        }
    };
    match content.forward::<ResetError>("Finding the staged content a reset would discard")? {
        None => Ok(None),
        Some(link::StagedContent::Link(mount)) => Ok(Some(mount)),
        Some(link::StagedContent::Node(path)) => Err(staged_node_refusal(&path)),
        Some(link::StagedContent::Merge(mount)) => Err(InvalidArguments {
            reason: format!("Failed to reset staged node {mount}: a merge is in progress there"),
        }
        .into()),
    }
}

/// What stands beside a node marked deleted under its name, having taken its place on disk
/// ([`beside_deleted`]).
enum Beside {
    /// Nothing the reset acts on, or the node is not marked deleted.
    Nothing,
    /// A dirty add or copy, which the reset discards to restore the deleted node.
    Replaced(NodeID),
    /// A node marked dirty as moved there, which the reset leaves, the deletion beside it marked,
    /// where it did not undo the move first ([`walk_paths_returning_moves`]).
    Moved(NodeID),
}

/// What stands beside `node_id` in `state_staged` under its name, `name_hash`, where `node_id` is
/// marked deleted and not staged: the node of that name not deleted, on either side of it in the
/// chain ([`State::find_subnode_beside`]). Refused where that node is staged, naming
/// `relative_path`, where the working tree holds both.
async fn beside_deleted(
    state_staged: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    (node_id, name_hash): (NodeID, u64),
    relative_path: &RelativePath,
) -> Result<Beside, ResetError> {
    let Ok(staged_node) = state_staged.node(repository.clone(), node_id).await else {
        return Ok(Beside::Nothing);
    };
    if !staged_node.is_dirty_delete() || staged_node.is_staged() {
        return Ok(Beside::Nothing);
    }
    let Some((sibling, sibling_node)) = state_staged
        .find_subnode_beside(
            repository.clone(),
            staged_node.parent,
            (node_id, name_hash),
            |node| !node.is_dirty_delete() && !node.is_staged_delete(),
        )
        .await
        .forward::<ResetError>("Failed to search the staged siblings")?
    else {
        return Ok(Beside::Nothing);
    };
    if sibling_node.is_staged() {
        return Err(staged_node_refusal(relative_path));
    }
    Ok(
        if sibling_node.is_dirty_add() || sibling_node.is_dirty_copy() {
            Beside::Replaced(sibling)
        } else if sibling_node.is_dirty_move() {
            Beside::Moved(sibling)
        } else {
            Beside::Nothing
        },
    )
}

/// Refuses `node_id` of `state` where it is staged, or where a node of its name staged for deletion
/// stands beside it: one scan of its parent's children, where the parent is staged, as one holding
/// a staged deletion is. The refusal names `relative_path`, where the working tree holds the node.
async fn refuse_staged_node(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node_id: NodeID,
    relative_path: &RelativePath,
) -> Result<(), ResetError> {
    let node = state
        .node(repository.clone(), node_id)
        .await
        .forward::<ResetError>("Failed to find staged node")?;
    if node.is_staged() {
        return Err(staged_node_refusal(relative_path));
    }
    if node_id == ROOT_NODE
        || !state
            .node(repository.clone(), node.parent)
            .await
            .forward::<ResetError>("Failed to find staged node")?
            .is_staged()
    {
        return Ok(());
    }
    let deleted = state
        .find_subnode_beside(
            repository.clone(),
            node.parent,
            (node_id, node.name_hash),
            Node::is_staged_delete,
        )
        .await
        .forward::<ResetError>("Failed to search the staged siblings")?;
    match deleted {
        Some(_) => Err(staged_node_refusal(relative_path)),
        None => Ok(()),
    }
}

/// Adds to `replaced` the dirty adds of `dirty_adds`, sorted by name hash, that stand beside
/// `node_id` in `state_staged` under `name_hash`, and refuses one that is staged, naming
/// `relative_path`, where the working tree holds them.
async fn replaced_dirty_adds(
    state_staged: &State,
    repository: &Arc<RepositoryContext>,
    dirty_adds: &[(NodeID, u64)],
    (node_id, name_hash): (NodeID, u64),
    relative_path: &RelativePath,
    replaced: &mut Vec<NodeID>,
) -> Result<(), ResetError> {
    for add in nodes_named(dirty_adds, name_hash).filter(|&id| id != node_id) {
        if state_staged
            .node(repository.clone(), add)
            .await
            .forward::<ResetError>("Failed to find staged node")?
            .is_staged()
        {
            return Err(staged_node_refusal(relative_path));
        }
        replaced.push(add);
    }
    Ok(())
}

/// The node the staged tree holds for `child`, a child of the target's directory carrying
/// `name_hash`: on a reset to the current revision, the node at `child` below `own_directory`, the
/// directory's own id where the staged tree holds it; on another, the node at the id `base` holds
/// the child's name at below the directory ([`BaseChildren`]). The node counts only where the
/// staged tree holds it below the directory under the name too ([`staged_node_placed`]).
async fn staged_child(
    state_staged: &State,
    repository: &Arc<RepositoryContext>,
    own_directory: Option<NodeID>,
    base: Option<&mut BaseDirectory>,
    child: NodeID,
    name_hash: u64,
) -> Result<Option<StagedNode>, ResetError> {
    let (id, directory) = match (base, own_directory) {
        (Some(base), _) => (
            base.children
                .find(&base.base, repository, child, name_hash)
                .await?,
            base.children.directory,
        ),
        (None, Some(directory)) => (Some(child), directory),
        (None, None) => return Ok(None),
    };
    match id {
        Some(id) => staged_node_placed(state_staged, repository, id, directory, name_hash).await,
        None => Ok(None),
    }
}

/// The node the staged tree holds for a directory a walk enters: `node_id` where `own` says, on a
/// reset to the current revision, and the one `base` names on a reset to another.
fn staged_directory(own: bool, node_id: NodeID, base: Option<&BaseDirectory>) -> Option<NodeID> {
    if own {
        Some(node_id)
    } else {
        base.map(|base| base.children.directory)
    }
}

/// What a directory walk to another revision than the staged tree's base holds, boxed, as a reset
/// to the current revision needs none of it: the base, and the children it holds below the staged
/// tree's node for the directory.
struct BaseDirectory {
    base: Arc<StagedBase>,
    children: BaseChildren,
}

impl BaseDirectory {
    fn of(base: Arc<StagedBase>, directory: NodeID) -> Box<Self> {
        Box::new(Self {
            base,
            children: BaseChildren::of(directory),
        })
    }
}

/// The nodes of `nodes`, sorted by name hash, that carry `name_hash`.
fn nodes_named(nodes: &[(NodeID, u64)], name_hash: u64) -> impl Iterator<Item = NodeID> + '_ {
    let start = nodes.partition_point(|&(_, hash)| hash < name_hash);
    nodes[start..]
        .iter()
        .take_while(move |&&(_, hash)| hash == name_hash)
        .map(|&(id, _)| id)
}

/// The children the staged tree's base holds below `directory`, among which a walk to another
/// revision finds the staged node of each child of the target's directory: at the child's own id
/// where the two revisions share the child's id, as revisions on one line mostly do, and otherwise
/// by name among the children, listed on the first child found elsewhere.
struct BaseChildren {
    directory: NodeID,
    /// Each child with its name hash, sorted by name hash for [`nodes_named`].
    listed: Option<Vec<(NodeID, u64)>>,
}

impl BaseChildren {
    fn of(directory: NodeID) -> Self {
        Self {
            directory,
            listed: None,
        }
    }

    /// The child `staged_base` holds below the directory under `name_hash`, for the target's
    /// child `target`. The listing is boxed, as only a child found at another id reads it.
    async fn find(
        &mut self,
        staged_base: &StagedBase,
        repository: &Arc<RepositoryContext>,
        target: NodeID,
        name_hash: u64,
    ) -> Result<Option<NodeID>, ResetError> {
        if self
            .holds_at(staged_base, repository, target, name_hash)
            .await?
        {
            return Ok(Some(target));
        }
        let listed = match &mut self.listed {
            Some(listed) => listed,
            None => self.listed.insert(
                Box::pin(Self::list(&staged_base.state, repository, self.directory)).await?,
            ),
        };
        Ok(nodes_named(listed, name_hash).next())
    }

    /// Whether `staged_base` holds a live child of the directory under `name_hash` at `target`,
    /// which it cannot past its node blocks.
    async fn holds_at(
        &self,
        staged_base: &StagedBase,
        repository: &Arc<RepositoryContext>,
        target: NodeID,
        name_hash: u64,
    ) -> Result<bool, ResetError> {
        let block_index = NodeBlock::index(target);
        if block_index >= staged_base.block_count {
            return Ok(false);
        }
        let block = staged_base
            .state
            .block(repository.clone(), block_index)
            .await
            .forward::<ResetError>("Reading a node of the staged tree's base")?;
        let reader = block.read();
        let index = Node::index(target);
        Ok(index < reader.node_count() && {
            let node = reader.node(index);
            !node.is_discarded() && node.parent == self.directory && node.name_hash == name_hash
        })
    }

    /// The children `staged_base` holds below `directory`, sorted by name hash; none where it
    /// holds no directory there, as a link holds its children in another tree.
    async fn list(
        staged_base: &State,
        repository: &Arc<RepositoryContext>,
        directory: NodeID,
    ) -> Result<Vec<(NodeID, u64)>, ResetError> {
        if !staged_base
            .node(repository.clone(), directory)
            .await
            .forward::<ResetError>("Reading a directory of the staged tree's base")?
            .is_directory()
        {
            return Ok(Vec::new());
        }
        let mut children = staged_base
            .node_children_with_name_hash(repository.clone(), directory)
            .await
            .forward::<ResetError>("Listing the children of the staged tree's base")?;
        children.sort_unstable_by_key(|&(_, name_hash)| name_hash);
        Ok(children)
    }
}

/// Removes `relative_path` from the working tree, counted against the tally `is_directory`
/// names it for. `keep_repositories` keeps each nested repository below it, with the directories
/// leading to one.
async fn reset_delete_path(
    operation: &InstanceWriteOperationImpl,
    stats: &Arc<ResetStats>,
    relative_path: &RelativePath,
    is_directory: bool,
    keep_repositories: bool,
) -> Result<(), ResetError> {
    lore_trace!("Reset removing path {}", relative_path.as_str());
    stats
        .delete_count(is_directory)
        .fetch_add(1, Ordering::Relaxed);
    send_delete(stats, relative_path);

    let removed = if keep_repositories {
        operation
            .remove_recursive_keeping_repositories(relative_path)
            .await
    } else {
        operation.remove_recursive(relative_path).await
    };
    removed.forward::<ResetError>("Failed to remove path")?;
    Ok(())
}

/// Renames the entry at `relative_path` to `name`, the revision's spelling, and answers the path
/// the node is reset at and whether it is renamed, which is reported as the node's move. A dry run
/// reports the move and resets the node where it stands, which is where the entry is, reporting
/// what it finds below as the move would leave it ([`ResetStats::reported`]). An entry is reset
/// where it stands, too, where a layer is mounted at or below it, as the rename would carry the
/// mount away from the path the layer names, and where the file system refuses the rename; either
/// is counted in the reset's `kept_spellings` for the warning it ends with. In the walk of a
/// repository other than a layer, an entry below a mount is the layer's, and the node is reset at
/// the revision's spelling, as it is where the rename leaves no entry at `relative_path`.
///
/// A cold path, boxed by its caller: only a node the working tree holds in another case reaches
/// it.
async fn respell(
    operation: &InstanceWriteOperationImpl,
    stats: &ResetStats,
    repository: &RepositoryContext,
    relative_path: &RelativePath,
    name: &str,
) -> (RelativePath, bool) {
    let to_path = relative_path.parent_path().join(name);
    let kept = |reason: String| {
        stats.kept_spellings.count.fetch_add(1, Ordering::Relaxed);
        stats.kept_spellings.first.get_or_init(|| KeptRename {
            from: relative_path.clone(),
            to: to_path.clone(),
            reason,
        });
        (relative_path.clone(), false)
    };
    if stats
        .layer_mounts
        .iter()
        .any(|mount| relative_path.covers_ignore_case(mount))
    {
        return kept("a layer is mounted at or below it".to_string());
    }
    if !repository.is_layer()
        && stats
            .layer_mounts
            .iter()
            .any(|mount| mount.covers_ignore_case(relative_path))
    {
        return (to_path, false);
    }
    if execution_context().globals().dry_run() {
        let reported = stats.reported(&to_path);
        send_move(&reported, &stats.reported(relative_path));
        stats
            .dry_run_moves
            .write()
            .push((relative_path.clone(), reported));
        return (relative_path.clone(), true);
    }
    match operation.rename(relative_path, &to_path).await {
        Ok(()) => {
            lore_trace!("Renamed {relative_path} to the spelling the revision holds, {to_path}");
            send_move(&to_path, relative_path);
            (to_path, true)
        }
        Err(refused)
            if operation
                .file_info(relative_path)
                .await
                .is_ok_and(|info| info.exists()) =>
        {
            kept(refused.to_string())
        }
        Err(_) => (to_path, false),
    }
}

/// The path the working tree holds the node `node`, which the revision names `name`, at in the
/// directory holding `relative_path`: the entry [`ListedSpellings::claim`] pairs with it, and
/// otherwise its name in the revision's spelling, no entry standing for it.
///
/// A cold path, boxed by its caller: only a path resolved to another spelling than the revision's
/// reaches it.
async fn path_held_for(
    operation: &InstanceWriteOperationImpl,
    relative_path: &RelativePath,
    name: &str,
    node: &Node,
) -> RelativePath {
    let directory = relative_path.parent_path();
    let held_as = ListedSpellings::read(operation, &directory)
        .await
        .claim(name, node);
    directory.join(held_as.as_deref().unwrap_or(name))
}

/// The entries of a directory a walk pairs its children with, found as the provider's
/// [`CaseLookup`] says, or listed before the children for a purge whatever it says.
///
/// A child is taken from the entry spelled as the revision spells it where there is one, and from
/// another spelling only where that is missing ([`ListedSpellings::claim`]). Another spelling held
/// beside the revision's is a name the revision tracks nothing under: a reset that does not purge
/// leaves it as the untracked content it is, and a purge removes it as it removes any untracked
/// entry. Neither merges the two.
///
/// A listing is boxed, so the walk holds a pointer for each kind: on Linux, which reads on a miss,
/// the walk holds no listing.
enum DirectorySpellings {
    /// Read before the children are walked.
    Listed(Box<ListedSpellings>),
    /// The spellings of the names the provider's index holds otherwise than a child, as the walk
    /// asks for each, gathered from the first child it holds in another spelling.
    PerName(Option<Box<ListedSpellings>>),
    /// Read on the first miss of a child's spelling, by whichever walk or file task meets it.
    OnMiss(Arc<MissedSpellings>),
    /// Released before a walk that does not purge waits on the subdirectories it spawned.
    Released,
}

impl DirectorySpellings {
    /// The entries of `directory` where `operation`'s [`CaseLookup`] finds them without a read of
    /// the directory before its children, and `None` where the walk lists it first, as it does
    /// where it purges.
    fn unlisted(
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
        purge: bool,
    ) -> Option<Self> {
        if purge {
            return None;
        }
        match operation.case_lookup() {
            CaseLookup::Listing => None,
            CaseLookup::PerName => Some(Self::PerName(None)),
            CaseLookup::OnMiss => Some(Self::OnMiss(Arc::new(MissedSpellings {
                directory: directory.clone(),
                listed: tokio::sync::Mutex::default(),
            }))),
        }
    }

    /// The path the walk takes the child `node` from, which the revision names `name`: the entry
    /// the working tree holds it in under another spelling, of its kind, and otherwise its name in
    /// the revision, which a miss settles later where the directory is read on one.
    async fn child_path(
        &mut self,
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
        name: &str,
        node: &Node,
    ) -> RelativePath {
        let spelled = directory.join(name);
        let held = match self {
            Self::Listed(listed) => listed.claim(name, node),
            Self::PerName(listed) => {
                if operation.holds_name_exactly(&spelled).await != Some(false) {
                    return spelled;
                }
                let listed = listed.get_or_insert_with(Box::default);
                Box::pin(claim_by_name(listed, operation, directory, name, node)).await
            }
            Self::OnMiss(_) | Self::Released => None,
        };
        held.map_or(spelled, |held| directory.join(held))
    }

    /// The entries a child's walk or file task reads on a miss, where the directory is read on
    /// one.
    fn missed(&self) -> Option<Arc<MissedSpellings>> {
        match self {
            Self::OnMiss(missed) => Some(missed.clone()),
            Self::Listed(_) | Self::PerName(_) | Self::Released => None,
        }
    }

    /// The listing read before the children, which a purge removes the unclaimed entries of.
    fn into_listed(self) -> Option<ListedSpellings> {
        match self {
            Self::Listed(listed) => Some(*listed),
            Self::PerName(_) | Self::OnMiss(_) | Self::Released => None,
        }
    }
}

/// [`ListedSpellings::claim`] of the child of a directory whose provider answers per name, where
/// it holds no entry spelled as the child: each spelling of the name its index holds
/// ([`InstanceReadOperation::names_folding_to`]) is added to `listed`, of the kind the working tree
/// holds it as, and the child claims among them. A cold path, boxed by its caller.
#[allow(clippy::manual_async_fn)]
fn claim_by_name<'a>(
    listed: &'a mut ListedSpellings,
    operation: &'a InstanceWriteOperationImpl,
    directory: &'a RelativePath,
    name: &'a str,
    node: &'a Node,
) -> impl Future<Output = Option<String>> + 'a {
    async move {
        let Ok(names) = operation.names_folding_to(directory, name).await else {
            return None;
        };
        for spelled in names {
            let file = operation
                .file_info(&directory.join(&spelled))
                .await
                .is_ok_and(|info| info.is_file());
            listed.add(node.name_hash, spelled, file);
        }
        listed.claim(name, node)
    }
}

/// The entries of a directory a walk reads only once the stat of a child's spelling misses
/// ([`CaseLookup::OnMiss`]), shared by the walks and file tasks of its children: the first miss
/// lists the directory, and every miss claims among its entries.
struct MissedSpellings {
    directory: RelativePath,
    listed: tokio::sync::Mutex<Option<ListedSpellings>>,
}

/// Where the stat of `relative_path` missed, renames the entry the working tree holds the node
/// `node` in under another spelling, the one `missed` pairs with it, to the revision's spelling
/// ([`respell`]), and answers the path the node is reset at and whether it is renamed. `None`
/// where no entry pairs with the node. A cold path, boxed by its callers.
async fn respell_missed(
    operation: &InstanceWriteOperationImpl,
    stats: &ResetStats,
    repository: &RepositoryContext,
    missed: &MissedSpellings,
    relative_path: &RelativePath,
    node: &Node,
) -> Option<(RelativePath, bool)> {
    let name = relative_path.name();
    let held = {
        let mut listed = missed.listed.lock().await;
        match &mut *listed {
            Some(listed) => listed,
            None => listed.insert(ListedSpellings::read(operation, &missed.directory).await),
        }
        .claim(name, node)?
    };
    let held = relative_path.parent_path().join(held);
    Some(respell(operation, stats, repository, &held, name).await)
}

/// [`respell_missed`] for a link's mount, which the walk stats here, as no other stat of the walk
/// reaches it before the linked walk does. A cold path, boxed by its caller.
async fn respell_mount_missed(
    operation: &InstanceWriteOperationImpl,
    stats: &ResetStats,
    repository: &RepositoryContext,
    missed: &MissedSpellings,
    relative_path: &RelativePath,
    node: &Node,
) -> Option<(RelativePath, bool)> {
    if !operation
        .file_info(relative_path)
        .await
        .is_ok_and(|info| !info.exists())
    {
        return None;
    }
    respell_missed(operation, stats, repository, missed, relative_path, node).await
}

/// Sends the Move event of what the reset moves from `from` to `to` in the working tree.
fn send_move(to: &RelativePath, from: &RelativePath) {
    event::LoreEvent::FileResetFile(LoreFileResetFileEventData {
        path: to.as_str().into(),
        action: LoreFileAction::Move,
        from_path: from.as_str().into(),
    })
    .send();
}

/// Sends the Delete event of `relative_path`, which the reset removes from the working tree, at
/// the path the reset reports it at ([`ResetStats::reported`]).
fn send_delete(stats: &ResetStats, relative_path: &RelativePath) {
    event::LoreEvent::FileResetFile(LoreFileResetFileEventData {
        path: LoreString::from(&stats.reported(relative_path)),
        action: LoreFileAction::Delete,
        from_path: LoreString::default(),
    })
    .send();
}

/// Removes what the working tree holds at `relative_path`, as [`reset_delete_path`] does, but
/// for a nested repository, which is left in place at any depth with the directories leading to
/// it, and a layer mount: a mount is left to the layer, and a directory on the way to one is
/// purged around it. A path below a mount is left as it is where `repository` is not a layer, as
/// a walk of the parent repository judges nothing the layer holds. A path the working tree does
/// not hold is left as it is. Each path removed, whole or around a mount, sends a Delete event.
async fn purge_path(
    operation: &Arc<InstanceWriteOperationImpl>,
    stats: &Arc<ResetStats>,
    repository: &RepositoryContext,
    relative_path: &RelativePath,
) -> Result<(), ResetError> {
    let mount = stats.layer_mounts.iter().find(|mount| {
        relative_path.covers_ignore_case(mount)
            || (!repository.is_layer() && mount.covers_ignore_case(relative_path))
    });
    let around_mount = match mount {
        Some(mount) if relative_path.len() < mount.len() => true,
        Some(_) => return Ok(()),
        None => false,
    };
    let Ok(info) = operation.file_info(relative_path).await else {
        return Ok(());
    };
    if !info.exists() {
        return Ok(());
    }
    if info.is_dir() {
        let repository_root = repository.require_path()?;
        if around_mount {
            return Box::pin(purge_untracked_children(
                operation,
                stats,
                repository_root,
                relative_path,
                None,
                None,
                true,
            ))
            .await;
        }
        let mut parent = relative_path
            .parent_path()
            .to_absolute_path(repository_root)
            .forward::<ResetError>("placing the purged path's parent below the root")?;
        if state::is_nested_repository_root(&mut parent, relative_path.name()).await {
            lore_trace!("Leaving nested repository {relative_path} in place");
            return Ok(());
        }
    }
    reset_delete_path(operation, stats, relative_path, info.is_dir(), true).await
}

/// Whether `mount` lies at or below `relative_path`, compared as
/// [`RelativePath::covers_ignore_case`] does: every mount does, where the path is the root.
#[lore_macro::test_pub]
fn mount_at_or_below(relative_path: &RelativePath, mount: &RelativePath) -> bool {
    relative_path.is_empty() || relative_path.covers_ignore_case(mount)
}

/// A file a target holds on the way down from a path a reset names to a layer mount at or below it.
struct FileOverMount<'a> {
    /// The path the reset names, as it names it.
    named: &'a RelativePath,
    mount: &'a RelativePath,
    /// The file's path, each name below `named` spelled as the target spells it.
    file: RelativePath,
}

/// Appends to `hits` the file `state_target` holds on the way down from `relative_path`, which
/// `state_path` names there, to each layer mount at or below it, as [`file_on_the_way`] finds it.
/// Reads the tree alone, and checks for a cancel before each mount.
async fn files_over_mounts<'a>(
    hits: &mut Vec<FileOverMount<'a>>,
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    relative_path: &'a RelativePath,
    state_path: &RelativePath,
    layer_mounts: &'a [RelativePath],
    single_node: bool,
) -> Result<(), ResetError> {
    for mount in layer_mounts {
        check_cancelled()?;
        if !mount_at_or_below(relative_path, mount) {
            continue;
        }
        if let Some(file) = file_on_the_way(
            repository,
            state_target,
            relative_path,
            state_path,
            mount,
            single_node,
        )
        .await?
        {
            hits.push(FileOverMount {
                named: relative_path,
                mount,
                file,
            });
        }
    }
    Ok(())
}

/// The first file `state_target` holds on the way down from `relative_path` to `mount`, the path
/// itself included, as a working tree path: each name below `relative_path` spelled as the target
/// spells it. `None` where a name on the way is missing before a file is reached, where the view
/// excludes a node on the way, asked as the walk asks it, or where `single_node` stops the way at
/// the path. A link on the way is crossed, as [`State::locate_node_below`] crosses one. It checks
/// for a cancel before each node it reads on the way.
async fn file_on_the_way(
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    relative_path: &RelativePath,
    state_path: &RelativePath,
    mount: &RelativePath,
    single_node: bool,
) -> Result<Option<RelativePath>, ResetError> {
    let force = execution_context().globals().force();
    let mut states = repository.filter.parent_exclusion_states(relative_path);
    let (mut node_id, (mut repository, mut state)) = match state_target
        .locate_held_node_below(repository.clone(), ROOT_NODE, state_path.as_str())
        .await
    {
        Ok(held) => held.into_parts(),
        Err(err) if err.is_node_not_found() => return Ok(None),
        Err(err) => return Err(err).forward::<ResetError>("Failed to find node"),
    };
    let mut path = relative_path.clone();
    let depth = if relative_path.is_empty() {
        0
    } else {
        relative_path.as_str().split('/').count()
    };
    let mut names = mount.as_str().split('/').skip(depth);
    loop {
        check_cancelled()?;
        let node = state
            .node(repository.clone(), node_id)
            .await
            .forward::<ResetError>("Failed to find node")?;
        let (child_states, excluded) = repository.filter.child_emit_unless_forced(
            force,
            FilterMode::empty(),
            states,
            &path,
            node.is_directory_or_link(),
            FilterMode::View,
        );
        if excluded {
            return Ok(None);
        }
        if node.is_file() {
            return Ok(Some(path));
        }
        let Some(name) = names.next().filter(|_| !single_node) else {
            return Ok(None);
        };
        states = child_states;
        if node.is_link() {
            let linked = node.linked_node();
            repository = repository.to_link_context(linked.repository).await;
            state = State::deserialize(repository.clone(), linked.revision)
                .await
                .forward::<ResetError>("Failed to deserialize revision state")?;
            node_id = linked.node;
            states = repository.filter.exclusion_states(&path);
        }
        node_id = match state
            .locate_node_below(repository.clone(), node_id, name)
            .await
            .and_then(FoundNode::into_own_node)
        {
            Ok(found) => found,
            Err(err) if err.is_node_not_found() => return Ok(None),
            Err(err) => return Err(err).forward::<ResetError>("Failed to find node"),
        };
        let Some(name) = state
            .node_name_clone_or_skip(repository.clone(), node_id)
            .await
            .forward::<ResetError>("Failed to get node name")?
        else {
            return Ok(None);
        };
        path = path.join(&name);
    }
}

/// Refuses the first of `hits` where the working tree holds a directory at the file, and the layer
/// at its mount: realizing the file would delete the directory, and the layer's files with it. The
/// path a hit names is spelled as the working tree spells it, as the walk spells it, and the
/// refusal names that path as a walk's failure does. It checks for a cancel before each hit.
/// Cold.
async fn refuse_files_over_mounts(
    operation: &InstanceReadOperationImpl,
    hits: &[FileOverMount<'_>],
) -> Result<(), ResetError> {
    for hit in hits {
        check_cancelled()?;
        let named = if hit.named.is_empty() {
            hit.named.clone()
        } else {
            util::fs::filesystem_path(operation, "", hit.named, None)
                .await
                .unwrap_or_else(|_| hit.named.clone())
        };
        let file = match hit.file.below(hit.named) {
            Some(below) if !below.is_empty() => named.join(below),
            _ => named,
        };
        if operation
            .file_info(&file)
            .await
            .is_ok_and(|info| info.is_dir())
            && operation
                .file_info(hit.mount)
                .await
                .is_ok_and(|info| info.is_dir())
        {
            let refusal = NotSupported {
                operation: format!(
                    "Resetting {file} to a file would delete the layer mounted at {}",
                    hit.mount
                ),
            };
            return wrap_path_error(operation, hit.named, refusal.into()).await;
        }
    }
    Ok(())
}

/// Refuses, as [`refuse_files_over_mounts`] does, a reset to `state_target` of the parent's
/// `parent_paths` and of each layer walk's paths, reading the tree for each and the working tree,
/// in an operation of its own, only for the files found over a mount: an operation freezes a
/// virtual filesystem.
async fn refuse_files_over_mounts_before_reset(
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    parent_paths: &[RelativePath],
    layer_walks: &[ResetLayerWalk],
    layer_mounts: &[RelativePath],
    single_node: bool,
) -> Result<(), ResetError> {
    let mut hits = Vec::new();
    for path in parent_paths {
        files_over_mounts(
            &mut hits,
            repository,
            state_target,
            path,
            path,
            layer_mounts,
            single_node,
        )
        .await?;
    }
    for walk in layer_walks {
        for (mount_path, state_path) in &walk.paths {
            files_over_mounts(
                &mut hits,
                &walk.state.repository,
                &walk.state.state_current,
                mount_path,
                state_path,
                layer_mounts,
                single_node,
            )
            .await?;
        }
    }
    if hits.is_empty() {
        return Ok(());
    }
    with_read_operation(repository.file_system(), async |operation| {
        refuse_files_over_mounts(&operation, &hits).await
    })
    .await
}

/// Apply the view filter, staged check, and dispatch a single child node
/// (file, directory, or link) to its appropriate handler. Files are pushed to
/// `file_tx`; directories and links recurse via `reset_walk_directory`.
/// `parent_states` is the filter verdict for the directory holding
/// `relative_path`, which this node's own query steps from. A reset asks the view
/// alone, and a purge deletes a node the view excludes, boxed, so a walk that does
/// not purge holds no room for it.
///
/// `relative_path` names the node as the working tree holds it, and `name` is its name as the
/// revision spells it. A node held in another case, which its caller has found of the node's kind,
/// is renamed to that spelling ([`respell`]) before it is walked or its file is handed off. Where
/// the caller reads its directory only on a miss, `missed` holds that directory's entries, and the
/// node is renamed where the stat of its spelling misses: in [`reset_file_realize`] for a file, in
/// [`reset_walk_directory`] for a directory, and here for a link's mount. A link is walked into
/// its linked repository, except on a provider holding its state, which serves nothing below a
/// link ([`holds_state`](crate::fs::filesystem_provider::FilesystemProvider::holds_state)).
///
/// `staged` is the node the staged tree holds where the walk found `node_id`, whose marks the
/// reset checks and clears, `None` where it holds none.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn, clippy::too_many_arguments)]
fn reset_walk_node(
    ctx: ResetContext,
    mut relative_path: RelativePath,
    name: String,
    node_id: u32,
    staged: Option<StagedNode>,
    node: Node,
    parent_states: FilterStates,
    missed: Option<Arc<MissedSpellings>>,
) -> impl Future<Output = Result<(), ResetError>> {
    let ResetContext {
        operation,
        repository,
        state_target,
        state_staged,
        staged_base,
        options,
        stats,
        tracker,
        file_tx,
    } = ctx;
    async move {
        let force = execution_context().globals().force();
        let (states, excluded) = repository.filter.child_emit_unless_forced(
            force,
            FilterMode::empty(),
            parent_states,
            &relative_path,
            node.is_directory_or_link(),
            FilterMode::View,
        );
        if excluded {
            lore_trace!("Path excluded by filter: {}", relative_path.as_str());
            if options.purge {
                Box::pin(purge_path(&operation, &stats, &repository, &relative_path)).await?;
            }
            return Ok(());
        }

        if let Some(staged) = staged {
            if staged.staged {
                if dry_run_unstaged_link(node.is_link()) {
                    return Ok(());
                }
                return Err(staged_node_refusal(&relative_path));
            }

            // Clear Dirty flag if set (reset restores file to current revision), then a dirty clear's
            // climb clears each parent that nothing below keeps dirty, up to one already clean.
            if staged.dirty {
                state_staged
                    .node_clear(&repository, staged.id, Clear::Dirty)
                    .await
                    .forward::<ResetError>("Failed to clear the dirty flags")?;
            }
        }

        let mut respelled = false;
        if relative_path.name() != name {
            (relative_path, respelled) = Box::pin(respell(
                &operation,
                &stats,
                &repository,
                &relative_path,
                &name,
            ))
            .await;
        }

        // If the node is a link, traverse into the linked repository
        if node.is_link() {
            if options.single_node || operation.holds_state() {
                return Ok(());
            }
            if let Some(missed) = &missed
                && let Some((held, _)) = Box::pin(respell_mount_missed(
                    &operation,
                    &stats,
                    &repository,
                    missed,
                    &relative_path,
                    &node,
                ))
                .await
            {
                relative_path = held;
            }

            return Box::pin(reset_walk_link(
                ResetContext {
                    operation,
                    repository,
                    state_target,
                    state_staged,
                    staged_base,
                    options,
                    stats,
                    tracker,
                    file_tx,
                },
                relative_path,
                node,
                staged,
            ))
            .await;
        }

        // If the node is a directory, recurse
        if node.is_directory() {
            if options.single_node {
                return Ok(());
            }

            stats.directory_reset_count.fetch_add(1, Ordering::Relaxed);

            return reset_walk_directory_recurse(
                ResetContext {
                    operation: operation.clone(),
                    repository,
                    state_target,
                    state_staged,
                    staged_base,
                    options,
                    stats,
                    tracker,
                    file_tx,
                },
                relative_path,
                node,
                node_id,
                staged.map(|staged| staged.id),
                states,
                missed,
            )
            .await;
        }

        // File: hand off to the consumer
        let permit = file_tx
            .reserve()
            .await
            .map_err(|_closed| ResetError::internal("File consumer dropped"))?;
        permit.send(ResetFileWorkItem {
            repository,
            relative_path,
            respelled,
            node,
            missed,
        });

        Ok(())
    }
}

/// Walks the repository the link node `node` mounts at `relative_path`, at its pin and at the
/// revision `staged`, the staged tree's node of the link, pins ([`linked_staged_root`]). A cold
/// path, boxed by [`reset_walk_node`]: a walk meets each link once, and inline the link's reads
/// would sit in the future of every node it walks.
async fn reset_walk_link(
    ctx: ResetContext,
    relative_path: RelativePath,
    node: Node,
    staged: Option<StagedNode>,
) -> Result<(), ResetError> {
    let ResetContext {
        operation,
        repository,
        state_staged,
        options,
        stats,
        tracker,
        file_tx,
        ..
    } = ctx;

    let link = node.linked_node();
    let linked_repository = repository.to_link_context(link.repository).await;
    let Some(linked_state_current) = crate::link::skip_denied(
        (link.repository, relative_path.as_str()),
        state::State::deserialize(linked_repository.clone(), link.revision),
    )
    .await
    .forward::<ResetError>("Failed to deserialize revision state")?
    else {
        return Ok(());
    };
    let linked_staged = match staged {
        Some(staged) => {
            Box::pin(linked_staged_root(
                (&repository, &state_staged),
                (staged.id, link.repository),
                &relative_path,
                (&stats, &tracker),
            ))
            .await?
        }
        None => None,
    };
    if link::denied(link.repository) {
        return Ok(());
    }

    stats.directory_reset_count.fetch_add(1, Ordering::Relaxed);

    let linked_root_node = linked_state_current
        .node(linked_repository.clone(), link.node)
        .await
        .forward::<ResetError>("Failed to deserialize revision state")?;

    let link_states = linked_repository.filter.exclusion_states(&relative_path);
    let (linked_state_staged, staged_base, staged_root) = match linked_staged {
        Some((linked_state_staged, mounted)) => {
            let staged_base = stats
                .staged_base(
                    &linked_state_staged,
                    &linked_state_current,
                    &linked_repository,
                )
                .await?;
            (linked_state_staged, staged_base, Some(mounted))
        }
        None => (linked_state_current.clone(), None, None),
    };

    reset_walk_directory_recurse(
        ResetContext {
            operation,
            repository: linked_repository,
            state_target: linked_state_current,
            state_staged: linked_state_staged,
            staged_base,
            options,
            stats,
            tracker,
            file_tx,
        },
        relative_path,
        linked_root_node,
        link.node,
        staged_root,
        link_states,
        None,
    )
    .await
}

/// The staged state the link `staged` of `state_staged`, a staged tree of `repository`, pins where
/// it links `linked_id`, shared with every mount of that repository there
/// ([`link::LinkTracker::track`]), with the node it mounts. `None` where the link pins another
/// repository, where the caller cannot read the repository, and where another mount the reset
/// doesn't name exposes the same node: a marker cleared against one working tree copy of a folder
/// may stand for a change in the other.
async fn linked_staged_root(
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    (staged, linked_id): (NodeID, crate::lore::RepositoryId),
    relative_path: &RelativePath,
    (stats, tracker): (&ResetStats, &link::LinkTracker),
) -> Result<Option<(Arc<State>, NodeID)>, ResetError> {
    let staged_node = state_staged
        .node(repository.clone(), staged)
        .await
        .forward::<ResetError>("Failed to find staged node")?;
    let pin = staged_node.linked_node();
    if !staged_node.is_link() || pin.repository != linked_id {
        return Ok(None);
    }
    let Some(shared) = link::skip_denied(
        (linked_id, relative_path.as_str()),
        tracker.track((repository, state_staged), staged, linked_id, pin.revision),
    )
    .await
    .forward::<ResetError>("Failed to deserialize revision state")?
    else {
        return Ok(None);
    };
    if shared_with_an_unnamed_mount(
        (repository, state_staged),
        (staged, relative_path),
        &shared,
        stats,
    )
    .await?
    {
        return Ok(None);
    }
    Ok(Some((shared, pin.node)))
}

/// Whether another mount of the repository the link `staged` of `state_staged` pins exposes the
/// node it mounts in `shared`, the staged state its mounts share, where the reset doesn't name
/// that mount: a marker cleared against one working tree copy of a folder may stand for a change
/// in the other. The working tree holds `staged` at `relative_path`. It checks for a cancel before
/// each other mount it reads the path of.
async fn shared_with_an_unnamed_mount(
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    (staged, relative_path): (NodeID, &RelativePath),
    shared: &State,
    stats: &ResetStats,
) -> Result<bool, ResetError> {
    stats
        .shared_with_unnamed
        .get(
            |(held, link)| Arc::ptr_eq(held, state_staged) && *link == staged,
            || (state_staged.clone(), staged),
            || async {
                let links = stats.link_registry(repository, state_staged).await?;
                let Some(&row) = links.iter().find(|row| row.local_node() == staged) else {
                    return Ok(true);
                };
                let others = link::mounts_sharing_node(
                    repository,
                    state_staged,
                    &links,
                    row,
                    &[shared.revision(), shared.committed_revision()],
                )
                .await
                .forward::<ResetError>("Failed to read the mounts of a link")?;
                for other in others {
                    check_cancelled()?;
                    if !named_by_reset(
                        repository,
                        state_staged,
                        (staged, relative_path),
                        other,
                        stats,
                    )
                    .await?
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            },
        )
        .await
}

/// Whether the reset names the mount `other` of `state_staged`, the staged tree holding the mount
/// `staged` the working tree holds at `relative_path`. A mount of a nested link counts as not named.
async fn named_by_reset(
    repository: &Arc<RepositoryContext>,
    state_staged: &State,
    (staged, relative_path): (NodeID, &RelativePath),
    other: NodeID,
    stats: &ResetStats,
) -> Result<bool, ResetError> {
    let path_of = async |node| {
        state_staged
            .node_path(repository.clone(), node)
            .await
            .forward::<ResetError>("Failed to read the path of a mount")
    };
    if !path_of(staged)
        .await?
        .eq_ignore_ascii_case(relative_path.as_str())
    {
        return Ok(false);
    }
    let Ok(other) = RelativePath::from_str(&path_of(other).await?);
    Ok(stats
        .named
        .iter()
        .any(|named| named.covers_ignore_case(&other)))
}

/// Walk the children of a directory node, dispatching each to `reset_walk_node`. Subdirectory
/// walks are gated by the `directory_inflight` counter: spawn when under `RESET_DIRECTORY_MAX`, run
/// inline (degrade to sync) once over. A file standing at the directory's path is deleted first. A
/// directory the working tree lacks is created here, before its children are walked, where the
/// walk creates it for itself ([`Filter::creates_directory`](crate::filter::Filter::creates_directory)),
/// and otherwise with what the walk creates below it.
/// Purge (when enabled) runs for every directory
/// once its child walks have completed. The purge is boxed, so a walk that does not purge holds no
/// room for it.
///
/// A child the working tree holds in another spelling, of its kind, is walked from the entry
/// paired with it, and every other child from its name in the revision. The directory's entries
/// are found as the provider's [`CaseLookup`] says ([`DirectorySpellings`]): listed before the
/// children are walked, and held while they are, a subdirectory walked in place included; asked
/// of the provider's index per child; or listed on a child's first miss. A purge lists the
/// directory before its children whatever the provider, and removes the entries no child claimed
/// from that same listing, held until then; a listing short of an entry leaves the purge to list
/// the directory again, the claimed names still left. A reset that does not purge releases the
/// listing before it waits on the subdirectories it spawned.
///
/// `missed` holds the entries of the parent directory where it is read on a miss: where the stat of
/// `directory_path` misses, the directory is walked from the entry paired with it there, renamed to
/// the revision's spelling ([`respell_missed`]).
///
/// `staged_id` is the node the staged tree holds for `node_id`, `None` where it holds none, and
/// [`staged_child`] finds each child's below it. On a reset to the current revision that is
/// `node_id` itself, and the walk holds no more than whether there is one; on a reset to another
/// revision the walk holds it in a [`BaseDirectory`]. A staged mark climbs to every ancestor, so a
/// staged node below the node found for a child refuses the child; a child of the root with none
/// found is refused by its path where the staged tree holds it as staged, a cold path, boxed.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn reset_walk_directory(
    ctx: ResetContext,
    mut directory_path: RelativePath,
    node: Node,
    node_id: NodeID,
    staged_id: Option<NodeID>,
    states: FilterStates,
    missed: Option<Arc<MissedSpellings>>,
) -> impl Future<Output = Result<(), ResetError>> {
    let ResetContext {
        operation,
        repository,
        state_target,
        state_staged,
        staged_base,
        options,
        stats,
        tracker,
        file_tx,
    } = ctx;
    let (own, mut base) = match staged_base {
        None => (staged_id == Some(node_id), None),
        Some(staged_base) => (
            false,
            staged_id.map(|id| BaseDirectory::of(staged_base, id)),
        ),
    };
    async move {
        lore_trace!("Resetting directory: {}", directory_path.as_str());

        let absent = clear_directory_path(
            &operation,
            &stats,
            &repository,
            missed.as_deref(),
            &mut directory_path,
            &node,
        )
        .await?;

        let mut child_node_iter = node.child();

        if absent
            && repository.filter.creates_directory(
                states,
                &directory_path,
                child_node_iter.is_none(),
            )
        {
            create_empty_directory::<ResetError>(&operation, &directory_path).await?;
        }
        if child_node_iter.is_none() {
            if !options.purge {
                return Ok(());
            }
            return Box::pin(purge_untracked_children(
                &operation,
                &stats,
                repository.require_path()?,
                &directory_path,
                None,
                None,
                false,
            ))
            .await;
        }

        let mut child_dirs: JoinSet<Result<(), ResetError>> = JoinSet::new();
        let mut held: Vec<HeldChild> = vec![];
        let mut failure: Option<ResetError> = None;
        let mut cycle = SiblingCycleGuard::new(node_id);
        let mut dirty_adds = match staged_directory(own, node_id, base.as_deref()) {
            Some(staged_id) => state_staged
                .node_dirty_add_children(repository.clone(), staged_id)
                .await
                .forward::<ResetError>("Listing the staged children")?,
            None => Vec::new(),
        };
        dirty_adds.sort_unstable_by_key(|&(_, name_hash)| name_hash);
        let mut replaced = Vec::new();
        let mut spellings =
            match DirectorySpellings::unlisted(&operation, &directory_path, options.purge) {
                Some(spellings) => spellings,
                None => DirectorySpellings::Listed(Box::new(
                    ListedSpellings::read(&operation, &directory_path).await,
                )),
            };

        while let Some(child_node_id) = child_node_iter {
            if let Err(cancelled) = check_cancelled() {
                failure = Some(cancelled.into());
                break;
            }
            let child_node = match state_target.node(repository.clone(), child_node_id).await {
                Ok(child_node) => child_node,
                Err(err) => {
                    failure = Some(forward_refusal_or(err, "reading a node block", |err| {
                        ResetError::internal_with_context(
                            err,
                            "Failed deserializing state node block",
                        )
                    }));
                    break;
                }
            };

            if let Err(err) = child_node
                .walk_step(child_node_id, node_id, &mut cycle)
                .forward::<ResetError>("Invalid node hierarchy in reset walk")
            {
                failure = Some(err);
                break;
            }

            let child_node_name = match state_target
                .node_name_clone_or_skip(repository.clone(), child_node_id)
                .await
                .forward::<ResetError>("Failed to get node name")
            {
                Ok(Some(name)) => name,
                Ok(None) => {
                    child_node_iter = child_node.sibling();
                    continue;
                }
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };

            let child_node_path = spellings
                .child_path(&operation, &directory_path, &child_node_name, &child_node)
                .await;
            if options.purge {
                held.push(HeldChild {
                    folded: child_node.name_hash,
                    exact: hash_string_bytes(child_node_name.as_bytes()),
                    node: child_node_id,
                });
            }
            let child_staged = match staged_child(
                &state_staged,
                &repository,
                own.then_some(node_id),
                base.as_deref_mut(),
                child_node_id,
                child_node.name_hash,
            )
            .await
            {
                Ok(child_staged) => child_staged,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            };
            let settled = match child_staged {
                Some(child_staged) => {
                    replaced_dirty_adds(
                        &state_staged,
                        &repository,
                        &dirty_adds,
                        (child_staged.id, child_node.name_hash),
                        &child_node_path,
                        &mut replaced,
                    )
                    .await
                }
                None if directory_path.is_empty() => {
                    Box::pin(refuse_staged(
                        &state_staged,
                        &repository,
                        &child_node_path,
                        &child_node_path,
                    ))
                    .await
                }
                None => Ok(()),
            };
            if let Err(err) = settled {
                failure = Some(err);
                break;
            }

            if child_node.is_directory() || child_node.is_link() {
                // Directory/link work recurses; gate via directory_inflight.
                let inflight = stats.directory_inflight.fetch_add(1, Ordering::Relaxed);

                let walk = reset_walk_node(
                    ResetContext {
                        operation: operation.clone(),
                        repository: repository.clone(),
                        state_target: state_target.clone(),
                        state_staged: state_staged.clone(),
                        staged_base: base.as_ref().map(|base| base.base.clone()),
                        options,
                        stats: stats.clone(),
                        tracker: tracker.clone(),
                        file_tx: file_tx.clone(),
                    },
                    child_node_path,
                    child_node_name,
                    child_node_id,
                    child_staged,
                    child_node,
                    states,
                    spellings.missed(),
                );
                let task_stats = stats.clone();
                let future = walk.inspect(move |_| {
                    task_stats
                        .directory_inflight
                        .fetch_sub(1, Ordering::Relaxed);
                });

                if inflight as usize > RESET_DIRECTORY_MAX {
                    if let Err(err) = future.await {
                        failure = Some(err);
                        break;
                    }
                } else {
                    lore_spawn!(child_dirs, future);
                }
            } else {
                // File / other leaf: walking is cheap (filter + staged + push to channel).
                let result = reset_walk_node(
                    ResetContext {
                        operation: operation.clone(),
                        repository: repository.clone(),
                        state_target: state_target.clone(),
                        state_staged: state_staged.clone(),
                        staged_base: base.as_ref().map(|base| base.base.clone()),
                        options,
                        stats: stats.clone(),
                        tracker: tracker.clone(),
                        file_tx: file_tx.clone(),
                    },
                    child_node_path,
                    child_node_name,
                    child_node_id,
                    child_staged,
                    child_node,
                    states,
                    spellings.missed(),
                )
                .await;
                if let Err(err) = result {
                    failure = Some(err);
                    break;
                }
            }

            child_node_iter = child_node.sibling();
        }
        if !options.purge {
            spellings = DirectorySpellings::Released;
        }

        while let Some(result) = child_dirs.join_next().await {
            let inner = result
                .internal("Recursion task failed")
                .map_err(ResetError::from)
                .flatten();
            failure = failure.or(inner.err());
        }
        if let Some(err) = failure {
            return Err(err);
        }
        stats
            .discards
            .queue(state_staged, repository.clone(), replaced);

        if !options.purge {
            return Ok(());
        }

        let held = HeldChildren::new(state_target, repository.clone(), held);
        Box::pin(purge_untracked_children(
            &operation,
            &stats,
            repository.require_path()?,
            &directory_path,
            Some(held),
            spellings.into_listed(),
            false,
        ))
        .await
    }
}

/// Removes the children the working tree holds under `directory_path` that the target revision
/// does not, which is what `--purge` adds to restoring the ones it does, and how a reset deletes a
/// directory around a layer mount. No filter is asked: an untracked path is removed whether an
/// ignore rule or the view matches it or not. Each removal is counted, and sends a Delete event
/// where `report` says so, as a delete around a mount does and a purge does not.
///
/// `held` holds the children the revision holds, each of them settled by the walk already,
/// restored or, where the view excludes it, removed, and an entry [`HeldChildren::leaves`] answers
/// for is left in place. An entry [`is_reserved_node_name`] answers for, such as `.lore` or
/// `.urc`, and a nested repository, a directory holding `.lore`, are left in place at any depth,
/// with the directories leading to them. What stands at a layer mount is left to the layer,
/// whatever its kind, and a directory on the way to one is purged around it.
///
/// Each removal runs in a task, and the tasks are drained to [`MAX_CONCURRENT_TREE_TASKS`] after
/// each spawn. The first failure, of the listing, a removal or a purge around a mount, ends the
/// listing, and it is answered once the tasks still live have been awaited.
///
/// The entries are those of `listed`, the listing the walk of the directory paired with its
/// children, less the ones a child claimed. Where that listing is short of an entry, or there is
/// none, a listing of the directory read here takes its place, still less the names a child
/// claimed in `listed`. A directory the working tree does not hold has nothing to purge.
///
/// Not an `async fn`, which would hold `listed` twice across the directory's description.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn purge_untracked_children<'a>(
    operation: &'a Arc<InstanceWriteOperationImpl>,
    stats: &'a Arc<ResetStats>,
    repository_root: &'a Path,
    directory_path: &'a RelativePath,
    held: Option<HeldChildren>,
    listed: Option<ListedSpellings>,
    report: bool,
) -> impl Future<Output = Result<(), ResetError>> + 'a {
    let mut filesystem_children = match listed {
        Some(listed) if listed.complete => PurgeEntries::Listed(listed.entries.into_iter()),
        claimed => PurgeEntries::Unread(claimed.unwrap_or_default()),
    };
    async move {
        if matches!(filesystem_children, PurgeEntries::Unread(_))
            && !operation
                .file_info(directory_path)
                .await
                .forward_any::<ResetError>("Failed to describe a directory to purge")?
                .is_dir()
        {
            return Ok(());
        }

        let mut probe: Option<PathBuf> = None;
        let mut tasks = JoinSet::new();
        let mut failure = None;
        while let Some(filesystem_child) = filesystem_children.next(operation, directory_path).await
        {
            if let Err(cancelled) = check_cancelled() {
                failure = Some(cancelled.into());
                break;
            }
            #[cfg(feature = "test-util")]
            let filesystem_child = PURGE_TASKS.entry(filesystem_child);
            let filesystem_child =
                match filesystem_child.forward_any::<ResetError>("Unusable directory entry") {
                    Ok(filesystem_child) => filesystem_child,
                    Err(err) => {
                        failure = Some(err);
                        break;
                    }
                };
            let name = filesystem_child.name.as_str();
            if is_reserved_node_name(name) {
                continue;
            }
            if let Some(held) = held.as_ref()
                && held
                    .leaves(operation, directory_path, name, filesystem_child.folded)
                    .await
            {
                continue;
            }

            let child_path = directory_path.join(name);
            let is_directory = !filesystem_child.file;
            if let Some(mount) = stats
                .layer_mounts
                .iter()
                .find(|mount| child_path.covers_ignore_case(mount))
                && (is_directory || mount.len() == child_path.len())
            {
                if mount.len() != child_path.len()
                    && let Err(err) = Box::pin(purge_untracked_children(
                        operation,
                        stats,
                        repository_root,
                        &child_path,
                        None,
                        None,
                        report,
                    ))
                    .await
                {
                    failure = Some(err);
                    break;
                }
                continue;
            }
            if is_directory {
                let probe = match directory_path
                    .to_absolute_path_cached(repository_root, &mut probe)
                    .forward::<ResetError>("placing the purged directory below the root")
                {
                    Ok(probe) => probe,
                    Err(err) => {
                        failure = Some(err);
                        break;
                    }
                };
                if state::is_nested_repository_root(probe, name).await {
                    lore_trace!("Leaving nested repository {child_path} in place");
                    continue;
                }
            }

            lore_trace!("Child node {name} not found, removing path from disk");

            stats
                .delete_count(is_directory)
                .fetch_add(1, Ordering::Relaxed);
            if report {
                send_delete(stats, &child_path);
            }

            let child_operation = operation.clone();
            #[cfg(feature = "test-util")]
            let live = PURGE_TASKS.enter();
            lore_spawn!(tasks, async move {
                #[cfg(feature = "test-util")]
                let _live = live;
                #[cfg(feature = "test-util")]
                PURGE_TASKS.wait_if_held().await;
                child_operation
                    .remove_recursive_keeping_repositories(&child_path)
                    .await
                    .forward::<ResetError>("Failed to remove invalid node")
            });
            if let Err(err) = lore_limit_drain_tasks!(
                tasks,
                MAX_CONCURRENT_TREE_TASKS,
                ResetError::internal("Recursion task failed")
            ) {
                failure = Some(err);
                break;
            }
        }

        while let Some(result) = tasks.join_next().await {
            let result = result
                .internal("Recursion task failed")
                .map_err(ResetError::from)
                .flatten();
            failure = failure.or(result.err());
        }

        failure.map_or(Ok(()), Err)
    }
}

/// Counts and holds the removal tasks purges spawn, and fails a purge's listing, for a test.
#[cfg(feature = "test-util")]
pub static PURGE_TASKS: crate::test_util::TaskProbe = crate::test_util::TaskProbe::new();

/// Holds the permits a reset's file consumer has free as it waits for one, for a test.
#[cfg(feature = "test-util")]
pub static RESET_FILE_PERMITS: crate::test_util::PermitHold = crate::test_util::PermitHold::new();

/// A child the target revision holds in a directory a purge lists.
#[lore_macro::test_pub]
struct HeldChild {
    /// The hash of its name folded, which [`hash_string`] gives.
    folded: u64,
    /// The hash of its name as spelled, which [`hash_string_bytes`] gives.
    exact: u64,
    node: NodeID,
}

/// The children the target revision holds in a directory a purge lists, sorted by the folded hash
/// of their names, with the tree to read a child's name from.
#[lore_macro::test_pub]
struct HeldChildren {
    state: Arc<State>,
    repository: Arc<RepositoryContext>,
    children: Vec<HeldChild>,
}

impl HeldChildren {
    #[lore_macro::test_pub]
    fn new(
        state: Arc<State>,
        repository: Arc<RepositoryContext>,
        mut children: Vec<HeldChild>,
    ) -> Self {
        children.sort_unstable_by_key(|child| child.folded);
        Self {
            state,
            repository,
            children,
        }
    }

    /// Whether the purge leaves the entry `name` of `directory`, folding to `folded`: one a child
    /// [`holds`](Self::holds), or the temporary file a write in progress puts such a child in
    /// place through. The storage layer appends its extension to the child's name:
    /// `a.txt.~loretemp` for `a.txt` and `a.~loretemp` for `a`, which has none; files earlier
    /// releases left are named `a..~loretemp`.
    async fn leaves(
        &self,
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
        name: &str,
        folded: u64,
    ) -> bool {
        if self.holds(operation, directory, name, name, folded).await {
            return true;
        }
        let Some(written) = name.strip_suffix(TEMP_FILE_EXTENSION) else {
            return false;
        };
        for written in std::iter::once(written).chain(written.strip_suffix('.')) {
            if self
                .holds(operation, directory, name, written, hash_string(written))
                .await
            {
                return true;
            }
        }
        false
    }

    /// Whether a child holds the entry `name` of `directory`, which stands for the name `written`
    /// its start spells, folding to `folded`: a child spelled as `written`, or one whose name it
    /// only folds to unless [`names_the_child`](Self::names_the_child) answers that the entry is
    /// another one. It is then an entry of its own, as on a file system that does not fold case,
    /// and the purge removes it beside the child the reset restores.
    async fn holds(
        &self,
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
        name: &str,
        written: &str,
        folded: u64,
    ) -> bool {
        let first = self.children.partition_point(|child| child.folded < folded);
        let folding = || {
            self.children[first..]
                .iter()
                .take_while(move |child| child.folded == folded)
        };
        let exact = hash_string_bytes(written.as_bytes());
        if folding().any(|child| child.exact == exact) {
            return true;
        }
        let suffix = &name[written.len()..];
        for child in folding() {
            if Box::pin(self.names_the_child(operation, directory, name, suffix, child.node)).await
            {
                return true;
            }
        }
        false
    }

    /// Whether the purge holds the entry `name` of `directory` as the child at `node`, compared
    /// with the child's name followed by `suffix`, which is how the entry spells past the name it
    /// stands for: all but where the entry is there and that names another entry. An entry gone at
    /// the check, as a directory the reset of the child replaces is for a moment, is held, since
    /// its name may name the child once the reset has written it; so is one that cannot be told
    /// apart from the child, and one folding to a child whose name the tree cannot read. An
    /// untracked hard link to the child, under a name that folds to the child's, names the child's
    /// file and is held too.
    ///
    /// A cold path, boxed by its caller: it reads the child's name from the tree.
    async fn names_the_child(
        &self,
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
        name: &str,
        suffix: &str,
        node: NodeID,
    ) -> bool {
        let Ok(mut child) = self
            .state
            .node_name_clone(self.repository.clone(), node)
            .await
        else {
            return true;
        };
        child.push_str(suffix);
        !matches!(
            operation
                .names_one_entry(&directory.join(name), &directory.join(&child))
                .await,
            Ok(Some(false))
        )
    }
}

/// The entries a purge reads: those of the walk's listing, or those of a listing it reads itself
/// on its first [`Self::next`], less the ones a child claimed in the walk's.
enum PurgeEntries {
    Listed(std::vec::IntoIter<ListedEntry>),
    Unread(ListedSpellings),
    Listing {
        listing: DirectoryListing,
        claimed: ListedSpellings,
    },
}

impl PurgeEntries {
    async fn next(
        &mut self,
        operation: &InstanceWriteOperationImpl,
        directory: &RelativePath,
    ) -> Option<Result<ListedEntry, FsError>> {
        loop {
            match self {
                Self::Listed(entries) => return entries.find(|entry| !entry.claimed).map(Ok),
                Self::Unread(claimed) => {
                    let claimed = std::mem::take(claimed);
                    match operation.read_directory(directory).await {
                        Ok(listing) => *self = Self::Listing { listing, claimed },
                        Err(err) => {
                            *self = Self::Listed(Vec::new().into_iter());
                            return Some(Err(err));
                        }
                    }
                }
                Self::Listing { listing, claimed } => match listing.next().await? {
                    Ok(entry) if claimed.claims(&entry.name, entry.name_hash) => {}
                    entry => return Some(entry.map(ListedEntry::listed)),
                },
            }
        }
    }
}

/// Drain the file work channel and run per-file reset work. Each task
/// `acquire_owned()`s a permit from `file_inflight` before being spawned;
/// the permit is dropped when the task completes, which back-pressures the
/// loop and ultimately the directory walker producing the items. Permits
/// grow with queue backlog up to `RESET_FILE_MAX`, mirroring clone. It checks for a cancel as it
/// takes each item, before it waits for the item's permit, and again once it holds the permit; at a
/// cancel of the call it starts no further item and waits for the tasks in flight.
async fn reset_file_consume(
    operation: Arc<InstanceWriteOperationImpl>,
    mut rx: mpsc::Receiver<ResetFileWorkItem>,
    stats: Arc<ResetStats>,
) -> Result<(), ResetError> {
    let mut tasks: JoinSet<Result<(), ResetError>> = JoinSet::new();
    let mut current_permits = stats.file_inflight.available_permits();
    let mut consume_error: Option<ResetError> = None;
    let cancellation = CancellationCheck::current();

    while let Some(item) = rx.recv().await {
        if let Err(cancelled) = cancellation.check() {
            consume_error = Some(cancelled.into());
            break;
        }
        let target =
            (rx.len() + 1 + RESET_FILE_DISCOVERY).clamp(RESET_FILE_DISCOVERY, RESET_FILE_MAX);
        if target > current_permits {
            stats.file_inflight.add_permits(target - current_permits);
            current_permits = target;
        }

        #[cfg(feature = "test-util")]
        RESET_FILE_PERMITS.take_free(&stats.file_inflight);
        let permit = Arc::clone(&stats.file_inflight)
            .acquire_owned()
            .await
            .expect("file_inflight semaphore closed unexpectedly");
        if let Err(cancelled) = cancellation.check() {
            consume_error = Some(cancelled.into());
            break;
        }

        stats.file_inflight_count.fetch_add(1, Ordering::Relaxed);
        let task_stats = stats.clone();
        lore_spawn!(
            tasks,
            reset_file_realize(operation.clone(), item, stats.clone()).inspect(move |_| {
                drop(permit);
                task_stats
                    .file_inflight_count
                    .fetch_sub(1, Ordering::Relaxed);
            })
        );

        while let Some(result) = tasks.try_join_next() {
            let inner = result
                .internal("File task failed")
                .map_err(ResetError::from)
                .flatten();
            consume_error = consume_error.or(inner.err());
        }

        if consume_error.is_some() {
            break;
        }
    }

    while let Some(result) = tasks.join_next().await {
        let inner = result
            .internal("File task failed")
            .map_err(ResetError::from)
            .flatten();
        consume_error = consume_error.or(inner.err());
    }

    if let Some(err) = consume_error {
        return Err(err);
    }

    Ok(())
}

/// Per-file reset work: stat, modified-check (vs. node hash), otherwise realize through the
/// operation the reset holds. Filter and staged checks, and the rename to the spelling the
/// revision holds, were already done by the walker, but where the stat of a file whose directory
/// is read on a miss misses, which renames it here ([`respell_missed`]); a renamed file counts as
/// reset.
///
/// Not an `async fn`, which would hold the work item as well as what it holds.
#[allow(clippy::manual_async_fn)]
fn reset_file_realize(
    operation: Arc<InstanceWriteOperationImpl>,
    item: ResetFileWorkItem,
    stats: Arc<ResetStats>,
) -> impl Future<Output = Result<(), ResetError>> {
    let ResetFileWorkItem {
        repository,
        mut relative_path,
        mut respelled,
        node,
        missed,
    } = item;
    async move {
        let mut info = operation.file_info(&relative_path).await;
        if let Some(missed) = missed
            && info.as_ref().is_ok_and(|info| !info.exists())
            && let Some((held, renamed)) = Box::pin(respell_missed(
                &operation,
                &stats,
                &repository,
                &missed,
                &relative_path,
                &node,
            ))
            .await
        {
            info = operation.file_info(&held).await;
            (relative_path, respelled) = (held, renamed);
        }

        let modified = match info.as_ref() {
            Ok(info) if info.is_file() && !execution_context().globals().force() => {
                state::file_modification(
                    repository.clone(),
                    &node,
                    info.mtime(),
                    info.size(),
                    &relative_path,
                    true, /* Force hash check */
                    &operation,
                    &lore_storage::ContentHashes::default(),
                )
                .await
                .forward::<ResetError>("Failed to check whether file changed")?
                .is_modified()
            }
            _ => true,
        };
        if !modified {
            if respelled {
                stats.file_reset_count.fetch_add(1, Ordering::Relaxed);
            } else {
                lore_trace!("File {relative_path} is not modified, no reset");
            }
            return Ok(());
        }

        lore_trace!("Recovering node with path {}", relative_path.as_str());

        // If being reset from a directory to a file the directory must be deleted before the file
        // is created.
        if info.is_ok_and(|info| info.is_dir()) {
            reset_delete_path(&operation, &stats, &relative_path, true, false).await?;
        }

        stats.file_reset_count.fetch_add(1, Ordering::Relaxed);
        event::LoreEvent::FileResetFile(LoreFileResetFileEventData {
            path: stats.reported(&relative_path).as_str().into(),
            action: LoreFileAction::Keep,
            from_path: LoreString::default(),
        })
        .send();

        crate::fs::realize::realize_file(
            repository.clone(),
            operation,
            relative_path,
            node,
            Arc::new(SyncRealizeStats::default()),
        )
        .await
        .forward::<ResetError>("Unable to restore path to selected state")
    }
}
