// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::future::Future;
use std::future::poll_fn;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use dashmap::DashMap;
use dashmap::DashSet;
use dashmap::Entry;
use futures::FutureExt;
use lore_base::lore_spawn;
use lore_base::runtime::DetachingJoinSet;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::sync::Notify;
use tokio::sync::OnceCell;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time;

use super::RepositoryAccess;
use super::RepositoryContext;
use super::RepositoryContextCreationArgs;
use super::RepositoryWriteToken;
use super::SharedStoreToUseConfig;
use super::VfsConfig;
use super::get_dot_lore_path;
use crate::branch;
use crate::dependency;
use crate::errors::*;
use crate::event;
use crate::filter;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::fs::filesystem_provider::HoldOptions;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::begin_write_operation;
use crate::fs::filesystem_provider::match_node_executable;
use crate::fs::filesystem_provider::set_file_to_node;
use crate::fs::hold;
use crate::fs::swfs::served_tree::layer_mount;
use crate::hash::hash_string_bytes;
use crate::instance::InstanceId;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::layer;
use crate::layer::Layer;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_info;
use crate::lore_trace;
use crate::lore_warn;
use crate::metadata;
use crate::node::*;
use crate::progress::DEFAULT_WORK_CHANNEL_CAPACITY;
use crate::progress::DiscoveryStats;
use crate::progress::ProgressTicker;
use crate::protocol;
use crate::repository;
use crate::repository::FileConfig;
use crate::repository::RepositoryConfig;
use crate::repository::StoreConfig;
use crate::repository::VfsType;
use crate::repository::prefetch;
use crate::repository::prefetch::TreePrefetch;
use crate::revision;
use crate::runtime::CancellationCheck;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::runtime::unless_cancelled;
use crate::state;
use crate::state::FileModification;
use crate::state::State;
use crate::state::StateNodeChildrenWithNameIterator;
use crate::state::file_modification;
use crate::util;
use crate::util::path::RelativePath;
use crate::util::serde::u8_as_bool;

#[cfg(not(feature = "test-util"))]
mod walkers;
#[cfg(feature = "test-util")]
pub mod walkers;

#[error_set(clone)]
pub enum CloneError {
    Cancelled,
    LinkPinsDiverge,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    FileNotFound,
    RevisionNotFound,
    BranchNotFound,
    WriteRequired,
    Oversized,
    InvalidPath,
    InvalidNodeHierarchy,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    AlreadyLinked,
    LayerNotFound,
    InvalidArguments,
    BranchAdvanced,
    BranchAlreadyExists,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    IdenticalMetadata,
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
    NotConnected,
    MissingIdentity,
}

#[lore_macro::test_pub]
struct RepositoryCloneGuard {
    pub path: PathBuf,
    pub clean_path_on_drop: bool,
}

impl RepositoryCloneGuard {
    pub fn new(path: &Path, dry_run: bool) -> Self {
        Self {
            path: path.to_path_buf(),
            clean_path_on_drop: dry_run && !path.exists(),
        }
    }
}

impl Drop for RepositoryCloneGuard {
    fn drop(&mut self) {
        if self.clean_path_on_drop {
            #[allow(clippy::disallowed_methods)] // Authorized clone-failure cleanup.
            let _ = std::fs::remove_dir_all(self.path.as_path());
        }
    }
}

/// Data for the event emitted when a clone starts.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryCloneBeginEventData {
    /// Identifier of the repository being cloned.
    pub repository: RepositoryId,
    /// Name of the branch being cloned.
    pub branch: LoreString,
    /// Revision being cloned.
    pub revision: Hash,
    /// Local path the clone is written to.
    pub path: LoreString,
}

/// Progress counts for a clone operation.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryCloneCountData {
    /// Number of files finished.
    pub file_complete: u64,
    /// Number of files kept as they already matched.
    pub file_retain: u64,
    /// Number of files replaced.
    pub file_replace: u64,
    /// Total number of files discovered to process.
    pub file_count: u64,
    /// Number of files currently being processed.
    pub file_inflight: u64,
    /// Number of fragment fetches currently in flight.
    pub fragment_inflight: u64,
    /// Number of bytes transferred so far.
    pub bytes_transferred: u64,
    /// Total number of bytes to transfer.
    pub bytes_total: u64,
    /// Non-zero once file discovery has finished.
    #[serde(with = "u8_as_bool")]
    pub discovery_complete: u8,
}

impl LoreRepositoryCloneCountData {
    pub fn new(stats: &Arc<CloneStats>) -> Self {
        Self {
            file_complete: stats.complete.file_complete.load(Ordering::Relaxed),
            file_retain: stats.complete.file_retain.load(Ordering::Relaxed),
            file_replace: stats.complete.file_replace.load(Ordering::Relaxed),
            file_count: stats.discovery.total_files.load(Ordering::Relaxed),
            file_inflight: stats.file_inflight_count.load(Ordering::Relaxed),
            // Process-wide remote-fetch counter covers every path (single-fragment, defragment leaves, metadata blocks); reflects total pressure across concurrent operations, not just this clone.
            fragment_inflight: lore_storage::remote_fetch_inflight(),
            bytes_transferred: stats.complete.bytes_transferred.load(Ordering::Relaxed),
            bytes_total: stats.discovery.total_bytes.load(Ordering::Relaxed),
            discovery_complete: stats.discovery.complete.load(Ordering::Relaxed) as u8,
        }
    }
}

/// Data for the event emitted to report clone progress.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryCloneProgressEventData {
    /// Current progress counts.
    pub count: LoreRepositoryCloneCountData,
}

/// Data for the event emitted when a clone succeeds. A clone that fails sends no such event, and
/// reports its outcome on the complete event as every clone does.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryCloneEndEventData {
    /// Name of the branch that was cloned.
    pub branch: LoreString,
    /// Revision that was cloned.
    pub revision: Hash,
    /// Final progress counts.
    pub count: LoreRepositoryCloneCountData,
}

const CLONE_DIRECTORY_MAX: usize = 10_000;
pub const CLONE_FILE_MAX: usize = 10_000;
pub const CLONE_FILE_DISCOVERY: usize = 100;

#[derive(Default)]
pub struct CloneCompleteStats {
    pub file_complete: AtomicU64,
    pub file_retain: AtomicU64,
    pub file_replace: AtomicU64,
    pub file_count: AtomicU64,
    pub bytes_transferred: AtomicU64,
}

pub struct CloneStats {
    pub discovery: DiscoveryStats,
    pub complete: CloneCompleteStats,

    pub file_inflight: Arc<Semaphore>,
    pub file_inflight_count: AtomicU64,
    pub directory_inflight: AtomicU64,

    /// Path hashes of the directories the clone created, or a dry run listed, so a later
    /// [`ensure_directory`] of one makes no call.
    pub created_parents: DashSet<u64>,
    /// The create of each directory under way, by path hash, which each [`ensure_directory`] of
    /// the directory meanwhile waits for and answers.
    pub creating_parents: DashMap<u64, Arc<OnceCell<Result<(), CloneError>>>>,
}

impl Default for CloneStats {
    fn default() -> Self {
        CloneStats {
            discovery: DiscoveryStats::default(),
            complete: CloneCompleteStats::default(),
            file_inflight: Arc::new(Semaphore::new(CLONE_FILE_DISCOVERY)),
            file_inflight_count: AtomicU64::new(0),
            directory_inflight: AtomicU64::new(0),
            created_parents: DashSet::new(),
            creating_parents: DashMap::new(),
        }
    }
}

impl CloneStats {
    /// Sends a progress event with the counts as they stand, in order with the other progress
    /// events of the clone ([`DiscoveryStats::send_progress`]).
    fn send_progress(self: &Arc<Self>) {
        self.discovery.send_progress(|| {
            self.send_progress_event();
        });
    }

    /// Sends a progress event with the counts as they stand, without the order lock
    /// ([`DiscoveryStats::send_progress`] holds it).
    fn send_progress_event(self: &Arc<Self>) {
        event::LoreEvent::RepositoryCloneProgress(LoreRepositoryCloneProgressEventData {
            count: LoreRepositoryCloneCountData::new(self),
        })
        .send();
    }
}

impl AsRef<DiscoveryStats> for CloneStats {
    fn as_ref(&self) -> &DiscoveryStats {
        &self.discovery
    }
}

/// Number of pending mtime writes that triggers a batch flush from
/// `clone_execute`'s stack-local buffer.

#[derive(Default)]
pub struct CloneOptions {
    /// Bare clone, do no sync any files
    pub bare: bool,
    /// Ignore existing files
    pub ignore_existing: bool,
    /// Write the clone's files with direct file write, whatever the new instance's
    /// `[file] direct_write` says, which the clone leaves as it is: on Windows, past the file cache.
    /// A clone writes every file at its own path either way
    pub direct_file_write: bool,
    /// Access recording whose paths a virtual clone warms in the background: one
    /// repository-relative path per line, directories ending with `/`
    pub prefetch: Option<String>,
    /// How much of the tree a virtual clone warms in the background; `None` takes the
    /// environment's setting ([`prefetch::plan`])
    pub tree_prefetch: Option<TreePrefetch>,
    /// Whether to use the shared store and options configuring it if desired
    pub shared_store_options: Option<SharedStoreToUseConfig>,
    /// Whether to use VFS
    pub vfs_options: Option<VfsConfig>,
    /// Clone without local repository tracking (memory-only stores)
    pub no_tracking: bool,
    /// Root files for dependency-based selective clone.
    /// When empty: clone all files (existing behavior).
    pub root_files: Vec<String>,
    /// Tags to filter dependencies by during resolution.
    pub dependency_tags: Vec<String>,
    /// Follow transitive dependencies recursively.
    pub dependency_recursive: bool,
    /// Maximum dependency traversal depth. 0 means unlimited.
    pub dependency_depth_limit: u32,
    /// Where the clone writes its files, cache every file metadata block of the cloned revision,
    /// which staging and committing write to, so both work without the remote, and fail the clone
    /// if that fails.
    pub cache_file_metadata: bool,
    /// Fragments the new instance's store holds before eviction removes some; 0 takes the default
    pub max_capacity: u64,
    /// Bytes the new instance's store holds before compaction reclaims space; 0 takes the default
    pub max_size: u64,
}

impl CloneOptions {
    /// The new instance's `[store]` config: the default limits, with the limits these options give
    /// in their place. Over a shared store, whose limits are set in its `shared_store.toml`, and
    /// where the clone keeps its stores in memory without limits, because it is without tracking or
    /// `global_in_memory` is set, the config holds the defaults, and given limits are reported as
    /// having no effect.
    #[lore_macro::test_pub]
    fn store_config(&self, global_in_memory: bool) -> StoreConfig {
        let in_memory = self.no_tracking || global_in_memory;
        if self.shared_store_options.is_none() && !in_memory {
            return StoreConfig::client_default_with_limits(self.max_capacity, self.max_size);
        }
        if self.max_capacity == 0 && self.max_size == 0 {
            return StoreConfig::client_default();
        }
        if in_memory {
            lore_warn!(
                "The store limits given to the clone have no effect, since the clone keeps its \
                 stores in memory, without limits"
            );
        } else {
            lore_warn!(
                "The store limits given to the clone have no effect, since the instance uses a \
                 shared store: set the shared store's limits as `max_capacity` and `max_size` in \
                 the `[store_config]` table of its `shared_store.toml`, or with `lore \
                 shared-store create --max-capacity --max-size`"
            );
        }
        StoreConfig::client_default()
    }
}

pub struct CloneWorkItem {
    pub repository: Arc<RepositoryContext>,
    pub node: Node,
    pub repository_path: RelativePath,
}

/// Shared context for dependency-driven discovery across all block workers.
struct DependencyDiscoverContext {
    /// Tags to filter dependency edges by. Empty means follow all edges.
    tags: Arc<[String]>,
    /// Follow transitive dependencies (dependencies of dependencies).
    recursive: bool,
    /// Maximum traversal depth. 0 means unlimited.
    depth_limit: u32,
    /// Tracks visited `NodeID`s across all concurrent block workers for dedup.
    visited: DashSet<NodeID>,
}

/// Work item dispatched to a per-block discovery task.
struct BlockDiscoverItem {
    node_id: NodeID,
    /// Expected parent of `node_id` (and of every sibling reached from it).
    /// Used to validate parent-back-pointers as the walk descends.
    expected_parent: NodeID,
    /// Filesystem-relative path from the clone root (dispatcher `repository.path`).
    /// In a warm-up: the parent directory's path.
    /// In dependency mode: the file's own path.
    repository_path: RelativePath,
    /// The view filter's verdict for `repository_path`, which each node reached
    /// from this item steps from rather than folding its whole path.
    /// Unused in dependency mode, where each path arrives whole.
    states: FilterStates,
    /// Whether this item should have its dependencies loaded. Always true for
    /// root items. For non-root items, true only when recursive is enabled.
    follow_deps: bool,
    /// In a warm-up, the level below the walk's root of the nodes this item reaches (1 for the
    /// root's children). In dependency mode, the dependency hops from a root file.
    depth: u32,
    /// Cycle detector state, carried across block boundaries.
    cycle: SiblingCycleGuard,
}

impl BlockDiscoverItem {
    /// The item walking the children of directory `parent` from `first_child`, at `path`, with the
    /// view filter's verdict `states` for it, one level below `depth`.
    fn children(
        first_child: NodeID,
        parent: NodeID,
        path: RelativePath,
        states: FilterStates,
        depth: u32,
    ) -> Self {
        Self {
            node_id: first_child,
            expected_parent: parent,
            repository_path: path,
            states,
            follow_deps: false,
            depth: depth.saturating_add(1),
            cycle: SiblingCycleGuard::new(parent),
        }
    }
}

