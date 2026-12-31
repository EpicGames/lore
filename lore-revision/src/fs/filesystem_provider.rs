// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Core filesystem provider types for repository operations.
//!
//! This module defines the trait that separates operation context creation (freeze for SWFS)
//! from actual file operations (work against frozen snapshot), and the operations that read and
//! write the working tree.

use std::collections::HashSet;
use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::error::Cancelled;
use lore_base::error::FileNotFound;
use lore_base::error::InvalidArguments;
use lore_base::error::InvalidPath;
use lore_base::error::LocalModifications;
use lore_base::error::NotSupported;
use lore_base::error::Oversized;
use lore_base::error::WriteRequired;
use lore_base::types::Fragment;
use lore_base::types::PassThroughHashMap;
use lore_error_set::ErrorSet;
use lore_error_set::error_set;
use lore_error_set::prelude::*;
use lore_io::clone::Backend;
use lore_io::clone::Volume;

use crate::filter::FilterMode;
use crate::filter::FilterStates;
#[cfg(target_os = "linux")]
use crate::fs::fuse::operation::FuseDirectoryListing;
#[cfg(target_os = "linux")]
use crate::fs::fuse::operation::FuseOperation;
use crate::fs::os::OsDirectoryListing;
use crate::fs::os::OsOperation;
use crate::fs::swfs::filesystem::SwfsOperation;
use crate::fs::walk::CloneStats;
use crate::fs::walk::Progress;
use crate::fs::walk::TreeSize;
use crate::hash::hash_string;
use crate::infer::ConflictMarkers;
use crate::lore::Address;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore_debug;
use crate::lore_trace;
use crate::lore_warn;
use crate::node::Node;
use crate::node::NodeFileMode;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::state::ChangeStream;
use crate::state::FilesystemDiffStats;
use crate::state::LayerMountInfo;
use crate::state::LinkMountInfo;
use crate::state::NodeComparison;
use crate::state::NodeMapping;
use crate::state::RecordedModifiedTimes;
use crate::state::SerializedBlocks;
use crate::state::State;
use crate::util::path::RelativePath;
use crate::util::path::covering_paths;

#[error_set]
pub enum FsError {
    Cancelled,
    FileNotFound,
    InvalidArguments,
    InvalidPath,
    LocalModifications,
    NotSupported,
    WriteRequired,
}

impl From<std::io::Error> for FsError {
    fn from(value: std::io::Error) -> Self {
        FsError::internal(value.to_string())
    }
}

/// What a walk measured at a path, as returned by `InstanceReadOperationImpl::file_info`.
///
/// The repository tracks files and directories. Anything else the file system holds — a device, a
/// socket — answers as holding nothing, and a directory listing skips a link rather than
/// describing what it points at. A path named on its own is stat'd through a link, so one naming
/// a link answers for the target it resolves to, except on a virtual clone, which answers one as
/// holding nothing. Supporting links means giving them a variant of their own rather than widening
/// one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileInfo {
    /// The path holds nothing, which a path the walk skipped also answers.
    NotExist,
    /// A directory, which stores none of the size, time or mode a file does.
    Directory,
    /// A file, with what the walk measured of it.
    File {
        /// Whether the file carries the executable bit, `None` where the platform has no
        /// such bit to read. See [`FileInfo::mode`].
        executable: Option<bool>,
        /// File size in bytes.
        size: u64,
        /// Modification time as Unix timestamp in milliseconds.
        mtime: u64,
    },
    /// A symbolic link, carrying the kind of target observed when it was staged and the target
    /// text's byte length.
    Symlink {
        target_is_dir: bool,
        target_exists: bool,
        size: u64,
        mtime: u64,
    },
}

impl FileInfo {
    /// What `metadata` measured at a path, read as [`from_stat`](Self::from_stat) reads it.
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self::from_stat(&lore_io::Stat::from(metadata))
    }

    /// What `stat` measured at a path.
    pub fn from_stat(stat: &lore_io::Stat) -> Self {
        match stat.kind {
            lore_io::StatKind::Directory => FileInfo::Directory,
            lore_io::StatKind::Other => FileInfo::NotExist,
            lore_io::StatKind::File => FileInfo::File {
                executable: crate::util::fs::mode_executable_observed(stat.mode),
                size: stat.len,
                mtime: crate::util::fs::modified_millis(stat.modified),
            },
        }
    }

    pub fn from_node_and_mtime(node: &Node, mtime: u64) -> Self {
        if node.mode & NodeFileMode::SYMBOLIC_LINK != 0 {
            return FileInfo::Symlink {
                // The node's mode records no target kind: whether the link is written as a
                // directory or a file link is decided when it is written.
                target_is_dir: false,
                target_exists: true,
                size: node.size,
                mtime,
            };
        }
        FileInfo::File {
            executable: Some(node.mode & NodeFileMode::Executable == NodeFileMode::Executable),
            size: node.size,
            mtime,
        }
    }

    /// Whether the file system holds anything here that the repository tracks.
    pub fn exists(&self) -> bool {
        !matches!(self, FileInfo::NotExist)
    }

    pub fn is_file(&self) -> bool {
        matches!(self, FileInfo::File { .. } | FileInfo::Symlink { .. })
    }

    pub fn is_dir(&self) -> bool {
        matches!(self, FileInfo::Directory)
    }

    /// The size of a file, and zero for anything else, which stores none.
    pub fn size(&self) -> u64 {
        match self {
            FileInfo::File { size, .. } | FileInfo::Symlink { size, .. } => *size,
            _ => 0,
        }
    }

    /// The modification time of a file, and zero for anything else, which stores none.
    pub fn mtime(&self) -> u64 {
        match self {
            FileInfo::File { mtime, .. } | FileInfo::Symlink { mtime, .. } => *mtime,
            _ => 0,
        }
    }

    /// Whether a file carries the executable bit, `None` where the platform has no such bit to
    /// read and where the path holds no file to read it from.
    pub fn executable(&self) -> Option<bool> {
        match self {
            FileInfo::File { executable, .. } => *executable,
            _ => None,
        }
    }

    /// The mode to store on a node whose mode is `previous`, as
    /// [`crate::util::fs::mode_from_observed`] answers it for what was read off the
    /// metadata this describes.
    pub fn mode(&self, previous: u16) -> u16 {
        let mode = crate::util::fs::mode_from_observed(self.is_file(), self.executable(), previous);
        match self {
            // A symbolic link node never carries the executable bit, and no target-kind bit:
            // the flag alone marks the node, and the mode is never rebuilt from a link's own
            // permission bits.
            FileInfo::Symlink { .. } => {
                (mode & !NodeFileMode::SYMBOLIC_LINK_MASK & !NodeFileMode::Executable.bits())
                    | NodeFileMode::SYMBOLIC_LINK
            }
            _ => mode & !NodeFileMode::SYMBOLIC_LINK_MASK,
        }
    }

    /// Whether this carries a different mode from `previous`, which is a modification of the
    /// file in its own right.
    ///
    /// A platform with no executable bit to read answers no, since `previous` is then what
    /// [`Self::mode`] stores.
    pub fn mode_differs_from(&self, previous: u16) -> bool {
        crate::util::fs::mode_changed(previous, self.mode(previous))
    }
}

/// One child of a directory listing.
pub struct DirectoryEntry {
    /// The child's name within its directory, not a path.
    pub name: String,
    /// What the listing measured at the name, which is a file or a directory: a listing yields
    /// no entry for what the repository holds nothing for.
    pub info: FileInfo,
    /// The hash of the lowercase name, which is what claiming the child among a node's children
    /// takes. Taken from the name this entry carries.
    pub name_hash: u64,
}

impl DirectoryEntry {
    /// The entry for `name`, holding `info`, its name hash taken from the name.
    pub fn new(name: String, info: FileInfo) -> Self {
        Self {
            name_hash: lore_storage::hash::hash_string(&name),
            name,
            info,
        }
    }
}

/// One child of a directory listing that yields every child.
pub enum ListedEntry {
    /// A file or a directory.
    Tracked(DirectoryEntry),
    /// A symbolic link or a special file, which the repository cannot track, by its name.
    Untracked(String),
    /// A symbolic link or a special file whose name is not text, which no path names.
    Unnamed,
}

/// Wraps every type a provider lists a directory with, so a listing dispatches statically for
/// the same reason [`InstanceWriteOperationImpl`] does.
pub enum StaticDispatchDirectoryListing {
    Os(Box<OsDirectoryListing>),
    /// Entries a provider built from what it holds, rather than read from a directory.
    Entries(EntriesListing),
    #[cfg(target_os = "linux")]
    Fuse(FuseDirectoryListing),
}

/// A listing of entries already in hand.
pub struct EntriesListing {
    entries: std::vec::IntoIter<DirectoryEntry>,
}

impl EntriesListing {
    fn next(&mut self) -> Option<Result<DirectoryEntry, FsError>> {
        self.entries.next().map(Ok)
    }
}

/// Directory entries, resolved as the consumer asks for them.
pub struct DirectoryListing {
    dispatch: StaticDispatchDirectoryListing,
}

impl DirectoryListing {
    pub fn new(dispatch: StaticDispatchDirectoryListing) -> Self {
        Self { dispatch }
    }

    /// A listing of `entries`, for a provider that holds the directory's children itself.
    pub fn from_entries(entries: Vec<DirectoryEntry>) -> Self {
        Self::new(StaticDispatchDirectoryListing::Entries(EntriesListing {
            entries: entries.into_iter(),
        }))
    }

    /// The next entry, or `None` once the directory is exhausted.
    ///
    /// Reads no further than the entry asked for, so a consumer that stops early stops the walk
    /// with it.
    pub async fn next(&mut self) -> Option<Result<DirectoryEntry, FsError>> {
        match &mut self.dispatch {
            StaticDispatchDirectoryListing::Os(this) => this.next().await,
            StaticDispatchDirectoryListing::Entries(this) => this.next(),
            #[cfg(target_os = "linux")]
            StaticDispatchDirectoryListing::Fuse(this) => this.next().await,
        }
    }

    /// The next entry as [`next`](Self::next) answers it, a symbolic link and a special file
    /// included, one whose name is not text as [`ListedEntry::Unnamed`]. An entry that could not
    /// be read is still left out.
    pub async fn next_with_untracked(&mut self) -> Option<Result<ListedEntry, FsError>> {
        match &mut self.dispatch {
            StaticDispatchDirectoryListing::Os(this) => this.next_with_untracked().await,
            StaticDispatchDirectoryListing::Entries(this) => {
                this.next().map(|entry| entry.map(ListedEntry::Tracked))
            }
            #[cfg(target_os = "linux")]
            StaticDispatchDirectoryListing::Fuse(this) => this.next_with_untracked().await,
        }
    }
}

/// A tree to diff against, before a path in it is resolved to a root. Resolving one
/// yields the [`NodeMapping`] the diff walks.
pub struct FilesystemDiffTree {
    pub repository: Arc<RepositoryContext>,
    pub state: Arc<State>,
}

/// What a staging walk records beyond the dirty flags every marking walk sets.
#[derive(Debug, Clone, Copy, Default)]
pub struct StageIntent {
    /// Set on every node the walk stages, beyond the staged action itself.
    pub node_flags: NodeFlags,
    /// The identity a new file node takes. A new one is minted where absent, so
    /// metadata can be attached before a commit assigns one.
    ///
    /// One identity serves the whole walk, so a caller supplying it stages one file.
    /// A move is paired to its delete by identity, and repeating one across unrelated
    /// files pairs those instead.
    pub file_id: Option<Context>,
}

/// How a walk finds the entry a directory holds a name in under another case than the revision
/// spells it, which turns on whether the file system folds case and on what answers for one name
/// without a read of the whole directory. A purge reads every directory it purges whatever the
/// answer, and pairs its children from that listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaseLookup {
    /// A path names only the entry spelled as it, so the stat of each child at the revision's
    /// spelling, which a walk makes anyway, misses where the working tree spells it otherwise, and
    /// the directory is read on its first miss alone: the OS provider on Linux. On a Linux file
    /// system that folds case every such stat hits, and the walk keeps the working tree's
    /// spelling.
    OnMiss,
    /// The provider answers for each name from an index of its own
    /// ([`InstanceReadOperationImpl::holds_name_exactly`], then
    /// [`InstanceReadOperationImpl::names_folding_to`]) without reading the directory: FUSE.
    PerName,
    /// A path names the entry whatever case it is spelled in, so only a read of the directory tells
    /// a spelling apart, and the walk reads each directory once before its children: the OS
    /// provider on Windows and macOS, and SWFS.
    #[default]
    Listing,
}

/// What a filesystem diff does with the differences it finds.
#[derive(Debug, Clone, Copy)]
pub enum FilesystemDiffIntent {
    /// Report them, leaving the trees untouched.
    Report,
    /// Report them as [`Report`](Self::Report) does, leaving out each entry `from` lacks that
    /// `current` does not track, which is what a reset to `from` leaves alone.
    ReportTracked,
    /// Set and clear `Dirty` on each node as the walk settles it.
    MarkDirty,
    /// Mark as [`MarkDirty`](Self::MarkDirty) does and record the staged action too.
    Stage(StageIntent),
}

impl FilesystemDiffIntent {
    /// Whether the walk persists what it finds as dirty flags rather than only reporting.
    pub fn marks_dirty(self) -> bool {
        matches!(
            self,
            FilesystemDiffIntent::MarkDirty | FilesystemDiffIntent::Stage(_)
        )
    }

    /// The intent a walk takes below a directory that replaced a file, all of whose content is
    /// new, so that a walk reporting tracked content alone reports it.
    pub fn below_replacement(self) -> Self {
        match self {
            FilesystemDiffIntent::ReportTracked => FilesystemDiffIntent::Report,
            intent => intent,
        }
    }

    /// What the walk stages beyond marking, where it stages at all.
    pub fn stage(self) -> Option<StageIntent> {
        match self {
            FilesystemDiffIntent::Stage(intent) => Some(intent),
            _ => None,
        }
    }
}