/// The items dispatched to one block's task, in the order they were dispatched, and what wakes
/// the task.
struct BlockQueue {
    items: parking_lot::Mutex<VecDeque<BlockDiscoverItem>>,
    /// Wakes the task: an item dispatched to its empty queue, and the walk's end.
    wake: Notify,
    /// Set as the walk ends, after which the task takes no item.
    closed: AtomicBool,
}

struct BlockDiscoverInner {
    pending: AtomicUsize,
    queues: DashMap<usize, Arc<BlockQueue>>,
    stopped: AtomicBool,
    /// The error that stopped the walk, the first one.
    error: parking_lot::Mutex<Option<CloneError>>,
    /// The walks of the trees links and layers mount below this one, which stop when it does
    /// ([`BlockDiscoverDispatcher::below`]).
    below: parking_lot::Mutex<Vec<std::sync::Weak<BlockDiscoverInner>>>,
}

impl BlockDiscoverInner {
    /// Closes every block queue, ending its task once the task has finished the item in hand.
    fn close(&self) {
        for queue in self.queues.iter() {
            queue.closed.store(true, Ordering::Release);
            queue.wake.notify_one();
        }
        self.queues.clear();
    }

    /// Stops the walk with `error`, unless it stopped already, and closes it. The error of the
    /// first stop is the one [`BlockDiscoverDispatcher::join`] answers.
    fn stop(&self, error: Option<CloneError>) {
        {
            let mut stopped_with = self.error.lock();
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
            *stopped_with = error;
        }
        for below in std::mem::take(&mut *self.below.lock()) {
            if let Some(below) = below.upgrade() {
                below.stop(None);
            }
        }
        self.close();
    }
}

/// What a per-block discovery walk is for.
enum Walk {
    /// A dependency clone's: the walk discovers the files its root files depend on.
    Dependency(DependencySink),
    /// A tree warm-up's: the walk loads the blocks it reaches. It follows every node's sibling
    /// link, and reads and filters the names of directories, as they decide what it enters, and
    /// of files where it hands them on ([`WarmUp::files`]).
    Warm(Arc<WarmUp>),
}

/// Where a dependency clone's discovery walk sends the files it reaches, and the cancellation of
/// the call it serves, which it checks before each item and each dependency it follows.
struct DependencySink {
    operation: Arc<InstanceWriteOperationImpl>,
    stats: Arc<CloneStats>,
    file_tx: mpsc::Sender<CloneWorkItem>,
    context: Arc<DependencyDiscoverContext>,
    cancellation: CancellationCheck,
}

/// The view's verdicts at a link mount, asked about as a directory, and at its parent, as a clone
/// walk stepped them.
#[derive(Clone, Copy)]
struct MountStates {
    parent: FilterStates,
    mount: FilterStates,
}

impl MountStates {
    /// Whether the clone creates the mount at `path`, whose linked tree's root is `root`, for
    /// itself, as it creates a directory ([`filter::Filter::creates_child_directory`]): the view
    /// keeps it, and the linked tree is empty or the view names it. Any other mount is created
    /// only as the parent of what the clone writes below it.
    fn creates(self, repository: &RepositoryContext, path: &RelativePath, root: &Node) -> bool {
        repository.filter.creates_child_directory(
            self.parent,
            self.mount,
            path,
            root.child().is_none(),
        )
    }
}

/// Loads a warm-up walk keeps in flight: of node blocks, and of the trees links and layers mount.
const WARM_BLOCK_LOADS: usize = 64;

/// A tree warm-up's walk: how deep it enters, its loads in flight, when it stops, and what it
/// reached.
struct WarmUp {
    /// Levels below the walk's root it enters directories at.
    levels: u32,
    /// Holds the loads in flight to [`WARM_BLOCK_LOADS`].
    loads: Semaphore,
    /// Answers whether the warm-up is to stop ([`BlockDiscoverDispatcher::stopped`]).
    stop: prefetch::StopWhen,
    /// Blocks loaded.
    blocks: AtomicU64,
    /// Directories the view keeps.
    directories: AtomicU64,
    /// Where the walk hands each file the view keeps and each part of the tree it fails to walk,
    /// if anywhere. The walk waits while the receiver is full and shuts down once it is gone. A
    /// walk that hands files on enters the links it reaches and the layers it is given, and goes
    /// on past a failure; one that does not enters none, and its first failure stops it.
    files: Option<mpsc::Sender<Walked>>,
}

/// What a tree warm-up hands on as it walks.
pub enum Walked {
    File(WalkedFile),
    /// A part of the tree the walk could not read: the link or layer at `path`, whose tree it
    /// could not load, or the directory at `path`, the root's being empty, some of whose entries
    /// it could not read, in the walked tree or in one a link or layer mounts. The walk goes on
    /// with the rest.
    Failed {
        path: RelativePath,
        error: CloneError,
    },
}

/// A file a tree warm-up walked.
pub struct WalkedFile {
    /// The repository that holds the file: the walked one, or the one a link mounts.
    pub repository: Arc<RepositoryContext>,
    pub path: RelativePath,
    /// The address of the file's content.
    pub address: lore_base::types::Address,
}

/// Shuts a warm-up walk down when its caller stops waiting for it
/// ([`BlockDiscoverDispatcher::shut_down`]).
struct ShutDownOnDrop(Arc<BlockDiscoverDispatcher>);

impl Drop for ShutDownOnDrop {
    fn drop(&mut self) {
        self.0.shut_down();
    }
}

/// Coordinates per-block discovery tasks for cloning with root files, walking the files they
/// depend on, and for tree warm-ups. Each block index gets a dedicated task that loads the block
/// once and walks every item dispatched to it from its [`BlockQueue`], in the order they were
/// dispatched.
struct BlockDiscoverDispatcher {
    inner: Arc<BlockDiscoverInner>,
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    walk: Walk,
    /// The walk's tasks, one for each block and one for each tree a link or layer mounts, which
    /// [`Self::join`] joins. Locked to spawn a task or to take one that ended, never across an
    /// await.
    tasks: parking_lot::Mutex<DetachingJoinSet<()>>,
}

impl BlockDiscoverDispatcher {
    fn new(repository: Arc<RepositoryContext>, state: Arc<State>, walk: Walk) -> Self {
        let inner = Arc::new(BlockDiscoverInner {
            pending: AtomicUsize::new(0),
            queues: DashMap::new(),
            stopped: AtomicBool::new(false),
            error: parking_lot::Mutex::new(None),
            below: parking_lot::Mutex::new(Vec::new()),
        });
        Self {
            inner,
            repository,
            state,
            walk,
            tasks: parking_lot::Mutex::new(DetachingJoinSet::default()),
        }
    }

    /// A walk of `state`, a tree a link or layer mounts in the tree `parent` walks, which stops
    /// when `parent` does.
    fn below(
        parent: &Self,
        repository: Arc<RepositoryContext>,
        state: Arc<State>,
        walk: Walk,
    ) -> Self {
        let walk = Self::new(repository, state, walk);
        parent.inner.below.lock().push(Arc::downgrade(&walk.inner));
        // Read after the walk is listed: a parent that stopped before then did not stop it.
        if parent.is_shutdown() {
            walk.inner.stop(None);
        }
        walk
    }

    fn dispatch(self: &Arc<Self>, item: BlockDiscoverItem) {
        if self.is_shutdown() || self.stopped() {
            return;
        }
        self.inner.pending.fetch_add(1, Ordering::AcqRel);

        let queue = self.queue(NodeBlock::index(item.node_id));
        let first = {
            let mut items = queue.items.lock();
            let first = items.is_empty();
            items.push_back(item);
            first
        };
        if first {
            queue.wake.notify_one();
        }
    }

    /// The queue of block `block_index`, spawning the block's task with it.
    fn queue(self: &Arc<Self>, block_index: usize) -> Arc<BlockQueue> {
        // The shard lock is held to look up or insert the queue alone, never across an await.
        #[allow(clippy::disallowed_methods)]
        let (queue, created) = match self.inner.queues.entry(block_index) {
            Entry::Occupied(entry) => (entry.get().clone(), false),
            Entry::Vacant(entry) => {
                let queue = Arc::new(BlockQueue {
                    items: parking_lot::Mutex::new(VecDeque::new()),
                    wake: Notify::new(),
                    closed: AtomicBool::new(false),
                });
                entry.insert(queue.clone());
                (queue, true)
            }
        };
        if created {
            let mut tasks = self.tasks.lock();
            lore_spawn!(
                tasks,
                block_discover_task(Arc::clone(self), block_index, queue.clone())
            );
        }
        queue
    }