/// Where a marking walk adds the directories leading to a path a caller names that the `from`
/// tree lacks: below `node` of the `from` tree, which the leading `skip` bytes of the path name,
/// with their separator. Past a link, `node` is in the tree the walk reached.
#[derive(Debug, Clone, Copy)]
pub struct ChainRoot {
    pub node: NodeID,
    pub skip: u32,
}

impl ChainRoot {
    /// The root, standing for none of the path.
    pub const ROOT: ChainRoot = ChainRoot {
        node: crate::node::ROOT_NODE,
        skip: 0,
    };
}

/// What to diff against the filesystem: `from` is the tree it is compared against and
/// `current` is what the working copy last held, which is how an unstaged add is told
/// apart from a tracked file.
pub struct FilesystemDiffContext {
    /// The operation the walk reads the working tree through, carried here because the walk
    /// spawns tasks and so needs one it can own rather than borrow.
    pub operation: Arc<InstanceReadOperationImpl>,
    pub from: NodeMapping,
    pub current: NodeMapping,
    /// The path as the file system spells it, which parts from the mappings' own spelling only
    /// where the two name a component with different case.
    pub filesystem_path: RelativePath,
    /// The filter's verdict at `filesystem_path`, or at its parent where `named_path` is set,
    /// which each child steps from rather than refolding the ancestors it already accounts for.
    pub states: FilterStates,
    /// The same verdict on the `from` side, which diverges from `states` once a move
    /// puts the two sides at different paths.
    pub from_states: FilterStates,
    /// Set for a walk over a path a caller names, to where a marking walk starts the directories
    /// leading to it. The walk asks the filter about `filesystem_path` itself once it reads what
    /// the working tree holds there, `states` and `from_states` then being the verdict at its
    /// parent; below it, each listing asks about the entries it lists.
    pub named_path: Option<ChainRoot>,
    pub filter_mode: FilterMode,
    pub intent: FilesystemDiffIntent,
    pub layer_mounts: Arc<Vec<LayerMountInfo>>,
    /// Every link mount in the compared tree, so a mount is told from a directory only
    /// the filesystem holds. Read from the trees, which is why the caller supplies it.
    pub link_mounts: Arc<Vec<LinkMountInfo>>,
    /// Where a marking walk holds the nodes it finds stale. `None` has the walk hold them itself
    /// and discard them once it has drained; a caller running several walks over one tree hands
    /// each the same queue and discards it once all of them have drained.
    pub discards: Option<Arc<crate::state::WalkDiscards>>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FileDifferenceFromNode {
    /// Whether the file content differs from the node.
    pub modified: bool,
    /// Whether the file carries a different mode from the node, which is a modification of the
    /// file in its own right and one the content answers nothing about.
    pub mode_differs: bool,
}

/// The node a file was measured against, and whether the current revision is what holds it.
#[derive(Debug, Clone, Copy)]
pub struct MeasuredNode {
    /// The node the file was measured against.
    pub node: Node,
    /// Whether the current revision is what holds it.
    pub is_current: bool,
}

/// Result of checking whether a file differs from a node.
#[derive(Debug, Clone, Copy)]
pub struct FileModifiedCheck {
    /// Basic file information.
    pub info: FileInfo,
    /// The node the file was measured against, where the state held one.
    pub measured: Option<MeasuredNode>,
    /// If it made sense for the difference to be computed (a file exists on the file system and the
    /// Merkle tree State had a node that was a file and not a directory).
    pub modification: Option<FileDifferenceFromNode>,
}

/// Filesystem provider trait - creates operation contexts.
///
/// For OS-backed filesystems, this is a simple factory.
/// For SWFS, this is where the filesystem freeze occurs.
#[async_trait]
pub trait FilesystemProvider: Send + Sync + 'static {
    /// Create a new filesystem operation context that reads and writes the working tree.
    ///
    /// A filesystem holds one operation at a time and the next begins once that one is
    /// finalized. The provider covers a whole mounted filesystem, so an operation covers
    /// every repository mounted in it: a link or layer at a subpath is a subtree of the
    /// same filesystem and takes the operation its parent already holds.
    ///
    /// The provider checks no authority to write: [`begin_write_operation`] asks for the write
    /// token of the repository whose working tree the operation changes.
    ///
    /// # Implementation notes
    ///
    /// - **`OsFilesystem`**: Returns a lightweight wrapper with no state.
    /// - **`SWFS`**: Freezes the filesystem, creates a snapshot, returns operations that work
    ///   against the snapshot.
    async fn begin_operation(&self) -> Result<Arc<InstanceWriteOperationImpl>, FsError>;

    /// Whether the provider holds the working tree's current state as a `State` it serves reads
    /// from, rather than as files on a filesystem. Its
    /// [`InstanceReadOperationImpl::changes_from_filesystem_to_state`] then answers every change
    /// the working tree holds without reading it. Every operation it begins answers the same
    /// ([`InstanceReadOperationImpl::holds_state`]), so a provider handing out another provider's
    /// operations answers as that provider does.
    ///
    /// Its diff is exact, so a status on it always scans, and a stage marks what the diff finds
    /// before it resolves its targets. A file it serves is compared by content alone, which it
    /// answers from addresses where it can, so no file is compared with the modified time Lore
    /// records for a working tree on a file system.
    ///
    /// # Implementation notes
    ///
    /// - **FUSE**: true. Every change reaches the tree through the provider, which diffs the
    ///   State it serves against the tree lore names by address.
    /// - **SWFS**: true. The mount serves the revision the instance stores, and the thaw that
    ///   ends an operation describes what a hold changed. A file SWFS holds unchanged is compared
    ///   by the address the served tree holds for it, and one SWFS froze by the frozen content;
    ///   a diff of the whole tree compares only the paths its modified-file record names.
    fn holds_state(&self) -> bool {
        false
    }

    /// The content of the file at `path` in the working tree, read without going through the
    /// file system the provider serves it on, by a provider that holds its state
    /// ([`Self::holds_state`]): the service never reads through its own mount. `None` where no
    /// file stands there, and from a provider over files on a file system for every path, as a
    /// caller reads those files directly.
    async fn read_held_file(&self, _path: &RelativePath) -> Result<Option<Bytes>, FsError> {
        Ok(None)
    }

    /// What cloning the instance tree at `source`, whose Lore directory is at `dot_path`, to
    /// `destination` would do, answered before anything is written but probe files, which are
    /// removed. A provider that cannot clone answers [`CloneAnswer::Unsupported`].
    async fn clone_answer(
        &self,
        _source: &Path,
        _dot_path: &Path,
        _destination: &Path,
    ) -> Result<CloneAnswer, InstanceCloneError> {
        Ok(CloneAnswer::Unsupported {
            reason: "this filesystem provider cannot clone instances".to_string(),
        })
    }

    /// Clones the instance tree at `source`, whose Lore directory is at `dot_path`, into
    /// `destination` as `answer` describes, leaving out the Lore directory's transient state and
    /// the files a clone writes for itself. `destination` exists and holds those files. An entry
    /// that fails to clone fails the clone, unless `copy_unclonable` lets it be copied.
    /// `run` counts what the clone does, can stop it, and holds what the clone keeps until the
    /// work it started has ended, even where the future is dropped before it.
    async fn clone_instance(
        &self,
        _source: &Path,
        _dot_path: &Path,
        _destination: &Path,
        _answer: &CloneAnswer,
        _copy_unclonable: bool,
        _run: &CloneRun,
    ) -> Result<CloneStats, InstanceCloneError> {
        Err(NotSupported {
            operation: "cloning an instance with this filesystem provider".to_string(),
        }
        .into())
    }
}

/// What a running clone of an instance counts and keeps.
pub struct CloneRun {
    /// What the clone has done so far, and the request to stop it.
    pub progress: Arc<Progress>,
    /// Kept until the work the clone started has ended, even where the future that started it
    /// is dropped first.
    pub hold: Arc<dyn std::any::Any + Send + Sync>,
}

/// What a filesystem provider's clone of an instance fails with.
#[error_set]
pub enum InstanceCloneError {
    /// The call cloning the instance was cancelled.
    Cancelled,
    /// A path the clone needs is gone.
    FileNotFound,
    /// A path the clone writes is taken.
    InvalidArguments,
    /// A path the clone is given names no place to clone to.
    InvalidPath,
    /// An entry cannot be cloned where the clone promised to share blocks.
    NotSupported,
    /// A volume the clone writes is full, the destination's or the source's.
    Oversized,
}

/// What cloning an instance's tree to a destination would do, as its filesystem provider answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloneAnswer {
    /// The clone shares the source's data blocks through `backend`, so it costs filesystem
    /// metadata, not content. `volume` holds the destination. `entry_by_entry` names the
    /// directories, relative to the tree, that a backend that clones whole directories clones
    /// entry by entry instead, as found before the clone.
    SharesBlocks {
        backend: Backend,
        volume: Volume,
        entry_by_entry: Arc<HashSet<PathBuf>>,
    },
    /// The clone copies `size` onto `volume`, which has `available` bytes free, because of
    /// `reason`, which names the volumes.
    CopiesBytes {
        reason: String,
        size: TreeSize,
        volume: Volume,
        available: u64,
    },
    /// No clone is possible, because of `reason`.
    Unsupported { reason: String },
}

/// The error an I/O failure `err` of a clone reports, by its kind, with `context` saying what was
/// being done.
#[lore_macro::test_pub]
pub(crate) fn clone_io_failure(err: std::io::Error, context: &str) -> InstanceCloneError {
    let message = format!("{context}: {err}");
    match err.kind() {
        std::io::ErrorKind::NotFound => FileNotFound { resource: message }.into(),
        std::io::ErrorKind::AlreadyExists => InvalidArguments { reason: message }.into(),
        std::io::ErrorKind::Unsupported => NotSupported { operation: message }.into(),
        std::io::ErrorKind::StorageFull
        | std::io::ErrorKind::QuotaExceeded
        | std::io::ErrorKind::FileTooLarge => Oversized { context: message }.into(),
        _ => InstanceCloneError::internal_with_context(err, context),
    }
}

/// The path of the Lore directory at `dot_path` relative to the working tree at `tree`, which
/// holds it in a directory a clone copies.
#[lore_macro::test_pub]
pub(crate) fn lore_directory_within<'a>(
    tree: &Path,
    dot_path: &'a Path,
) -> Result<&'a Path, InstanceCloneError> {
    dot_path.strip_prefix(tree).map_err(|_outside| {
        InvalidPath {
            path: format!(
                "{}: the Lore directory is outside the working tree at {}",
                dot_path.display(),
                tree.display()
            ),
        }
        .into()
    })
}

/// Begins a write operation on the working tree of `repository`. `token` is the repository's
/// write token, which grants authority to change the working tree. The function requires it as
/// an argument so a caller without one does not compile. If `repository` holds its own token,
/// builds with debug assertions assert that `token` is the same authority as that token
/// ([`RepositoryWriteToken::is_same_authority`]). The returned operation does not borrow the
/// token, so the caller must keep the token for as long as it uses the operation.
pub fn begin_write_operation<E>(
    repository: &RepositoryContext,
    token: &RepositoryWriteToken,
) -> impl Future<Output = Result<Arc<InstanceWriteOperationImpl>, E>> + use<E>
where
    E: ErrorSet,
{
    repository.debug_assert_write_token(token);
    begin_unchecked_operation(repository.file_system())
}

/// Begins an operation on `filesystem`, checking no authority to write.
async fn begin_unchecked_operation<E>(
    filesystem: Arc<dyn FilesystemProvider>,
) -> Result<Arc<InstanceWriteOperationImpl>, E>
where
    E: ErrorSet,
{
    filesystem
        .begin_operation()
        .await
        .forward_any::<E>("Failed to start filesystem operation")
}

/// Runs `work` in the operation `begin` opens and passes it the value `hand` makes from that
/// operation. [`with_write_operation`] and [`with_read_operation`] share this body.
/// `with_write_operation` describes it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn run_in_operation<Begin, Begun, Hand, Handed, T, E, F>(
    begin: Begin,
    hand: Hand,
    work: F,
) -> impl Future<Output = Result<T, E>>
where
    Begin: FnOnce() -> Begun,
    Begun: Future<Output = Result<Arc<InstanceWriteOperationImpl>, E>>,
    Hand: FnOnce(&Arc<InstanceWriteOperationImpl>) -> Handed,
    E: ErrorSet,
    F: AsyncFnOnce(Handed) -> Result<T, E>,
{
    async move {
        let operation = begin().await?;
        let result = work(hand(&operation)).await;
        if result.is_err() {
            operation.fail();
        }
        let finalized = operation
            .finalize()
            .await
            .forward_any::<E>("Failed to finish filesystem operation");
        let value = result?;
        finalized?;
        Ok(value)
    }
}

/// Runs `work` in one write operation on the working tree of `repository`. The `token`
/// authorizes the operation as it does for [`begin_write_operation`]. The function finalizes
/// the operation whether or not the work succeeds, so a failure never leaves a filesystem
/// frozen. The future borrows the token for its entire lifetime, which extends past the finalize.
/// This prevents the caller from dropping the token while the operation runs. The future stores
/// nothing for the token.
///
/// The finalize is told what the work wrote, which the operation records as each write is asked
/// for, and whether the work failed ([`InstanceReadOperationImpl::fail`]). The work's error is
/// reported ahead of a finalize failure, being the one that explains the run.
pub fn with_write_operation<'r, 't, T, E, F>(
    repository: &'r RepositoryContext,
    token: &'t RepositoryWriteToken,
    work: F,
) -> impl Future<Output = Result<T, E>> + use<'r, 't, T, E, F>
where
    E: ErrorSet,
    F: AsyncFnOnce(Arc<InstanceWriteOperationImpl>) -> Result<T, E>,
{
    repository.debug_assert_write_token(token);
    run_in_operation(
        move || begin_unchecked_operation::<E>(repository.file_system()),
        Arc::clone,
        work,
    )
}

/// Runs `work` inside one read operation, finalizing it as [`with_write_operation`] does.
///
/// The read operation is that of an operation [`FilesystemProvider::begin_operation`] begins.
pub fn with_read_operation<T, E, F>(
    filesystem: Arc<dyn FilesystemProvider>,
    work: F,
) -> impl Future<Output = Result<T, E>>
where
    E: ErrorSet,
    F: AsyncFnOnce(Arc<InstanceReadOperationImpl>) -> Result<T, E>,
{
    run_in_operation(
        move || begin_unchecked_operation::<E>(filesystem),
        |operation| operation.read_operation().clone(),
        work,
    )
}

/// Creates `path` and any missing ancestor.
///
/// A directory already standing there is the state asked for. Anything else standing there is
/// reported, the caller holding a directory and nothing to put in that thing's place.
pub async fn create_empty_directory<E>(
    operation: &InstanceWriteOperationImpl,
    path: &RelativePath,
) -> Result<(), E>
where
    E: ErrorSet,
{
    operation
        .create_dir_all(path)
        .await
        .forward_any_with::<E, _>(|| format!("Failed to create directory {path}"))?;
    lore_trace!("Created empty directory: {path}");
    Ok(())
}

/// Sets the executable bit at `path` to what `node` holds, where `file_info` reports a bit to
/// compare against. A platform that reports none leaves the file alone.
pub async fn match_node_executable<E>(
    operation: &InstanceWriteOperationImpl,
    path: &RelativePath,
    node: &Node,
    file_info: &FileInfo,
) -> Result<(), E>
where
    E: ErrorSet,
{
    let node_executable = node.mode & NodeFileMode::Executable == NodeFileMode::Executable;
    if file_info
        .executable()
        .is_some_and(|observed| observed != node_executable)
    {
        operation
            .make_executable(path, node_executable)
            .await
            .forward_any_with::<E, _>(|| format!("Failed to set the executable bit of {path}"))?;
    }
    Ok(())
}

/// Sets the file at `path` to what `node` holds, its content and then its executable bit, and
/// reports the fragment the content came from and the file as the content write left it.
///
/// The write reports the file where it captured one on its open handle, and the file is looked
/// up where it did not.
pub async fn set_file_to_node<E>(
    operation: &InstanceWriteOperationImpl,
    repository: Arc<RepositoryContext>,
    node: &Node,
    path: &RelativePath,
) -> Result<(Fragment, FileInfo), E>
where
    E: ErrorSet,
{
    let (fragment, written) = operation
        .set_file_to_immutable_store_contents(repository, node.address, path)
        .await
        .forward_any_with::<E, _>(|| format!("Failed to write file {path}"))?;
    let file_info = match written {
        Some(file_info) => file_info,
        None => operation
            .file_info(path)
            .await
            .forward_any_with::<E, _>(|| format!("Failed to read the file written at {path}"))?,
    };
    match_node_executable::<E>(operation, path, node, &file_info).await?;
    Ok((fragment, file_info))
}

/// Every spelling of `name` that `listing` holds that folds to the same name, by the fold each
/// entry carries ([`InstanceReadOperationImpl::names_folding_to`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn names_in_listing_folding_to(
    mut listing: DirectoryListing,
    name: &str,
) -> impl Future<Output = Result<Vec<String>, FsError>> + Send + use<> {
    let folded = hash_string(name);
    async move {
        let mut matches = Vec::new();
        loop {
            let Some(entry) = listing.next().await else {
                break;
            };
            let entry = entry?;
            if entry.name_hash == folded {
                matches.push(entry.name);
            }
        }
        Ok(matches)
    }
}

/// An operation for one provider, with one variant per provider. A `match` on it calls the
/// provider's operation with static dispatch, though the compiler does not know which provider is
/// in use.
pub enum StaticDispatchInstanceOperation {
    Os(OsOperation),
    Swfs(Box<SwfsOperation>),
    #[cfg(target_os = "linux")]
    Fuse(FuseOperation),
    #[cfg(feature = "test-util")]
    Test(test_util::TestOperation),
}

/// What holding a target revision does to the local changes at the paths it changes
/// ([`InstanceWriteOperationImpl::hold_state`]). Without `overwrite_local`, `keep_local` or
/// `reset_local`, a local change at such a path refuses the hold, as it refuses a sync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HoldOptions {
    /// Give a local file the target's content, or remove it where the target removes it, as a
    /// forced sync does, whatever `keep_local` asks.
    pub overwrite_local: bool,
    /// Keep each local change, a local deletion included, as a sync forwarding local changes
    /// does.
    pub keep_local: bool,
    /// Give every path the held revision tracks and a local change holds what the target holds
    /// there, whether the target changes the path or not, as a sync resetting local changes does:
    /// local edits take the target's content and spelling, and local deletions come back. Local
    /// files at paths the held revision does not track stay, unless the target places a node
    /// where they stand: a file takes their place, and a node of the other kind removes them
    /// whole. Overwrites as `overwrite_local` does.
    pub reset_local: bool,
    /// Check and report what holding the target changes, changing nothing.
    pub dry_run: bool,
}

impl HoldOptions {
    /// Whether the hold gives the local files at the paths it changes the target's content, or
    /// removes them, as a forced sync and one resetting local changes do.
    pub fn overwrites_local(&self) -> bool {
        self.overwrite_local || self.reset_local
    }
}

/// An operation that reads the working tree without changing what it presents. It holds the
/// provider's operation and what the command that began it keeps for it. Each read matches on
/// the provider's operation ([`StaticDispatchInstanceOperation`]): SWFS reads a consistent
/// snapshot, and the OS provider reads the filesystem directly. It has no method that changes
/// what the working tree presents, so a call that writes through it does not compile:
/// [`InstanceWriteOperationImpl`] has those.
///
/// At finalization, a provider may still act on what a command read through the operation.
/// SWFS names to its thaw the files the command found unchanged, and describes again each link
/// or layer mount whose state has changed since the mount last described it.
pub struct InstanceReadOperationImpl {
    dispatch: StaticDispatchInstanceOperation,
    /// What the provider that began the operation answers for [`FilesystemProvider::holds_state`].
    holds_state: bool,
    /// Whether the operation began in a dry run, which writes nothing through it.
    dry_run: bool,
    finalized: AtomicBool,
    changed: AtomicBool,
    /// Whether the work the operation was opened for failed, which a provider that holds what it was
    /// told a commit stored until the work is known to have succeeded drops.
    failed: AtomicBool,
    modified_times: Arc<RecordedModifiedTimes>,
    /// The filesystem clock, read once, the first time [`Self::clock_floor`] is asked.
    clock_floor: tokio::sync::OnceCell<u64>,
    /// Whether a walk of the tree lists directories and probes names through this operation's own
    /// reads, which it does where the operation answers for the tree itself, rather than reading
    /// the file system.
    lists_through_operation: AtomicBool,
    /// How many notes of renames to another spelling, and of changes of what a directory lists, the
    /// operation made ([`Self::respellings`]).
    respellings: AtomicU64,
    /// The renames to another spelling the operation noted ([`RespellingLog`]).
    respelling_log: parking_lot::Mutex<RespellingLog>,
    /// Whether the operation notes its renames to another spelling ([`Self::note_respellings`]).
    notes_respellings: AtomicBool,
    /// How many directories were listed through the operation, for their entries or for the
    /// spellings of a name.
    #[cfg(feature = "test-util")]
    directory_reads: std::sync::atomic::AtomicUsize,
}

/// The renames to another spelling an operation noted
/// ([`InstanceReadOperationImpl::respelled_since`]). Each rename is noted as it starts and again as
/// it ends or fails, and a change of what a directory lists, which renames noted as moves alone
/// made, is noted once ([`Self::note_changed_in`]). Each note is numbered by how many notes were
/// made up to it. What is kept
/// is found by the hash of a path, so that the notes concerning one directory are found without
/// reading the others.
#[derive(Default)]
struct RespellingLog {
    /// How many notes were made.
    notes: u64,
    /// For each path a rename was from or to, by its hash, the number of the last note of such a
    /// rename.
    renamed: PassThroughHashMap<u64, u64>,
    /// For each directory an entry of which was renamed, by the hash of its path, the number of
    /// the last note of such a rename, but for a rename noted as a move alone
    /// ([`Self::note_move`]), or of a change of what it lists ([`Self::note_changed_in`]).
    renamed_in: PassThroughHashMap<u64, u64>,
}

impl RespellingLog {
    /// Notes that the rename of `from` to `to`, another spelling of its name in the same
    /// directory, starts or ends.
    fn note(&mut self, from: &RelativePath, to: &RelativePath) {
        self.note_move(from, to);
        let directory = from
            .as_str()
            .rsplit_once('/')
            .map_or("", |(above, _)| above);
        self.renamed_in.insert(
            lore_storage::hash::hash_string_bytes(directory.as_bytes()),
            self.notes,
        );
    }

    /// Notes a change of what `directory` lists, made by renames noted as moves alone
    /// ([`Self::note_move`]).
    fn note_changed_in(&mut self, directory: &str) {
        self.notes += 1;
        self.renamed_in.insert(
            lore_storage::hash::hash_string_bytes(directory.as_bytes()),
            self.notes,
        );
    }

    /// Notes that the rename of `from` to `to` starts or ends, as a move of the two paths alone,
    /// which leaves what their directory lists to the caller.
    fn note_move(&mut self, from: &RelativePath, to: &RelativePath) {
        self.notes += 1;
        for path in [from, to] {
            self.renamed.insert(
                lore_storage::hash::hash_string_bytes(path.as_str().as_bytes()),
                self.notes,
            );
        }
    }

    /// Whether a note after the first `since` is of a rename of an entry of `directory`, but for a
    /// rename noted as a move alone ([`Self::note_move`]), or from or to `directory` or a directory
    /// above it, or of a path of the same hash as one of these.
    fn touched_since(&self, directory: &str, since: u64) -> bool {
        last_note_of(&self.renamed_in, directory) > since || self.last_move_note(directory) > since
    }

    /// The last note of a rename from or to `directory` or a directory above it, or of a path of
    /// the same hash as one of these; 0 where there is none.
    fn last_move_note(&self, directory: &str) -> u64 {
        covering_paths(directory)
            .map(|(path, _)| last_note_of(&self.renamed, path))
            .max()
            .unwrap_or(0)
    }
}

/// The last note `notes`, the last note of each path by its hash, holds of `path`; 0 where there is
/// none.
fn last_note_of(notes: &PassThroughHashMap<u64, u64>, path: &str) -> u64 {
    notes
        .get(&lore_storage::hash::hash_string_bytes(path.as_bytes()))
        .copied()
        .unwrap_or(0)
}

/// An operation that reads and writes the working tree. It dereferences to the
/// [`InstanceReadOperationImpl`] it holds, so what takes a read operation by reference takes this one
/// too. [`Self::read_operation`] returns that read operation to own. Its methods change what the
/// working tree presents, or tell the provider what a commit stored from the working tree
/// ([`stored`](Self::stored), [`committed`](Self::committed)).
pub struct InstanceWriteOperationImpl {
    read: Arc<InstanceReadOperationImpl>,
}

impl std::ops::Deref for InstanceWriteOperationImpl {
    type Target = InstanceReadOperationImpl;

    fn deref(&self) -> &InstanceReadOperationImpl {
        &self.read
    }
}

impl InstanceReadOperationImpl {
    /// Sets the state symbolic link nodes are resolved against when they are written, where the
    /// operation writes to a real filesystem. Providers that answer for the tree itself resolve
    /// against the tree they serve, and ignore this.
    pub fn set_symlink_state(&self, state: Arc<State>) {
        if let StaticDispatchInstanceOperation::Os(this) = &self.dispatch {
            this.set_symlink_state(state);
        }
    }

    fn new(dispatch: StaticDispatchInstanceOperation, holds_state: bool) -> Self {
        let lists_through_operation = matches!(dispatch, StaticDispatchInstanceOperation::Swfs(_));
        Self {
            lists_through_operation: AtomicBool::new(lists_through_operation),
            respellings: AtomicU64::new(0),
            respelling_log: parking_lot::Mutex::default(),
            notes_respellings: AtomicBool::new(false),
            #[cfg(feature = "test-util")]
            directory_reads: std::sync::atomic::AtomicUsize::new(0),
            dispatch,
            holds_state,
            dry_run: crate::runtime::try_execution_context()
                .is_some_and(|context| context.globals().dry_run()),
            finalized: AtomicBool::new(false),
            changed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            modified_times: Arc::default(),
            clock_floor: tokio::sync::OnceCell::new(),
        }
    }

    /// How many notes the operation has made: of renames to another spelling
    /// ([`InstanceWriteOperationImpl::rename_to_spelling`],
    /// [`InstanceWriteOperationImpl::rename_to_settled_spelling`]) since it was told to note them
    /// ([`Self::note_respellings`]), two for each rename, one as it starts and one as it ends,
    /// whether or not it succeeded, or only the latter for a rename under way when it was told; and
    /// one for each change of what a directory lists ([`Self::note_listing_changed`]), told or not.
    #[lore_macro::test_pub]
    pub(crate) fn respellings(&self) -> u64 {
        self.respellings.load(Ordering::Acquire)
    }

    /// Has the operation note its renames to another spelling from now on
    /// ([`Self::respelled_since`]), for a reader that reads the working tree after this returns.
    /// A rename under way is noted as it ends. Without it, no rename is noted, so that an
    /// operation no record follows keeps nothing of its renames.
    #[lore_macro::test_pub]
    pub(crate) fn note_respellings(&self) {
        self.notes_respellings.store(true, Ordering::SeqCst);
    }