    fn item_complete(&self) {
        let prev = self.inner.pending.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0);
        if prev == 1 {
            self.inner.close();
        }
    }

    fn set_error(&self, error: CloneError) {
        self.inner.stop(Some(error));
    }

    fn is_shutdown(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    /// Stops the walk: nothing more is dispatched, no queued item is processed, and no block task
    /// waiting for a load permit loads its block. Loads that hold a permit and the item in hand
    /// complete, and [`Self::join`] returns once they have.
    fn shut_down(&self) {
        self.inner.stop(None);
        if let Walk::Warm(warm) = &self.walk {
            warm.loads.close();
        }
    }

    /// Where the walk hands on what it fails to walk, if it goes on past a failure.
    fn failures(&self) -> Option<&mpsc::Sender<Walked>> {
        match &self.walk {
            Walk::Warm(warm) => warm.files.as_ref(),
            Walk::Dependency(_) => None,
        }
    }

    /// Hands `error` on to `failures` as the failure of the part of the tree at `path`, and
    /// shuts the walk down where the receiver is gone.
    async fn hand_on_failure(
        &self,
        failures: &mpsc::Sender<Walked>,
        path: RelativePath,
        error: CloneError,
    ) {
        // The slot first, so the wait for one holds no item.
        match failures.reserve().await {
            Ok(slot) => slot.send(Walked::Failed { path, error }),
            Err(_) => self.shut_down(),
        }
    }

    /// Hands the file at `path`, with its content at `address`, on to `files`, and shuts the
    /// walk down where the receiver is gone.
    async fn hand_on_file(
        &self,
        files: &mpsc::Sender<Walked>,
        path: RelativePath,
        address: lore_base::types::Address,
    ) {
        // The slot first, so the wait for one holds no item.
        match files.reserve().await {
            Ok(slot) => slot.send(Walked::File(WalkedFile {
                repository: self.repository.clone(),
                path,
                address,
            })),
            Err(_) => self.shut_down(),
        }
    }

    /// Whether a warm-up's `stop` answers true, shutting the walk down where it does.
    fn stopped(&self) -> bool {
        let stopped = matches!(&self.walk, Walk::Warm(warm) if (warm.stop)());
        if stopped {
            self.shut_down();
        }
        stopped
    }

    /// Waits for every task the walk spawns to end, those spawned while it waits included, and
    /// answers the error that stopped the walk, if any. A block task ends once the walk has ended
    /// or stopped and the task has finished the item in hand, and the walk of a mounted tree once
    /// its own tasks have. A task that ends without finishing stops the walk with an internal
    /// error.
    async fn join(&self) -> Result<(), CloneError> {
        while let Some(joined) = poll_fn(|cx| self.tasks.lock().poll_join_next(cx)).await {
            if let Err(error) = joined {
                self.set_error(CloneError::internal_with_context(
                    error,
                    "Joining a task of the per-block discovery walk",
                ));
            }
        }
        match &*self.inner.error.lock() {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// Loads block `block_index` for the walk of `dispatcher` and processes the items of `queue` it
/// holds. When cloning walks the dependencies it follows, every file operation of the load takes
/// the syscall pool's top priority ([`lore_io::top_priority`]): its reads, a store write it makes
/// itself, and the tasks it spawns that carry its priority, such as the read of a payload stored
/// as a fragment list. So its loads do not wait behind the writes of the files the walk has
/// already handed out. A warm walk's load, which runs in the background, takes the default
/// priorities.
async fn block_discover_task(
    dispatcher: Arc<BlockDiscoverDispatcher>,
    block_index: usize,
    queue: Arc<BlockQueue>,
) {
    let loaded = {
        let _permit = match &dispatcher.walk {
            Walk::Warm(warm) => warm.loads.acquire().await.ok(),
            Walk::Dependency(_) => None,
        };
        if dispatcher.is_shutdown() || dispatcher.stopped() {
            return;
        }
        let load = dispatcher
            .state
            .block_with_nametable(dispatcher.repository.clone(), block_index);
        match &dispatcher.walk {
            Walk::Dependency(_) => lore_io::top_priority(load).await,
            Walk::Warm(_) => load.await,
        }
    };
    let block =
        match loaded.forward::<CloneError>("Failed to deserialize revision state node block") {
            Ok(block) => block,
            Err(error) => {
                let Some(failures) = dispatcher.failures() else {
                    dispatcher.set_error(error);
                    return;
                };
                // Boxed: a failure is rare, and its future would widen every task's.
                Box::pin(fail_block_items(&dispatcher, &queue, failures, error)).await;
                return;
            }
        };
    if let Walk::Warm(warm) = &dispatcher.walk {
        warm.blocks.fetch_add(1, Ordering::Relaxed);
    }

    loop {
        let Some(item) = next_block_item(&dispatcher, &queue).await else {
            return;
        };
        if let Err(failed) = process_block_item(&dispatcher, &block, block_index, item).await {
            let ItemFailed { error, path } = *failed;
            let (Some(failures), Some(path)) = (dispatcher.failures(), path) else {
                dispatcher.set_error(error);
                return;
            };
            // Boxed: a failure is rare, and its future would widen every task's.
            Box::pin(dispatcher.hand_on_failure(failures, path, error)).await;
            dispatcher.item_complete();
        }
    }
}

/// Why the walk of one item failed, with the item's path to name the failure by: the directory
/// a warm-up's item walks the entries of. A dependency walk hands no failure on, and gives none.
/// Boxed where it is returned: a failure is rare, and it would widen every answer.
struct ItemFailed {
    error: CloneError,
    path: Option<RelativePath>,
}

/// Hands on, as failed with `error`, each directory with entries in a block the walk could not
/// load, so that the walk goes on past it.
async fn fail_block_items(
    dispatcher: &BlockDiscoverDispatcher,
    queue: &BlockQueue,
    failures: &mpsc::Sender<Walked>,
    error: CloneError,
) {
    while let Some(item) = next_block_item(dispatcher, queue).await {
        dispatcher
            .hand_on_failure(failures, item.repository_path, error.clone())
            .await;
        dispatcher.item_complete();
    }
}

/// The first item `queue` holds; `None` once the walk ends or stops.
async fn next_block_item(
    dispatcher: &BlockDiscoverDispatcher,
    queue: &BlockQueue,
) -> Option<BlockDiscoverItem> {
    loop {
        let woken = queue.wake.notified();
        if queue.closed.load(Ordering::Acquire) || dispatcher.is_shutdown() {
            return None;
        }
        if let Some(item) = queue.items.lock().pop_front() {
            return Some(item);
        }
        woken.await;
    }
}

/// Walks the nodes of `block` from `item` for the walk of `dispatcher`: an item of a dependency
/// walk as [`process_block_item_dependency`] does, and an item of a warm-up by dispatching each
/// directory the view keeps fewer than its levels below the root. A chain that leaves the block is
/// dispatched to the task of the block it continues in.
///
/// # Errors
///
/// [`ItemFailed`]: the item's own path comes back with the error, so that no item's path is
/// copied to name a failure that rarely comes.
async fn process_block_item(
    dispatcher: &Arc<BlockDiscoverDispatcher>,
    block: &Arc<NodeBlock>,
    block_index: usize,
    item: BlockDiscoverItem,
) -> Result<(), Box<ItemFailed>> {
    let warm = match &dispatcher.walk {
        Walk::Dependency(sink) => {
            return process_block_item_dependency(dispatcher, sink, block, item)
                .await
                .map_err(|error| Box::new(ItemFailed { error, path: None }));
        }
        Walk::Warm(warm) => warm,
    };
    let failed = |error: CloneError, path: RelativePath| {
        Box::new(ItemFailed {
            error,
            path: Some(path),
        })
    };

    let mut current_node_id = item.node_id;
    let expected_parent = item.expected_parent;
    let mut cycle = item.cycle;

    loop {
        let node_index = Node::index(current_node_id);
        let node = block.node(node_index);

        if let Err(error) = node
            .walk_step(current_node_id, expected_parent, &mut cycle)
            .forward::<CloneError>("invalid node hierarchy in revision state")
        {
            return Err(failed(error, item.repository_path));
        }
        let node_name = if node.is_directory() || warm.files.is_some() {
            match block
                .node_name_ref_or_skip(current_node_id)
                .forward::<CloneError>("Failed to deserialize node name")
            {
                Ok(node_name) => node_name,
                Err(error) => return Err(failed(error, item.repository_path)),
            }
        } else {
            None
        };

        if let Some(node_name) = node_name {
            // The name lives no longer than the path takes to build, so no wait below holds it.
            let node_path = {
                if node_name.is_empty() {
                    let error = CloneError::internal("Failed to deserialize node name");
                    return Err(failed(error, item.repository_path));
                }
                item.repository_path.join(&*node_name)
            };

            let filter = &dispatcher.repository.filter;
            let is_directory = node.is_directory_or_link();
            // A walk that hands files on runs under its caller's call, which takes no event for
            // each path the view leaves out.
            let (node_states, excluded) = if warm.files.is_some() {
                filter.child_excludes_tree(item.states, &node_path, is_directory, FilterMode::View)
            } else {
                filter.child_emit_excludes(item.states, &node_path, is_directory, FilterMode::View)
            };
            if !excluded {
                if node.is_link() {
                    warm_enter_link(dispatcher, warm, node, node_path);
                } else if node.is_directory() {
                    warm.directories.fetch_add(1, Ordering::Relaxed);
                    if item.depth < warm.levels
                        && let Some(first_child) = node.child()
                    {
                        dispatcher.dispatch(BlockDiscoverItem::children(
                            first_child,
                            current_node_id,
                            node_path,
                            node_states,
                            item.depth,
                        ));
                    }
                } else if let Some(files) = &warm.files {
                    dispatcher
                        .hand_on_file(files, node_path, node.address)
                        .await;
                }
            }
        }

        match node.sibling() {
            Some(sibling_id) if NodeBlock::index(sibling_id) == block_index => {
                current_node_id = sibling_id;
            }
            Some(sibling_id) => {
                dispatcher.dispatch(BlockDiscoverItem {
                    node_id: sibling_id,
                    expected_parent,
                    repository_path: item.repository_path,
                    // Siblings share the parent this item walks under.
                    states: item.states,
                    follow_deps: false,
                    depth: item.depth,
                    cycle,
                });
                break;
            }
            None => break,
        }
    }

    dispatcher.item_complete();
    Ok(())
}

/// Processes `item` of a dependency walk: hands its file on to be written, and follows its
/// dependencies. The loads of its dependency data and of each dependency's path take the syscall
/// pool's top priority, as the walk's block loads do ([`block_discover_task`]); the parent
/// directories it creates take a write's default. Fails with `Cancelled` where the call the walk
/// serves is cancelled, checked before the item and before each dependency it follows.
async fn process_block_item_dependency(
    dispatcher: &Arc<BlockDiscoverDispatcher>,
    clone: &DependencySink,
    block: &Arc<NodeBlock>,
    item: BlockDiscoverItem,
) -> Result<(), CloneError> {
    clone.cancellation.check()?;
    let dep_ctx = &clone.context;
    let node_index = Node::index(item.node_id);
    let node = block.node(node_index);

    // In dependency mode, relative_path is the file's own path (not parent's)
    if !dispatcher.repository.filter.emit_excludes(
        &item.repository_path,
        node.is_directory(),
        FilterMode::View,
    ) && node.is_file()
    {
        clone
            .stats
            .discovery
            .total_files
            .fetch_add(1, Ordering::Relaxed);
        clone
            .stats
            .discovery
            .total_bytes
            .fetch_add(node.size, Ordering::Relaxed);

        let Ok(permit) = clone.file_tx.reserve().await else {
            return Err(CloneError::internal("Recursion task failed"));
        };
        permit.send(CloneWorkItem {
            repository: dispatcher.repository.clone(),
            node,
            repository_path: item.repository_path.clone(),
        });
    }

    // Only load and follow dependencies when this item is marked to do so.
    // Root items always follow deps; non-root items only when recursive.
    // Respect depth limit: 0 means unlimited, otherwise stop at the limit.
    if !item.follow_deps || (dep_ctx.depth_limit > 0 && item.depth >= dep_ctx.depth_limit) {
        dispatcher.item_complete();
        return Ok(());
    }

    let dep_data = lore_io::top_priority(dependency::load_dependency_data(
        dispatcher.repository.clone(),
        &dispatcher.state,
        item.node_id,
        dependency::DEPENDENCIES_KEY,
    ))
    .await;

    if let Ok(dep_data) = dep_data {
        for entry in dep_data.iter() {
            if !entry.matches_tags(&dep_ctx.tags) {
                continue;
            }

            clone.cancellation.check()?;
            // Dedup across all concurrent workers
            if !dep_ctx.visited.insert(entry.node) {
                continue;
            }

            // Resolve filesystem-relative path for the dependency target
            let Ok(dep_path_str) = lore_io::top_priority(
                dispatcher
                    .state
                    .node_path(dispatcher.repository.clone(), entry.node),
            )
            .await
            else {
                continue; // Stale dependency, skip silently
            };
            let Ok(dep_relative) = RelativePath::new_from_initial_path(&dep_path_str) else {
                continue;
            };

            event::LoreEvent::DependencyResolveItem(
                dependency::LoreDependencyResolveItemEventData {
                    source: item.repository_path.as_str().into(),
                    target: dep_relative.as_str().into(),
                    tags: LoreArray::from_vec(
                        entry
                            .tags
                            .iter()
                            .map(|t| LoreString::from(t.as_ref()))
                            .collect(),
                    ),
                },
            )
            .send();

            // Create parent directories
            let dep_path = dep_relative;
            let parent = dep_path.parent_path();
            if !parent.is_empty() {
                clone
                    .operation
                    .create_dir_all(&parent)
                    .await
                    .forward::<CloneError>("Creating parent directory")?;
            }

            dispatcher.dispatch(BlockDiscoverItem {
                node_id: entry.node,
                expected_parent: INVALID_NODE,
                repository_path: dep_path,
                // Dependency mode asks about a whole path, not a walk step.
                states: FilterStates::ROOT,
                follow_deps: dep_ctx.recursive,
                depth: item.depth + 1,
                cycle: SiblingCycleGuard::new(INVALID_NODE),
            });
        }
    }

    dispatcher.item_complete();
    Ok(())
}

#[derive(Default, Debug)]
pub struct CloneLayer {
    /// Repository name or ID
    pub repository: String,
    /// Path in the layer repository
    pub source_path: String,
    /// Path in current repository
    pub mount_path: String,
    /// Metadata to use to link layer revisions
    pub metadata: Option<String>,
}

pub struct VirtualLayer {
    pub repository: Arc<RepositoryContext>,
    /// Path in the layer repository
    pub source_path: RelativePath,
    /// Path in current repository
    pub mount_path: RelativePath,
    /// Revision
    pub state: Arc<State>,
}

/// Clones the repository at `repository_url` as `identity` into a new instance at `path`, at
/// `revision` or the latest revision of the default branch, under the view at `view` and with
/// `layer` where given.
///
/// A cancel of the call is taken before the forced removal of an earlier Lore directory, before
/// each read from the remote ahead of creating the instance, while it waits for the connect to the
/// remote and for the remote's repository service, while it waits for the path's write access or,
/// opening the instance, for its stores, before it resolves and loads the revision, before it
/// opens its session with the remote, in the walk of the files, and once the files are written.
/// Cancelled, it returns through the path a failure takes: it leaves no instance, a registered
/// instance with no current revision, or an instance whose anchor names the cloned branch and
/// revision and whose working tree holds whole, kept and absent files, and each file of several
/// fragments whose write the cancel stopped at full size and part written, with no modified-time
/// record. Creating the instance and the records that end the call take no cancel: creating the
/// instance is a fixed number of writes, and the shared store where it is used for the first time,
/// and the records grow with the files written and, over a shared store, with the lost
/// registrations it removes.
#[allow(clippy::too_many_arguments)]
pub async fn clone(
    repository_url: &str,
    identity: &str,
    path: &Path,
    revision: Option<String>,
    view: Option<&Path>,
    layer: Option<CloneLayer>,
    options: CloneOptions,
) -> Result<(), CloneError> {
    // Parsed before `--force` removes an existing instance, so a refused URL leaves it in place.
    let (remote_url, name) = repository::parse_url(repository_url, false)
        .forward::<CloneError>("Invalid repository URL")?;

    let context = execution_context();
    let call = context.globals();

    let vfs = options
        .vfs_options
        .as_ref()
        .map_or(VfsType::None, |vfs| vfs.vfs_type);
    let swfs = vfs == VfsType::Swfs;
    // A VFS clone mounts the repository, and a mount cannot be removed again.
    if call.dry_run() && vfs.is_virtual() {
        let kind = if swfs { "an SWFS" } else { "a FUSE" };
        return Err(CloneError::from(InvalidArguments {
            reason: format!("--dry-run is not supported when cloning {kind} instance"),
        }));
    }
    if swfs {
        repository::refuse_instance_nested_at(path)?;
        repository::refuse_swfs_past_mount_limit()?;
    } else {
        repository::refuse_nesting_in_swfs_mount(path)?;
    }

    // Read before anything below can create the path, so cleanup only removes what this call created.
    let mount_point_preexisted = path.exists();

    let existing_dot_dir =
        get_dot_lore_path(path).forward::<CloneError>("finding the Lore directory")?;
    if existing_dot_dir.exists() {
        if call.force() && repository::force_may_replace(path, &existing_dot_dir) {
            // A dry run could not set up the clone without replacing the repository it would
            // only report on, and a repository it removed cannot be restored afterwards.
            if call.dry_run() {
                return Err(CloneError::from(InvalidArguments {
                    reason: format!(
                        "--dry-run with --force would replace the repository in {}, clone to \
                         another path to preview it",
                        path.display()
                    ),
                }));
            }
            check_cancelled()?;
            lore_io::IoDriver::global()
                .remove_dir_all(existing_dot_dir.as_path())
                .await
                .internal_with(|| {
                    format!("removing previous repository in path {}", path.display())
                })?;
        } else {
            return Err(CloneError::from(RepositoryAlreadyExists {
                path: path.display().to_string(),
            }));
        }
    }

    let mut repository_path_guard = RepositoryCloneGuard::new(path, call.dry_run());
    let mut dot_directory_guard = RepositoryCloneGuard::new(&existing_dot_dir, call.dry_run());

    check_cancelled()?;
    // Resolve the repository name
    let repository_data = repository::resolve_by_name(&remote_url, &name, identity)
        .await
        .forward::<CloneError>("Failed to resolve repository")?;

    // Spin up connection to actual repository
    // TODO(mjansson): Make use of the initial connection for repository resolve
    // and "upgrade" it to an authorized connection with revision client
    let remote =
        protocol::connect_unless_cancelled(remote_url.as_str(), identity, repository_data.id)
            .await
            .forward_with::<CloneError, _>(|| {
                format!("Failed to connect to remote {remote_url}")
            })?;

    let resolved_identity = if !identity.is_empty() {
        Some(identity.to_string())
    } else {
        // `protocol::connect` with empty identity routes through
        // `auth_exchange`, which picks a cached identity scoped to the
        // server's auth_url. `remote.identity()` is that resolved user_id —
        // the same form (JWT `sub`) that production commits use for
        // `created-by`/`committed-by`, so the display layer's user_id
        // → name lookup in `lore history` still works.
        let resolved = remote.identity();
        (!resolved.is_empty()).then(|| resolved.to_string())
    };

    let repository_config = RepositoryConfig {
        remote_url: Some(remote_url),
        identity: resolved_identity,
        shared_store_to_use: options.shared_store_options.clone(),
        store: Some(options.store_config(execution_context().globals().in_memory())),
        file: Some(FileConfig::default()),
        vfs: options.vfs_options.clone(),
        sync: None,
    };
    repository_config
        .validate()
        .forward::<CloneError>("Error validating repository config")?;
    let is_fuse = repository_config.vfs_type() == VfsType::Fuse;

    check_cancelled()?;
    let repository::RepositoryMetadata {
        default_branch: default_branch_id,
        default_branch_name,
        ..
    } = {
        // Dummy repository context just to be able to load the repository
        // metadata from the remote
        // TODO(mjansson): Clean up this connect flow
        let (immutable_store, mutable_store) =
            repository::create_client_memory_stores()
                .await
                .forward::<CloneError>("Failed to initialize repository on disk")?;

        let repository = Arc::new(RepositoryContext::new(RepositoryContextCreationArgs {
            paths: None,
            immutable_store,
            mutable_store,
            id: repository_data.id,
            instance_id: InstanceId::default(),
            remote: Ok(remote.clone()),
            filter: Arc::default(),
            filesystem_provider: None,
        }));

        repository.set_disable_upload(true);

        repository::metadata(repository, repository_data.metadata)
            .await
            .forward::<CloneError>("Repository not found")?
    };

    // Mint a single write token at the start of clone and share siblings into
    // each of the three contexts we construct (`create_local`,
    // `load_and_connect_with_token`, filter-view rebuild). Refcounted sharing
    // keeps the per-path write mutex held end-to-end without re-acquiring it
    // — a re-acquire attempt would deadlock, since the guard is non-reentrant.
    let write_token = unless_cancelled(RepositoryWriteToken::acquire(path)).await?;
    // The working tree's write operation takes this share, as `write_token` moves into the setup.
    let clone_token = write_token.share();

    let repository_id = repository_data.id;
    let no_tracking = options.no_tracking;
    let access = if no_tracking {
        RepositoryAccess::NoStore
    } else {
        RepositoryAccess::ReadWrite
    };

    let prefetch_branch_fut = {
        let remote = remote.clone();
        let revision_pinned = revision.is_some();
        async move {
            if revision_pinned {
                Ok::<_, CloneError>(None)
            } else {
                let status = branch::load_remote(remote, repository_id, default_branch_id)
                    .await
                    .forward::<CloneError>("Failed to load repository state from remote")?;
                Ok(Some(status))
            }
        }
    };

    let local_init_fut = async move {
        if let Err(cancelled) = check_cancelled() {
            return (None, Err(cancelled.into()));
        }
        let creating = no_cancel();
        let created = match repository::create_local(
            path,
            &write_token,
            repository_id,
            default_branch_id,
            default_branch_name,
            repository_config,
            no_tracking,
        )
        .await
        .forward::<CloneError>("Failed to initialize repository on disk")
        {
            Ok(repository) => repository,
            Err(error) => return (None, Err(error)),
        };
        drop(creating);
        let instance_id = created.instance_id;
        lore_debug!("Initialized repository on disk in {}", path.display());

        // Share the outer write token to whichever context we load. The Client
        // token's per-path mutex (acquired at the top of clone) serializes
        // concurrent same-path clones; the mutex is meaningful even in NoStore
        // mode because both clones still race on the destination directory's
        // file materialization. Sharing here means downstream helpers
        // (`branch::create` → `create_record`'s metadata swap / `claim_name` /
        // `store_latest`) see a context with write capability and can populate
        // the (in-memory or on-disk) mutable store.
        let load_token = Some(write_token.share());
        let loaded = repository::load_and_connect_with_token(path, access, load_token)
            .await
            .forward::<CloneError>("Failed to load revision state");
        // Kept until the loaded context has claimed the stores, so it joins the created
        // context's claims and finds the stores current rather than reading them again.
        drop(created);
        (Some(instance_id), loaded)
    };

    // Not `try_join!`: a prefetch failure must not drop the instance id of a mount to undo.
    let ((created_instance_id, local_result), prefetch_result) =
        tokio::join!(local_init_fut, prefetch_branch_fut);

    if let Some(instance_id) = created_instance_id
        && local_result.is_err()
    {
        abandon_failed_fuse_clone(path, is_fuse, mount_point_preexisted, instance_id).await;
    }

    let repository = local_result?;
    let instance_id = repository.instance_id;

    let held = repository.clone();
    let result = clone_into(
        repository,
        &clone_token,
        remote,
        default_branch_id,
        prefetch_result,
        path,
        revision,
        view,
        layer,
        Arc::new(options),
        &mut repository_path_guard,
        &mut dot_directory_guard,
    )
    .await;
    let result = clone_writing_held_back(&held, result).await;

    if result.is_err() {
        abandon_failed_fuse_clone(path, is_fuse, mount_point_preexisted, instance_id).await;
    }

    result
}

/// [`clone`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn clone_boxed_in_debug<'a>(
    repository_url: &'a str,
    identity: &'a str,
    path: &'a Path,
    revision: Option<String>,
    view: Option<&'a Path>,
    layer: Option<CloneLayer>,
    options: CloneOptions,
) -> impl Future<Output = Result<(), CloneError>> + Send + 'a {
    clone(
        repository_url,
        identity,
        path,
        revision,
        view,
        layer,
        options,
    )
}

/// Sets on `repository`, the context a clone materializes its files through, what the clone's
/// `options` ask of it: no upload, every file written at its own path with no temporary file, and
/// direct file write where `options.direct_file_write` asks, whatever the new instance's
/// `[file] direct_write` says.
#[lore_macro::test_pub]
fn apply_clone_settings(repository: &RepositoryContext, options: &CloneOptions) {
    repository.set_disable_upload(true);
    repository.set_write_in_place(true);
    if options.direct_file_write {
        repository.set_direct_file_write(true);
    }
}

/// Undoes a FUSE clone's mount after a failure past a successful `create_local`. A no-op off
/// Linux and when `is_fuse` is false; best-effort otherwise, logged and never allowed to shadow
/// the original failure it is cleaning up after.
#[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
async fn abandon_failed_fuse_clone(
    path: &Path,
    is_fuse: bool,
    mount_point_preexisted: bool,
    instance_id: InstanceId,
) {
    #[cfg(target_os = "linux")]
    {
        if is_fuse
            && let Some(mount_manager) =
                crate::fs::mount_manager_state::MountManagerState::mount_manager()
            && let Err(error) = mount_manager
                .fuse()
                .abandon_clone(path, instance_id, !mount_point_preexisted)
                .await
        {
            lore_warn!(
                "Failed to undo the FUSE instance mount at {}: {error}",
                path.display()
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, is_fuse, mount_point_preexisted, instance_id);
    }
}

/// Returns `result`, the outcome of cloning into the instance `repository`, once what cloning held
/// back is written where it failed ([`RepositoryContext::flush_held_back_after_failure`]), in a
/// stretch that takes no cancel, so that cloning writes it before it returns on every way out once
/// its instance is open. Cloning that succeeds has written it in its own flush.
#[lore_macro::test_pub]
async fn clone_writing_held_back(
    repository: &RepositoryContext,
    result: Result<(), CloneError>,
) -> Result<(), CloneError> {
    if result.is_err() {
        let _finishing = no_cancel();
        repository
            .flush_held_back_after_failure(execution_context().globals().flush_options())
            .await;
    }
    result
}

/// Completes [`clone`] once the repository exists locally: returns the error of
/// `prefetched_branch`, the fetch of the branch that ran beside the open of `repository`, where it
/// failed, and otherwise applies the view, resolves the revision and layer
/// ([`resolve_cloned_revision`]), records the branch and materializes the tree. Over a shared
/// store, it removes the store's lost instance registrations meanwhile
/// ([`crate::instance::remove_lost_instances`]), in a task it waits for before it returns, however
/// cloning ends.
///
/// Sends the clone end event only for a clone that succeeded. A failure to materialize the tree
/// is reported ahead of a failure to record the branch or to finish the operation. A clone whose
/// file operation fails to start returns that failure once it has recorded the branch and flushed
/// the instance's stores, and logs a failure of either.
///
/// A function of its own because its locals live across several awaits: kept in [`clone`] they
/// would take space in its future while the repository is created as well.
#[lore_macro::test_pub]
#[allow(clippy::too_many_arguments)]
async fn clone_into(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    remote: Arc<lore_transport::Connection>,
    default_branch: crate::lore::BranchId,
    prefetched_branch: Result<Option<branch::BranchStatus>, CloneError>,
    path: &Path,
    revision: Option<String>,
    view: Option<&Path>,
    layer: Option<CloneLayer>,
    options: Arc<CloneOptions>,
    repository_path_guard: &mut RepositoryCloneGuard,
    dot_directory_guard: &mut RepositoryCloneGuard,
) -> Result<(), CloneError> {
    let prefetched_branch = prefetched_branch?;
    let context = execution_context();
    let call = context.globals();

    // Copy the view definition if given
    let filter_view = if let Some(view) = view {
        let mut view_target = repository.dot_dir_path()?.to_path_buf();
        view_target.push(repository::VIEW_FILTER);
        lore_io::IoDriver::global()
            .copy(view, &view_target)
            .await
            .internal_with(|| {
                format!(
                    "Failed to copy file from {} to {}",
                    view.display(),
                    view_target.display()
                )
            })?;

        Some(
            filter::load_view(view_target.as_path()).forward_with::<CloneError, _>(|| {
                format!("Failed to load view {}", view.display())
            })?,
        )
    } else {
        None
    };

    // Rebuild the context with the filter view applied. The helper inherits
    // stores, repo lock, and the write token — the latter via `share()` so
    // the rebuilt context carries a sibling of the outer `write_token` and
    // keeps the per-path mutex guard held for downstream writes (state
    // serialization, anchor persistence, branch creation, etc.) regardless
    // of whether the stores are in-memory (`--no-tracking`) or on-disk.
    let new_context = repository.with_filter_and_remote(
        Arc::new(filter_view.unwrap_or_default()),
        Ok(remote.clone()),
    );
    let repository = Arc::new(new_context);

    apply_clone_settings(&repository, &options);

    // A stale registration stays: its instance may be one this machine doesn't see.
    let pruning = options
        .shared_store_options
        .as_ref()
        .and_then(|o| o.use_shared_store)
        .unwrap_or(false)
        .then(|| lore_spawn!(crate::instance::remove_lost_instances(repository.clone())));
    let resolved = resolve_cloned_revision(
        &repository,
        &remote,
        default_branch,
        prefetched_branch,
        revision,
        layer.as_ref(),
        &options,
    )
    .await;
    let ClonedRevision {
        revision,
        branch_id,
        branch,
        state,
        metadata,
    } = match resolved {
        Ok(resolved) => resolved,
        Err(err) => {
            join_pruning(pruning).await;
            return Err(err);
        }
    };

    let branch_name = branch::name(&metadata).unwrap_or_default().to_string();

    let store_task: tokio::task::JoinHandle<Result<(), CloneError>> =
        lore_spawn!(store_cloned_branch(
            repository.clone(),
            branch_id,
            branch_name.clone(),
            branch.metadata,
            revision,
        ));

    event::LoreEvent::RepositoryCloneBegin(LoreRepositoryCloneBeginEventData {
        repository: repository.id,
        branch: LoreString::from(branch_name.as_str()),
        revision,
        path: path.into(),
    })
    .send();

    let stats = Arc::new(CloneStats::default());

    let begun = begin_write_operation::<CloneError>(&repository, token)
        .await
        .forward::<CloneError>("Starting the file operation of cloning");
    let operation = match begun {
        Ok(operation) => operation,
        Err(err) => {
            finish_failed_start(&repository, branch_id, store_task, pruning).await;
            return Err(err);
        }
    };

    let materialize_result = clone_materialize(
        CloneContext {
            repository: repository.clone(),
            state,
            operation: operation.clone(),
            stats: stats.clone(),
            options,
            modified_times: Arc::new(crate::state::RecordedModifiedTimes::default()),
        },
        remote.clone(),
        revision,
        branch_id,
    )
    .await;

    if materialize_result.is_err() {
        operation.fail();
    }
    let finished = finish_clone(&repository, store_task, operation, pruning).await;

    if !call.dry_run() {
        repository_path_guard.clean_path_on_drop = false;
        dot_directory_guard.clean_path_on_drop = false;
    }

    materialize_result.and(finished)?;

    event::LoreEvent::RepositoryCloneEnd(LoreRepositoryCloneEndEventData {
        branch: branch_name.into(),
        revision,
        count: LoreRepositoryCloneCountData::new(&stats),
    })
    .send();

    Ok(())
}

/// Ends cloning into `repository` where its file operation failed to start, in a stretch that takes
/// no cancel: waits for `store_task`, the task that stores the records of the cloned branch
/// `branch_id`, flushes the instance's stores, logging a failure of either, and waits for
/// `pruning`, the removal of lost registrations, where one was started.
async fn finish_failed_start(
    repository: &RepositoryContext,
    branch_id: crate::lore::BranchId,
    store_task: tokio::task::JoinHandle<Result<(), CloneError>>,
    pruning: Option<tokio::task::JoinHandle<Result<u32, crate::instance::InstanceError>>>,
) {
    let _finishing = no_cancel();
    match store_task.await {
        Ok(Ok(())) => {}
        Ok(Err(stored)) => {
            lore_warn!("Failed to store the cloned branch {branch_id}: {stored}");
        }
        Err(joined) => {
            lore_warn!("The task storing the cloned branch {branch_id} failed: {joined}");
        }
    }
    let flush_options = execution_context().globals().flush_options();
    if let Err(flushed) = repository.flush(flush_options).await {
        lore_warn!(
            "Failed to flush the cloned branch {branch_id} after the file operation failed to start: {flushed}"
        );
    }
    join_pruning(pruning).await;
}

/// The records that end cloning into `repository`, in a stretch that takes no cancel: waits for
/// `store_task`, the task that stores the cloned branch's records, flushes the instance's stores
/// ([`clone_flush_result`]), ends the file operation `operation`, and waits for `pruning`, the
/// removal of lost registrations, where one was started. Answers a failure to store the branch
/// ahead of one to end the operation, and that ahead of the flush's. Its length grows with what
/// cloning wrote, which the flush writes, and with the lost registrations the removal has left.
async fn finish_clone(
    repository: &RepositoryContext,
    store_task: tokio::task::JoinHandle<Result<(), CloneError>>,
    operation: Arc<InstanceWriteOperationImpl>,
    pruning: Option<tokio::task::JoinHandle<Result<u32, crate::instance::InstanceError>>>,
) -> Result<(), CloneError> {
    let _tail = no_cancel();
    let store_result: Result<(), CloneError> = match store_task.await {
        Ok(r) => r,
        Err(e) if e.is_cancelled() => Ok(()),
        Err(e) => Err(CloneError::internal(format!("Store task failed: {e}"))),
    };

    let context = execution_context();
    let call = context.globals();
    let flush_result = clone_flush_result(
        repository.flush(call.flush_options()).await,
        call.no_background_flush(),
    );

    let operation_result = operation
        .finalize()
        .await
        .forward::<CloneError>("Finishing operation");

    join_pruning(pruning).await;

    store_result.and(operation_result).and(flush_result)
}

/// What [`resolve_cloned_revision`] resolves: the revision to clone, its branch and the branch's
/// status, the revision's state and the branch's metadata.
struct ClonedRevision {
    revision: Hash,
    branch_id: crate::lore::BranchId,
    branch: branch::BranchStatus,
    state: Arc<State>,
    metadata: metadata::Metadata,
}

/// Resolves what cloning into `repository` writes: the revision `revision` names, or else the
/// latest revision of the repository's default branch `default_branch`, whose status
/// `prefetched_branch` holds where it was fetched beside the open, moved to the revision that
/// matches `layer` where given. Refuses a dependency set onto a provider that holds its state
/// ([`refuse_on_held_state`]). Loads the revision's state and the branch's metadata side by side,
/// each to its end, and reports a failure of the state's load ahead of one of the metadata's.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn resolve_cloned_revision<'a>(
    repository: &'a Arc<RepositoryContext>,
    remote: &'a Arc<lore_transport::Connection>,
    default_branch: crate::lore::BranchId,
    prefetched_branch: Option<branch::BranchStatus>,
    revision: Option<String>,
    layer: Option<&'a CloneLayer>,
    options: &'a CloneOptions,
) -> impl Future<Output = Result<ClonedRevision, CloneError>> + 'a {
    async move {
        check_cancelled()?;
        let (revision, branch_id) = if let Some(revision) = revision {
            let search = execution_context().globals().search_location();
            let resolved = revision::resolve_in_branch(repository.clone(), revision, search)
                .await
                .forward::<CloneError>("Invalid revision signature")?;
            (resolved.revision, resolved.branch)
        } else {
            (Hash::default(), default_branch)
        };

        let branch = if let Some(branch) = prefetched_branch {
            branch
        } else {
            branch::load_remote(remote.clone(), repository.id, branch_id)
                .await
                .forward::<CloneError>("Failed to load repository state from remote")?
        };

        let mut revision = if revision.is_zero() {
            if branch.latest.is_zero() {
                if branch_id != default_branch {
                    return Err(CloneError::internal(
                        "Cloned an empty repository without revisions - did you try to clone a non-existing branch?",
                    ));
                }
                lore_warn!(
                    "Cloned an empty repository without revisions - did you forget to push?"
                );
            }
            branch.latest
        } else {
            revision
        };

        if let Some(layer) = layer {
            check_cancelled()?;
            let repository_id = {
                let repository_service = remote
                    .repository()
                    .await
                    .forward::<CloneError>("Failed to resolve given layer repository")?;
                let response = repository_service
                    .query(None, Some(layer.repository.as_str()))
                    .await
                    .forward::<CloneError>("Failed to resolve given layer repository")?;
                response.id
            };
            lore_info!(
                "Resolved layer repository: {} -> {}",
                layer.repository,
                repository_id
            );

            lore_info!("Resolving layer revisions");
            let layer_repository = repository.to_layer_context(repository_id).await;
            let layer_latest = layer::latest_revision(layer_repository.clone(), branch_id)
                .await
                .forward::<CloneError>("Failed to get layer latest revision")?;
            let state_target = state::State::deserialize(repository.clone(), revision)
                .await
                .forward::<CloneError>("Failed to load revision state")?;
            let (layer_revision, main_revision) = layer::find_revision_match(
                repository.clone(),
                layer_repository.clone(),
                branch_id,
                state_target.clone(),
                layer_latest,
                layer.metadata.as_deref(),
            )
            .await
            .forward::<CloneError>("Unable to find a matching revision for layer")?;

            lore_debug!(
                "Layer {layer:?} found revision {layer_revision} matching main revision {main_revision}"
            );
            if main_revision != revision {
                revision = main_revision;
                lore_info!(
                    "Using main repository revision {revision} to match layer metadata {}",
                    layer.metadata.as_deref().unwrap_or_default()
                );
            }
        }
        refuse_on_held_state(repository, options, revision)?;

        check_cancelled()?;
        let (state, metadata) = tokio::join!(
            async {
                State::deserialize(repository.clone(), revision)
                    .await
                    .forward::<CloneError>("Failed to load revision state")
            },
            async {
                metadata::Metadata::deserialize(repository.clone(), branch.metadata)
                    .await
                    .forward::<CloneError>("Failed to load repository state from remote")
            }
        );
        Ok(ClonedRevision {
            revision,
            branch_id,
            branch,
            state: state?,
            metadata: metadata?,
        })
    }
}