    /// Whether a note made after the first `since` notes ([`Self::respellings`]) is of a rename to
    /// another spelling of an entry of `directory`, but for one noted as a move of its two paths
    /// alone ([`InstanceWriteOperationImpl::rename_to_settled_spelling`]), or from or to
    /// `directory` or a directory above it, `directory` being a path from the instance root, or of
    /// a change of what `directory` lists ([`Self::note_listing_changed`]), all of which may have
    /// changed what the directory lists. Paths are told apart by their hashes,
    /// so a rename of another path of the same hash answers true too. A caller may hold a lock of
    /// its own, such as a stage's record, while it asks; the lock that holds the notes is taken
    /// only to read the notes and while a note is made, and no other lock is taken under it.
    pub(crate) fn respelled_since(&self, directory: &str, since: u64) -> bool {
        self.respelling_log.lock().touched_since(directory, since)
    }

    /// The last note ([`Self::respellings`]) of a rename to another spelling from or to
    /// `directory` or a directory above it, `directory` being a path from the instance root,
    /// either of which may have brought entries into the directory, with paths told apart as
    /// [`Self::respelled_since`] tells them apart; 0 where there is none. A rename of an entry of
    /// `directory` is not counted.
    pub(crate) fn last_move_note(&self, directory: &str) -> u64 {
        self.respelling_log.lock().last_move_note(directory)
    }

    /// How many notes of renames to another spelling the operation has made
    /// ([`Self::respellings`]), where it notes them ([`Self::note_respellings`]); `None` where it
    /// doesn't, so that a rename made from then on may go unnoted.
    pub(crate) fn noted_respellings(&self) -> Option<u64> {
        self.notes_respellings
            .load(Ordering::SeqCst)
            .then(|| self.respellings())
    }

    /// Notes the start or the end of the rename of `from` to `to` ([`RespellingLog::note`]). The
    /// count of notes is set under the lock that holds them, so that the notes
    /// [`Self::respelled_since`] reads include those the count counts.
    fn note_respelling(&self, from: &RelativePath, to: &RelativePath) {
        let mut log = self.respelling_log.lock();
        log.note(from, to);
        self.respellings.store(log.notes, Ordering::Release);
    }

    /// Notes the start or the end of the rename of `from` to `to` as a move of the two paths alone
    /// ([`RespellingLog::note_move`]), the count set as [`Self::note_respelling`] sets it.
    fn note_move(&self, from: &RelativePath, to: &RelativePath) {
        let mut log = self.respelling_log.lock();
        log.note_move(from, to);
        self.respellings.store(log.notes, Ordering::Release);
    }

    /// Notes that what `directory`, a path from the instance root, lists may have changed through
    /// renames noted as moves alone ([`InstanceWriteOperationImpl::rename_to_settled_spelling`]),
    /// as a rename of an entry of it is noted ([`Self::respelled_since`]), so that a listing of it
    /// read before this is read again.
    #[lore_macro::test_pub]
    pub(crate) fn note_listing_changed(&self, directory: &str) {
        let mut log = self.respelling_log.lock();
        log.note_changed_in(directory);
        self.respellings.store(log.notes, Ordering::Release);
    }

    pub(crate) async fn preflight_symlinks(
        &self,
        file_links: bool,
        directory_links: bool,
    ) -> Result<(), FsError> {
        if !file_links && !directory_links {
            return Ok(());
        }
        match &self.dispatch {
            StaticDispatchInstanceOperation::Os(operation) => {
                operation
                    .preflight_symlinks(file_links, directory_links)
                    .await
            }
            StaticDispatchInstanceOperation::Swfs(_) => Err(NotSupported {
                operation: "checking symbolic-link support in SWFS".to_string(),
            }
            .into()),
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(_) => Ok(()),
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(_) => Ok(()),
        }
    }

    /// Whether a walk of the tree takes its directories and name probes from this operation's
    /// own reads, rather than from the file system.
    pub fn lists_through_operation(&self) -> bool {
        self.lists_through_operation.load(Ordering::Acquire)
    }

    /// Has a walk list through the operation, or not, whatever the operation is.
    #[cfg(feature = "test-util")]
    pub fn set_listing_through_operation(&self, through_operation: bool) {
        self.lists_through_operation
            .store(through_operation, Ordering::Release);
    }

    /// How many directories were listed through the operation, for their entries or for the
    /// spellings of a name.
    #[cfg(feature = "test-util")]
    pub fn directory_reads(&self) -> usize {
        self.directory_reads.load(Ordering::Relaxed)
    }

    /// The filesystem clock of `repository`'s working copy as the operation first asked for it,
    /// read then ([`crate::state::read_clock_floor`]): a file the operation reads after asking
    /// may record its time only where it is older, so no write after the read shares it. No
    /// floor, `u64::MAX`, for a provider that holds its state
    /// ([`Self::holds_state`]): a commit there records the time of each file it stores
    /// however recent, and a diff's comparison records against the floor the provider reads itself
    /// (`record_local_time`).
    pub async fn clock_floor(&self, repository: &RepositoryContext) -> u64 {
        if self.holds_state() {
            return u64::MAX;
        }
        *self
            .clock_floor
            .get_or_init(|| crate::state::read_clock_floor(repository))
            .await
    }

    /// Collects that `path` holds the content of the node written there, for a caller that
    /// knows which revision the operation leaves current.
    pub fn record_modified_time(
        &self,
        repository: &RepositoryContext,
        path: &RelativePath,
        mtime: u64,
    ) {
        if self.dry_run {
            return;
        }
        self.modified_times.record(repository, path, mtime);
    }

    /// Collects an entry keyed by the caller, stored and discarded with the recorded times.
    pub fn record_modified_entry(&self, entry: crate::state::ModifiedTimeEntry) {
        self.modified_times.push(entry);
    }

    /// The operation's collector, for a clone whose files are stored and discarded with the rest.
    pub fn modified_times(&self) -> Arc<RecordedModifiedTimes> {
        self.modified_times.clone()
    }

    /// Takes the times collected so far. Times left behind are dropped with the operation,
    /// which is what an operation that does not know its resulting revision wants.
    pub fn take_modified_times(&self) -> RecordedModifiedTimes {
        self.modified_times.take()
    }

    /// Whether this call is the one that finalizes, so a second is refused rather than
    /// thawing a filesystem another caller still holds.
    fn claim_finalize(&self) -> bool {
        !self.finalized.swap(true, Ordering::AcqRel)
    }

    /// Collects that the operation was asked to write, which is what [`Self::finalize`] reports.
    ///
    /// Recorded for the call rather than for its outcome: a write that failed part of the way
    /// through leaves the same stale cache behind as one that succeeded.
    fn record_change(&self) {
        self.changed.store(true, Ordering::Release);
    }

    /// Notes that the work this operation was opened for failed, ahead of its finalize.
    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    /// Finishes the operation, reporting to the provider behind it whether the work wrote.
    ///
    /// # Implementation notes
    ///
    /// - **`OsOperation`**: Nothing to finish, the writes having gone to the filesystem the
    ///   reads come from.
    /// - **`SWFS`**: Thaws the filesystem, clearing the write cache where writes were made.
    /// - **`FuseOperation`**: Serves from the store the local files a marking diff under the
    ///   command's write token found unchanged, then writes back the time of the files the
    ///   operation served from the store again.
    pub async fn finalize(&self) -> Result<(), FsError> {
        if !self.claim_finalize() {
            return Err(FsError::internal("Operation already finalized"));
        }
        let changes_made = self.changed.load(Ordering::Acquire);
        let succeeded = !self.failed.load(Ordering::Acquire);
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.finalize(changes_made, succeeded),
            StaticDispatchInstanceOperation::Os(_this) => Ok(()),
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.finalize(changes_made, succeeded).await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.finalize().await;
                Ok(())
            }
        }
    }

    /// Whether the provider that began this operation holds its state in a `State`
    /// ([`FilesystemProvider::holds_state`]).
    pub fn holds_state(&self) -> bool {
        self.holds_state
    }

    /// Whether the provider lists the directories of the revision it serves itself, as SWFS does,
    /// so that a directory stands there whatever the operation creates or removes on disk.
    pub fn lists_revision_directories(&self) -> bool {
        matches!(self.dispatch, StaticDispatchInstanceOperation::Swfs(_))
    }

    /// Whether the operation is handed the revisions of `repository` to hold
    /// ([`InstanceWriteOperationImpl::hold_state`]): every repository realized through an operation of
    /// a provider that holds its state, except, on SWFS, a layer's, which the mount serves from
    /// the layer's own repository and which is realized through the operation's writes
    /// (`SwfsOperation::holds_revisions_of`).
    pub fn holds_revisions_of(&self, repository: &RepositoryContext) -> bool {
        self.holds_state
            && match &self.dispatch {
                StaticDispatchInstanceOperation::Swfs(this) => this.holds_revisions_of(repository),
                _ => true,
            }
    }

    /// Whether the operation is a dry run's, which writes nothing.
    #[cfg(target_os = "linux")]
    pub(crate) fn dry_run(&self) -> bool {
        self.dry_run
    }

    /// The time recorded for `path`, where the provider compares a local file of its State by it
    /// before reading it, as an instance on disk compares each file: 0 for none, and `None`
    /// where the provider reads the file instead.
    #[cfg(target_os = "linux")]
    pub(crate) async fn recorded_local_time(
        &self,
        repository: &RepositoryContext,
        path: &RelativePath,
    ) -> Option<u64> {
        match &self.dispatch {
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.recorded_time(repository, path).await
            }
            _ => None,
        }
    }

    /// Records `mtime` for `path`, a local file a diff found holding the content of `revision`,
    /// the diff's current revision, after [`Self::recorded_local_time`] answered `expected` for
    /// it.
    #[cfg(target_os = "linux")]
    pub(crate) async fn record_local_time(
        &self,
        repository: &RepositoryContext,
        path: &RelativePath,
        times: (u64, u64),
        revision: crate::lore::Hash,
    ) {
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch {
            this.record_compared_time(repository, path, times, revision)
                .await;
        }
    }

    /// What the file at `path` holds, measured from `node`, the record a diff walk read of it,
    /// where the operation answers from a `State`: the FUSE provider reads a local-content node's
    /// host file and a tracked node's record, never resolving the path. Other operations read the
    /// path.
    #[cfg(target_os = "linux")]
    pub async fn measure(&self, path: &RelativePath, node: &Node) -> Result<FileInfo, FsError> {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.measure(path, node).await,
            _ => self.file_info(path).await,
        }
    }

    /// Whether `path` names a symbolic link [`InstanceReadOperationImpl::file_info`] answers as
    /// holding nothing: a virtual clone versions none. Other operations' `file_info` follows a
    /// link, and answer false.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub async fn unversioned_symlink_at(&self, path: &RelativePath) -> Result<bool, FsError> {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.symlink_at(path).await,
            _ => {
                let _ = path;
                Ok(false)
            }
        }
    }

    /// Whether a write at `path` meets such a symbolic link, at the path or above it: the user's,
    /// which a command must not write over or through.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub async fn unversioned_symlink_at_or_above(
        &self,
        path: &RelativePath,
    ) -> Result<bool, FsError> {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.symlink_at_or_above(path).await,
            _ => {
                let _ = path;
                Ok(false)
            }
        }
    }

    /// Checks, over the OS file system, what a rename of `from` to `to`, another spelling of its
    /// name, checks before it moves anything, and moves nothing
    /// ([`OsOperation::check_respelling`](super::os::OsOperation::check_respelling)): answers the
    /// paths below `to` of the files of other content the rename would meet, and
    /// [`LocalModifications`] where it would meet an entry of another kind. Another provider checks
    /// nothing.
    pub async fn check_respelling(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<Vec<RelativePath>, FsError> {
        match &self.dispatch {
            StaticDispatchInstanceOperation::Os(this) => this.check_respelling(from, to).await,
            _ => Ok(Vec::new()),
        }
    }
}

impl InstanceWriteOperationImpl {
    /// The write operation over `dispatch`, a provider's operation. `holds_state` is what that
    /// provider answers for [`FilesystemProvider::holds_state`].
    pub fn new(dispatch: StaticDispatchInstanceOperation, holds_state: bool) -> Self {
        Self {
            read: Arc::new(InstanceReadOperationImpl::new(dispatch, holds_state)),
        }
    }

    /// The read operation this one holds, for a caller that must own the operation it reads
    /// through, as a task it spawns must.
    pub fn read_operation(&self) -> &Arc<InstanceReadOperationImpl> {
        &self.read
    }

    /// Notes that a commit deleted the file at `path`, so the provider names it as removed once the
    /// commit went through, where SWFS lists it or a directory above it as deleted: SWFS holds
    /// the user's deletion until a thaw names the path. Counted as a change, outside a dry run.
    pub fn committed_removal(&self, path: &RelativePath) {
        if self.dry_run {
            return;
        }
        if let StaticDispatchInstanceOperation::Swfs(this) = &self.dispatch {
            this.committed_removal(path);
            self.record_change();
        }
    }

    /// Notes that a commit deleted the directory at `path` and all it held, so the provider names
    /// what SWFS holds deleted there once the commit went through. Counted as a change, outside a
    /// dry run.
    pub fn committed_tree_removal(&self, path: &RelativePath) {
        if self.dry_run {
            return;
        }
        if let StaticDispatchInstanceOperation::Swfs(this) = &self.dispatch {
            this.committed_tree_removal(path);
            self.record_change();
        }
    }

    /// Notes that the link or layer mounted at `path` now stands at a state the operation could not
    /// see while it ran, as one realized before the state holding the change was stored, so the
    /// operation describes the mount again on finalizing. A plain filesystem has nothing to describe.
    pub fn mount_changed(&self, path: &RelativePath) {
        if self.dry_run {
            return;
        }
        if let StaticDispatchInstanceOperation::Swfs(this) = &self.dispatch {
            this.mount_changed(path);
            self.record_change();
        }
    }

    /// Serves `link`, a link node of the instance's own tree, at `path`, in place of what stands
    /// there, or takes away the link standing at `path` where `None`, where the provider holds
    /// its state in a `State` ([`FilesystemProvider::holds_state`]): such a provider serves a link
    /// from its node, so a command changing a link changes what it serves (ADR-00036). A link
    /// placed over a local change is refused unless `force`, which discards the change. A path
    /// through a link takes nothing, as the link's pin serves it. Nothing for other providers,
    /// which write a link's files, nor in a dry run. Counts as a change.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub async fn place_link(
        &self,
        path: &RelativePath,
        link: Option<&Node>,
        force: bool,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            self.record_change();
            // Boxed: kept out of the future of every caller, a change's realize among them.
            // Type-erased: a caller's `Send` check of it overflows the recursion limit.
            let placed: crate::BoxFuture<'_, Result<(), FsError>> =
                Box::pin(this.place_link(path, link, force));
            return placed.await;
        }
        let _ = (path, link, force);
        Ok(())
    }

    /// Serves at `path` a copy of the node `side` names, with every node below it, where nothing
    /// stands there and the provider holds its state in a `State`
    /// ([`FilesystemProvider::holds_state`]): what a reset puts back of the current revision where
    /// a link staged in its place goes, which other providers create on disk. A path through a
    /// link takes nothing. Nothing for other providers, nor in a dry run. Counts as a change.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub async fn place_copy(
        &self,
        path: &RelativePath,
        side: &crate::state::NodeMapping,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            self.record_change();
            return this.place_copy(path, side).await;
        }
        let _ = (path, side);
        Ok(())
    }

    /// [`Self::place_link`] of the link standing at `path` moved to the revision `pin`, mounting
    /// its node `source`; nothing where no link stands there.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub async fn repin_link(
        &self,
        path: &RelativePath,
        pin: Hash,
        source: NodeID,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            self.record_change();
            return this.repin_link(path, pin, source).await;
        }
        let _ = (path, pin, source);
        Ok(())
    }

    /// Starts warming what `plan` names into the local store in the background, for a provider
    /// that holds its state; returns at once. Other providers hold every file already and ignore
    /// it.
    ///
    /// # Implementation notes
    ///
    /// - **FUSE**: starts at the call, as the mount serves the held revision already.
    /// - **SWFS**: starts once the operation has ended, as the thaw is what has the mount serve
    ///   the revision, and not at all where the operation fails.
    pub fn start_prefetch(&self, plan: crate::repository::prefetch::PrefetchPlan) {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.filesystem().start_prefetch(plan),
            StaticDispatchInstanceOperation::Swfs(this) => this.start_prefetch(plan),
            _ => drop(plan),
        }
    }

    /// Hands the provider `paths`, directories the commit adds or moves, which the provider settles
    /// once the revision is current. Other providers ignore them.
    pub(crate) fn hand_directories(&self, paths: Vec<RelativePath>) {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.hand_directories(paths),
            _ => drop(paths),
        }
    }

    /// Keeps `blocks`, the committed State's blocks as its serialize wrote them, in memory until
    /// the provider settles against that State. A provider that holds no `State` drops them.
    pub(crate) fn keep_serialized_blocks(&self, blocks: SerializedBlocks) {
        match &self.dispatch {
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) if self.holds_state => {
                this.keep_serialized_blocks(blocks);
            }
            _ => drop(blocks),
        }
    }

    /// Drops what [`Self::keep_serialized_blocks`] kept: the commit settles nothing.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_self))]
    pub(crate) fn drop_serialized_blocks(&self) {
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch {
            this.drop_serialized_blocks();
        }
    }

    /// Owes the provider's settle of the commit before its revision may become current: until
    /// the settle completes with no error, a removal of a node the commit may have added records
    /// its deletion ([`FuseOperation::owe_settle`]). Other providers owe nothing.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub(crate) async fn owe_settle(&self) {
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            this.owe_settle().await;
        }
    }

    /// Ends what [`Self::owe_settle`] owes: the revision never became current.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_self))]
    pub(crate) fn release_settle_owed(&self) {
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch {
            this.release_settle_owed();
        }
    }

    /// Deletes a directory and its contents as [`InstanceWriteOperationImpl::remove_recursive`]
    /// does, but keeps each nested repository in it, with the directories leading to one. An SWFS
    /// mount deletes nothing on disk, so there the two are the same, and a virtual clone deletes as
    /// `remove_recursive` does: its provider tracks no nested repository. Nor does a test
    /// provider, which records the path as `remove_recursive` does.
    pub async fn remove_recursive_keeping_repositories(
        &self,
        path: &RelativePath,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.remove_recursive(path).await,
            StaticDispatchInstanceOperation::Os(this) => {
                this.remove_recursive_keeping_repositories(path).await
            }
            StaticDispatchInstanceOperation::Swfs(this) => this.remove_recursive(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.remove_recursive(path).await,
        }
    }

    /// Renames `from` to `to`, another spelling of its name in the same directory, as
    /// [`InstanceWriteOperationImpl::rename`] does. Over the OS file system a merge of two
    /// directories fails before anything moves where a directory both hold holds a name that is not
    /// text ([`OsOperation::respell`](super::os::OsOperation::respell)). A dry run moves nothing:
    /// over the OS file system it checks what the rename checks and has the operation's later reads
    /// of `to` answer from where the content stays
    /// ([`OsOperation::respell_unmoved`](super::os::OsOperation::respell_unmoved)), so that it
    /// fails where the rename fails and reads what the rename leaves. Another provider renames as
    /// for a rename, and its dry run checks nothing.
    ///
    /// The renames are boxed as the cold paths they are ([`Self::respell`]). Where the operation
    /// notes its renames ([`InstanceReadOperationImpl::note_respellings`]), the rename is noted
    /// before it is made and again once it ends, whether or not it succeeded, so that a listing
    /// read before it ended is known to be read before it.
    pub async fn rename_to_spelling(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let noted = self.notes_respellings.load(Ordering::SeqCst);
        if noted {
            self.note_respelling(from, to);
        }
        let renamed = self.respell(from, to).await;
        if noted || self.notes_respellings.load(Ordering::SeqCst) {
            self.note_respelling(from, to);
        }
        renamed
    }

    /// Renames `from` to `to` as [`Self::rename_to_spelling`] does, for a caller that settles what
    /// their directory lists itself, `to` in place of `from`, as a stage's record settles the
    /// listing it keeps of it
    /// ([`ResolvedPrefixes::record_settled`](crate::util::fs::ResolvedPrefixes::record_settled)):
    /// where the two spellings name one entry, as on a file system that folds case, which may keep
    /// the stored spelling, `to` names that entry too. Where the operation notes its renames, the
    /// rename is noted as it starts and as it ends as a move of `from` and `to` alone, which drops
    /// what is recorded of them and of the paths below them. A rename that fails, and one after
    /// which their directory is listed from elsewhere than before, as from the SWFS mount after the
    /// first write to it in the directory, are noted, as they end, as [`Self::rename_to_spelling`]
    /// notes them, which drops the listing of their directory too.
    pub async fn rename_to_settled_spelling(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let noted = self.notes_respellings.load(Ordering::SeqCst);
        if noted {
            self.note_move(from, to);
        }
        let listed_from_mount = self.lists_directory_of_from_mount(from);
        let renamed = self.respell(from, to).await;
        if !noted && !self.notes_respellings.load(Ordering::SeqCst) {
            return renamed;
        }
        if renamed.is_ok() && listed_from_mount == self.lists_directory_of_from_mount(from) {
            self.note_move(from, to);
        } else {
            self.note_respelling(from, to);
        }
        renamed
    }

    /// The rename of [`Self::rename_to_spelling`], unnoted. Boxed as the cold path it is: only a
    /// stage meeting a spelling the tree does not carry takes it.
    fn respell<'a>(
        &'a self,
        from: &'a RelativePath,
        to: &'a RelativePath,
    ) -> crate::BoxFuture<'a, Result<(), FsError>> {
        match &self.dispatch {
            StaticDispatchInstanceOperation::Os(this) if self.dry_run => {
                Box::pin(this.respell_unmoved(from, to))
            }
            StaticDispatchInstanceOperation::Os(this) => {
                self.record_change();
                Box::pin(this.respell(from, to))
            }
            _ => Box::pin(self.rename(from, to)),
        }
    }

    /// Whether the directory of `path` is listed from the SWFS mount rather than from what SWFS
    /// froze (`SwfsOperation::lists_directory_of_from_mount`); false over another provider.
    fn lists_directory_of_from_mount(&self, path: &RelativePath) -> bool {
        match &self.dispatch {
            StaticDispatchInstanceOperation::Swfs(this) => this.lists_directory_of_from_mount(path),
            _ => false,
        }
    }

    /// Renames `from` to `to`, another spelling of its name, as
    /// [`InstanceWriteOperationImpl::rename`] does, but over the OS file system a file moved onto a
    /// file of other content replaces it, at `to` and among the children a merge of two directories
    /// meets ([`OsOperation::rename_replacing`](super::os::OsOperation::rename_replacing)). Another
    /// provider renames as for a rename. A dry run moves nothing.
    pub async fn rename_replacing(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        let StaticDispatchInstanceOperation::Os(this) = &self.dispatch else {
            return self.rename(from, to).await;
        };
        self.record_change();
        this.rename_replacing(from, to).await
    }

    /// Renames `from` to `to` as [`InstanceWriteOperationImpl::rename`] does. Where the rename is
    /// refused, the working tree holds `from` and the directory `to` lands in is missing, creates
    /// it and the missing directories above it and renames again, removing those it created where
    /// that rename fails too ([`Self::rename_into_created_parent`]).
    pub async fn rename_creating_parent(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let Err(refused) = self.rename(from, to).await else {
            return Ok(());
        };
        Box::pin(self.rename_into_created_parent(from, to, refused)).await
    }

    /// The rename of `from` to `to` after its refusal, `refused`: answers `refused` where the
    /// working tree holds nothing at `from` or [`Self::missing_ancestors`] finds no directory above
    /// `to` missing, and otherwise the error of the create or of the rename into the directories
    /// created. Boxed, being cold.
    async fn rename_into_created_parent(
        &self,
        from: &RelativePath,
        to: &RelativePath,
        refused: FsError,
    ) -> Result<(), FsError> {
        if !self.file_info(from).await.is_ok_and(|info| info.exists()) {
            return Err(refused);
        }
        let missing = self.missing_ancestors(to).await;
        let Some(deepest) = missing.first() else {
            return Err(refused);
        };
        create_empty_directory::<FsError>(self, deepest).await?;
        let Err(failed) = self.rename(from, to).await else {
            return Ok(());
        };
        for directory in &missing {
            if let Err(left) = self.remove_empty_directory(directory).await {
                lore_warn!(
                    "A rename of {from} to {to} leaves {directory}, which it created: {left}"
                );
                break;
            }
        }
        Err(failed)
    }

    /// The directories above `path` the working tree holds nothing at, deepest first, up to the
    /// first one it holds or cannot describe.
    async fn missing_ancestors(&self, path: &RelativePath) -> Vec<RelativePath> {
        let mut missing = Vec::new();
        let mut parent = path.parent_path();
        while !parent.is_empty() && matches!(self.file_info(&parent).await, Ok(FileInfo::NotExist))
        {
            let above = parent.parent_path();
            missing.push(parent);
            parent = above;
        }
        missing
    }

    /// Hands `target`, under `repository`, its context, to a provider that holds its state in a
    /// `State` ([`FilesystemProvider::holds_state`]) to hold as the revision the working tree
    /// stands at, its local changes refused, kept, overwritten or reset as `options` asks
    /// ([`crate::fs::hold`]). Outside a dry run the hold counts as a change. An operation that
    /// holds no `State` refuses, changing nothing.
    ///
    /// # Implementation notes
    ///
    /// - **FUSE**: carries the State it serves to `target` in place.
    /// - **SWFS**: notes the changes to `target` for the thaw that ends the operation to describe,
    ///   as the mount serves the revision the instance stores then.
    pub async fn hold_state(
        &self,
        repository: Arc<RepositoryContext>,
        target: Arc<State>,
        options: HoldOptions,
    ) -> Result<(), FsError> {
        if let StaticDispatchInstanceOperation::Swfs(this) = &self.dispatch
            && self.holds_state
        {
            if !options.dry_run {
                self.record_change();
            }
            return this.hold_state(repository, target, options).await;
        }
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            if !options.dry_run {
                self.record_change();
            }
            return crate::fs::fuse::swap::hold_mounted(
                this.filesystem(),
                self,
                repository,
                target,
                options,
            )
            .await;
        }
        #[cfg(feature = "test-util")]
        if let StaticDispatchInstanceOperation::Test(this) = &self.dispatch
            && self.holds_state
        {
            if !options.dry_run {
                self.record_change();
            }
            return this.hold_state(&target, options);
        }
        let _ = (repository, target, options);
        Err(FsError::internal(
            "Unable to hold a revision through an operation that holds no State",
        ))
    }

    /// Reads the ignore file at the root of the revision the provider serves into the local store,
    /// where the provider holds its state in a `State` ([`FilesystemProvider::holds_state`]), so a
    /// command run offline finds it. A failure is left for the next command to report. Other
    /// providers read the ignore file from the working tree, and nothing is read here, nor in a dry
    /// run. An SWFS mount reads the ignore file of the revision it serves each time it loads one,
    /// which the thaw ending the operation does.
    #[lore_macro::test_pub]
    #[cfg_attr(not(target_os = "linux"), allow(clippy::unused_async))]
    pub(crate) async fn warm_held_ignore_file(&self) {
        if self.dry_run {
            return;
        }
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch
            && self.holds_state
        {
            this.filesystem().warm_ignore_file().await;
        }
        #[cfg(feature = "test-util")]
        if let StaticDispatchInstanceOperation::Test(this) = &self.dispatch
            && self.holds_state
        {
            this.warm_count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl InstanceReadOperationImpl {
    /// Diff the filesystem under `diff.filesystem_path` against the trees it names, answering
    /// with the changes as the walk finds them.
    ///
    /// Reports files added, modified or deleted on disk, and metadata changes.
    /// `diff.intent` decides whether the trees are marked as it goes.
    ///
    /// Returns rather than walks: the walk runs behind the stream, bounded in how far ahead of
    /// its reader it may get. What the caller does with the changes -- collect them, read each
    /// once, or stop at the first of some kind -- is the stream's to answer and not this.
    pub fn changes_from_filesystem_to_state(
        &self,
        diff: FilesystemDiffContext,
    ) -> ChangeStream<FilesystemDiffStats> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                this.changes_from_filesystem_to_state(diff)
            }
            StaticDispatchInstanceOperation::Os(this) => {
                this.changes_from_filesystem_to_state(diff)
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.changes_from_filesystem_to_state(diff)
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.changes_from_filesystem_to_state(diff)
            }
        }
    }

    /// Get basic file information for a path.
    ///
    /// Returns file existence, type, size, mtime, and mode without checking
    /// content modification against a node.
    pub async fn file_info(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.file_info(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.file_info(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.file_info(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.file_info(path).await,
        }
    }

    /// What [`file_info`](Self::file_info) reports where the working tree spells the path as
    /// `path` does, and [`FileInfo::NotExist`] where it spells it otherwise. It stands beside
    /// `file_info` so that a provider holding its own index, which answers a path in any case,
    /// answers both in the one lookup a stage takes per target, as FUSE does. Every other provider
    /// answers `file_info`, which answers so only where the file system tells case apart.
    pub async fn file_info_as_spelled(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.file_info(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.file_info(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.file_info(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.file_info_as_spelled(path).await,
        }
    }

    /// What [`file_info`](Self::file_info) reports, read from the working tree rather than
    /// from the tree the path is tracked in.
    ///
    /// For a path known to lie outside the tracked revision tree and to exist in the
    /// filesystem alone — a merge sidecar, a scratch file. A provider serving tracked content
    /// virtually holds no node for one, so it cannot answer for it from what it tracks, and
    /// [`file_info`](Self::file_info) reports it absent. A caller asking about a path the
    /// revision does track asks there instead.
    pub async fn untracked_file_info(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.untracked_file_info(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.untracked_file_info(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.untracked_file_info(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.untracked_file_info(path).await,
        }
    }

    /// Whether the working tree holds a directory at each of `paths`, as a stat of each path
    /// answers, which folds case where the file system does, pushed to `held` in order: a file,
    /// nothing, or a path through a file holds none. A failure is answered.
    ///
    /// The OS provider, whose stats permission refuses, reads the paths side by side, and takes a
    /// path a stat is refused permission for as holding a directory. Every other provider reads
    /// [`file_info`](Self::file_info) one path at a time, and takes a path as that answers it, a
    /// refused stat included.
    pub async fn directories_held(
        &self,
        paths: Arc<[RelativePath]>,
        held: &mut Vec<bool>,
    ) -> Result<(), FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                held.reserve(paths.len());
                for path in paths.iter() {
                    held.push(this.file_info(path).await?.is_dir());
                }
            }
            StaticDispatchInstanceOperation::Os(this) => {
                return this.directories_held(paths, held).await;
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                held.reserve(paths.len());
                for path in paths.iter() {
                    held.push(this.file_info(path).await?.is_dir());
                }
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                held.reserve(paths.len());
                for path in paths.iter() {
                    held.push(this.file_info(path).await?.is_dir());
                }
            }
        }
        Ok(())
    }

    /// Whether the directory holding `path` holds a child named exactly as `path` spells it.
    ///
    /// The question a case resolution nearly always has, and one lookup answers it: no
    /// directory read and no string to hold the answer. `Some(false)` says the name is not
    /// held in this spelling rather than that it is absent, and `None` is the filesystem
    /// declining to say — macOS for every name, Windows past its path limit — which only
    /// [`names_folding_to`](Self::names_folding_to) answers.
    pub async fn holds_name_exactly(&self, path: &RelativePath) -> Option<bool> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.holds_name_exactly(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.holds_name_exactly(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.holds_name_exactly(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.holds_name_exactly(path).await,
        }
    }

    /// How a walk finds the entry a directory holds a name in under another case than the one it
    /// asks for ([`CaseLookup`]).
    pub fn case_lookup(&self) -> CaseLookup {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.case_lookup(),
            StaticDispatchInstanceOperation::Os(this) => this.case_lookup(),
            StaticDispatchInstanceOperation::Swfs(_) => CaseLookup::Listing,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.case_lookup(),
        }
    }

    /// Every spelling of `name` the directory at `path` holds that folds to the same name, and
    /// empty where no spelling is.
    ///
    /// Reads the directory, which is what answering for a spelling other than the one asked
    /// about takes. A caller that only needs to know whether its own spelling is the one on
    /// disk asks [`holds_name_exactly`](Self::holds_name_exactly).
    ///
    /// Names are claimed by the fold [`read_directory`](Self::read_directory) already carries,
    /// which is the same digest a node's children are matched on: a spelling this reports is one
    /// the tree would resolve to the same node. A link is not among them, a listing holding no
    /// entry for one.
    ///
    /// The OS and SWFS providers read the directory ([`names_in_listing_folding_to`]). FUSE
    /// answers without reading it.
    pub async fn names_folding_to(
        &self,
        path: &RelativePath,
        name: &str,
    ) -> Result<Vec<String>, FsError> {
        #[cfg(feature = "test-util")]
        self.directory_reads.fetch_add(1, Ordering::Relaxed);
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.names_folding_to(path, name).await,
            StaticDispatchInstanceOperation::Os(this) => {
                names_in_listing_folding_to(this.read_directory(path).await?, name).await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                names_in_listing_folding_to(this.read_directory(path).await?, name).await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.names_folding_to(path, name).await,
        }
    }

    /// The children of the directory at `path`, described as the repository tracks them.
    ///
    /// A link, a device and anything else the repository holds nothing for is left out, as is a
    /// name that could not be read: one unreadable name says nothing about the rest of the
    /// directory. A name that is not text is reported, nothing being possible with such a name
    /// that is not a guess.
    ///
    /// Returns rather than reads: the listing resolves entries as its consumer asks for them, so
    /// a directory of any width costs the same to hold and a consumer that stops early stops the
    /// walk with it. A path holding no directory is reported here rather than as a listing of
    /// nothing.
    pub async fn read_directory(&self, path: &RelativePath) -> Result<DirectoryListing, FsError> {
        #[cfg(feature = "test-util")]
        self.directory_reads.fetch_add(1, Ordering::Relaxed);
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.read_directory(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.read_directory(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.read_directory(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.read_directory(path).await,
        }
    }

    /// Where the content at `path` is read from, in this operation's view of the working tree.
    ///
    /// The provider's own business is where content is held, so it answers with a source rather
    /// than with content, a hash or a comparison: nothing here commits it to reading. Whether a
    /// file holds content already stored is [`file_holds_content`](Self::file_holds_content),
    /// which a provider keeping its own record answers without reading at all.
    ///
    /// A caller that needs the bytes — to address content matching nothing stored — takes its
    /// source from here rather than naming a host path the provider may not read through. A path
    /// holding no file, nothing or a directory, has no content: a provider that resolves the path
    /// to name a source reports `FileNotFound`, and one that names a host path without reading it
    /// leaves the read to fail. A provider that cannot name the content of a file reports why.
    pub async fn content_source(
        &self,
        path: &RelativePath,
    ) -> Result<lore_storage::ContentSource<'static>, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.content_source(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.content_source(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.content_source(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.content_source(path).await,
        }
    }

    /// Whether the file at `path` holds the content `previous` addresses, and `previous_size`
    /// bytes of it.
    ///
    /// How the answer is reached is the operation's own business. One materializing its files
    /// reads and measures them; one that records what it wrote answers from that record without
    /// reading anything. A file that cannot be read is reported as such rather than as either
    /// answer, so a caller does not act on a comparison that never happened.
    ///
    /// Takes the address to compare against rather than a change, so a caller holding both sides
    /// of one can ask about either. Reads no recorded modification time: a recorded time speaks
    /// for the node the current revision holds and answers for no other.
    ///
    /// `mtime` is the modification time the caller read for the file before asking, 0 where it read
    /// none. A provider that serves a matching file from the store records that time for it; the
    /// others ignore it.
    ///
    /// `established` carries what comparing this file has already settled, so a caller measuring
    /// one path against several addresses reads it no more than the answers require. A provider
    /// answering without reading leaves it untouched.
    pub async fn file_holds_content(
        &self,
        repository: Arc<RepositoryContext>,
        path: &RelativePath,
        mtime: u64,
        previous: Address,
        previous_size: u64,
        established: &lore_storage::ContentHashes,
    ) -> Result<NodeComparison, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                this.file_holds_content(
                    repository,
                    path,
                    mtime,
                    previous,
                    previous_size,
                    established,
                )
                .await
            }
            StaticDispatchInstanceOperation::Os(this) => {
                this.file_holds_content(
                    repository,
                    path,
                    mtime,
                    previous,
                    previous_size,
                    established,
                )
                .await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.file_holds_content(
                    repository,
                    path,
                    mtime,
                    previous,
                    previous_size,
                    established,
                )
                .await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.file_holds_content(
                    repository,
                    path,
                    mtime,
                    previous,
                    previous_size,
                    established,
                )
                .await
            }
        }
    }

    /// Whether `to` names the entry of the working tree `from` does, as another spelling of its
    /// name does on a file system that folds case: `None` where `from` names nothing, and `false`
    /// where `to` names nothing or another entry.
    ///
    /// A provider answers from the tree it serves. The OS provider reads the file system's own
    /// identity of each file, symbolic links followed. A provider serving a tree of its own, as
    /// FUSE and SWFS do, answers by the entry of that tree each path resolves to, any spelling of a
    /// name finding it, and a path its tree holds no entry at names nothing.
    pub async fn names_one_entry(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<Option<bool>, FsError> {
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.names_one_entry(from, to).await,
            StaticDispatchInstanceOperation::Os(this) => this.names_one_entry(from, to).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.names_one_entry(from, to).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.names_one_entry(from, to).await,
        }
    }

    /// Whether the content at `path` can be diffed, or must only be compared opaquely.
    ///
    /// Reads the head of the content, which is what telling text from an opaque format takes.
    /// Content that cannot be read is not diffable, there being nothing to diff, and neither is a
    /// path holding no file. A provider that cannot name the content of a file reports why
    /// ([`content_source`](Self::content_source)).
    ///
    /// Derived from [`content_source`](Self::content_source), except on FUSE, which reads the head
    /// of the content itself.
    pub async fn infer_is_diffable(&self, path: &RelativePath) -> Result<bool, FsError> {
        #[cfg(target_os = "linux")]
        if let StaticDispatchInstanceOperation::Fuse(this) = &self.dispatch {
            return this.infer_is_diffable(path).await;
        }
        let source = match self.content_source(path).await {
            Ok(source) => source,
            Err(FsError::FileNotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        };
        Ok(crate::infer::infer_is_diffable(&source)
            .await
            .unwrap_or(false))
    }

    /// Whether the content at `path` holds conflict markers, or the path holds no file.
    ///
    /// Content that cannot be opened or read holds none, a failed read logged at debug. A provider
    /// that cannot name the content of a file reports why
    /// ([`content_source`](Self::content_source)).
    ///
    /// Derived from [`content_source`](Self::content_source).
    pub async fn infer_is_conflicted(
        &self,
        path: &RelativePath,
    ) -> Result<ConflictMarkers, FsError> {
        let source = match self.content_source(path).await {
            Ok(source) => source,
            Err(FsError::FileNotFound(_)) => return Ok(ConflictMarkers::NoFile),
            Err(err) => return Err(err),
        };
        Ok(crate::infer::infer_is_conflicted(&source)
            .await
            .unwrap_or_else(|err| {
                lore_debug!("Conflict check cannot read {path}: {err}");
                ConflictMarkers::Absent
            }))
    }
}