/// Waits for `pruning`, the removal of lost registrations that cloning started, where it started
/// one. The removal is best effort: cloning does not report its outcome, a stop at a cancel
/// included.
async fn join_pruning(
    pruning: Option<tokio::task::JoinHandle<Result<u32, crate::instance::InstanceError>>>,
) {
    if let Some(pruning) = pruning {
        let _ = pruning.await;
    }
}

/// Stores the cloned branch `branch_id` in the local store. Where the store lacks the branch, it
/// swaps `branch_metadata` in as its metadata from none and claims `branch_name` for it unless
/// another branch holds the name or the mapping changes during the clone
/// ([`branch::claim_name_unless_held`]), failing where its read of the mapping fails. Metadata
/// another writer stored first is left as it is, with its name, and logged. A non-zero `revision`
/// is stored as the branch's latest, converged with the remote, and as its last sync, over the
/// local latest it reads, which counts as zero where it cannot be read. A cancelled read of the
/// local latest fails with `Cancelled`, and no latest is stored.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn store_cloned_branch(
    repository: Arc<RepositoryContext>,
    branch_id: crate::lore::BranchId,
    branch_name: String,
    branch_metadata: Hash,
    revision: Hash,
) -> impl Future<Output = Result<(), CloneError>> {
    async move {
        if !branch::exist_local(repository.clone(), branch_id).await {
            let held = branch::mutable_try_store(
                repository.clone(),
                branch::METADATA,
                branch_id,
                Hash::default(),
                branch_metadata,
            )
            .await
            .forward::<CloneError>("Failed to create local branch")?;
            if !held.is_zero() {
                lore_warn!(
                    "Another writer stored the metadata of the cloned branch {branch_id} first, so cloning leaves it"
                );
            } else if !branch::claim_name_unless_held(repository.clone(), &branch_name, branch_id)
                .await
                .forward::<CloneError>("Failed to create local branch")?
            {
                lore_warn!(
                    "The name {branch_name} names another branch or changed while cloning, so it doesn't name the cloned branch {branch_id}"
                );
            }
        }
        if !revision.is_zero() {
            let local_latest = absent_unless::<_, _, CloneError>(
                branch::load_latest(repository.clone(), branch_id).await,
                branch::BranchError::is_cancelled,
                "Failed to create local branch",
            )?
            .unwrap_or_default();
            branch::store_synced_latest(&repository, branch_id, local_latest, revision)
                .await
                .forward::<CloneError>("Failed to create local branch")?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct CloneContext {
    pub repository: Arc<RepositoryContext>,
    pub state: Arc<State>,
    pub operation: Arc<InstanceWriteOperationImpl>,
    pub options: Arc<CloneOptions>,
    pub stats: Arc<CloneStats>,
    /// Times of the files this clone writes, recorded once it has written them all.
    pub modified_times: Arc<state::RecordedModifiedTimes>,
}

/// What every file write of a clone shares ([`clone_file`]): the working tree's operation, the
/// options and the statistics, behind one pointer, so a write takes one reference rather than one
/// to each.
#[lore_macro::test_pub]
struct FileWriteContext {
    operation: Arc<InstanceWriteOperationImpl>,
    options: Arc<CloneOptions>,
    stats: Arc<CloneStats>,
}

impl FileWriteContext {
    /// The write context of `ctx`.
    fn of(ctx: &CloneContext) -> Arc<Self> {
        Arc::new(Self {
            operation: ctx.operation.clone(),
            options: ctx.options.clone(),
            stats: ctx.stats.clone(),
        })
    }
}

/// Refuses a clone of `revision` restricted to a dependency set onto a provider that holds its
/// state in a `State` ([`FilesystemProvider::holds_state`](crate::fs::filesystem_provider::FilesystemProvider::holds_state)),
/// which holds whole revisions. A bare clone, or one of an empty repository, writes no tree, so it
/// is refused nothing.
#[lore_macro::test_pub]
fn refuse_on_held_state(
    repository: &RepositoryContext,
    options: &CloneOptions,
    revision: Hash,
) -> Result<(), CloneError> {
    if options.bare
        || revision.is_zero()
        || options.root_files.is_empty()
        || !repository.file_system().holds_state()
    {
        return Ok(());
    }
    Err(hold::refused("restrict cloning to a dependency set").into())
}

/// The clone's outcome of `flushed`, its flush of the cloned repository's stores: the flush's
/// error for a clone that holds back its stores' background index writes
/// ([`crate::interface::LoreGlobalArgs::no_background_flush`]), and `Ok`, after a warning, for
/// any other clone.
#[lore_macro::test_pub]
fn clone_flush_result(
    flushed: Result<(), crate::repository::RepositoryError>,
    held_back: bool,
) -> Result<(), CloneError> {
    match flushed {
        Err(err) if held_back => {
            Err(err).forward::<CloneError>("flushing the cloned repository's stores")
        }
        Err(err) => {
            lore_warn!("Failed to flush the cloned repository's stores: {err}");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Hands a provider that holds its state in a `State` ([`InstanceReadOperationImpl::holds_state`])
/// `ctx.state` to hold ([`InstanceWriteOperationImpl::hold_state`]) instead of walking a tree that does
/// not exist, then starts the background prefetch that `ctx.options` asks for and returns without
/// waiting for it, answering whether it held. The provider loads whatever the prefetch has not
/// yet warmed on demand.
///
/// A bare clone, or one of an empty repository, hands it nothing, as either writes no tree, and
/// so does a dry run.
///
/// [`InstanceReadOperationImpl::holds_state`]: crate::fs::filesystem_provider::InstanceReadOperationImpl::holds_state
#[lore_macro::test_pub]
async fn clone_materialize_hold(ctx: &CloneContext) -> Result<bool, CloneError> {
    if ctx.options.bare || ctx.state.revision().is_zero() {
        return Ok(false);
    }
    if execution_context().globals().dry_run() {
        return Ok(false);
    }
    ctx.operation
        .hold_state(
            ctx.repository.clone(),
            ctx.state.clone(),
            HoldOptions::default(),
        )
        .await
        .forward::<CloneError>("Holding the cloned revision")?;
    let plan = prefetch::plan(ctx.options.tree_prefetch, ctx.options.prefetch.as_deref()).await;
    if !plan.is_empty() {
        ctx.operation.start_prefetch(plan);
    }
    Ok(true)
}

/// Caches `state`'s own records, and with `file_metadata` its file metadata blocks, in a task of
/// its own ([`State::cache_fragments`]).
fn spawn_fragment_cache(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    file_metadata: bool,
) -> tokio::task::JoinHandle<Result<(), crate::state::StateError>> {
    let repository = repository.clone();
    let state = state.clone();
    lore_spawn!(async move { state.cache_fragments(repository, file_metadata).await })
}

/// Clones onto a provider that holds its state in a `State`: [`clone_materialize_hold`], then,
/// where it held, caches the state's records ([`spawn_fragment_cache`]), so the state reads and
/// commits offline, and reads the held ignore file into the store meanwhile
/// ([`InstanceWriteOperationImpl::warm_held_ignore_file`]). Answers the caching task.
#[lore_macro::test_pub]
async fn clone_onto_held_state(
    ctx: &CloneContext,
) -> Result<Option<tokio::task::JoinHandle<Result<(), crate::state::StateError>>>, CloneError> {
    if !clone_materialize_hold(ctx).await? {
        return Ok(None);
    }
    let cache_task =
        spawn_fragment_cache(&ctx.repository, &ctx.state, ctx.options.cache_file_metadata);
    ctx.operation.warm_held_ignore_file().await;
    Ok(Some(cache_task))
}

/// Materializes `revision` in the working tree and records it, and `branch_id`, as the instance's
/// current state, which it records whether or not materializing succeeded, unless a cancel or a
/// failure ends it before it holds the state or opens its session with the remote. A failure to
/// materialize is reported ahead of a failure to record the state.
async fn clone_materialize(
    ctx: CloneContext,
    remote: Arc<lore_transport::Connection>,
    revision: Hash,
    branch_id: crate::lore::BranchId,
) -> Result<(), CloneError> {
    let CloneContext {
        repository,
        state,
        options,
        stats,
        ..
    } = ctx.clone();
    let mut clone_result = Ok(());
    let mut cache_task = None;

    if ctx.operation.holds_state() {
        cache_task = clone_onto_held_state(&ctx).await?;
    } else if !options.bare && !revision.is_zero() {
        lore_info!("Pull state {revision}");
        check_cancelled()?;
        let correlation_id = execution_context().globals().correlation_id.to_string();
        let _storage = remote
            .session(repository.id, &correlation_id)
            .await
            .forward::<CloneError>("Failed to load repository state from remote")?;

        let _ticker = ProgressTicker::start(
            stats.clone(),
            time::Duration::from_millis(100),
            CloneStats::send_progress_event,
        );

        cache_task = Some(spawn_fragment_cache(
            &repository,
            &state,
            options.cache_file_metadata,
        ));

        clone_result = clone_in_path(ctx).await;
    }

    stats.send_progress();

    if let Some(task) = cache_task {
        let cached = task.await;
        if options.cache_file_metadata {
            clone_result = clone_result.and_then(|()| {
                cached
                    .internal("Caching the cloned state")?
                    .forward("Failed to cache file metadata for working offline")
            });
        }
    }
    clone_result = clone_result.and_then(|()| check_cancelled().map_err(CloneError::from));

    let _tail = no_cancel();
    let anchor_result = async {
        crate::instance::store_current_anchor_branch(&repository, branch_id).await?;
        crate::instance::store_current_anchor(&repository, revision).await
    }
    .await
    .forward::<CloneError>("Failed to write current state anchor to repository");

    clone_result.and(anchor_result)
}

/// Writes the files of `ctx.state` to the working tree: the whole tree the view keeps with the
/// directory walkers ([`walkers::clone_walking`]), or, when cloning with root files, the files
/// they depend on, discovering them in one task and writing them in another.
///
/// File writes continue after an individual failure, except one with `Cancelled`, after which no
/// more writes start. The first write failure takes precedence over a discovery failure;
/// structural metadata errors still stop discovery.
#[lore_macro::test_pub]
async fn clone_in_path(ctx: CloneContext) -> Result<(), CloneError> {
    if ctx.options.root_files.is_empty() {
        return walkers::clone_walking(ctx).await;
    }
    let (file_tx, file_rx) = mpsc::channel(DEFAULT_WORK_CHANNEL_CAPACITY);
    let producer = lore_spawn!(discover_dependencies(ctx.clone(), file_tx));
    let consumer = lore_spawn!(clone_execute(file_rx, ctx));

    let (producer_result, consumer_result) = tokio::join!(producer, consumer);
    let producer_result = producer_result.internal("Recursion task failed")?;
    let consumer_result = consumer_result.internal("Recursion task failed")?;
    consumer_result?;
    producer_result?;

    Ok(())
}

/// Discovers the files `ctx.options.root_files` depend on, and sends them to `file_tx`
/// ([`walk_dependencies`]). Marks discovery complete in `ctx.stats` once that ends, however it
/// ends, and only then drops `file_tx`, so the writers see discovery complete before the channel
/// closes.
#[lore_macro::test_pub]
async fn discover_dependencies(
    ctx: CloneContext,
    file_tx: mpsc::Sender<CloneWorkItem>,
) -> Result<(), CloneError> {
    let stats = ctx.stats.clone();
    let walked = walk_dependencies(ctx, file_tx.clone()).await;
    #[cfg(feature = "test-util")]
    crate::test_util::discovery_step(crate::test_util::DiscoveryStep::Walked).await;
    stats.discovery.complete.store(true, Ordering::Relaxed);
    // Send a progress event immediately when discovery finishes,
    // ensuring at least one progress event has discoveryComplete=true
    stats.send_progress();
    drop(file_tx);
    walked
}

/// Walks the dependencies of `ctx.options.root_files`, sending each file the view keeps to
/// `file_tx`. Resolves the root files at the syscall pool's top priority, as the walk loads every
/// block ([`block_discover_task`]). Returns once every task of the walk has ended, each after the
/// item it holds: a load, a send to `file_tx`, or a create of a dependency's parent directory.
async fn walk_dependencies(
    ctx: CloneContext,
    file_tx: mpsc::Sender<CloneWorkItem>,
) -> Result<(), CloneError> {
    // Dependency discovery mode, which leaves what lies outside the set absent.
    let options = ctx.options.clone();
    let roots = lore_io::top_priority(dependency::resolve::resolve_root_nodes(
        &ctx.repository,
        &ctx.state,
        &options.root_files,
    ))
    .await
    .forward::<CloneError>("Resolving the root files")?;

    for (_, repository_path) in &roots {
        let parent = repository_path.parent_path();
        if !parent.is_empty() {
            ctx.operation
                .create_dir_all(&parent)
                .await
                .forward::<CloneError>("Failed to root path parent directory")?;
        }
    }

    let context = Arc::new(DependencyDiscoverContext {
        tags: options.dependency_tags.clone().into(),
        recursive: options.dependency_recursive,
        depth_limit: options.dependency_depth_limit,
        visited: DashSet::new(),
    });
    let dispatcher = Arc::new(BlockDiscoverDispatcher::new(
        ctx.repository,
        ctx.state,
        Walk::Dependency(DependencySink {
            operation: ctx.operation,
            stats: ctx.stats,
            file_tx,
            context: context.clone(),
            cancellation: CancellationCheck::current(),
        }),
    ));
    for (node_id, repository_path) in roots {
        context.visited.insert(node_id);
        dispatcher.dispatch(BlockDiscoverItem {
            node_id,
            expected_parent: INVALID_NODE,
            repository_path,
            // Dependency mode asks about a whole path, not a walk step.
            states: FilterStates::ROOT,
            follow_deps: true,
            depth: 0,
            cycle: SiblingCycleGuard::new(INVALID_NODE),
        });
    }

    event::LoreEvent::DependencyResolveEnd(dependency::LoreDependencyResolveEndEventData {
        resolved_count: context.visited.len() as u64,
    })
    .send();

    dispatcher.join().await
}

/// What a tree warm-up walked.
#[derive(Clone, Copy, Debug, Default)]
pub struct WarmedTree {
    /// Directories the view keeps, entered or not.
    pub directories: u64,
    /// Node blocks loaded, each with its name table.
    pub blocks: u64,
}

/// Loads, with its name table and through the block loads a listing makes, every node block holding
/// entries of a directory the view keeps fewer than `levels` levels below the root, the root
/// included; linked trees are not entered. `u32::MAX` walks the whole view and zero loads nothing.
/// The per-block discovery walk does the walking, one task per block and at most
/// [`WARM_BLOCK_LOADS`] blocks loading at a time. Its loads are a listing's: at demand priority,
/// and each block taken into the state's ring of recently loaded blocks, where a warm-up of more
/// blocks than the ring holds displaces blocks demand reads loaded. The walk shuts down once `stop` answers true,
/// reading nothing where it does at the start, and when its future is dropped
/// ([`BlockDiscoverDispatcher::shut_down`]). It returns once every load it started has ended; the
/// loads of a dropped walk end after it.
pub async fn warm_tree(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    levels: u32,
    stop: prefetch::StopWhen,
) -> Result<WarmedTree, CloneError> {
    warm_walk(repository, state, levels, stop, None, Vec::new()).await
}

/// Walks the whole view of `state`'s tree as [`warm_tree`] does, the tree of each link it
/// reaches, and the tree each of `layers` mounts at its current revision where `state` holds
/// nothing at the layer's path, as a mount serves it. It hands each file the view keeps to
/// `files`, in no order. A link or layer whose tree it cannot load, and a directory some of
/// whose entries it cannot read, in any of these trees, is handed on as failed, and the walk
/// goes on. The walk waits while `files` is full, and shuts down once its receiver is gone or
/// `stop` answers true. It returns once every load it started has ended.
///
/// # Errors
///
/// [`CloneError`] where the root of `state`'s tree cannot be read.
pub async fn walk_files(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    layers: Vec<Layer>,
    stop: prefetch::StopWhen,
    files: mpsc::Sender<Walked>,
) -> Result<WarmedTree, CloneError> {
    warm_walk(repository, state, u32::MAX, stop, Some(files), layers).await
}

async fn warm_walk(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    levels: u32,
    stop: prefetch::StopWhen,
    files: Option<mpsc::Sender<Walked>>,
    layers: Vec<Layer>,
) -> Result<WarmedTree, CloneError> {
    let warm = Arc::new(WarmUp {
        levels,
        loads: Semaphore::new(WARM_BLOCK_LOADS),
        stop,
        blocks: AtomicU64::new(0),
        directories: AtomicU64::new(0),
        files,
    });
    let dispatcher = Arc::new(BlockDiscoverDispatcher::new(
        repository.clone(),
        state.clone(),
        Walk::Warm(warm.clone()),
    ));
    let _shut_down = ShutDownOnDrop(dispatcher.clone());
    if levels > 0 && !dispatcher.stopped() {
        let root = state
            .node(repository, ROOT_NODE)
            .await
            .forward::<CloneError>("Failed to deserialize revision state node block")?;
        // Each layer and the root are counted before any task of the walk starts, so the count
        // of pending items does not reach zero, which closes the walk's queues, while one is
        // still to be entered.
        dispatcher
            .inner
            .pending
            .fetch_add(layers.len(), Ordering::AcqRel);
        if let Some(first_child) = root.child() {
            dispatcher.dispatch(BlockDiscoverItem::children(
                first_child,
                ROOT_NODE,
                RelativePath::new(),
                FilterStates::ROOT,
                0,
            ));
        }
        for layer in layers {
            let path = RelativePath::new_from_initial_path(&layer.target_path).unwrap_or_default();
            warm_enter_mounted(&dispatcher, &warm, path, move |walk, warm| async move {
                warm_discover_layer(&walk, warm, &layer).await
            });
        }
    }
    dispatcher.join().await?;
    Ok(WarmedTree {
        directories: warm.directories.load(Ordering::Relaxed),
        blocks: warm.blocks.load(Ordering::Relaxed),
    })
}

/// Starts the walk of the tree the link `node` at `link_path` mounts ([`warm_discover_link`]), in
/// a task the walk of `dispatcher` joins, and hands a linked tree that cannot be loaded on as
/// failed at `link_path`. It starts none for a warm-up that hands no files on, for a walk that
/// has stopped, or for a link the repository may not read.
fn warm_enter_link(
    dispatcher: &Arc<BlockDiscoverDispatcher>,
    warm: &Arc<WarmUp>,
    node: Node,
    link_path: RelativePath,
) {
    if warm.files.is_none()
        || dispatcher.is_shutdown()
        || !dispatcher
            .repository
            .can_read_link(node.linked_node().repository)
    {
        return;
    }
    dispatcher.inner.pending.fetch_add(1, Ordering::AcqRel);
    let mounted_at = link_path.clone();
    warm_enter_mounted(dispatcher, warm, mounted_at, move |walk, warm| async move {
        warm_discover_link(&walk, warm, node, link_path).await
    });
}

/// Runs `enter`, the walk of a tree mounted at `path`, in a task the walk of `dispatcher` joins,
/// and hands a tree that cannot be loaded on as failed at `path`. The caller has counted
/// the task among the walk's pending items.
fn warm_enter_mounted<Enter, Entering>(
    dispatcher: &Arc<BlockDiscoverDispatcher>,
    warm: &Arc<WarmUp>,
    path: RelativePath,
    enter: Enter,
) where
    Enter: FnOnce(Arc<BlockDiscoverDispatcher>, Arc<WarmUp>) -> Entering + Send + 'static,
    Entering: Future<Output = Result<(), CloneError>> + Send,
{
    let mut tasks = dispatcher.tasks.lock();
    let dispatcher = Arc::clone(dispatcher);
    let warm = warm.clone();
    lore_spawn!(tasks, async move {
        let walked = enter(dispatcher.clone(), warm.clone()).await;
        if let Err(error) = walked
            && let Some(failures) = &warm.files
        {
            dispatcher.hand_on_failure(failures, path, error).await;
        }
        dispatcher.item_complete();
    });
}

/// Walks the tree the link `node` at `link_path` mounts for the warm-up `warm`, as part of the
/// walk `parent` belongs to: stopped with it, and counted with it. The load of the linked
/// revision takes one of the warm-up's load permits, as a block's does, so that a tree of many
/// links loads no more of them at once than node blocks. A walk that shut down while the load
/// waited for its permit walks nothing.
///
/// # Errors
///
/// [`CloneError`] where the linked tree cannot be loaded, as where the link's remote cannot be
/// reached and the store does not hold it. A failure further into the linked tree is handed on
/// as one in the parent's tree is. A link the repository may not read is not walked at all.
async fn warm_discover_link(
    parent: &Arc<BlockDiscoverDispatcher>,
    warm: Arc<WarmUp>,
    node: Node,
    link_path: RelativePath,
) -> Result<(), CloneError> {
    let link = node.linked_node();
    let (linked_repository, link_state) = {
        let Ok(_load) = warm.loads.acquire().await else {
            return Ok(());
        };
        let linked_repository = parent.repository.to_link_context(link.repository).await;
        let link_state = State::deserialize(linked_repository.clone(), link.revision)
            .await
            .forward::<CloneError>("Failed to load the revision state a link mounts")?;
        (linked_repository, link_state)
    };
    warm_discover_mounted(
        parent,
        warm,
        linked_repository,
        link_state,
        link.node,
        link_path,
    )
    .await
}

/// Walks the tree `layer` mounts for the warm-up `warm`, as [`warm_discover_link`] walks a
/// link's. A layer whose path the walked revision holds, or the view excludes, is not walked.
///
/// # Errors
///
/// [`CloneError`] where the layer's tree cannot be loaded.
async fn warm_discover_layer(
    parent: &Arc<BlockDiscoverDispatcher>,
    warm: Arc<WarmUp>,
    layer: &Layer,
) -> Result<(), CloneError> {
    let mount = {
        let Ok(_load) = warm.loads.acquire().await else {
            return Ok(());
        };
        layer_mount(&parent.repository, Some(&parent.state), layer)
            .await
            .forward::<CloneError>("Failed to load the revision state a layer mounts")?
    };
    let Some(mount) = mount else {
        return Ok(());
    };
    if parent
        .repository
        .filter
        .excludes_tree(&mount.path, true, FilterMode::View)
    {
        return Ok(());
    }
    warm_discover_mounted(
        parent,
        warm,
        mount.repository,
        mount.state,
        mount.source,
        mount.path,
    )
    .await
}

/// Walks the tree below node `source` of `state`, of `repository`, mounted at `path`, for the
/// warm-up `warm`, as part of the walk `parent` belongs to, and returns once that tree is
/// walked. The load of `source` takes one of the warm-up's load permits.
async fn warm_discover_mounted(
    parent: &Arc<BlockDiscoverDispatcher>,
    warm: Arc<WarmUp>,
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    source: NodeID,
    path: RelativePath,
) -> Result<(), CloneError> {
    let root_node = {
        let Ok(_load) = warm.loads.acquire().await else {
            return Ok(());
        };
        state
            .node(repository.clone(), source)
            .await
            .forward::<CloneError>("Failed to deserialize revision state node block")?
    };
    warm.directories.fetch_add(1, Ordering::Relaxed);
    let Some(first_child) = root_node.child() else {
        return Ok(());
    };
    let states = repository.filter.exclusion_states(&path);
    let dispatcher = Arc::new(BlockDiscoverDispatcher::below(
        parent,
        repository,
        state,
        Walk::Warm(warm),
    ));
    dispatcher.dispatch(BlockDiscoverItem::children(
        first_child,
        source,
        path,
        states,
        0,
    ));
    dispatcher.join().await
}

/// Writes each file `rx` hands over ([`clone_file`]), at most as many at once as
/// [`CloneStats::file_inflight`] holds permits, and stores the modified times of the files written
/// once every write has ended. A failed write does not stop the others; the first failure is
/// answered. Once it finds a write failed with `Cancelled`, or the call it serves cancelled, as it
/// takes the next file, it writes no more files: it drops that one, closes `rx` and waits for the
/// writes in flight, and a cancel of the call fails it with `Cancelled` where no write failed
/// first. The modified times are stored in a stretch that takes no cancel.
pub async fn clone_execute(
    mut rx: mpsc::Receiver<CloneWorkItem>,
    ctx: CloneContext,
) -> Result<(), CloneError> {
    // A missing fragment must not prevent later files from being attempted. Keep the
    // first failure for the terminal result while reporting each failed attempt.
    let mut failure = None;
    let mut tasks: JoinSet<Result<Option<state::ModifiedTimeEntry>, CloneError>> = JoinSet::new();
    let repository = ctx.repository.clone();
    let stats = ctx.stats.clone();
    // Permit cap grows monotonically with queue depth; unused permits cost nothing. Starts from whatever caller configured (default CLONE_FILE_DISCOVERY).
    let mut current_permits = stats.file_inflight.available_permits();
    // Each `clone_file` returns its modified-time entry, where it has one, and they are collected
    // as the JoinSet drains.
    let modified_times = ctx.modified_times.clone();
    let writes = FileWriteContext::of(&ctx);
    let cancellation = CancellationCheck::current();

    while let Some(item) = rx.recv().await {
        let mut cancelled = false;
        while let Some(result) = tasks.try_join_next() {
            cancelled |= record_write(result, &modified_times, &mut failure);
        }
        if let Err(call_cancelled) = cancellation.check() {
            failure.get_or_insert(call_cancelled.into());
            cancelled = true;
        }
        if cancelled {
            rx.close();
            break;
        }
        // Target = queue backlog + headroom so the next recv never stalls on acquire; jump to max once discovery is done and no more items will arrive.
        let target = if stats.discovery.complete.load(Ordering::Relaxed) {
            CLONE_FILE_MAX
        } else {
            // +1 accounts for the item we just received.
            (rx.len() + 1 + CLONE_FILE_DISCOVERY).clamp(CLONE_FILE_DISCOVERY, CLONE_FILE_MAX)
        };
        if target > current_permits {
            stats.file_inflight.add_permits(target - current_permits);
            current_permits = target;
        }

        // Acquire permit before spawning to provide backpressure to the channel.
        // When all permits are held, this blocks the loop and stops draining the
        // channel, allowing it to fill up and apply backpressure to the producer.
        let permit = Arc::clone(&stats.file_inflight)
            .acquire_owned()
            .await
            .expect("file_inflight semaphore closed unexpectedly");

        lore_spawn!(
            tasks,
            clone_file(
                writes.clone(),
                item.repository,
                item.node,
                item.repository_path,
                permit
            )
        );
    }

    while let Some(result) = tasks.join_next().await {
        record_write(result, &modified_times, &mut failure);
    }

    {
        let _recording = no_cancel();
        modified_times.store(repository.clone()).await;
    }

    if let Some(err) = failure {
        Err(err)
    } else {
        Ok(())
    }
}

/// Records the outcome of a write task: its modified-time entry in `modified_times`, or its
/// failure ([`keep_failure`]). A task that panicked or was aborted fails with an internal error.
/// Answers whether the write failed with `Cancelled`.
#[lore_macro::test_pub]
fn record_write(
    joined: Result<Result<Option<state::ModifiedTimeEntry>, CloneError>, tokio::task::JoinError>,
    modified_times: &state::RecordedModifiedTimes,
    failure: &mut Option<CloneError>,
) -> bool {
    match joined
        .map_err(|err| CloneError::internal_with_context(err, "A write task failed"))
        .and_then(|written| written)
    {
        Ok(Some(entry)) => {
            modified_times.push(entry);
            false
        }
        Ok(None) => false,
        Err(err) => keep_failure(err, failure),
    }
}

/// Records the failure of a task of [`clone_node`] ([`keep_failure`]). A task that panicked or was
/// aborted fails with an internal error.
fn record_task(
    joined: Result<Result<(), CloneError>, tokio::task::JoinError>,
    failure: &mut Option<CloneError>,
) {
    if let Err(err) = joined
        .map_err(|err| CloneError::internal_with_context(err, "Recursion task failed"))
        .and_then(|done| done)
    {
        keep_failure(err, failure);
    }
}

/// Keeps `err` in `failure` where none came first, and logs it as a warning unless it is
/// `Cancelled`, so each failed attempt is named while the first failure is the answer. Answers
/// whether `err` is `Cancelled`.
fn keep_failure(err: CloneError, failure: &mut Option<CloneError>) -> bool {
    let cancelled = err.is_cancelled();
    if !cancelled {
        lore_warn!(
            "Cloning could not materialize content: {err}\n{}",
            err.trace()
        );
    }
    failure.get_or_insert(err);
    cancelled
}

/// Clones what the directory `node` at `repository_path` holds, where the directory stands.
/// `states` is the view filter's verdict for `repository_path`, which each child steps from rather
/// than folding its whole path. A child directory is created for itself only where the view keeps
/// it, and the revision holds it empty or the view names it ([`filter::Filter::creates_directory`]); any
/// other is created as the parent of what is written below it. An entry of the directory that
/// cannot be read, or a cancel of the call, ends the walk before the next entry. The answer comes
/// once every task the walk spawned has ended: the entry that cannot be read where there is one,
/// and otherwise the first failure.
#[lore_macro::test_pub]
pub(crate) async fn clone_node(
    ctx: CloneContext,
    storage: Arc<lore_transport::StorageSession>,
    repository_path: RelativePath,
    node: NodeID,
    states: FilterStates,
) -> Result<(), CloneError> {
    let repository = ctx.repository.clone();
    let state = ctx.state.clone();

    // A missing fragment must not prevent later files from being attempted. Keep the
    // first failure for the terminal result while reporting each failed attempt.
    let mut failure = None;
    let mut tasks = JoinSet::new();
    let mut writes = None;

    let mut children =
        StateNodeChildrenWithNameIterator::new(state.clone(), repository.clone(), node)
            .await
            .forward::<CloneError>("Failed to deserialize revision state node block")?;
    let cancellation = CancellationCheck::current();
    loop {
        if let Err(cancelled) = cancellation.check() {
            failure.get_or_insert(cancelled.into());
            break;
        }
        let (child_id, child_node, child_name) = match children
            .next()
            .await
            .forward::<CloneError>("Failed to deserialize revision state node block")
        {
            Ok(Some(child)) => child,
            Ok(None) => break,
            Err(err) => {
                failure = Some(err);
                break;
            }
        };
        if child_name.is_empty() {
            failure = Some(CloneError::internal("Failed to deserialize node name"));
            break;
        }
        // Takes the name by value so its block read lock ends here, rather than reaching the
        // clone of the child below (see NodeNameLock docs).
        let child_repository_path = repository_path.join(child_name);

        let (child_states, excluded) = repository.filter.child_emit_excludes(
            states,
            &child_repository_path,
            child_node.is_directory_or_link(),
            FilterMode::View,
        );
        if !excluded {
            if child_node.is_file() {
                spawn_clone_file(
                    &mut tasks,
                    writes
                        .get_or_insert_with(|| FileWriteContext::of(&ctx))
                        .clone(),
                    repository.clone(),
                    ctx.modified_times.clone(),
                    child_node,
                    child_repository_path,
                )
                .await;
            } else if child_node.is_link() {
                spawn_clone_link(
                    &mut tasks,
                    ctx.clone(),
                    child_node,
                    child_repository_path,
                    MountStates {
                        parent: states,
                        mount: child_states,
                    },
                );
            } else if child_node.is_directory() {
                let creates = repository.filter.creates_child_directory(
                    states,
                    child_states,
                    &child_repository_path,
                    child_node.child().is_none(),
                );
                let result = if child_node.child().is_none() {
                    if creates {
                        ensure_directory(
                            &child_repository_path,
                            &ctx.operation,
                            &ctx.stats,
                            execution_context().globals().dry_run(),
                        )
                        .await
                    } else {
                        Ok(())
                    }
                } else if creates
                    // Boxed: only a directory the view names and that holds entries takes it.
                    && let Err(error) = Box::pin(ensure_directory(
                        &child_repository_path,
                        &ctx.operation,
                        &ctx.stats,
                        execution_context().globals().dry_run(),
                    ))
                    .await
                {
                    Err(error)
                } else {
                    spawn_clone_directory(
                        &mut tasks,
                        ctx.clone(),
                        storage.clone(),
                        child_id,
                        child_repository_path,
                        child_states,
                    )
                    .await
                };
                if let Err(err) = result {
                    keep_failure(err, &mut failure);
                }
            }
        }

        while let Some(result) = tasks.try_join_next() {
            record_task(result, &mut failure);
        }
    }

    while let Some(result) = tasks.join_next().await {
        record_task(result, &mut failure);
    }

    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn clone_child_node(
    ctx: CloneContext,
    storage: Arc<lore_transport::StorageSession>,
    repository_path: RelativePath,
    node: NodeID,
    states: FilterStates,
) -> Pin<Box<dyn Future<Output = Result<(), CloneError>> + Send>> {
    Box::pin(clone_node(ctx, storage, repository_path, node, states))
}

/// Creates `directory` and its ancestors, and records it in `stats`, so a later call for it makes
/// no syscall. A call while another creates the directory waits for that create and answers its
/// result ([`CloneStats::creating_parents`]); a race only repeats an idempotent create. With
/// `dry_run` it lists each of them not listed yet, outermost first, and creates nothing.
#[lore_macro::test_pub]
async fn ensure_directory(
    directory: &RelativePath,
    operation: &Arc<InstanceWriteOperationImpl>,
    stats: &CloneStats,
    dry_run: bool,
) -> Result<(), CloneError> {
    if directory.is_empty() {
        return Ok(());
    }
    // Hash the path's own bytes without allocation; case variants on Windows at worst trigger a redundant idempotent create_dir_all.
    let directory_hash = hash_string_bytes(directory.as_str().as_bytes());
    if stats.created_parents.contains(&directory_hash) {
        return Ok(());
    }
    if dry_run {
        list_directories(directory, stats);
        return Ok(());
    }
    // The shard lock is held to look up or insert the create alone, never across an await.
    #[allow(clippy::disallowed_methods)]
    let creation = stats
        .creating_parents
        .entry(directory_hash)
        .or_default()
        .clone();
    let created = creation
        .get_or_init(|| create_directory(directory, operation))
        .await
        .clone();
    if created.is_ok() {
        stats.created_parents.insert(directory_hash);
    }
    stats
        .creating_parents
        .remove_if(&directory_hash, |_, held| Arc::ptr_eq(held, &creation));
    created
}

/// Creates `directory` and its ancestors. A directory that exists but cannot be created over, such
/// as the clone root on a container bind mount, a drive root or a share with an access list, counts
/// as created. The check after a failed create is a cold path and boxed, so the future holds the
/// create alone.
async fn create_directory(
    directory: &RelativePath,
    operation: &Arc<InstanceWriteOperationImpl>,
) -> Result<(), CloneError> {
    if let Err(err) = operation.create_dir_all(directory).await
        && !Box::pin(operation.file_info(directory))
            .await
            .is_ok_and(|info| info.is_dir())
    {
        return Err(CloneError::internal_with_context(
            err,
            &format!("Failed to create directory {directory}"),
        ));
    }
    Ok(())
}

/// Lists `directory` and each ancestor a dry run has not listed yet, outermost first, recording
/// each in `stats` as [`ensure_directory`] records one it creates.
#[cold]
fn list_directories(directory: &RelativePath, stats: &CloneStats) {
    let mut unlisted = Vec::new();
    let mut path = directory.as_str();
    while !path.is_empty()
        && stats
            .created_parents
            .insert(hash_string_bytes(path.as_bytes()))
    {
        unlisted.push(path);
        path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    for path in unlisted.into_iter().rev() {
        lore_info!("{}", path);
    }
}

/// Whether the file `node` is stored as more than one fragment: its content is larger than
/// [`lore_base::types::FRAGMENT_SIZE_THRESHOLD`].
fn spans_fragments(node: &Node) -> bool {
    node.size > lore_base::types::FRAGMENT_SIZE_THRESHOLD as u64
}

/// Writes `node` to `repository_path` of `repository`, or retains the file there when it holds the
/// node, with what every write of the clone shares, `writes`.
///
/// Returns the modified time entry of a file written, or retained with a time older than the
/// operation's clock floor ([`InstanceReadOperationImpl::clock_floor`]), which a comparison reads before
/// reading the file; `None`
/// for any other retained file, one a dry run would write, or one `ignore_existing` leaves in
/// place. Counts the file as in flight, and holds `permit`, until it is done. The write of a file
/// stored as more than one fragment ([`spans_fragments`]), from its create through its reads from
/// the store, its writes and the stat after them, to the setting of its executable bit, takes at
/// least the syscall pool's high priority ([`lore_io::high_priority`]), which lifts its writes. Its
/// checks of the file already at the path, and [`ensure_directory`]'s creation of the directory it
/// goes in, which other files share, keep the default priorities. A cancelled comparison with the
/// file already at the path fails the write with `Cancelled` and leaves the file as it is. Not an
/// `async fn`, which would hold a second copy of its arguments.
///
/// [`InstanceReadOperationImpl::clock_floor`]: crate::fs::filesystem_provider::InstanceReadOperationImpl::clock_floor
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn clone_file(
    writes: Arc<FileWriteContext>,
    repository: Arc<RepositoryContext>,
    node: Node,
    repository_path: RelativePath,
    permit: OwnedSemaphorePermit,
) -> impl Future<Output = Result<Option<state::ModifiedTimeEntry>, CloneError>> {
    writes
        .stats
        .complete
        .file_count
        .fetch_add(1, Ordering::Relaxed);
    writes
        .stats
        .file_inflight_count
        .fetch_add(1, Ordering::Relaxed);
    let inflight = writes.clone();

    async move {
        let FileWriteContext {
            operation,
            options,
            stats,
        } = &*writes;
        let context = execution_context();
        let call = context.globals();
        let force = call.force();
        let file_info = operation.file_info(&repository_path).await;
        if let Ok(file_info) = file_info
            && file_info.exists()
        {
            if options.ignore_existing {
                lore_trace!("Ignore existing file {}", repository_path);
                return Ok(None);
            }

            // Check if the existing file matches what we will realize from state. Only an
            // established match retains the file: a file that cannot be read settles nothing, and
            // keeping it would leave content nobody compared standing in for the node.
            let matches_node = match file_modification(
                repository.clone(),
                &node,
                file_info.mtime(),
                file_info.size(),
                &repository_path,
                force,
                operation,
                &lore_storage::ContentHashes::default(),
            )
            .await
            {
                Ok(modification) => matches!(
                    modification,
                    FileModification::UnmodifiedByMtime | FileModification::UnmodifiedByHash
                ),
                Err(err) if err.is_cancelled() => {
                    return Err(err)
                        .forward_any::<CloneError>("Comparing the file at the path to the node");
                }
                Err(_) => false,
            };
            if matches_node {
                // Existing file is identical, just use it
                match_node_executable::<CloneError>(operation, &repository_path, &node, &file_info)
                    .await?;

                lore_trace!("Retain {}", repository_path);
                stats.complete.file_retain.fetch_add(1, Ordering::Relaxed);
                stats.complete.file_complete.fetch_add(1, Ordering::Relaxed);
                let floor = operation.clock_floor(&repository).await;
                return Ok((file_info.mtime() < floor).then(|| {
                    state::file_modified_time_entry(
                        &repository,
                        &repository_path,
                        file_info.mtime(),
                    )
                }));
            }
            if !force {
                lore_error!(
                    "File already exist in file system and not identical {}",
                    repository_path
                );
                return Err(CloneError::internal(format!(
                    "File already exist in file system: {repository_path}"
                )));
            }
            if !call.dry_run() {
                let mut retry = util::fs::file_unlink_retry();

                while let Err(err) = operation.remove_recursive(&repository_path).await {
                    lore_trace!(
                        "Unable to unlink local directory {}: {} (attempt {} of {})",
                        repository_path,
                        err,
                        retry.counter() + 1,
                        retry.limit()
                    );
                    if !retry.wait().await {
                        return Err(CloneError::internal(format!(
                            "Failed to force delete existing file {repository_path}"
                        )));
                    }
                }
            }
            stats.complete.file_replace.fetch_add(1, Ordering::Relaxed);
            lore_trace!("Replace {}", repository_path);
        } else {
            lore_trace!("Create {}", repository_path);
        }

        ensure_directory(
            &repository_path.parent_path(),
            operation,
            stats,
            call.dry_run(),
        )
        .await?;
        if !call.dry_run() {
            let write = set_file_to_node::<CloneError>(
                operation,
                repository.clone(),
                &node,
                &repository_path,
            );
            let (fragment, file_info) = if spans_fragments(&node) {
                lore_io::high_priority(write).await?
            } else {
                write.await?
            };
            stats
                .complete
                .bytes_transferred
                .fetch_add(fragment.size_content, Ordering::Relaxed);

            // Returned rather than recorded here: the caller collects each entry in
            // `ctx.modified_times`, which is stored once after the clone, so no
            // `clone_file` task waits on a write of its own.
            stats.complete.file_complete.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(state::file_modified_time_entry(
                &repository,
                &repository_path,
                file_info.mtime(),
            )));
        }

        stats.complete.file_complete.fetch_add(1, Ordering::Relaxed);

        Ok(None)
    }
    .map(move |result| {
        inflight
            .stats
            .file_inflight_count
            .fetch_sub(1, Ordering::Relaxed);
        drop(permit);
        result
    })
}

/// Spawns [`clone_file`] once a file permit is free. The task records the file's modified time
/// in `modified_times` itself, as the tasks of `clone_node` return none.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn spawn_clone_file(
    tasks: &mut JoinSet<Result<(), CloneError>>,
    writes: Arc<FileWriteContext>,
    repository: Arc<RepositoryContext>,
    modified_times: Arc<state::RecordedModifiedTimes>,
    node: Node,
    repository_path: RelativePath,
) -> impl Future<Output = ()> + '_ {
    async move {
        let permit = Arc::clone(&writes.stats.file_inflight)
            .acquire_owned()
            .await
            .expect("file_inflight semaphore closed unexpectedly");
        lore_spawn!(
            tasks,
            clone_file(writes, repository, node, repository_path, permit).map(move |result| {
                match result {
                    Ok(Some(entry)) => {
                        modified_times.push(entry);
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(err) => Err(err),
                }
            })
        );
    }
}

/// Clones the tree the link `node` at `repository_path` mounts, where its remote can be reached. The
/// mount is created as [`MountStates::creates`] says.
fn spawn_clone_link(
    tasks: &mut JoinSet<Result<(), CloneError>>,
    ctx: CloneContext,
    node: Node,
    repository_path: RelativePath,
    mount_states: MountStates,
) {
    lore_spawn!(tasks, async move {
        let link = node.linked_node();
        let Some((linked_repository, link_storage)) = connect_link(&ctx.repository, &link).await
        else {
            return Ok(());
        };
        let (link_state, creates) =
            walkers::load_linked_tree(linked_repository.clone(), link.revision, link.node)
                .await
                .map(|(state, root)| {
                    let creates = mount_states.creates(&ctx.repository, &repository_path, &root);
                    (state, creates)
                })?;
        lore_info!("Clone link {} in {}", linked_repository.id, repository_path);
        if creates {
            let dry_run = execution_context().globals().dry_run();
            ensure_directory(&repository_path, &ctx.operation, &ctx.stats, dry_run).await?;
        }
        clone_child_node(
            CloneContext {
                repository: linked_repository,
                state: link_state,
                ..ctx
            },
            link_storage,
            repository_path,
            link.node,
            mount_states.mount,
        )
        .await
    });
}

/// The repository the link `link` of a tree of `repository` names, with a session of its remote,
/// where the remote can be reached and opens a session for it; `None` where it cannot, which
/// reads as having no access to the linked repository.
async fn connect_link(
    repository: &RepositoryContext,
    link: &NodeLink,
) -> Option<(Arc<RepositoryContext>, Arc<lore_transport::StorageSession>)> {
    lore_debug!("Resolve link {} node {}", link.repository, link.node);
    let linked_repository = repository.to_link_context(link.repository).await;
    let link_remote = linked_repository.remote().await.ok()?;
    let correlation_id = execution_context().globals().correlation_id.to_string();
    let Ok(session) = link_remote
        .session(linked_repository.id, &correlation_id)
        .await
    else {
        // TODO(mjansson): Differentiate between not authorized and other connection failures
        lore_debug!("Failed connecting to link remote storage, assume no access rights");
        return None;
    };
    Some((linked_repository, session))
}

/// Clones the directory `node` at `repository_path`, whose view verdict is `states`, as
/// [`clone_node`] describes.
async fn spawn_clone_directory(
    tasks: &mut JoinSet<Result<(), CloneError>>,
    ctx: CloneContext,
    storage: Arc<lore_transport::StorageSession>,
    node: NodeID,
    repository_path: RelativePath,
    states: FilterStates,
) -> Result<(), CloneError> {
    let stats = ctx.stats.clone();
    let inflight = stats
        .directory_inflight
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let future = async move {
        let result = clone_child_node(ctx, storage, repository_path, node, states).await;

        stats
            .directory_inflight
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);

        result
    };

    if inflight as usize > CLONE_DIRECTORY_MAX {
        future.await
    } else {
        lore_spawn!(tasks, future);
        Ok(())
    }
}

/*
static int
urc_repository_clone_module_in_path(urc_repository_t* repository, urc_state_t* state, uint32_t root_node,
                                    urc_path_t* local_path, urc_clone_context_t* context) {
    // TODO: This needs tracking and free on clone complete
    urc_clone_repository_context_t* repository_context = urc_calloc(1, sizeof(urc_clone_repository_context_t));
    repository_context->clone_context = context;
    repository_context->repository = repository;
    repository_context->state = state;

    urc_nametable_deserialize(repository->store, repository->id, state);

    urc_relative_path_t* relative_path = urc_relative_path_allocate();

    int err = urc_repository_clone_node(repository, state, root_node, local_path, relative_path, repository_context, 0);

    urc_relative_path_free(relative_path);

    return err;
}
*/