impl InstanceWriteOperationImpl {
    /// Make a file executable (Unix) or set executable bit equivalent.
    ///
    /// On Windows, this is a no-op.
    pub async fn make_executable(
        &self,
        path: &RelativePath,
        executable: bool,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(_this) => panic!(),
            StaticDispatchInstanceOperation::Os(this) => {
                this.make_executable(path, executable).await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.make_executable(path, executable).await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.make_executable(path, executable).await
            }
        }
    }

    /// Create a directory if it doesn't exist (mkdir -p behavior).
    pub async fn create_dir_all(&self, path: &RelativePath) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.create_dir_all(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.create_dir_all(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.create_dir_all(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.create_dir_all(path).await,
        }
    }

    /// Writes `contents` to `path` in the file system the operation was opened on, replacing
    /// what is there. Empty contents leave an empty file.
    ///
    /// Raw bytes the caller holds, written as they are: the merged text a text conflict
    /// resolves to, and the empty base a merge leaves beside a file where the revision holds
    /// none. The path may well be one the revision tracks; the bytes are not, coming from the
    /// caller rather than from a node.
    ///
    /// Content a node addresses is written by [`write_node`](Self::write_node) or
    /// [`set_file_to_immutable_store_contents`](Self::set_file_to_immutable_store_contents),
    /// which take it from the immutable store rather than from the caller.
    pub async fn write_file(&self, path: &RelativePath, contents: Bytes) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.write_file(path, contents).await,
            StaticDispatchInstanceOperation::Os(this) => this.write_file(path, contents).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.write_file(path, contents).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.write_file(path, contents).await,
        }
    }

    /// Moves what the file system holds at `from` to `to`, unifying the two where `to` is
    /// occupied rather than refusing: a file takes the place of the file there, and a directory
    /// hands each of its children over before it goes, a child directory under these same
    /// rules. A child file replaces no file the destination holds: one holding the same content
    /// is removed, and one holding other content fails the move. A file moved to another
    /// spelling of its own name, where the working tree holds a file under each, is settled the
    /// same way.
    ///
    /// A `from` and `to` of different kinds, one a file and one a directory, is refused, there
    /// being no move that leaves one of them.
    ///
    /// A case change is a move like any other, `from` and `to` differing only in spelling. It
    /// is what the unification is for: a file system holding both spellings side by side leaves
    /// two entries to merge rather than one to rename. Where `to` names the entry `from` does,
    /// as it does on a file system that folds case, a refused rename is answered as refused and
    /// nothing is unified.
    pub async fn rename(&self, from: &RelativePath, to: &RelativePath) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.rename(from, to).await,
            StaticDispatchInstanceOperation::Os(this) => this.rename(from, to).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.rename(from, to).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.rename(from, to).await,
        }
    }

    /// Delete a file or empty directory.
    pub async fn remove(&self, path: &RelativePath) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.remove(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.remove(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.remove(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.remove(path).await,
        }
    }

    /// Delete the directory at `path`, which fails where `path` holds entries or is no
    /// directory, with [`FileNotFound`] where nothing stands at `path`.
    pub async fn remove_empty_directory(&self, path: &RelativePath) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.remove_empty_directory(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.remove_empty_directory(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.remove_empty_directory(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.remove_empty_directory(path).await,
        }
    }

    /// Delete a directory and all contents.
    pub async fn remove_recursive(&self, path: &RelativePath) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => this.remove_recursive(path).await,
            StaticDispatchInstanceOperation::Os(this) => this.remove_recursive(path).await,
            StaticDispatchInstanceOperation::Swfs(this) => this.remove_recursive(path).await,
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => this.remove_recursive(path).await,
        }
    }

    /// Write `node`'s content to `path`, creating the directory above it where it is missing,
    /// applying the node's mode, and reporting what the file looks like once written.
    ///
    /// One call rather than four because the steps are never useful apart, and each one asked
    /// separately resolves the same name against the root again.
    ///
    /// A path that cannot be read back once written is an error: what the file looks like is
    /// the point of the call, and a caller records a modified time from it.
    pub async fn write_node(
        &self,
        repository: Arc<RepositoryContext>,
        node: &Node,
        path: &RelativePath,
    ) -> Result<FileInfo, FsError> {
        if self.dry_run {
            return Ok(FileInfo::from_node_and_mtime(node, 0));
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                this.write_node(repository, node, path).await
            }
            StaticDispatchInstanceOperation::Os(this) => {
                this.write_node(repository, node, path).await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.write_node(repository, node, path).await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.write_node(repository, node, path).await
            }
        }
    }

    /// Sets the file at `path` to the content `address` names, reporting the fragment it came
    /// from and what the file looks like where the write reported it.
    ///
    /// The zero hash addresses no stored content and leaves an empty file, the store holding
    /// nothing to read it from. A caller materializing a tree asks here for every node and does
    /// not sort the empty ones out itself.
    ///
    /// Named by address rather than by node, so a caller holding an address alone -- one
    /// writing out content no revision describes -- reaches the same write.
    ///
    /// The file information is `None` where the write did not report it, which a caller needing
    /// it answers with [`file_info`](InstanceReadOperationImpl::file_info).
    pub async fn set_file_to_immutable_store_contents(
        &self,
        repository: Arc<RepositoryContext>,
        address: Address,
        path: &RelativePath,
    ) -> Result<(Fragment, Option<FileInfo>), FsError> {
        if self.dry_run {
            return Ok((Fragment::default(), None));
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(_this) => panic!(),
            StaticDispatchInstanceOperation::Os(this) => {
                this.set_file_to_immutable_store_contents(repository, address, path)
                    .await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.set_file_to_immutable_store_contents(repository, address, path)
                    .await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.set_file_to_immutable_store_contents(repository, address, path)
                    .await
            }
        }
    }

    /// Copy the contents of `source_path` to `destination_path`, with the destination being a
    /// scratch file that is not expected to be part of the repository even if it's in its path.
    pub async fn copy_file(
        &self,
        source_path: &RelativePath,
        destination_path: &RelativePath,
    ) -> Result<(), FsError> {
        if self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(_this) => panic!(),
            StaticDispatchInstanceOperation::Os(this) => {
                this.copy_file(source_path, destination_path).await
            }
            StaticDispatchInstanceOperation::Swfs(this) => {
                this.copy_file(source_path, destination_path).await
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.copy_file(source_path, destination_path).await
            }
        }
    }

    /// Receives a report from a commit of the instance's repository: the commit read `path` through
    /// this operation and stored its content as `address`, `size` bytes long, with `mode`.
    /// The commit records `mtime` for the path, the time the file showed before the commit read it.
    /// The commit reports each file it reads from the working tree before it passes the revision
    /// containing those files to [`committed`](Self::committed). It does not report view-excluded
    /// files, whose content it takes from the staged node. Dry runs and failed commits report the
    /// content they stored but pass no revision. The report is forwarded only where the provider
    /// holds its state in a `State` ([`FilesystemProvider::holds_state`]).
    ///
    /// # Implementation notes
    ///
    /// - **`OsFilesystem`**: does nothing.
    /// - **SWFS**: records the path. Once the commit is known to have succeeded, the thaw names
    ///   the path so SWFS drops the change it holds there.
    /// - **FUSE**: keeps the report with the record it made while serving the file.
    ///   `committed` uses that record to serve the file without resolving its path again.
    pub fn stored(&self, path: &RelativePath, address: Address, size: u64, mode: u16, mtime: u64) {
        if !self.holds_state {
            return;
        }
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                this.stored(path, address, size, mode, mtime);
            }
            StaticDispatchInstanceOperation::Os(_) => {}
            // A dry run's thaw must name nothing the commit stored: the file is still the
            // user's change. Counted as a change, so the thaw names the path whether or not the
            // commit goes on to hand its revision over.
            StaticDispatchInstanceOperation::Swfs(this) => {
                if !self.dry_run {
                    this.stored(path, address, size, mode, mtime);
                    self.record_change();
                }
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.stored(path, address, size, mode, mtime);
            }
        }
    }

    /// Takes `committed` as the working tree's revision. A commit of the instance's repository
    /// stored this revision from the files it read through this operation, made it current and
    /// flushed it. It is passed on only outside a dry run and only where the provider holds its
    /// state in a `State` ([`FilesystemProvider::holds_state`]), and that counts as a change. A
    /// failure is logged as a warning, and the commit stands. A commit of a link alone or of a
    /// layer is refused on such a provider: either would make a revision current without passing it
    /// to the provider.
    ///
    /// `committed` is the State the commit stored, not a copy. Avoid keeping it after the call. The
    /// commit may modify it and reuse it as the staged anchor for local changes it did not commit.
    ///
    /// # Implementation notes
    ///
    /// - **`OsFilesystem`**: does nothing.
    /// - **SWFS**: does nothing. When the operation thaws, the mount serves the
    ///   revision the instance stores.
    /// - **FUSE**: serves from `committed`, rather than from `write/`, each file the commit read
    ///   that nothing has written to since; such a file leaves `write/`.
    pub async fn committed(
        &self,
        repository: Arc<RepositoryContext>,
        committed: Arc<State>,
    ) -> Result<(), FsError> {
        if !self.holds_state || self.dry_run {
            return Ok(());
        }
        self.record_change();
        match &self.dispatch {
            #[cfg(feature = "test-util")]
            StaticDispatchInstanceOperation::Test(this) => {
                this.committed(repository, committed).await
            }
            StaticDispatchInstanceOperation::Os(_) | StaticDispatchInstanceOperation::Swfs(_) => {
                Ok(())
            }
            #[cfg(target_os = "linux")]
            StaticDispatchInstanceOperation::Fuse(this) => {
                this.committed(repository, committed).await
            }
        }
    }
}

/// The operation behind [`StaticDispatchInstanceOperation::Test`], which the crate's tests
/// begin from a filesystem provider of their own.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use bytes::Bytes;
    use lore_base::error::Cancelled;
    use lore_base::error::FileNotFound;
    use lore_base::error::LocalModifications;
    use lore_base::types::Fragment;
    use lore_error_set::prelude::*;
    use parking_lot::Mutex;

    use crate::fs::filesystem_provider::CaseLookup;
    use crate::fs::filesystem_provider::DirectoryListing;
    use crate::fs::filesystem_provider::FileInfo;
    use crate::fs::filesystem_provider::FilesystemDiffContext;
    use crate::fs::filesystem_provider::FsError;
    use crate::fs::filesystem_provider::HoldOptions;
    use crate::lore::Address;
    use crate::lore::Hash;
    use crate::node::Node;
    use crate::node::NodeID;
    use crate::repository::RepositoryContext;
    use crate::state::ChangeStream;
    use crate::state::FilesystemDiffStats;
    use crate::state::NodeComparison;
    use crate::state::State;
    use crate::state::StateError;
    use crate::util::path::RelativePath;

    /// Each `hold_state` call recorded as `(target revision, options)`.
    pub type HoldCalls = Arc<Mutex<Vec<(Hash, HoldOptions)>>>;

    /// Each `committed` call recorded as `(revision handed over, current revision at the call,
    /// whether the State handed over holds no staged or dirty node)`.
    pub type CommittedCalls = Arc<Mutex<Vec<(Hash, Hash, bool)>>>;

    /// Each `stored` call recorded as `(path, address, size, mode, whether a revision had been
    /// handed over before the call)`.
    pub type StoredCalls = Arc<Mutex<Vec<(String, Address, u64, u16, bool)>>>;

    /// What a [`TestOperation`] call a [`PathHook`] runs at answers for a path.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PathCall {
        /// The file information of the path.
        FileInfo,
        /// Where the content at the path is read from.
        ContentSource,
        /// The spellings of a name the directory at the path holds.
        Spellings,
        /// The entries of the directory at the path.
        Listing,
        /// The create of the directory at the path and its ancestors.
        DirectoryCreate,
        /// The write of a node's content to the path.
        Write,
        /// The removal of the single entry at the path.
        Remove,
        /// The rename of the entry at the path.
        Rename,
    }

    /// What a [`TestOperation`] awaits once it has answered a call for a path and before it hands
    /// the answer back, given the call and the path: the points a test holds a task at.
    pub type PathHook = Arc<
        dyn Fn(PathCall, &RelativePath) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
    >;

    /// Answers the reads and the directory create these tests make, refuses each rename unless
    /// `refuses_rename` says otherwise, and records each finalize, `stored` and `committed` call,
    /// hold, warm-up of the held ignore file and recursive removal, which removes nothing. Where it
    /// reads from a directory, it also writes and removes single entries there. `write_fails` fails
    /// only the directory create. Every other member panics.
    #[derive(Default)]
    pub struct TestOperation {
        pub file_info_count: Arc<AtomicUsize>,
        /// Awaited once each file information, content source, spellings of a name, listing of a
        /// directory, directory create, node write, single removal and rename is answered, where
        /// given. A file information, content source or spellings of a name the provider was told
        /// to fail returns at once.
        pub path_hook: Option<PathHook>,
        /// Whether `holds_name_exactly` and `names_folding_to` read the directory the provider
        /// reads from, where it reads from one, rather than answering as `holds_paths` says.
        pub reads_spellings: bool,
        pub holds_name_count: Arc<AtomicUsize>,
        pub names_folding_count: Arc<AtomicUsize>,
        pub finalize_events: Arc<Mutex<Vec<bool>>>,
        /// How many finalizes were told the work failed.
        pub failed_finalizes: Arc<AtomicUsize>,
        pub finalize_fails: bool,
        pub write_fails: bool,
        /// Whether the provider cannot describe any path, as one that cannot stat the working
        /// tree.
        pub file_info_fails: bool,
        /// Paths the provider cannot describe.
        pub failing_file_infos: Arc<Mutex<Vec<String>>>,
        /// Paths whose content the provider cannot compare with stored content.
        pub failing_comparisons: Arc<Mutex<Vec<String>>>,
        /// Paths whose file information answers `Cancelled`.
        pub cancelled_file_infos: Arc<Mutex<Vec<String>>>,
        /// Directories the provider cannot read for the spellings of a name.
        pub failing_spellings: Arc<Mutex<Vec<String>>>,
        pub holds_paths: bool,
        /// Whether the provider cannot name the content at any path.
        pub content_source_fails: bool,
        /// Whether the provider holds no file at any path.
        pub content_source_missing: bool,
        pub hold_calls: HoldCalls,
        /// How many times the held ignore file was read into the store
        /// ([`InstanceWriteOperationImpl::warm_held_ignore_file`]).
        pub warm_count: Arc<AtomicUsize>,
        pub stored_calls: StoredCalls,
        pub committed_calls: CommittedCalls,
        /// Whether each `committed` call fails.
        pub committed_fails: bool,
        /// The operation file information and content are read through, where given.
        pub reads: Option<crate::fs::os::OsOperation>,
        /// Whether each hold is refused for local changes.
        pub hold_refuses: bool,
        /// Paths whose scan fails, as one over a working tree that cannot be read does.
        pub failing_scans: Arc<Mutex<Vec<String>>>,
        /// Paths whose scan finds the named node of the tree it walks stale, and queues it for
        /// discarding where it is handed a queue.
        pub stale_on_scan: Arc<Mutex<Vec<(String, NodeID)>>>,
        /// Paths each recursive removal was asked for, which removes nothing.
        pub removed: Arc<Mutex<Vec<String>>>,
        /// How `names_one_entry` answers.
        pub identity: TestIdentity,
        /// What `case_lookup` answers.
        pub case_lookup: CaseLookup,
        /// How many directories were read.
        pub directory_reads: Arc<AtomicUsize>,
        /// How many directory creates were asked for.
        pub directory_creates: Arc<AtomicUsize>,
        /// Paths each removal of an empty directory was asked for.
        pub empty_directory_removals: Arc<Mutex<Vec<String>>>,
        /// How many renames were asked for.
        pub rename_count: Arc<AtomicUsize>,
        /// The error that refuses each rename, by the number of renames asked for before it, or
        /// `None` to carry it out in the directory the provider reads from. Without it, or without
        /// a directory to read from, every rename is refused.
        pub refuses_rename: Option<fn(usize) -> Option<FsError>>,
    }

    /// How a [`TestOperation`] answers `names_one_entry`.
    #[derive(Clone, Copy, Debug, Default)]
    pub enum TestIdentity {
        /// From the paths as spelled, as a file system that does not fold case does.
        #[default]
        Exact,
        /// From the paths folded, as a file system that folds case does.
        Folded,
        /// As though `from` names nothing, as a path whose entry is gone does.
        NamesNothing,
        /// With an error, as a file system that cannot read what a path names does.
        Fails,
    }

    impl TestOperation {
        /// Records the finalize, the writes it was told the operation made, and whether it was told
        /// the work failed.
        pub(super) fn finalize(&self, changes_made: bool, succeeded: bool) -> Result<(), FsError> {
            if !succeeded {
                self.failed_finalizes.fetch_add(1, Ordering::Relaxed);
            }
            self.finalize_events.lock().push(changes_made);
            if self.finalize_fails {
                return Err(FsError::internal("Finalize failed"));
            }
            Ok(())
        }

        /// What the provider was told to hold, which for the default is a path the filesystem
        /// does not hold.
        fn held(&self) -> FileInfo {
            if self.holds_paths {
                FileInfo::File {
                    executable: None,
                    size: 0,
                    mtime: 0,
                }
            } else {
                FileInfo::NotExist
            }
        }

        /// Records the target revision and the options it was given, rather than acting on
        /// either, having no State to hold, then refuses for local changes where told to.
        pub(super) fn hold_state(
            &self,
            target: &State,
            options: HoldOptions,
        ) -> Result<(), FsError> {
            self.hold_calls.lock().push((target.revision(), options));
            if self.hold_refuses {
                return Err(LocalModifications.into());
            }
            Ok(())
        }
    }

    impl TestOperation {
        /// Reports a working tree holding exactly what the state does, which is what a walk over a
        /// tree with nothing to reconcile answers, except where the provider was told the path's
        /// scan fails or finds a node stale.
        pub fn changes_from_filesystem_to_state(
            &self,
            diff: FilesystemDiffContext,
        ) -> ChangeStream<FilesystemDiffStats> {
            let path = diff.filesystem_path.as_str();
            if let Some(discards) = diff.discards.as_ref() {
                let stale: Vec<NodeID> = self
                    .stale_on_scan
                    .lock()
                    .iter()
                    .filter(|(stale_path, _)| stale_path == path)
                    .map(|(_, node)| *node)
                    .collect();
                discards.queue(diff.from.state.clone(), diff.from.repository.clone(), stale);
            }
            if self
                .failing_scans
                .lock()
                .iter()
                .any(|failing| failing == path)
            {
                return ChangeStream::spawn(|_changes| async {
                    Err(StateError::internal("The working tree cannot be read"))
                });
            }
            ChangeStream::nothing()
        }

        /// Counts the lookup, and reports what the directory it reads from holds where given and
        /// otherwise what the provider was told to hold, except where it was told it cannot
        /// describe the path or that describing it answers `Cancelled`.
        pub async fn file_info(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
            self.file_info_count.fetch_add(1, Ordering::AcqRel);
            if self.file_info_fails
                || self
                    .failing_file_infos
                    .lock()
                    .iter()
                    .any(|failing| failing == path.as_str())
            {
                return Err(FsError::internal("File information failed"));
            }
            if self
                .cancelled_file_infos
                .lock()
                .iter()
                .any(|cancelled| cancelled == path.as_str())
            {
                return Err(Cancelled.into());
            }
            let info = match &self.reads {
                Some(reads) => reads.file_info(path).await,
                None => Ok(self.held()),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::FileInfo, path).await;
            }
            info
        }

        /// Reports what the provider was told to hold, without counting: the lookup counts
        /// read what went through the tracked tree, which this did not.
        #[allow(clippy::unused_async)]
        pub async fn untracked_file_info(&self, _path: &RelativePath) -> Result<FileInfo, FsError> {
            Ok(self.held())
        }

        /// Counts the lookup and reports the spelling asked about as the one held, so a
        /// resolver reading through this one settles a path without reading a directory; where
        /// `reads_spellings` says so, answers as the directory the provider reads from holds it.
        pub async fn holds_name_exactly(&self, path: &RelativePath) -> Option<bool> {
            self.holds_name_count.fetch_add(1, Ordering::AcqRel);
            if self.reads_spellings
                && let Some(reads) = &self.reads
            {
                return reads.holds_name_exactly(path).await;
            }
            Some(self.holds_paths)
        }

        /// Counts the read, fails where the directory is among `failing_spellings`, and answers the
        /// spellings the directory the provider reads from holds where `reads_spellings` says so,
        /// and otherwise the name alone where it holds paths.
        pub async fn names_folding_to(
            &self,
            path: &RelativePath,
            name: &str,
        ) -> Result<Vec<String>, FsError> {
            self.names_folding_count.fetch_add(1, Ordering::AcqRel);
            if self
                .failing_spellings
                .lock()
                .iter()
                .any(|failing| failing == path.as_str())
            {
                return Err(FsError::internal("Reading the spellings failed"));
            }
            let spellings = match &self.reads {
                Some(reads) if self.reads_spellings => {
                    super::names_in_listing_folding_to(reads.read_directory(path).await?, name)
                        .await
                }
                _ if self.holds_paths => Ok(vec![name.to_string()]),
                _ => Ok(vec![]),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::Spellings, path).await;
            }
            spellings
        }

        /// This provider's
        /// [`case_lookup`](crate::fs::filesystem_provider::InstanceReadOperationImpl::case_lookup).
        pub fn case_lookup(&self) -> CaseLookup {
            self.case_lookup
        }

        /// Counts the read and lists the directory the provider reads from, and panics where it
        /// reads from none.
        pub async fn read_directory(
            &self,
            path: &RelativePath,
        ) -> Result<DirectoryListing, FsError> {
            self.directory_reads.fetch_add(1, Ordering::AcqRel);
            let listing = match &self.reads {
                Some(reads) => reads.read_directory(path).await,
                None => panic!("Test operation reads no directory"),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::Listing, path).await;
            }
            listing
        }

        /// The file under the directory the provider reads from. Reports no file where the
        /// provider was told it holds none, fails where it was told it cannot name content, and
        /// panics where it reads from no directory.
        pub async fn content_source(
            &self,
            path: &RelativePath,
        ) -> Result<lore_storage::ContentSource<'static>, FsError> {
            if self.content_source_missing {
                return Err(FileNotFound {
                    resource: path.to_string(),
                }
                .into());
            }
            if self.content_source_fails {
                return Err(FsError::internal("Content source failed"));
            }
            let source = match &self.reads {
                Some(reads) => reads.content_source(path).await,
                None => panic!("Test operation unimplemented except finalize"),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::ContentSource, path).await;
            }
            source
        }

        /// Fails where the provider was told it cannot compare the path, and otherwise compares the
        /// file under the directory the provider reads from, and panics where it reads from none.
        pub async fn file_holds_content(
            &self,
            repository: Arc<RepositoryContext>,
            path: &RelativePath,
            mtime: u64,
            previous: Address,
            previous_size: u64,
            established: &lore_storage::ContentHashes,
        ) -> Result<NodeComparison, FsError> {
            if self
                .failing_comparisons
                .lock()
                .iter()
                .any(|failing| failing == path.as_str())
            {
                return Err(FsError::internal("Comparison failed"));
            }
            match &self.reads {
                Some(reads) => {
                    reads
                        .file_holds_content(
                            repository,
                            path,
                            mtime,
                            previous,
                            previous_size,
                            established,
                        )
                        .await
                }
                None => panic!("Test operation unimplemented except finalize"),
            }
        }

        /// Uses [`TestIdentity`] to answer from the paths alone.
        #[allow(clippy::unused_async)]
        pub async fn names_one_entry(
            &self,
            from: &RelativePath,
            to: &RelativePath,
        ) -> Result<Option<bool>, FsError> {
            match self.identity {
                TestIdentity::Exact => Ok(Some(from.as_str() == to.as_str())),
                TestIdentity::Folded => Ok(Some(from.as_lowercase_str() == to.as_lowercase_str())),
                TestIdentity::NamesNothing => Ok(None),
                TestIdentity::Fails => Err(FsError::internal("The entries cannot be told apart")),
            }
        }
    }

    impl TestOperation {
        /// This provider's
        /// [`make_executable`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::make_executable).
        #[allow(clippy::unused_async)]
        pub async fn make_executable(
            &self,
            _path: &RelativePath,
            _executable: bool,
        ) -> Result<(), FsError> {
            panic!("Test operation unimplemented except finalize")
        }

        /// Creates the directory under the directory the provider reads from, where it reads from
        /// one, and otherwise succeeds without a tree behind it; fails where the provider was told
        /// writes fail. Counts each call in `directory_creates`, and awaits `path_hook` before it
        /// hands the result back, where given.
        pub async fn create_dir_all(&self, path: &RelativePath) -> Result<(), FsError> {
            self.directory_creates.fetch_add(1, Ordering::Relaxed);
            let created = match (&self.reads, self.write_fails) {
                (_, true) => Err(FsError::internal("Write failed")),
                (Some(reads), false) => reads.create_dir_all(path).await,
                (None, false) => Ok(()),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::DirectoryCreate, path).await;
            }
            created
        }

        /// Writes under the directory the provider reads from, and panics where it reads from none.
        pub async fn write_file(
            &self,
            path: &RelativePath,
            contents: Bytes,
        ) -> Result<(), FsError> {
            match &self.reads {
                Some(reads) => reads.write_file(path, contents).await,
                None => panic!("Test operation unimplemented except finalize"),
            }
        }

        /// Counts the rename, and refuses it, as a file system that cannot carry it does, or
        /// carries it out as `refuses_rename` says. Awaits `path_hook` for `from` once the rename
        /// has answered, where given.
        pub async fn rename(&self, from: &RelativePath, to: &RelativePath) -> Result<(), FsError> {
            let asked = self.rename_count.fetch_add(1, Ordering::AcqRel);
            let renamed = match (&self.reads, self.refuses_rename) {
                (Some(reads), Some(refuses)) => match refuses(asked) {
                    Some(refused) => Err(refused),
                    None => reads.rename(from, to).await,
                },
                _ => Err(FsError::internal("Rename refused")),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::Rename, from).await;
            }
            renamed
        }

        /// Removes under the directory the provider reads from, and panics where it reads from
        /// none. Awaits `path_hook` once the removal has answered, where given.
        pub async fn remove(&self, path: &RelativePath) -> Result<(), FsError> {
            let removed = match &self.reads {
                Some(reads) => reads.remove(path).await,
                None => panic!("Test operation unimplemented except finalize"),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::Remove, path).await;
            }
            removed
        }

        /// Records the path and removes under the directory the provider reads from, and panics
        /// where it reads from none.
        pub async fn remove_empty_directory(&self, path: &RelativePath) -> Result<(), FsError> {
            self.empty_directory_removals.lock().push(path.to_string());
            match &self.reads {
                Some(reads) => reads.remove_empty_directory(path).await,
                None => panic!("Test operation unimplemented except finalize"),
            }
        }

        /// Records the path, removing nothing.
        #[allow(clippy::unused_async)]
        pub async fn remove_recursive(&self, path: &RelativePath) -> Result<(), FsError> {
            self.removed.lock().push(path.to_string());
            Ok(())
        }

        /// Writes under the directory the provider reads from, and panics where it reads from none.
        /// Awaits `path_hook` once the write has answered, where given.
        pub async fn write_node(
            &self,
            repository: Arc<RepositoryContext>,
            node: &Node,
            path: &RelativePath,
        ) -> Result<FileInfo, FsError> {
            let written = match &self.reads {
                Some(reads) => reads.write_node(repository, node, path).await,
                None => panic!("Test operation unimplemented except finalize"),
            };
            if let Some(hook) = &self.path_hook {
                hook(PathCall::Write, path).await;
            }
            written
        }

        /// This provider's
        /// [`set_file_to_immutable_store_contents`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::set_file_to_immutable_store_contents).
        #[allow(clippy::unused_async)]
        pub async fn set_file_to_immutable_store_contents(
            &self,
            _repository: Arc<RepositoryContext>,
            _address: Address,
            _path: &RelativePath,
        ) -> Result<(Fragment, Option<FileInfo>), FsError> {
            panic!("Test operation unimplemented except finalize")
        }

        /// This provider's
        /// [`copy_file`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::copy_file).
        #[allow(clippy::unused_async)]
        pub async fn copy_file(
            &self,
            _source_path: &RelativePath,
            _destination_path: &RelativePath,
        ) -> Result<(), FsError> {
            panic!("Test operation unimplemented except finalize")
        }

        /// Records what was stored, and whether a revision had been handed over before.
        pub fn stored(
            &self,
            path: &RelativePath,
            address: Address,
            size: u64,
            mode: u16,
            _mtime: u64,
        ) {
            let handed_over = !self.committed_calls.lock().is_empty();
            self.stored_calls.lock().push((
                path.as_str().to_owned(),
                address,
                size,
                mode,
                handed_over,
            ));
        }

        /// Records the revision it was given, the current revision at the call and whether the
        /// State is clean, and fails where the provider was told to.
        pub async fn committed(
            &self,
            repository: Arc<RepositoryContext>,
            committed: Arc<State>,
        ) -> Result<(), FsError> {
            let (current, _) = crate::instance::load_current_anchor(&repository)
                .await
                .forward_any::<FsError>("loading the current anchor")?;
            let staged_or_dirty = committed
                .node_has_staged_or_dirty_children(repository, crate::node::ROOT_NODE)
                .await
                .forward_any::<FsError>("reading the committed State")?;
            self.committed_calls
                .lock()
                .push((committed.revision(), current, !staged_or_dirty));
            if self.committed_fails {
                return Err(FsError::internal("Taking the committed revision failed"));
            }
            Ok(())
        }
    }
}
