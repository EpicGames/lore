// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::io::Read;

use futures::StreamExt;
use lore_base::fs::lock::FSLock;
use lore_base::types::BranchPoint;
pub mod clone;
pub mod create;
pub mod delete;
pub mod dump;
pub mod info;
pub mod list;
pub mod prefetch;
pub mod reference;
pub mod rename;
pub mod status;
pub mod store;
pub mod verify;
mod write_token;

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use dashmap::DashMap;
use lore_base::lore_spawn_guarded;
use lore_error_set::prelude::*;
use lore_storage::local::store_lock::StoreGuard;
use lore_transport::Connection;
use lore_transport::ProtocolError;
use lore_transport::RepositoryData;
use lore_transport::SessionPool;
use serde::Deserialize;
use serde::Serialize;
use zerocopy::IntoBytes;

use crate::branch;
use crate::branch::BranchLatestStatus;
use crate::errors::*;
use crate::event;
use crate::filter;
use crate::filter::Filter;
use crate::find;
use crate::find::FindError;
use crate::fs::filesystem_provider::FilesystemProvider;
use crate::fs::filesystem_provider::with_read_operation;
use crate::fs::mount_manager::MountRecord;
use crate::fs::mount_manager_state::MountManagerState;
use crate::fs::os::OsFilesystem;
use crate::global::GlobalConfig;
use crate::global::external_dir::create_external_dir;
use crate::global::external_dir::resolve::resolve;
use crate::hash;
use crate::instance::InstanceId;
use crate::interface::LoreBranchLocation;
use crate::interface::LoreGlobalArgs;
use crate::interface::LoreString;
use crate::layer;
use crate::lock::causal_client::moves;
use crate::lock::causal_client::route::OwningRepository;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_warn;
use crate::metadata::Metadata;
use crate::protocol;
use crate::protocol::RemoteEndpoint;
use crate::protocol::RemoteFuture;
use crate::revision;
use crate::revision::sync;
use crate::revision::sync::SyncOptions;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::runtime::unless_cancelled;
use crate::shared_store::get_shared_store_for_repo;
use crate::shared_store::get_shared_store_path_for_repo;
use crate::state;
use crate::state::CanReadRepository;
use crate::state::allow_all_repositories;
use crate::store::ImmutableStore;
use crate::store::KeyType;
use crate::store::MutableStore;
use crate::store::ReadConsistency;
use crate::store::immutable::ImmutableStoreCreateOptions;
use crate::store::immutable::ImmutableStoreSettings;
use crate::util;
use crate::util::path::PathError;
use crate::util::path::RelativePath;
use crate::util::path::make_absolute;

/// Details of the branch involved in a branch switch.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchSwitchData {
    /// Branch identifier.
    pub id: BranchId,
    /// Branch name.
    pub name: LoreString,
    /// Latest revision known locally for the branch.
    pub latest_local: Hash,
    /// Latest revision known on the remote for the branch.
    pub latest_remote: Hash,
    /// Revision the branch is switched to.
    pub revision: Hash,
    /// Where the branch exists: local, remote, or both.
    pub location: LoreBranchLocation,
}

impl LoreBranchSwitchData {
    fn new(
        id: BranchId,
        name: &str,
        latest_local: Hash,
        latest_remote: Hash,
        revision: Hash,
        location: LoreBranchLocation,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            latest_local,
            latest_remote,
            revision,
            location,
        }
    }
}

/// Data for the event emitted when a branch switch starts.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchSwitchBeginEventData {
    /// Details of the branch being switched to.
    pub branch: LoreBranchSwitchData,
}

/// Data for the event emitted when a branch switch finishes.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchSwitchEndEventData {
    /// Details of the branch that was switched to.
    pub branch: LoreBranchSwitchData,
}

/// Data for the event emitted when a repository dump starts.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryDumpBeginEventData {
    /// Repository identifier.
    pub repository: RepositoryId,
    /// Revision being dumped.
    pub revision: Hash,
}

/// Data for the event emitted when a repository dump finishes.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryDumpEndEventData {
    /// Placeholder field. The event carries no data.
    pub _unused: u32,
}

/// Data for the event emitted when a repository configuration value is read.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryConfigGetEventData {
    /// Configuration key.
    pub key: LoreString,
    /// Configuration value for the key.
    pub value: LoreString,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct RepositoryConfig {
    pub remote_url: Option<String>,
    pub identity: Option<String>,
    #[serde(alias = "global_store_to_use")]
    pub shared_store_to_use: Option<SharedStoreToUseConfig>,
    pub store: Option<StoreConfig>,
    pub file: Option<FileConfig>,
    pub vfs: Option<VfsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncConfig>,
}

impl RepositoryConfig {
    pub fn validate(&self) -> Result<(), RepositoryError> {
        let vfs = self.vfs_type();
        if vfs.is_virtual()
            && !matches!(
                self.shared_store_to_use.as_ref(),
                Some(SharedStoreToUseConfig {
                    use_shared_store: Some(true),
                    ..
                })
            )
        {
            return Err(RepositoryError::internal(format!(
                "Using the {vfs} VFS without a shared store"
            )));
        }
        Ok(())
    }

    /// The VFS serving the instance's working tree. A config without a `[vfs]` section names
    /// none, which is what [`VfsType::None`] says, not a fallback.
    pub fn vfs_type(&self) -> VfsType {
        self.vfs
            .as_ref()
            .map_or(VfsType::None, |vfs_config| vfs_config.vfs_type)
    }

    /// The time a virtual clone's files show where no swap has recorded one: the config's, or now
    /// where the config holds none.
    pub fn vfs_base_time(&self) -> u64 {
        self.vfs
            .as_ref()
            .and_then(|vfs_config| vfs_config.base_time)
            .unwrap_or_else(util::time::timestamp)
    }
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct StoreConfig {
    pub max_capacity: Option<usize>,
    pub eviction_delay: Option<usize>,
    pub max_size: Option<usize>,
    pub compaction_delay: Option<usize>,
    pub verify_write: Option<bool>,
    /// Keep the content of files commands fetch from the remote, and of those they write, in the
    /// store. Instances that share a store with others want this, so a second instance at the same
    /// revision reads content locally rather than fetching all of it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_payloads: Option<bool>,
}

impl StoreConfig {
    /// The limits and delays a new instance's config and a new shared store's config hold.
    pub fn client_default() -> Self {
        StoreConfig {
            max_capacity: Some(2_000_000),
            eviction_delay: Some(30),
            max_size: Some(10 * 1024 * 1024 * 1024),
            compaction_delay: Some(50),
            verify_write: None,
            cache_payloads: None,
        }
    }

    /// [`Self::client_default`], with `max_capacity` fragments and `max_size` bytes in place of the
    /// default limits where they are not 0.
    pub fn client_default_with_limits(max_capacity: u64, max_size: u64) -> Self {
        StoreConfig {
            max_capacity: (max_capacity != 0).then_some(max_capacity as usize),
            max_size: (max_size != 0).then_some(max_size as usize),
            ..StoreConfig::default()
        }
        .with_default_limits()
    }

    /// This config, with the limits and delays it leaves out taken from [`Self::client_default`].
    pub fn with_default_limits(&self) -> Self {
        let default = Self::client_default();
        StoreConfig {
            max_capacity: self.max_capacity.or(default.max_capacity),
            eviction_delay: self.eviction_delay.or(default.eviction_delay),
            max_size: self.max_size.or(default.max_size),
            compaction_delay: self.compaction_delay.or(default.compaction_delay),
            ..self.clone()
        }
    }

    pub fn to_options(&self) -> ImmutableStoreCreateOptions {
        ImmutableStoreCreateOptions {
            max_capacity: Some(self.max_capacity.unwrap_or_default()),
            eviction_delay: Some(
                self.eviction_delay
                    .map_or_default(|sec| Duration::from_secs(sec as u64)),
            ),
            max_size: Some(self.max_size.unwrap_or_default()),
            compaction_delay: Some(
                self.compaction_delay
                    .map_or_default(|sec| Duration::from_secs(sec as u64)),
            ),
        }
    }
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsType {
    #[default]
    None,
    Swfs,
    Fuse,
}

impl std::fmt::Display for VfsType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            VfsType::None => "none",
            VfsType::Swfs => "swfs",
            VfsType::Fuse => "fuse",
        })
    }
}

impl VfsType {
    /// Whether the working tree is a mount the service makes, SWFS or FUSE, whose `.lore`
    /// directory lives outside it, rather than a plain directory.
    pub fn is_virtual(self) -> bool {
        matches!(self, VfsType::Swfs | VfsType::Fuse)
    }
}

#[error_set]
pub enum VfsConfigError {}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct VfsConfig {
    pub vfs_type: VfsType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_time: Option<u64>,
}

/// Decides whether the automatic incremental background GC (evictor + compactor) is
/// spawned for a freshly opened store, returning the caps to spawn it with or
/// [`ImmutableStoreCreateOptions::none`] to leave it unspawned.
///
/// Incremental GC is the default on write operations (`!read_only`). It is
/// suppressed by `--no-gc` and on dry-run commands (`suppress_incremental`, which
/// the caller folds together), since a dry run adds no content to collect and its
/// background tasks would otherwise race its own teardown. Read-only opens never
/// spawn it. When enabled but the repository has no `[store]` config, the built-in
/// [`StoreConfig::client_default`] caps apply.
#[lore_macro::test_pub]
fn incremental_gc_options(
    read_only: bool,
    suppress_incremental: bool,
    config_store: Option<&StoreConfig>,
) -> ImmutableStoreCreateOptions {
    if !read_only && !suppress_incremental {
        config_store
            .cloned()
            .unwrap_or_else(StoreConfig::client_default)
            .to_options()
    } else {
        ImmutableStoreCreateOptions::none()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FileConfig {
    direct_write: Option<bool>,
    flush_write: Option<bool>,
}

impl Default for FileConfig {
    fn default() -> Self {
        FileConfig {
            direct_write: Some(false),
            flush_write: Some(false),
        }
    }
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct SyncConfig {
    /// Fetch every tree block and name table of the target in bulk before a sync walks it,
    /// rather than each as the walk reaches it. It fetches the whole tree whatever the view, so
    /// it suits instances whose syncs walk most of a large tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefetch_tree: Option<bool>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct SharedStoreToUseConfig {
    #[serde(alias = "use_global_store")]
    pub use_shared_store: Option<bool>,
    #[serde(alias = "global_store_path")]
    pub shared_store_path: Option<String>,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// Whether a repository being created or cloned should be backed by a shared store.
///
/// `Inherit` is zero so a zero-initialized C struct keeps following the machine's
/// `use_shared_store_automatically` setting, as callers have always relied on. `Disabled` exists
/// because that inherited setting is otherwise unconditional: without it, a caller on a machine
/// that opts in automatically has no way to ask for a repository backed by its own store.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    Debug,
    Default,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub enum LoreSharedStoreMode {
    /// Follow the machine's `use_shared_store_automatically` global setting.
    #[default]
    Inherit = 0,
    /// Always back the repository with a shared store.
    Enabled = 1,
    /// Never back the repository with a shared store, whatever the global config says.
    Disabled = 2,
}

lore_base::carries_no_text!(LoreSharedStoreMode);

impl LoreSharedStoreMode {
    /// The mode a repository whose working tree `vfs` serves is made with. A virtual one always
    /// uses a shared store: an SWFS instance keeps its content there, and the service finds the
    /// FUSE instances it mounts through the shared stores when it starts. So
    /// [`Inherit`](Self::Inherit) enables one for it, and [`Disabled`](Self::Disabled) is refused.
    pub fn for_vfs(self, vfs: VfsType) -> Result<Self, InvalidArguments> {
        match self {
            _ if !vfs.is_virtual() => Ok(self),
            Self::Disabled => Err(InvalidArguments {
                reason: format!(
                    "An instance with the {vfs} VFS always uses a shared store, so it can't be \
                     made with the shared store disabled"
                ),
            }),
            Self::Inherit | Self::Enabled => Ok(Self::Enabled),
        }
    }
}

impl SharedStoreToUseConfig {
    pub fn from_api_args(
        global_config: &GlobalConfig,
        use_shared_store: LoreSharedStoreMode,
        path: &LoreString,
    ) -> Result<Option<SharedStoreToUseConfig>, PathError> {
        let enabled = match use_shared_store {
            LoreSharedStoreMode::Disabled => false,
            LoreSharedStoreMode::Enabled => true,
            LoreSharedStoreMode::Inherit => global_config
                .use_shared_store_automatically
                .unwrap_or(false),
        };
        if enabled {
            Ok(Some(SharedStoreToUseConfig {
                use_shared_store: Some(true),
                shared_store_path: if let Some(path_string) = Into::<Option<&str>>::into(path) {
                    Some(make_absolute(path_string)?.to_string_lossy().to_string())
                } else {
                    None
                },
            }))
        } else {
            Ok(None)
        }
    }
}

/// How the volume of a working tree sets the modified time of a file Lore writes, read on Windows
/// once per command, as a command with write access to the instance loads the repository. The
/// volume is known by the name of its file system alone, so a network share whose server reports
/// NTFS or `ReFS` takes that file system's variant, though no share is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WrittenTime {
    /// Not measured: a time read on a file's open handle may differ from the one the file keeps
    /// once closed. Any file system but NTFS and `ReFS`, a volume that cannot be read, a working
    /// tree whose volume is not read (a virtual instance, a dry run, a command without write
    /// access), and every working tree off Windows.
    Unmeasured,
    /// The file keeps the time a write reads on its open handle, as observed on NTFS.
    KeptAtWrite,
    /// The volume settles the time when the file's handle closes, as `ReFS` does, a Dev Drive
    /// included, and can give the file a time a tick of the system clock later than one read on
    /// the open handle. A file of one fragment keeps the time its write sets on the handle
    /// ([`lore_storage::ReadOptions::stamps_written_time`]).
    SettledAtClose,
}

impl WrittenTime {
    /// The variant whose discriminant is `discriminant`, and [`Self::Unmeasured`] for a value no
    /// variant has.
    fn from_discriminant(discriminant: u8) -> Self {
        match discriminant {
            value if value == Self::KeptAtWrite as u8 => Self::KeptAtWrite,
            value if value == Self::SettledAtClose as u8 => Self::SettledAtClose,
            _ => Self::Unmeasured,
        }
    }
}

pub struct RepositoryRuntimeSettings {
    /// Disable store fragments on remote
    pub disable_upload: AtomicBool,
    /// Disable caching fragments locally on get from remote (except state fragments which are always cached)
    pub disable_cache: AtomicBool,
    /// Write directly to target file instead of write to temporary file + move
    pub direct_file_write: AtomicBool,
    /// Write every file at its own path, with no temporary file, whatever `direct_file_write` says
    pub write_in_place: AtomicBool,
    /// How the working tree's volume sets the modified time of a file Lore writes, the
    /// discriminant of a [`WrittenTime`]
    written_time: AtomicU8,
    /// Prefetch a sync target's tree in bulk, from `[sync] prefetch_tree`
    pub prefetch_tree: AtomicBool,
}

impl Default for RepositoryRuntimeSettings {
    fn default() -> Self {
        RepositoryRuntimeSettings {
            disable_upload: AtomicBool::new(true),
            disable_cache: AtomicBool::new(true),
            direct_file_write: AtomicBool::new(false),
            write_in_place: AtomicBool::new(false),
            written_time: AtomicU8::new(WrittenTime::Unmeasured as u8),
            prefetch_tree: AtomicBool::new(false),
        }
    }
}

impl Clone for RepositoryRuntimeSettings {
    fn clone(&self) -> Self {
        RepositoryRuntimeSettings {
            disable_upload: AtomicBool::new(self.disable_upload.load(Ordering::Relaxed)),
            disable_cache: AtomicBool::new(self.disable_cache.load(Ordering::Relaxed)),
            direct_file_write: AtomicBool::new(self.direct_file_write.load(Ordering::Relaxed)),
            write_in_place: AtomicBool::new(self.write_in_place.load(Ordering::Relaxed)),
            written_time: AtomicU8::new(self.written_time.load(Ordering::Relaxed)),
            prefetch_tree: AtomicBool::new(self.prefetch_tree.load(Ordering::Relaxed)),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.disable_upload.store(
            source.disable_upload.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.disable_cache.store(
            source.disable_cache.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.direct_file_write.store(
            source.direct_file_write.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.write_in_place.store(
            source.write_in_place.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.written_time.store(
            source.written_time.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.prefetch_tree.store(
            source.prefetch_tree.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
}

/// Proof of write capability for a repository command.
///
/// Two shapes:
///
/// - [`Client`](Self::Client): carries a reference-counted guard on the
///   per-path write mutex (see [`write_token`]). The token's existence *is*
///   the mutex being held. You cannot mint one without acquiring the mutex,
///   and you cannot release the mutex while keeping the token. A command
///   that performs multiple context constructions in sequence (notably
///   clone: `create_local` → `load_and_connect` → filter rebuild) calls
///   [`share`](Self::share) to hand each construction a sibling token that
///   refcounts the same guard.
/// - [`Server`](Self::Server): carries nothing. The server's storage layer
///   serializes writes via per-bucket `RwLock`s, so the per-path write
///   mutex is not the concurrency boundary; the token exists purely as
///   type-level proof of write authorization for the handle API. Gated by
///   [`ServerContext`].
/// - [`InMemory`](Self::InMemory): carries nothing, for the same reason as
///   `Server` — a path-less context has no per-path mutex to take, and the
///   only writes it makes are content-addressed store writes and the branch
///   tip, which the tip compare-and-swap serializes. Gated by
///   [`InMemoryContext`].
///
/// Tokens are stored as `Option<…>` on `RepositoryContext`; leaf write
/// sites fetch via `repository.try_write_token().ok_or(WriteRequired)?`.
/// The helpers that begin a write operation on the working tree
/// ([`begin_write_operation`](crate::fs::filesystem_provider::begin_write_operation),
/// [`with_write_operation`](crate::fs::filesystem_provider::with_write_operation))
/// take the token as an argument, not from the context.
#[must_use]
pub enum RepositoryWriteToken {
    Client(Arc<tokio::sync::OwnedMutexGuard<()>>),
    Server,
    InMemory,
}

impl RepositoryWriteToken {
    /// Acquire the per-path write mutex and wrap the guard in a fresh
    /// client token. Blocks until any other in-process writer on this path
    /// releases.
    pub async fn acquire(path: &Path) -> Self {
        let mutex = write_token::write_mutex_for_path(path);
        let guard = mutex.lock_owned().await;
        Self::Client(Arc::new(guard))
    }

    /// Takes the per-path write mutex [`Self::acquire`] takes, without waiting, and wraps the
    /// guard in a fresh client token. `None` while another in-process writer on this path holds
    /// it.
    pub fn try_acquire(path: &Path) -> Option<Self> {
        let guard = write_token::write_mutex_for_path(path)
            .try_lock_owned()
            .ok()?;
        Some(Self::Client(Arc::new(guard)))
    }

    /// Mint a server token. No mutex is taken — the server relies on the
    /// storage layer's per-bucket `RwLock`s for concurrency.
    ///
    /// Gated by [`ServerContext`]: only crates that explicitly opt in by
    /// implementing the marker trait for one of their own types can mint a
    /// server token. Within `lore-revision`, the internal marker
    /// [`InternalServerContext`] is used by the server-context constructors.
    pub fn server<S: ServerContext>(_: &S) -> Self {
        Self::Server
    }

    /// Mint a token for a path-less in-memory context. No mutex is taken —
    /// there is no working-tree path to key one on.
    ///
    /// Gated by [`InMemoryContext`] on the same principle as
    /// [`server`](Self::server): a crate opts in by implementing the marker
    /// for one of its own types, so skipping the per-path mutex is a
    /// compile-time decision rather than a call-site one.
    pub fn in_memory<C: InMemoryContext>(_: &C) -> Self {
        Self::InMemory
    }

    /// Produce a sibling token. For [`Client`](Self::Client), the sibling
    /// refcounts the same underlying mutex guard so multi-context commands
    /// keep the mutex held until every sibling drops. For
    /// [`Server`](Self::Server), returns another `Server` — nothing to
    /// share.
    ///
    /// Safe to expose: `share` does not circumvent the mutex (the guard is
    /// still held exactly once, just refcounted) and `acquire` and
    /// `try_acquire` are the only ways to mint a fresh client token. A share
    /// is for a holder that needs a token of its own while another keeps the
    /// original, such as each context `lore clone` constructs in sequence.
    pub fn share(&self) -> Self {
        match self {
            Self::Client(guard) => Self::Client(guard.clone()),
            Self::Server => Self::Server,
            Self::InMemory => Self::InMemory,
        }
    }

    /// Whether `other` has the same authority as this token. For a [`Client`](Self::Client) token,
    /// they must be shares of the same guard. For other tokens, they must be the same kind.
    pub fn is_same_authority(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Client(guard), Self::Client(other)) => Arc::ptr_eq(guard, other),
            (Self::Server, Self::Server) | (Self::InMemory, Self::InMemory) => true,
            (Self::Client(_) | Self::Server | Self::InMemory, _) => false,
        }
    }
}

/// Marker trait that gates [`RepositoryWriteToken::in_memory`].
///
/// The counterpart to [`ServerContext`] for path-less in-memory contexts. The
/// trait body is empty — it exists purely to make "I am an in-memory context" a
/// compile-time prerequisite for skipping the per-path write mutex.
pub trait InMemoryContext {}

/// Marker trait that gates [`RepositoryWriteToken::server`].
///
/// Server-side crates implement this on a private unit type to opt in to
/// minting server tokens. The trait body is empty — it exists purely to
/// make "I am a server" a compile-time prerequisite for skipping the
/// per-path write mutex.
pub trait ServerContext {}

/// Internal marker used by `RepositoryContext::new_server_context` and
/// friends so this crate can mint server tokens without exposing a generic
/// constructor or a free function.
struct InternalServerContext;
impl ServerContext for InternalServerContext {}
const INTERNAL_SERVER_CONTEXT: InternalServerContext = InternalServerContext;

/// State machine for the remote connection. Lives behind `Arc<RwLock<_>>` so related
/// contexts (e.g. filter views) can share the same underlying connection state while
/// link/layer contexts each connect to their module.
#[lore_macro::test_pub]
pub(crate) enum RemoteState {
    /// No remote configured, or globals set offline — permanent terminal state.
    Offline,
    /// Connection attempt in flight; awaiters poll the shared future.
    Pending(RemoteFuture),
    /// Connection established. [`RepositoryContext::reconnect_if_lost`] replaces one that went
    /// stale.
    Connected(Arc<Connection>),
    /// Connection attempt failed. Terminal, except that
    /// [`RepositoryContext::reconnect_if_lost`] arms a connect in its place.
    Failed(ProtocolError),
}

/// Public snapshot variant returned by `RepositoryContext::remote_status`. Mirrors
/// `RemoteState` without carrying the in-flight future, so callers never accidentally
/// drive the connect from a snapshot.
pub enum RemoteStatus {
    Offline,
    Pending,
    Connected(Arc<Connection>),
    Failed(ProtocolError),
}

#[derive(Debug, Clone)]
pub struct RepositoryPaths {
    path: PathBuf,
    dot_path: PathBuf,
}

/// Refuses a working-copy root that is not valid text.
///
/// Every path Lore reports, resolves from a user argument or keys a cache on is built from
/// this root, and each of those needs one spelling that survives a round trip. A root
/// without one could only be spelled approximately, so a path parsed back from a report
/// could name a different file than the one on disk. Refusing once, where a working copy is
/// opened or created, is what lets every path built from it be spelled losslessly.
pub fn require_text_root(path: &Path) -> Result<(), RepositoryError> {
    if path.to_str().is_some() {
        return Ok(());
    }
    Err(RepositoryError::from(InvalidPath {
        path: path.to_string_lossy().into_owned(),
    }))
}

impl RepositoryPaths {
    pub fn new(path: PathBuf, dot_path: PathBuf) -> Self {
        Self { path, dot_path }
    }
}

/// How a repository is mounted into the working tree of the one that names it.
///
/// A mount is one or the other, never both: a link is recorded in the parent's
/// revision and a layer only in its local configuration, so the two reach a
/// repository by different routes and a context arrives by exactly one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    /// Recorded in the parent's revision, so it travels with every clone.
    Link,
    /// Configured locally, so it is absent from every clone.
    Layer,
}

impl MountKind {
    fn name(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Layer => "layer",
        }
    }

    /// The refusal of a mount of this kind at `path` that overlaps a mount of the other kind at
    /// `existing_path`.
    pub(crate) fn overlap(self, path: &str, existing_path: &str) -> InvalidArguments {
        let existing = match self {
            Self::Link => Self::Layer,
            Self::Layer => Self::Link,
        }
        .name();
        let existing_path = crate::link::display_path(existing_path);
        InvalidArguments {
            reason: format!(
                "{} mount {} overlaps the {existing} mounted at {existing_path}; pick a path that \
                 neither contains nor sits inside it, or remove it first with `lore {existing} \
                 remove {existing_path}`",
                self.name(),
                crate::link::display_path(path),
            ),
        }
    }
}

/// How the reads that take their options from a [`RepositoryContext`]
/// ([`read_options_from_repository`](crate::immutable::read_options_from_repository)) use the
/// local store.
#[lore_macro::test_pub]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalReads {
    /// The local store first, a failed local read taken as a miss.
    Probe,
    /// Not the local store: nothing is read from it or stored in it
    /// ([`RepositoryContext::reading_remote_only`]).
    Skip,
    /// The local store first, a failed local read reported as an error where no remote is in
    /// reach ([`RepositoryContext::strict_local_reads`]).
    Strict,
}

#[lore_macro::test_pub]
pub struct RepositoryContext {
    /// Working-tree path for this repository. `None` for path-less contexts
    /// (server-side handlers, in-memory revision-tree handles) that operate
    /// only on the underlying stores. Code that walks the working tree calls
    /// [`RepositoryContext::require_path`] to fail with
    /// [`RepositoryError::InvalidArguments`] when the path is absent.
    pub paths: Option<RepositoryPaths>,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    file_system: Arc<dyn FilesystemProvider>,
    pub id: RepositoryId,
    /// The root top level repository ID.
    root_id: RepositoryId,
    pub instance_id: crate::instance::InstanceId,
    remote: Arc<tokio::sync::RwLock<RemoteState>>,
    pub filter: Arc<Filter>,
    /// Which linked repositories a walk may descend into; every context derived from this one keeps
    /// it. A client reads everything, as the server authorizes its reads; a server context takes
    /// one at construction, so none is permissive by default.
    link_read: CanReadRepository,
    settings: RepositoryRuntimeSettings,
    /// How this context was mounted, or `None` where it stands on its own.
    mount: Option<MountKind>,
    write_token: Option<RepositoryWriteToken>,
    repo_lock: Option<Arc<RepositoryLock>>,
    /// The modified-time records of an instance whose stores are in memory, kept beside them
    /// ([`InMemoryStores`]), in place of [`Self::repo_lock`]'s.
    memory_records: Option<Arc<crate::records::InstanceRecords>>,
    /// Store claims this context holds that [`Self::repo_lock`]'s holder does not.
    ///
    /// `None` when this context created that holder, or has no claims of its own. A
    /// context that joined a cached one keeps its own here, because the holder's claims
    /// belong to whichever command created it and may be on directories this one is not
    /// using. Shared, as the holder is, with the contexts derived from this one and with
    /// the flush this context spawns when its command ends.
    own_stores: Option<Arc<lore_storage::local::store_lock::StoreHold>>,
    /// The hold on the immutable store's background index writes, for a command that leaves them
    /// until it ends ([`crate::interface::LoreGlobalArgs::no_background_flush`]). Shared, as
    /// [`Self::own_stores`] is, with the contexts derived from this one and with the flush this
    /// context spawns when its command ends, which drops it once the stores are flushed.
    background_flush: Option<Arc<lore_storage::local::immutable_store::BackgroundFlushHold>>,
    /// The storage session pool this repository's reads and writes take sessions from,
    /// resolved on first use, and resolved again for a call under another correlation id or
    /// once the pool is stale, as after a reconnect rotated the server's session map.
    session_pool: parking_lot::RwLock<Option<Arc<SessionPool>>>,
    /// Whether this context is the only holder of its session pool, so the pool's sessions
    /// stop with the context, as a revision tree handle's do. Otherwise, where no endpoint is set
    /// ([`Self::with_remote_endpoint`]), the connection pins the pool as well, for later calls
    /// under the same correlation id to take.
    holds_its_sessions: bool,
    /// The endpoint the session pool is resolved through in place of the connection, if set.
    endpoint: Option<Arc<RemoteEndpoint>>,
    /// Set by [`Self::new_server_context()`], [`Self::reading_remote_only()`] and
    /// [`Self::strict_local_reads()`].
    pub(crate) local_reads: LocalReads,
    /// Set by [`Self::with_remote_trust`]; `None` leaves the trust of the remote to the call's
    /// globals.
    pub(crate) remote_trust: Option<bool>,
    /// The lazy storage session this context's reads and writes carry, with the correlation id
    /// it was built for. Held strongly: a pending session re-resolves after invalidation, so one
    /// serves every operation against this context's partition under that correlation id, until
    /// an operation under another replaces it.
    lazy_session: parking_lot::RwLock<Option<(Arc<str>, Arc<lore_transport::StorageSession>)>>,
}

impl std::fmt::Debug for RepositoryContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RepositoryContext({})", self.id)
    }
}

impl RemoteState {
    /// Classify a resolved connect result into a terminal state. A `NoRemote` error
    /// reflects "no remote configured" rather than a failure, so it becomes `Offline`.
    #[lore_macro::test_pub]
    fn from_result(remote: Result<Arc<Connection>, ProtocolError>) -> Self {
        match remote {
            Ok(conn) => RemoteState::Connected(conn),
            Err(ProtocolError::NoRemote(_)) => RemoteState::Offline,
            Err(err) => RemoteState::Failed(err),
        }
    }

    /// The state of a context whose connect is `connect`: pending on it, or what its failure to
    /// start classifies as.
    fn connecting(connect: Result<RemoteFuture, ProtocolError>) -> Self {
        match connect {
            Ok(future) => RemoteState::Pending(future),
            Err(error) => RemoteState::from_result(Err(error)),
        }
    }

    /// Whether this state holds a connect that failed, or a connection that went stale once the
    /// transport gave up reconnecting it, so no read can reach the remote through it again.
    fn is_lost(&self) -> bool {
        match self {
            RemoteState::Failed(_) => true,
            RemoteState::Connected(connection) => connection.stale.load(Ordering::Relaxed),
            RemoteState::Offline | RemoteState::Pending(_) => false,
        }
    }

    /// The state of a context that connects to the remote `config` names at its first use, in the
    /// execution context of this call, whatever the command was told about going offline.
    pub(crate) fn on_first_use(repository: RepositoryId, config: &RepositoryConfig) -> Self {
        let correlation_id = crate::runtime::try_execution_context()
            .map_or_default(|context| context.globals().correlation_id.to_string());
        Self::connecting(
            remote_connect(repository, correlation_id, config, config.identity.clone())
                .map(protocol::lazy_shared_connect),
        )
    }
}

fn remote_arc(state: RemoteState) -> SharedRemote {
    Arc::new(tokio::sync::RwLock::new(state))
}

/// Whether the current command's mutable writes are discarded: true in a client's dry run, where
/// [`RepositoryContext::new_with_state`] wraps the mutable store of each context it builds in a
/// [`WriteDiscardingMutableStore`](crate::store::write_discarding::WriteDiscardingMutableStore),
/// which contexts derived from those keep. A read after a discarded write answers what the store
/// held before it. A context built otherwise, such as by [`RepositoryContext::new_server_context`],
/// keeps its store as it is given.
pub(crate) fn discards_mutable_writes() -> bool {
    crate::runtime::try_execution_context()
        .is_some_and(|context| context.is_client() && context.globals().dry_run())
}

/// A context's remote, which contexts made from it share: the connection, its pending connect,
/// or why there is none.
pub(crate) type SharedRemote = Arc<tokio::sync::RwLock<RemoteState>>;

pub struct RepositoryContextCreationArgs {
    pub paths: Option<RepositoryPaths>,
    pub immutable_store: Arc<dyn ImmutableStore>,
    pub mutable_store: Arc<dyn MutableStore>,
    pub id: RepositoryId,
    pub instance_id: crate::instance::InstanceId,
    pub remote: Result<Arc<Connection>, ProtocolError>,
    pub filter: Arc<Filter>,
    pub filesystem_provider: Option<Arc<dyn FilesystemProvider>>,
}

/// Stops the flush [`RepositoryContext::try_spawn_post_command_flush`] spawns, once armed, before
/// it flushes anything, whichever task or thread spawned it. Process-wide, so a test that arms it
/// runs in a process of its own.
#[cfg(feature = "test-util")]
pub static POST_COMMAND_FLUSH: std::sync::LazyLock<crate::test_util::ArmedPause> =
    std::sync::LazyLock::new(crate::test_util::ArmedPause::default);

impl RepositoryContext {
    pub fn new(create_args: RepositoryContextCreationArgs) -> Self {
        Self::new_with_state(
            create_args.paths,
            create_args.immutable_store,
            create_args.mutable_store,
            create_args.id,
            create_args.instance_id,
            RemoteState::from_result(create_args.remote),
            create_args.filter,
            create_args.filesystem_provider,
        )
    }

    #[lore_macro::test_pub]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_state(
        paths: Option<RepositoryPaths>,
        immutable_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        id: RepositoryId,
        instance_id: crate::instance::InstanceId,
        remote: RemoteState,
        filter: Arc<Filter>,
        filesystem_provider: Option<Arc<dyn FilesystemProvider>>,
    ) -> Self {
        let mutable_store: Arc<dyn MutableStore> = if discards_mutable_writes() {
            Arc::new(
                crate::store::write_discarding::WriteDiscardingMutableStore::new(mutable_store),
            )
        } else {
            mutable_store
        };
        let file_system = filesystem_provider.unwrap_or_else(|| {
            Self::default_filesystem(
                paths
                    .as_ref()
                    .map_or(Path::new(""), |paths| paths.path.as_ref()),
            )
        });
        RepositoryContext {
            link_read: allow_all_repositories(),
            paths,
            immutable_store,
            mutable_store,
            id,
            root_id: id,
            instance_id,
            remote: remote_arc(remote),
            filter,
            settings: RepositoryRuntimeSettings::default(),
            mount: None,
            write_token: None,
            repo_lock: None,
            memory_records: None,
            own_stores: None,
            background_flush: None,
            session_pool: Default::default(),
            holds_its_sessions: false,
            endpoint: None,
            local_reads: LocalReads::Probe,
            remote_trust: None,
            lazy_session: Default::default(),
            file_system,
        }
    }

    /// Every field a context derived from this one carries over unchanged, for a
    /// deriving constructor to spread and then name only what it changes.
    ///
    /// The filter is carried as the same handle, not rebuilt. A diff tells one view from two by
    /// pointer identity on it, so a fresh handle holding the same rules would leave every diff
    /// across a mount doing two-view work for a view that has not changed.
    ///
    /// The session cells are the exception, starting empty rather than adopting sessions that
    /// belong to another partition. The endpoint is kept, as it answers per partition.
    fn inherited(&self) -> Self {
        RepositoryContext {
            link_read: self.link_read.clone(),
            paths: self.paths.clone(),
            immutable_store: self.immutable_store.clone(),
            mutable_store: self.mutable_store.clone(),
            id: self.id,
            root_id: self.root_id,
            instance_id: self.instance_id,
            remote: self.remote.clone(),
            filter: self.filter.clone(),
            settings: self.settings.clone(),
            mount: self.mount,
            write_token: self.write_token.as_ref().map(|token| token.share()),
            repo_lock: self.repo_lock.clone(),
            memory_records: self.memory_records.clone(),
            own_stores: self.own_stores.clone(),
            background_flush: self.background_flush.clone(),
            session_pool: Default::default(),
            holds_its_sessions: self.holds_its_sessions,
            endpoint: self.endpoint.clone(),
            local_reads: self.local_reads,
            remote_trust: self.remote_trust,
            lazy_session: Default::default(),
            file_system: self.file_system.clone(),
        }
    }

    /// This context aimed at the repository mounted at `id` over `remote`, keeping the working
    /// tree it is materialized into.
    ///
    /// Every path in a working tree is spelled relative to the root this keeps, so the paths a
    /// walk carries across a mount stay the paths the filesystem, the filter and the
    /// modified-time keys answer for. A path within the mounted tree is derived from its node
    /// by [`State::node_path`](crate::state::State::node_path).
    ///
    /// Takes the remote state already resolved or armed rather than awaiting a connect here, which
    /// would nest one future inside another, and `to_link_context` is awaited on every link the
    /// read paths cross.
    fn mounted(&self, id: RepositoryId, mount: MountKind, remote: RemoteState) -> Self {
        RepositoryContext {
            id,
            remote: remote_arc(remote),
            mount: Some(mount),
            ..self.inherited()
        }
    }

    #[cfg(feature = "test-util")]
    pub fn with_link_read(mut self, link_read: CanReadRepository) -> Self {
        self.link_read = link_read;
        self
    }

    pub fn can_read_link(&self, id: RepositoryId) -> bool {
        (self.link_read)(id)
    }

    pub fn path(&self) -> Option<&Path> {
        self.paths.as_ref().map(|paths| paths.path.as_ref())
    }

    /// Borrow the working-tree path required by filesystem-backed operations.
    /// Returns [`crate::errors::InvalidArguments`] for path-less contexts
    /// (server-side handlers, in-memory revision-tree handles); see the
    /// `path` field's documentation for the contract. Returning the FFI
    /// error directly lets `?` propagate into any caller `error_set` that
    /// carries an `InvalidArguments` variant.
    pub fn require_path(&self) -> Result<&Path, crate::errors::InvalidArguments> {
        self.path().ok_or_else(|| crate::errors::InvalidArguments {
            reason: "repository context has no working-tree path".to_string(),
        })
    }

    /// The modified times this instance has recorded: beside its stores where they are in memory,
    /// and otherwise in its dot directory, where this context holds the instance's repository lock
    /// and the instance keeps them there. Other contexts keep them in the mutable store.
    pub fn instance_records(&self) -> Option<&Arc<crate::records::InstanceRecords>> {
        self.memory_records
            .as_ref()
            .or_else(|| self.repo_lock.as_deref().and_then(RepositoryLock::records))
    }

    /// The repository lock whose records this context writes back once its stores are flushed:
    /// none where it keeps its records beside its in-memory stores, whose flush does not reach the
    /// stores on disk that the lock's records describe.
    fn records_lock(&self) -> Option<&Arc<RepositoryLock>> {
        self.repo_lock
            .as_ref()
            .filter(|_| self.memory_records.is_none())
    }

    /// Writes the records of [`Self::records_lock`] back to the instance's Lore directory now, as
    /// the flush that ends a command does. Does nothing where that lock holds no records or this
    /// context holds no write token.
    ///
    /// # Errors
    ///
    /// The first error writing a shard. A shard that failed stays changed, so the next write-back
    /// tries it again.
    #[lore_macro::test_pub]
    pub(crate) async fn write_back_instance_records(&self) -> std::io::Result<()> {
        match (self.records_lock(), &self.write_token) {
            (Some(lock), Some(token)) => lock.write_back_records(token, false).await,
            _ => Ok(()),
        }
    }

    pub fn dot_dir_path(&self) -> Result<&Path, crate::errors::InvalidArguments> {
        if let Some(paths) = &self.paths {
            Ok(paths.dot_path.as_ref())
        } else {
            Err(InvalidArguments {
                reason: "repository context has no dot lore path".to_string(),
            })
        }
    }

    /// Display the working-tree path for logging and error messages. Renders
    /// `<unset>` for path-less contexts so log lines remain readable when the
    /// working tree is intentionally absent.
    pub fn path_for_display(&self) -> std::path::Display<'_> {
        self.path()
            .unwrap_or_else(|| Path::new("<unset>"))
            .display()
    }

    /// The root top level repository ID.
    pub fn root_id(&self) -> RepositoryId {
        self.root_id
    }

    pub fn salt(&self) -> &'static [u8] {
        SALT_LORE
    }

    /// Attach a process-local repository `FSLock` holder to this context, together
    /// with any store claims this caller holds that the holder does not.
    ///
    /// Both live for the lifetime of the context, and of the flush it spawns when its
    /// command ends. `stores` is empty when this context
    /// created the holder — its claims went into it — and carries this caller's own
    /// when it joined one another command had already created, whose claims are on
    /// whichever store objects *that* command was using. Keeping them here is what
    /// makes the containment hold per caller rather than per cache entry.
    #[must_use]
    #[lore_macro::test_pub]
    pub(crate) fn with_repository_lock(
        mut self,
        lock: Arc<RepositoryLock>,
        stores: lore_storage::local::store_lock::StoreHold,
    ) -> Self {
        self.repo_lock = Some(lock);
        self.with_store_hold(stores)
    }

    /// Attach the modified-time records kept beside this context's in-memory stores, where it has
    /// any, which this context and every context derived from it record their times in.
    #[must_use]
    pub(crate) fn with_memory_records(
        mut self,
        records: Option<Arc<crate::records::InstanceRecords>>,
    ) -> Self {
        self.memory_records = records;
        self
    }

    /// Attach store claims this context holds for its lifetime, and for the flush it spawns
    /// when it ends, where no repository lock is taken: the creation of a repository, a mounted
    /// filesystem, and a context over a shared store. A hold covering no on-disk store attaches
    /// nothing.
    #[must_use]
    pub(crate) fn with_store_hold(
        mut self,
        stores: lore_storage::local::store_lock::StoreHold,
    ) -> Self {
        self.own_stores = (!stores.is_empty()).then(|| Arc::new(stores));
        self
    }

    /// This context holding back its immutable store's background index writes where `hold` is
    /// set, see [`Self::background_flush`].
    #[must_use]
    #[lore_macro::test_pub]
    pub(crate) fn holding_background_flush(mut self, hold: bool) -> Self {
        if hold {
            self.background_flush = self
                .immutable_store
                .clone()
                .hold_background_flush()
                .map(Arc::new);
        }
        self
    }

    /// Attach store claims this context shares with other contexts, released once the last of
    /// them drops: a mounted filesystem shares its claims with every context it serves through,
    /// so work done through any of them keeps the claims until it ends. `None` attaches nothing.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn with_shared_store_hold(
        mut self,
        stores: Option<Arc<lore_storage::local::store_lock::StoreHold>>,
    ) -> Self {
        self.own_stores = stores;
        self
    }

    /// A remote for a holder that serves past the command that built this context, a mounted
    /// filesystem: its connect started now, in this call's execution context, from the instance's
    /// configuration, whatever the command was told about going offline, since content the holder
    /// serves later may be stored on the remote alone. None where the configuration names no
    /// remote or cannot be read.
    #[cfg(target_os = "linux")]
    pub(crate) fn serving_remote(&self) -> SharedRemote {
        let config = self
            .paths
            .as_ref()
            .and_then(|paths| load_config(paths.dot_path.join(CONFIG)).ok());
        let correlation_id = crate::runtime::try_execution_context()
            .map_or_default(|context| context.globals().correlation_id.to_string());
        remote_arc(match config {
            Some(config) => RemoteState::connecting(connect_remote(
                self.id,
                correlation_id,
                &config,
                config.identity.clone(),
            )),
            None => RemoteState::Offline,
        })
    }

    /// Arms a connect to the remote `config` names in place of one that failed or a connection
    /// that went stale, as [`RemoteState::on_first_use`] does. Drops the session pool and the
    /// storage session held for the lost one, so the next read takes the new connection. Skips a
    /// state lock held elsewhere.
    #[lore_macro::test_pub]
    pub(crate) fn reconnect_if_lost(&self, config: &RepositoryConfig) {
        let Ok(mut remote) = self.remote.try_write() else {
            return;
        };
        if !remote.is_lost() {
            return;
        }
        *remote = RemoteState::on_first_use(self.id, config);
        *self.session_pool.write() = None;
        *self.lazy_session.write() = None;
    }

    /// This context aimed at the repository mounted at `id` as `mount`, connected through this
    /// context's remote at its first use, whatever that remote has settled on by then.
    #[lore_macro::test_pub]
    pub(crate) fn to_mounted_context_on_first_use(
        &self,
        id: RepositoryId,
        mount: MountKind,
    ) -> Arc<Self> {
        let parent = self.remote.clone();
        let connect = protocol::lazy_shared_connect(async move {
            resolve_remote(&parent, to_its_end)
                .await?
                .connect_module(id)
                .await
        });
        Arc::new(self.mounted(id, mount, RemoteState::Pending(connect)))
    }

    /// Gives `remote`, a holder's shared remote ([`Self::serving_remote`]), this context's
    /// connection, or its connect under way, where `remote` failed, went stale or never
    /// connected: a holder whose own connect failed, as a remount before the network is up does,
    /// reaches the remote again through the next command that does. Takes no lock another holds.
    #[cfg(target_os = "linux")]
    pub(crate) fn repair_shared_remote(&self, remote: &SharedRemote) {
        if Arc::ptr_eq(&self.remote, remote) {
            return;
        }
        let Ok(mut shared) = remote.try_write() else {
            return;
        };
        if !(shared.is_lost() || matches!(*shared, RemoteState::Offline)) {
            return;
        }
        let Ok(own) = self.remote.try_read() else {
            return;
        };
        match &*own {
            RemoteState::Connected(connection) => {
                *shared = RemoteState::Connected(connection.clone());
            }
            RemoteState::Pending(connect) => *shared = RemoteState::Pending(connect.clone()),
            RemoteState::Offline | RemoteState::Failed(_) => {}
        }
    }

    /// This context over `remote`, which the contexts of one holder share
    /// ([`Self::serving_remote`]).
    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn with_shared_remote(&self, remote: &SharedRemote) -> Self {
        RepositoryContext {
            remote: remote.clone(),
            ..self.inherited()
        }
    }

    /// Claims this context's stores as [`claim_stores`] does, for a holder that uses them outside
    /// any command: a mounted filesystem.
    ///
    /// # Errors
    ///
    /// [`RepositoryError`] if either store's claim cannot be taken.
    #[cfg(target_os = "linux")]
    pub(crate) async fn hold_stores(
        &self,
    ) -> Result<lore_storage::local::store_lock::StoreHold, RepositoryError> {
        claim_stores(&self.immutable_store, &self.mutable_store).await
    }

    /// Attach a [`RepositoryWriteToken`] to this context. The token carries
    /// the per-path write-mutex guard, so the caller must have already
    /// obtained it via [`RepositoryWriteToken::acquire`] (fresh mint +
    /// guard) or `RepositoryWriteToken::share` (sibling of an already-held
    /// guard — crate-internal only).
    ///
    /// Normal write-mode contexts receive their token inside
    /// [`load_and_connect`] and [`create_local`]. This accessor is public
    /// primarily so integration tests can construct a write-capable context
    /// around their own fabricated stores; it is safe to expose because
    /// minting a token still requires acquiring the real per-path mutex.
    #[must_use]
    pub fn with_write_token(mut self, token: RepositoryWriteToken) -> Self {
        self.write_token = Some(token);
        self
    }

    /// This context reading from the remote alone, in place of strict local reads: the reads that
    /// take their options from it
    /// ([`read_options_from_repository`](crate::immutable::read_options_from_repository)) skip the
    /// local store and store nothing in it, whatever the cache setting or a fragment's local cache
    /// priority asks.
    #[must_use]
    pub fn reading_remote_only(mut self) -> Self {
        self.local_reads = LocalReads::Skip;
        self
    }

    /// This context telling a failed local read from a miss, in place of reading from the remote
    /// alone: in the reads that take their options from it, where no remote is in reach, a local
    /// read that fails or finds a corrupt fragment reports an error, and only an address the local
    /// store does not hold reports `AddressNotFound`.
    #[must_use]
    pub fn strict_local_reads(mut self) -> Self {
        self.local_reads = LocalReads::Strict;
        self
    }

    /// This context trusting the remote as `trust` says, whatever the call's globals say, in the
    /// reads that take their options from it: a payload fetched from a trusted remote has only its
    /// sizes checked
    /// ([`ReadOptions::trust_remote`](lore_storage::options::ReadOptions::trust_remote)).
    #[must_use]
    pub fn with_remote_trust(mut self, trust: bool) -> Self {
        self.remote_trust = Some(trust);
        self
    }

    /// Spawn a background task that flushes pending store writes to disk.
    /// Called by the client dispatcher after a command completes.
    ///
    /// The immutable store is flushed unconditionally: read-only commands
    /// can still dirty it by caching remote-fetched fragments locally (see
    /// `load_fragment` in `lore-storage`), so skipping the flush for
    /// read-only contexts would lose those cache writes on process exit.
    /// Immutable-store mutations are content-addressed and idempotent, so
    /// cross-process concurrent flushes are safe at the data-structure
    /// level.
    ///
    /// The mutable store, and the instance's records, are only flushed when the
    /// context holds a write token. A read-only command cannot have dirtied the
    /// mutable store. It can change the records, by adopting times read from the
    /// store and by marking a shard it could not read to be replaced. The flush
    /// of a later command with a write token that shares the repository lock
    /// writes those changes, and otherwise they are dropped with the lock; the
    /// next command reads them again. The records of [`Self::records_lock`] are
    /// written once the stores are flushed, as [`Self::flush`] writes them, and a
    /// command over in-memory stores writes none. Where the command changed
    /// them, the task takes a sibling of the token when it is spawned and holds
    /// it across the store flushes as well as the write-back. That keeps another
    /// command from changing the records and the anchors between the two, so the
    /// next write command on the instance waits for the whole flush. The sibling
    /// is released once the records are written or, when the flush fails and
    /// writes none, last.
    ///
    /// The stores are flushed through [`lore_storage::flush_stores`]. A failed
    /// flush is logged with the repository's ID.
    ///
    /// The `Arc<RepositoryLock>` is cloned into the task, so the repository
    /// flock and the store claims it contains outlive the caller's
    /// `RepositoryContext` until the flush is done. Without it both would be
    /// released at end-of-command, and another process could take the stores
    /// and race this flush with its own writes to the per-bucket index files.
    ///
    /// So are this context's own claims, when it joined a lock another command
    /// created. Released as the context drops, they would leave the flush holding
    /// the repository flock while it claims a store again — the reverse of the
    /// order every command takes them in, and a deadlock against a command in
    /// another process holding that store and waiting for the repository.
    pub fn try_spawn_post_command_flush(&self, options: lore_storage::FlushOptions) {
        let repository_id = self.id;
        let immutable_store = self.immutable_store.clone();
        let mutable_store = self.try_mutable_store_arc();
        let repo_lock = self.repo_lock.clone();
        let records_token = self
            .records_lock()
            .and_then(|lock| lock.records())
            .is_some_and(|records| records.is_dirty())
            .then(|| self.write_token.as_ref().map(RepositoryWriteToken::share))
            .flatten();
        let own_stores = self.own_stores.clone();
        let background_flush = self.background_flush.clone();
        lore_base::runtime::LORE_CONTEXT.sync_scope(
            Arc::new(crate::interface::ExecutionContext::default())
                as Arc<dyn std::any::Any + Send + Sync>,
            || {
                lore_spawn_guarded!(async move {
                    #[cfg(feature = "test-util")]
                    POST_COMMAND_FLUSH.pass().await;
                    let durable = options.sync_data;
                    // A flag, so that the flush's result is not held across the write-back.
                    let flushed = lore_storage::flush_stores(
                        immutable_store,
                        mutable_store,
                        options,
                    )
                    .await
                    .inspect_err(|err| {
                        lore_warn!(
                            "Failed to flush repository {repository_id} after a command: {err}"
                        );
                    })
                    .is_ok();
                    if flushed && let (Some(lock), Some(token)) = (&repo_lock, records_token) {
                        lock.write_back_records_or_warn(&token, durable).await;
                    }
                    // The repository flock first, then the store claims it was taken inside.
                    drop(repo_lock);
                    drop(own_stores);
                    drop(background_flush);
                });
            },
        );
    }

    /// Keeps this context's stores for `duration`, as [`keep_stores_alive`] describes. Called
    /// by the client dispatcher after a command, while the command's claims are still held.
    /// Not a write; safe to call regardless of the context's access mode.
    pub fn spawn_keep_alive(&self, duration: Duration) {
        keep_stores_alive(
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            duration,
        );
    }

    pub fn immutable_store(&self) -> Arc<dyn ImmutableStore> {
        self.immutable_store.clone()
    }

    /// The immutable store, borrowed, for a caller that needs no ownership of it.
    pub fn immutable_store_ref(&self) -> &Arc<dyn ImmutableStore> {
        &self.immutable_store
    }

    /// Read-only view of the mutable store. Always available; bound to the
    /// `&self` borrow so it cannot outlive the context reference.
    pub fn read_mutable_store<'a>(&'a self) -> crate::store::handles::ReadHandle<'a> {
        crate::store::handles::ReadHandle::new(&self.mutable_store)
    }

    /// Write-capable view of the mutable store. Requires a
    /// [`RepositoryWriteToken`] reference as compile-time proof of write
    /// authorization; the returned handle is bound to the token borrow's
    /// lifetime.
    pub fn write_mutable_store<'a>(
        &'a self,
        token: &'a RepositoryWriteToken,
    ) -> crate::store::handles::WriteHandle<'a> {
        crate::store::handles::WriteHandle::new(&self.mutable_store, token)
    }

    /// Opportunistic write access. Returns `Some(WriteHandle)` when the
    /// context was constructed for a write command, `None` otherwise. Used
    /// by code that performs skip-safe writes (e.g. cache updates deep in
    /// a read-mostly call chain) or by write-mode command callbacks that
    /// prefer the handle-based API over passing a token reference around.
    #[must_use]
    pub fn try_write_mutable_store(&self) -> Option<crate::store::handles::WriteHandle<'_>> {
        self.write_token
            .as_ref()
            .map(|token| crate::store::handles::WriteHandle::new(&self.mutable_store, token))
    }

    /// Owned `Arc` to the mutable store, gated on the write token. Returns
    /// `Some(Arc)` for write-mode contexts, `None` for read-only ones. Use
    /// when a fire-and-forget background task needs to perform writes and
    /// must outlive the borrow scope of a [`crate::store::handles::WriteHandle`].
    /// The Arc keeps the store alive for as long as the spawned task holds it.
    #[must_use]
    pub fn try_mutable_store_arc(&self) -> Option<Arc<dyn MutableStore>> {
        self.write_token
            .as_ref()
            .map(|_| self.mutable_store.clone())
    }

    /// Borrow the write capability token attached to this context, if any.
    /// Returns `Some(&token)` for write-mode contexts, `None` for
    /// read-only. Callers that need to fail with their own error type on
    /// read-only contexts pair this with `.ok_or(SomeError::WriteRequired)?`.
    #[must_use]
    pub fn try_write_token(&self) -> Option<&RepositoryWriteToken> {
        self.write_token.as_ref()
    }

    /// In builds with debug assertions, if this context holds a write token, asserts that `token`
    /// and the held token represent the same authority
    /// ([`RepositoryWriteToken::is_same_authority`]).
    pub(crate) fn debug_assert_write_token(&self, token: &RepositoryWriteToken) {
        debug_assert!(
            self.try_write_token()
                .is_none_or(|held| held.is_same_authority(token)),
            "the write token passed is not the authority the repository holds"
        );
    }

    pub fn file_system(&self) -> Arc<dyn FilesystemProvider> {
        self.file_system.clone()
    }

    fn default_filesystem(path: &Path) -> Arc<dyn FilesystemProvider> {
        Arc::new(OsFilesystem::new(path))
    }

    /// Create a server-side repository context without filesystem provider.
    ///
    /// Server contexts don't need filesystem access as they operate on stores directly. They tell a
    /// failed read from content the store doesn't hold ([`Self::strict_local_reads`]), and so do
    /// the contexts made from them.
    pub fn new_server_context(
        immutable_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        id: RepositoryId,
        link_read: CanReadRepository,
    ) -> Self {
        RepositoryContext {
            link_read,
            file_system: Self::default_filesystem(Path::new("")),
            paths: None,
            immutable_store,
            mutable_store,
            id,
            root_id: id,
            instance_id: crate::instance::InstanceId::default(),
            remote: remote_arc(RemoteState::Offline),
            filter: Arc::default(),
            settings: RepositoryRuntimeSettings::default(),
            mount: None,
            write_token: Some(RepositoryWriteToken::server(&INTERNAL_SERVER_CONTEXT)),
            repo_lock: None,
            memory_records: None,
            own_stores: None,
            background_flush: None,
            session_pool: Default::default(),
            holds_its_sessions: false,
            endpoint: None,
            local_reads: LocalReads::Strict,
            remote_trust: None,
            lazy_session: Default::default(),
        }
    }

    /// Takes no link read policy: retargeting the repository must not widen what the requester
    /// may read.
    pub fn to_server_context(&self, id: RepositoryId) -> Self {
        RepositoryContext {
            id,
            root_id: id,
            remote: remote_arc(RemoteState::Offline),
            mount: None,
            write_token: Some(RepositoryWriteToken::server(&INTERNAL_SERVER_CONTEXT)),
            repo_lock: None,
            own_stores: None,
            background_flush: None,
            ..self.inherited()
        }
    }

    /// A server context on the zero repository, for a call that names none.
    pub fn new_null_context(
        immutable_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        link_read: CanReadRepository,
    ) -> Self {
        Self::new_server_context(
            immutable_store,
            mutable_store,
            RepositoryId::default(),
            link_read,
        )
    }

    /// This context without the write token and repository lock, for a holder that outlives
    /// the command it came from: a token held past the command blocks every later write to the
    /// instance. Its filesystem provider is an invalid one, so the holder never keeps the
    /// provider alive.
    pub fn without_command_locks(&self) -> Self {
        RepositoryContext {
            write_token: None,
            repo_lock: None,
            own_stores: None,
            background_flush: None,
            file_system: crate::fs::invalid_filesystem_provider::InvalidFilesystemProvider::new(),
            ..self.inherited()
        }
    }

    /// A context over this context's stores for the instance mounted at `root` whose `.lore` is
    /// `dot_path`, as the service serves it when remounting: the instance's view, a remote
    /// connected on first use, no write token, and the records this context keeps beside its
    /// in-memory stores, where it has any. Reads nothing inside `root`.
    #[cfg(target_os = "linux")]
    pub(crate) fn mounted_instance_context(
        &self,
        root: &Path,
        dot_path: &Path,
        instance_id: InstanceId,
        config: &RepositoryConfig,
    ) -> Result<Self, RepositoryError> {
        let id = read_id_from_file(dot_path.join(ID)).internal("Repository not found")?;
        let filter = Arc::new(
            filter::load_view(dot_path.join(VIEW_FILTER))
                .forward::<RepositoryError>("Failed to load repository view")?,
        );
        let context = execution_context();
        let remote = RemoteState::connecting(connect(
            id,
            context.globals(),
            config,
            config.identity.clone(),
        ));
        let mounted = Self::new_with_state(
            Some(RepositoryPaths::new(
                root.to_path_buf(),
                dot_path.to_path_buf(),
            )),
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            id,
            instance_id,
            remote,
            filter,
            None,
        )
        .with_memory_records(self.memory_records.clone());
        mounted.set_disable_cache(cache_disabled(context.globals(), config));
        Ok(mounted)
    }

    /// Rebuild this context with a different filter view and remote connection,
    /// inheriting everything else. Used by clone (`repository/clone.rs`) to apply
    /// a filter view on top of an already-loaded context without re-exposing
    /// the raw `Arc<dyn MutableStore>`.
    pub(crate) fn with_filter_and_remote(
        &self,
        filter: Arc<Filter>,
        remote: Result<Arc<Connection>, ProtocolError>,
    ) -> Self {
        RepositoryContext {
            filter,
            remote: remote_arc(RemoteState::from_result(remote)),
            ..self.inherited()
        }
    }

    /// This context aimed at the repository a link mounts. See [`Self::to_mounted_context`].
    #[allow(clippy::unused_async)]
    pub async fn to_link_context(&self, id: RepositoryId) -> Arc<Self> {
        self.to_mounted_context(id, MountKind::Link)
    }

    /// This context aimed at the repository a link mounts, reading only what the instance holds:
    /// it never connects to the remote.
    pub(crate) fn to_local_link_context(&self, id: RepositoryId) -> Arc<Self> {
        Arc::new(self.mounted(id, MountKind::Link, RemoteState::Offline))
    }

    /// This context aimed at the repository a layer draws from, as
    /// [`Self::to_link_context`] does for a link.
    #[allow(clippy::unused_async)]
    pub async fn to_layer_context(&self, id: RepositoryId) -> Arc<Self> {
        self.to_mounted_context(id, MountKind::Layer)
    }

    /// Takes a settled parent state at once, so local work never waits on a connect. A connection
    /// serves every repository on its server, so a connected parent's serves the mounted one.
    fn to_mounted_context(&self, id: RepositoryId, mount: MountKind) -> Arc<Self> {
        let settled = match self.remote.try_read().as_deref() {
            Ok(state @ RemoteState::Connected(connection)) if !state.is_lost() => {
                RemoteState::Connected(connection.clone())
            }
            Ok(RemoteState::Offline) => RemoteState::Offline,
            Ok(RemoteState::Failed(error)) => RemoteState::Failed(error.clone()),
            _ => return self.to_mounted_context_on_first_use(id, mount),
        };
        Arc::new(self.mounted(id, mount, settled))
    }

    /// This context reading the same repository through `filter`, inheriting everything else as
    /// the same handles, the connection state cell included.
    ///
    /// The write token travels, as it does through every other builder here. Writes deep in a read
    /// path are gated on it and skip themselves without one — chiefly
    /// [`state::file_modified_against_node`](crate::state::file_modified_against_node), which
    /// records the modified time of a file a hash check just established as unmodified — so a
    /// context without one leaves every later pass to pay the hash again.
    pub fn to_filter_context(&self, filter: Arc<Filter>) -> Self {
        RepositoryContext {
            filter,
            ..self.inherited()
        }
    }

    /// This context with no view filter, so tree operations reach every node.
    pub(crate) fn to_full_tree_context(&self) -> Arc<Self> {
        Arc::new(self.to_filter_context(Arc::new(Filter::default())))
    }

    pub fn disable_cache(&self) -> bool {
        self.settings.disable_cache.load(Ordering::Relaxed)
    }

    pub fn set_disable_cache(&self, disable: bool) {
        self.settings
            .disable_cache
            .store(disable, Ordering::Relaxed);
    }

    pub fn disable_upload(&self) -> bool {
        self.settings.disable_upload.load(Ordering::Relaxed)
    }

    pub fn set_disable_upload(&self, disable: bool) {
        self.settings
            .disable_upload
            .store(disable, Ordering::Relaxed);
    }

    pub fn direct_file_write(&self) -> bool {
        self.settings.direct_file_write.load(Ordering::Relaxed)
    }

    pub fn set_direct_file_write(&self, direct: bool) {
        self.settings
            .direct_file_write
            .store(direct, Ordering::Relaxed);
    }

    /// See [`RepositoryRuntimeSettings::write_in_place`].
    pub fn write_in_place(&self) -> bool {
        self.settings.write_in_place.load(Ordering::Relaxed)
    }

    /// See [`RepositoryRuntimeSettings::write_in_place`].
    pub fn set_write_in_place(&self, in_place: bool) {
        self.settings
            .write_in_place
            .store(in_place, Ordering::Relaxed);
    }

    /// How the working tree's volume sets the modified time of a file Lore writes: see
    /// [`WrittenTime`].
    pub fn written_time(&self) -> WrittenTime {
        WrittenTime::from_discriminant(self.settings.written_time.load(Ordering::Relaxed))
    }

    /// Sets what [`Self::written_time`] answers.
    pub fn set_written_time(&self, written_time: WrittenTime) {
        self.settings
            .written_time
            .store(written_time as u8, Ordering::Relaxed);
    }

    pub fn prefetch_tree(&self) -> bool {
        self.settings.prefetch_tree.load(Ordering::Relaxed)
    }

    pub fn set_prefetch_tree(&self, prefetch: bool) {
        self.settings
            .prefetch_tree
            .store(prefetch, Ordering::Relaxed);
    }

    /// Flushes the stores through [`lore_storage::flush_stores`], then writes back the records of
    /// [`Self::records_lock`], synced under `options.sync_data` as the stores are, where this
    /// context holds a write token. The records wait for the stores: written ahead of a flush that fails, they
    /// would describe content the instance's anchors on disk do not name, and a scan would trust
    /// them. A failed write-back is logged and does not fail the flush: the records are advisory,
    /// and a shard that failed stays changed.
    pub async fn flush(&self, options: lore_storage::FlushOptions) -> Result<(), RepositoryError> {
        lore_storage::flush_stores(
            self.immutable_store.clone(),
            Some(self.mutable_store.clone()),
            options,
        )
        .await
        .forward::<RepositoryError>("flushing the stores")?;
        if let (Some(lock), Some(token)) = (self.records_lock(), &self.write_token) {
            lock.write_back_records_or_warn(token, options.sync_data)
                .await;
        }
        Ok(())
    }

    /// Flushes as [`Self::flush`] does where this context holds back its stores' background index
    /// writes ([`Self::background_flush`]), for a command that writes them before it reports its
    /// result, and does nothing otherwise.
    ///
    /// # Errors
    ///
    /// [`RepositoryError`] from the flush.
    pub async fn flush_held_back(
        &self,
        options: lore_storage::FlushOptions,
    ) -> Result<(), RepositoryError> {
        if self.background_flush.is_none() {
            return Ok(());
        }
        self.flush(options).await
    }

    /// Flushes as [`Self::flush_held_back`] does for a command that failed, whose error is its
    /// outcome, and logs a failure of the flush as a warning.
    pub async fn flush_held_back_after_failure(&self, options: lore_storage::FlushOptions) {
        if let Err(err) = self.flush_held_back(options).await {
            lore_warn!(
                "Failed to flush repository {} after a failed command: {err}",
                self.id
            );
        }
    }

    /// Returns the remote connection, awaiting the pending connect task on first call.
    /// Concurrent callers share a single in-flight connect via the state machine's
    /// `Shared` future. After resolution, the state is promoted so subsequent calls
    /// hit the read-lock fast path.
    pub fn remote(&self) -> impl Future<Output = Result<Arc<Connection>, ProtocolError>> + '_ {
        resolve_remote(&self.remote, to_its_end)
    }

    /// [`Self::remote`], giving up the wait for the pending connect at a cancel of the current
    /// call, with `Cancelled`. The connect runs on as the library's work, and the context stays
    /// pending on it, so the next caller takes its outcome.
    pub fn remote_unless_cancelled(
        &self,
    ) -> impl Future<Output = Result<Arc<Connection>, ProtocolError>> + '_ {
        resolve_remote(&self.remote, |connect| unless_cancelled(connect))
    }

    /// The storage session pool for this repository under `correlation_id`, resolved once and
    /// reused for as long as it [`serves`](SessionPool::serves) that correlation id. Resolved
    /// through the endpoint [`Self::with_remote_endpoint`] set where there is one, and through
    /// the context's connection otherwise.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[lore_macro::test_pub]
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn session_pool<'a>(
        &'a self,
        correlation_id: &'a str,
    ) -> impl Future<Output = Result<Arc<SessionPool>, ProtocolError>> + 'a {
        async move {
            if let Some(pool) = self.cached_session_pool(correlation_id) {
                return Ok(pool);
            }
            let pool = if let Some(endpoint) = &self.endpoint {
                endpoint.session_pool(&self.id, correlation_id).await?
            } else {
                self.connection_session_pool(correlation_id).await?
            };
            *self.session_pool.write() = Some(pool.clone());
            Ok(pool)
        }
    }

    /// The session pool for this repository under `correlation_id` from the context's connection:
    /// one the connection does not pin where the context holds its sessions, and one it pins
    /// otherwise.
    ///
    /// A future of its own, so that the connection, borrowed across either await, is held by this
    /// future alone and not by every state of [`Self::session_pool`]'s. Not an `async fn`, which
    /// would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn connection_session_pool<'a>(
        &'a self,
        correlation_id: &'a str,
    ) -> impl Future<Output = Result<Arc<SessionPool>, ProtocolError>> + 'a {
        async move {
            let remote = self.remote().await?;
            if self.holds_its_sessions {
                remote.unpinned_session_pool(self.id, correlation_id).await
            } else {
                remote.session_pool(self.id, correlation_id).await
            }
        }
    }

    /// This context as the only holder of its session pools, so their sessions stop with it
    /// rather than stay pinned on the connection.
    pub fn holding_its_sessions(mut self) -> Self {
        self.holds_its_sessions = true;
        self
    }

    /// This context taking its session pools from `endpoint` in place of its connection, so the
    /// endpoint holds them and [`Self::holding_its_sessions`] does not apply. The endpoint is
    /// asked only when a remote read or write needs a session under a correlation id that no pool
    /// held here serves.
    #[must_use]
    pub fn with_remote_endpoint(mut self, endpoint: Arc<RemoteEndpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The lazy storage session for this context under `correlation_id`, shared by every
    /// operation under it. `build` makes one for the correlation id in place of a session held
    /// for another, so operations of overlapping calls under distinct ids never share one.
    /// Partition-scoped, so a derived context for a link or a layer resolves its own rather than
    /// borrowing one started for another partition.
    pub(crate) fn lazy_session(
        &self,
        correlation_id: &str,
        build: impl FnOnce(Arc<str>) -> Arc<lore_transport::StorageSession>,
    ) -> Arc<lore_transport::StorageSession> {
        if let Some((held, session)) = self.lazy_session.read().as_ref()
            && **held == *correlation_id
        {
            return session.clone();
        }
        let mut lazy = self.lazy_session.write();
        if let Some((held, session)) = lazy.as_ref()
            && **held == *correlation_id
        {
            return session.clone();
        }
        let correlation_id = Arc::<str>::from(correlation_id);
        let session = build(correlation_id.clone());
        *lazy = Some((correlation_id, session.clone()));
        session
    }

    /// The session pool if one is already resolved and serves `correlation_id`, without
    /// touching the remote. `None` means "resolve it", not "there is none".
    ///
    /// Private so the pool is only ever reached through [`Self::session_pool`]. A
    /// caller handed the pool directly would pick from it eagerly, and an eager
    /// session cannot be invalidated and retried — see [`crate::immutable`]'s
    /// session resolution.
    #[lore_macro::test_pub]
    fn cached_session_pool(&self, correlation_id: &str) -> Option<Arc<SessionPool>> {
        self.session_pool
            .read()
            .as_ref()
            .filter(|pool| pool.serves(correlation_id))
            .cloned()
    }

    /// Hold `pool` as resolved, standing in for a resolution against a live remote.
    #[cfg(feature = "test-util")]
    pub fn set_session_pool(&self, pool: &Arc<SessionPool>) {
        *self.session_pool.write() = Some(pool.clone());
    }

    /// Whether this context is known to hold no remote, answered without waiting
    /// on the state lock or driving a pending connect.
    ///
    /// [`RemoteState::Offline`] is terminal, so a `true` answer stands for the life
    /// of the context and a caller can skip building a storage session outright.
    /// Everything else answers `false`, a state lock held elsewhere included: that
    /// costs only the session the caller would have built anyway. A failed connect
    /// is not offline — a session built on one reports the failure, which is the
    /// answer that belongs to it.
    #[lore_macro::test_pub]
    pub(crate) fn is_offline(&self) -> bool {
        self.remote
            .try_read()
            .is_ok_and(|state| matches!(&*state, RemoteState::Offline))
    }

    /// Snapshot of the remote state. Awaits the state lock (cheap — only contended
    /// briefly during promotion) but never drives or awaits the pending connect.
    /// Callers that only care about the already-resolved outcome — e.g. teardown
    /// paths releasing sessions — use this to avoid forcing resolution of a connect
    /// that the command body never needed.
    pub async fn remote_status(&self) -> RemoteStatus {
        match &*self.remote.read().await {
            RemoteState::Offline => RemoteStatus::Offline,
            RemoteState::Pending(_) => RemoteStatus::Pending,
            RemoteState::Connected(c) => RemoteStatus::Connected(c.clone()),
            RemoteState::Failed(e) => RemoteStatus::Failed(e.clone()),
        }
    }

    pub fn is_link(&self) -> bool {
        self.mount == Some(MountKind::Link)
    }

    pub fn is_layer(&self) -> bool {
        self.mount == Some(MountKind::Layer)
    }
}

#[error_set]
pub enum RepositoryError {
    Cancelled,
    LinkPinsDiverge,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    FileNotFound,
    RevisionNotFound,
    BranchNotFound,
    BranchAlreadyExists,
    WriteRequired,
    Oversized,
    InvalidPath,
    InvalidNodeHierarchy,
    InvalidArguments,
    AddressNotFound,
    PayloadNotFound,
    AlreadyLinked,
    LayerNotFound,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    SharedStoreNotFound,
    Conflict,
    NothingStaged,
    BranchAdvanced,
    LinkPathNotFound,
    NotALink,
    NotALayer,
    LockNotFound,
    LockNotOwned,
    TokenNotFound,
    IdenticalMetadata,
    LocalModifications,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    MaxHistorySearchDepth,
    NotConnected,
    MissingIdentity,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RepositoryAccess {
    NoStore,
    ReadOnly,
    ReadWrite,
}

pub const DOT_URC: &str = ".urc";
pub const DOT_LORE: &str = ".lore";
pub const ID: &str = "id";
pub const INSTANCE: &str = "instance";
pub const CONFIG: &str = "config.toml";
pub const SERVICE: &str = "service";
pub const DOT_URCIGNORE: &str = ".urcignore";
pub const DOT_LOREIGNORE: &str = ".loreignore";
/// The instance's own ignore rules, in its Lore directory. They only exclude, and are never
/// committed.
pub const INSTANCE_IGNORE: &str = "ignore";

/// Whether `name` is the repository's own directory: in any ASCII case, with the trailing dots and
/// spaces Windows drops, as the 8.3 short name Windows gives it, such as `LORE~1`, or with a stream
/// of it after a colon, such as `.lore::$INDEX_ALLOCATION`.
///
/// No node carries such a name: a writer refuses it, a per-node read refuses it, and a walk
/// skips the node, so content in a revision never stands in for the control directory, on a
/// filesystem that folds case as much as on one that does not.
///
/// Every such spelling opens with the directory's name or its short name, so a name opening with
/// neither is answered from its first bytes.
#[inline]
pub fn is_reserved_node_name(name: &str) -> bool {
    let name = name.as_bytes();
    [DOT_URC, DOT_LORE].into_iter().any(|dot| {
        strip_prefix_ignore_ascii_case(name, dot.as_bytes())
            .or_else(|| strip_short_name(name, dot.trim_start_matches('.').as_bytes()))
            .is_some_and(names_the_stem_on_windows)
    })
}

/// `name` past `prefix`, which it opens with in any ASCII case.
fn strip_prefix_ignore_ascii_case<'a>(name: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let (head, tail) = name.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

/// `name` past the 8.3 short name Windows makes from `stem`, which it opens with: the stem, a
/// tilde and a number, in any ASCII case.
fn strip_short_name<'a>(name: &'a [u8], stem: &[u8]) -> Option<&'a [u8]> {
    let tail = strip_prefix_ignore_ascii_case(name, stem)?.strip_prefix(b"~")?;
    let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
    (digits > 0).then_some(&tail[digits..])
}

/// Whether Windows reads a name ending in `tail` as the name before it, or as a stream of it:
/// `tail` is dots and spaces, then anything after a colon.
fn names_the_stem_on_windows(tail: &[u8]) -> bool {
    for &byte in tail {
        match byte {
            b':' => return true,
            b'.' | b' ' => {}
            _ => return false,
        }
    }
    true
}

pub const SALT_URC: &[u8] = b"urc";
// We cannot easily change this as it is also used on server to create
// the mutable keys - it would lose track of existing repos in production
// So for now keep using "urc" salt when hashing mutable keys
pub const SALT_LORE: &[u8] = b"urc";
//pub const SALT_LORE: &[u8] = b"lore";

pub const VIEW_FILTER: &str = "view";
pub const LAYER: &str = "layer.toml";
pub const TEMP_FILE_EXTENSION: &str = ".~loretemp";
pub const BASE_SUFFIX: &str = "~base";
pub const THEIRS_SUFFIX: &str = "~theirs";
pub const MINE_SUFFIX: &str = "~mine";

/// The suffixes a conflicted merge names its copies of a file with, beside the file itself in
/// the working tree.
///
/// A conflict writes only the sides it has, so fewer than three may be present, and a clean
/// automerge removes the ones it wrote.
pub const MERGE_ARTIFACT_SUFFIXES: [&str; 3] = [MINE_SUFFIX, THEIRS_SUFFIX, BASE_SUFFIX];

/// The name of the file a merge copy named `name` sits beside: `name` without the
/// [`MERGE_ARTIFACT_SUFFIXES`] suffix it ends in. `None` where it ends in none of them, or is a
/// suffix alone.
pub fn merge_copy_owner(name: &str) -> Option<&str> {
    MERGE_ARTIFACT_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|owner| !owner.is_empty())
}

/// Refuses another SWFS instance once the service mounts its limit of them
/// ([`SwfsSettings::mount_limit`](crate::global::SwfsSettings::mount_limit)).
///
/// An early check, so a create or clone that would be refused fails before any of the instance is
/// made rather than after the setup work. It claims nothing: two instances can both pass it, and
/// [`SwfsMountManager::create_mount`](crate::fs::swfs::mount_manager::SwfsMountManager::create_mount)
/// checks again under a lock as it mounts, which is what keeps the count within the limit. Outside
/// a service there is no mount to count, and creating the instance is refused there anyway.
pub(crate) fn refuse_swfs_past_mount_limit() -> Result<(), NotSupported> {
    match MountManagerState::mount_manager() {
        Some(manager) => manager.swfs().refuse_past_mount_limit(),
        None => Ok(()),
    }
}

/// Refuses a repository at `path` inside an SWFS instance's mount, whether or not it is an SWFS
/// instance itself.
///
/// A nested repository is an instance with its own state whose working tree lies in the parent's,
/// unknown to it: inside a mount, its files would live in the parent's SWFS write cache. Links and
/// layers are a separate kind of nesting, the parent's own content its operations realize, and
/// are not refused here.
pub(crate) fn refuse_nesting_in_swfs_mount(
    path: &std::path::Path,
) -> Result<(), crate::errors::InvalidArguments> {
    if let Some(mount) =
        MountManagerState::mount_manager().and_then(|manager| manager.swfs().mount_containing(path))
    {
        return Err(crate::errors::InvalidArguments {
            reason: format!(
                "{} can't be used: it lies inside the SWFS instance at {}, which holds no nested \
                 repository with its own state",
                path.display(),
                mount.display()
            ),
        });
    }
    Ok(())
}

/// Refuses `path`, for a new instance or an external root, where it is nested in an instance:
/// inside another repository's working tree, where it would be a tree the parent's scans include,
/// or inside an SWFS or FUSE instance's mount, whose Lore directory is outside its tree and whose
/// files the mount presents.
pub(crate) fn refuse_instance_nested_at(
    path: &std::path::Path,
) -> Result<(), crate::errors::InvalidArguments> {
    refuse_nesting_in_swfs_mount(path)?;
    #[cfg(target_os = "linux")]
    if let Some((mount, _)) = crate::fs::fuse::discover::lore_mount_containing(path) {
        return Err(crate::errors::InvalidArguments {
            reason: format!(
                "{} can't be used: it lies inside the FUSE instance mounted at {}, whose files the \
                 mount presents",
                path.display(),
                mount.display()
            ),
        });
    }
    if let Some(parent) = path
        .ancestors()
        .skip(1)
        .find(|ancestor| ancestor.join(DOT_LORE).is_dir() || ancestor.join(DOT_URC).is_dir())
    {
        return Err(crate::errors::InvalidArguments {
            reason: format!(
                "{} can't be used: it lies inside the working tree of the repository at {}, whose \
                 scans would include it",
                path.display(),
                parent.display()
            ),
        });
    }
    Ok(())
}

/// What finding a Lore directory can fail with: an invalid path, or an internal error naming why
/// the external directory of the virtual instance at the path is unknown.
#[error_set]
pub enum DotLorePathError {
    InvalidPath,
}

/// The Lore directory of the instance at `path`: the external `.lore` of a virtual instance
/// mounted there, or the `.lore` (or legacy `.urc`) in `path`. In the service, a mounted path
/// answers from what its mount recorded. Elsewhere, inside a FUSE mount, the external root is
/// resolved only once the mount matches, so a path outside a virtual instance pays nothing for
/// it.
pub fn get_dot_lore_path(path: &std::path::Path) -> Result<PathBuf, DotLorePathError> {
    dot_lore_path(path, None)
}

/// [`get_dot_lore_path`] in the external root `state` its caller resolved, for a caller that judges
/// several instances.
pub fn get_dot_lore_path_in(
    path: &std::path::Path,
    state: &crate::global::external_dir::resolve::RootState,
) -> Result<PathBuf, DotLorePathError> {
    dot_lore_path(path, Some(state))
}

/// [`get_dot_lore_path`] in the external root `state`, or one it resolves where that is `None`.
fn dot_lore_path(
    path: &std::path::Path,
    state: Option<&crate::global::external_dir::resolve::RootState>,
) -> Result<PathBuf, DotLorePathError> {
    if let Some(mount_manager) = MountManagerState::mount_manager() {
        match mount_manager.check_for_external_lore_dir(path) {
            Ok(Some(path)) => return Ok(path),
            Ok(None) => {}
            Err(_) => {
                return Err(InvalidPath {
                    path: format!("{}", path.display()),
                }
                .into());
            }
        }
    };
    #[cfg(target_os = "linux")]
    if let Some(dot_lore) =
        crate::fs::fuse::discover::discover_external_dot_lore(path, state)
            .forward::<DotLorePathError>("finding the Lore directory of a FUSE instance")?
    {
        return Ok(dot_lore);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = state;
    let legacy = path.join(DOT_URC);
    Ok(if legacy.is_dir() {
        legacy
    } else {
        path.join(DOT_LORE)
    })
}

/// Splits a repository URL into its remote URL and repository name.
///
/// With `allow_no_remote`, an argument carrying no URL scheme is a repository name and
/// yields an empty remote URL, naming a repository that has no remote at all. Callers
/// that require a reachable remote — clone, delete, info, link — pass `false` so a
/// missing host is an error rather than a silently local repository.
///
/// A URL that holds a `?` or a `#`, even with nothing after it, is [`InvalidArguments`]: its
/// name would drop that character and everything after it, and so name another repository.
/// So is a URL whose path has a `.` or `..` segment, plain or percent-encoded: parsing resolves
/// it, and the name would be another repository's.
pub fn parse_url(url: &str, allow_no_remote: bool) -> Result<(String, String), RepositoryError> {
    // No scheme means no host to find, so the whole argument is the name. That
    // includes a slash-separated one such as `org/project`, which `is_valid_name`
    // supports: reading the first segment as a host would both truncate the name and
    // record a remote the caller never configured. Naming a remote takes a scheme.
    if allow_no_remote && !url.contains("://") {
        return Ok((String::default(), url.to_string()));
    }
    let parsed = lore_transport::parse_remote_url(url).map_err(|err| {
        RepositoryError::from(InvalidArguments {
            reason: format!("Invalid URL: {err}"),
        })
    })?;
    let separator = parsed
        .query()
        .map(|_| '?')
        .or_else(|| parsed.fragment().map(|_| '#'));
    if let Some(separator) = separator {
        return Err(RepositoryError::from(InvalidArguments {
            reason: format!(
                "repository URL '{url}' contains '{separator}'; repository names cannot \
                 contain '?' or '#'"
            ),
        }));
    }
    if let Some(segment) = given_dot_segment(url) {
        return Err(RepositoryError::from(InvalidArguments {
            reason: format!(
                "repository URL '{url}' contains the path segment '{segment}'; repository \
                 names cannot contain a '.' or '..' segment"
            ),
        }));
    }
    let protocol = parsed.scheme();
    let host = parsed.host_str().ok_or_else(invalid_url)?;
    let name = parsed.path().trim_matches('/');
    if name.is_empty() {
        return Err(invalid_url());
    }

    let mut remote_url = protocol.to_string();
    remote_url.push_str("://");
    remote_url.push_str(host);
    if let Some(port) = parsed.port() {
        remote_url.push_str(format!(":{port}").as_str());
    }

    Ok((remote_url, name.to_string()))
}

fn invalid_url() -> RepositoryError {
    RepositoryError::from(InvalidArguments {
        reason: "Invalid URL".to_string(),
    })
}

/// The first `.` or `..` segment, plain or with `%2e`, in the path of `url` as given.
///
/// The URL parser resolves these segments, so they are gone from the parsed path. To see the
/// segments the parser sees, this applies its preprocessing: it trims leading and trailing C0
/// controls and spaces, and removes tabs and newlines. It takes a scheme to be present as
/// [`lore_transport::parse_remote_url`] does, from the argument before that preprocessing, and
/// then ends it at the first `:`, where the parser does, rather than at a `://` that may be in the
/// path. It splits on `\` as well as `/` for every scheme, as the parser does for special schemes
/// such as `https`. For other schemes that also refuses a `.` or `..` between `\` characters in
/// the path, which no name [`is_valid_name`] accepts holds, or in the userinfo, which Lore remote
/// URLs don't use.
///
/// It reads a query or fragment as path, so the caller must refuse `?` and `#` first.
fn given_dot_segment(url: &str) -> Option<String> {
    let has_scheme = url.contains("://");
    let trimmed = url.trim_matches(|c: char| c <= ' ');
    let url: Cow<'_, str> = if trimmed.contains(['\t', '\n', '\r']) {
        trimmed
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .collect::<String>()
            .into()
    } else {
        trimmed.into()
    };
    let after_scheme = match url.split_once(':') {
        Some((_, rest)) if has_scheme => rest.trim_start_matches(['/', '\\']),
        _ => &url,
    };
    let path = after_scheme
        .split_once(['/', '\\'])
        .map_or("", |(_, path)| path);
    path.split(['/', '\\'])
        .find(|segment| {
            [".", "%2e", "..", ".%2e", "%2e.", "%2e%2e"]
                .iter()
                .any(|dot| segment.eq_ignore_ascii_case(dot))
        })
        .map(str::to_string)
}

/// Reads the repository config, defaulting only when it is absent.
///
/// Read synchronously — see [`util::config::load_blocking`], which carries the reasoning. A
/// config that is present but unreadable is an error rather than a default: this file holds the
/// remote URL, so defaulting past a read failure presents a repository that merely could not be
/// opened as one with no remote, and the next save writes that back.
fn load_config(config_path: impl AsRef<Path>) -> Result<RepositoryConfig, RepositoryError> {
    util::config::load_blocking(config_path)
        .forward::<RepositoryError>("Failed to load config file")
}

async fn save_config(
    config_path: impl AsRef<Path>,
    config: &RepositoryConfig,
) -> Result<(), RepositoryError> {
    util::config::save(config, config_path)
        .await
        .forward::<RepositoryError>("Failed to save config file")
}

pub fn load_repository_config_from_dot_dir(
    dot_path: &Path,
) -> Result<RepositoryConfig, RepositoryError> {
    let config_path = dot_path.join(CONFIG);

    load_config(config_path.as_path())
}

pub fn load_repository_config(path: impl AsRef<Path>) -> Result<RepositoryConfig, RepositoryError> {
    load_repository_config_from_dot_dir(
        &get_dot_lore_path(path.as_ref())
            .forward::<RepositoryError>("finding the Lore directory")?,
    )
}

/// Whether the repository at `path`, whose Lore directory [`get_dot_lore_path`] finds at
/// `dot_path`, may be removed to put a new one in its place. Only an ordinary repository may. A
/// Lore directory outside `path` belongs to a mounted virtual clone whatever its config holds, and
/// a config that names a VFS marks one inside it.
#[lore_macro::test_pub]
pub(crate) fn force_may_replace(path: &Path, dot_path: &Path) -> bool {
    dot_path.parent() == Some(path)
        && !load_repository_config_from_dot_dir(dot_path)
            .is_ok_and(|config| config.vfs_type().is_virtual())
}

/// Process-local holder for the repository directory `FSLock`. Lifetime is managed via an `Arc`
/// and a weak-ref cache, so overlapping commands that share the lock take one acquisition between
/// them, and an exclusive holder is shared with none; the underlying flock drops when the last
/// strong reference is released.
#[lore_macro::test_pub]
pub(crate) struct RepositoryLock {
    /// The instance's recorded modified times, the set its mount shares
    /// ([`crate::records::InstanceRecords::open_canonical`]), or `None` where the command that
    /// created the holder keeps them elsewhere ([`records_location`]). Written back by the
    /// context's flush, before the lock is released.
    records: Option<Arc<crate::records::InstanceRecords>>,
    /// Declared before the store locks so it drops before them. Rust drops fields in declaration order,
    /// so the repository flock is released before the store locks that contain
    /// it — the reverse of acquisition, which is what containment means on the
    /// way out.
    _lock: FSLock,
    /// The store locks this repository lock lives inside.
    ///
    /// Owning them is what carries the containment past the acquisition: the flock
    /// above is released before them, so a repository lock never outlives the store
    /// claims it was taken under.
    ///
    /// What the constructor enforces is that a caller passes *its* claims, not that
    /// those claims are non-empty — an in-memory store has nothing to claim and
    /// legitimately contributes none. A caller that joins a holder another command
    /// created keeps its own claims on its context instead, since the ones in here
    /// belong to that other command and may be on store objects this one is not
    /// using.
    ///
    /// Repository creation takes no repository lock, so it builds none of this: its
    /// writes go through the stores, each taking its own claim.
    _stores: lore_storage::local::store_lock::StoreHold,
    /// This holder's place in its directory's [`RepositoryLockGate`]: shared with the other
    /// holders of the process, or alone. Declared last, so the flock is released before an
    /// exclusive holder in this process can be created for the directory.
    admission: LockAdmission,
}

impl RepositoryLock {
    /// The instance's recorded modified times, the set its mount shares, or `None` where the
    /// command that created the holder keeps them elsewhere.
    pub(crate) fn records(&self) -> Option<&Arc<crate::records::InstanceRecords>> {
        self.records.as_ref()
    }

    /// Writes back the instance's records, each shard synced to disk where `durable`, keeping this
    /// lock until every write has landed.
    ///
    /// # Errors
    ///
    /// The first error writing a shard. A shard that failed stays changed, so the next write-back
    /// tries it again.
    async fn write_back_records(
        self: &Arc<Self>,
        token: &RepositoryWriteToken,
        durable: bool,
    ) -> std::io::Result<()> {
        match &self.records {
            Some(records) => records.write_back(token, durable, Arc::clone(self)).await,
            None => Ok(()),
        }
    }

    /// [`Self::write_back_records`], logging a failure: the records are advisory.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments beside the write-back's
    /// future, in every flush; the write-back's future is mapped rather than awaited in a block,
    /// which would hold it twice.
    fn write_back_records_or_warn<'a>(
        self: &'a Arc<Self>,
        token: &'a RepositoryWriteToken,
        durable: bool,
    ) -> impl Future<Output = ()> + 'a {
        futures::FutureExt::map(self.write_back_records(token, durable), |written| {
            if let Err(err) = written {
                lore_warn!("Failed to write modified time records: {err}");
            }
        })
    }

    /// Whether a command can share this holder, which it can unless the holder is held alone or
    /// a command waits to hold the lock alone. A command turned away waits for its turn at the
    /// gate, behind the one waiting to hold the lock alone, so commands that keep a shared holder
    /// alive never keep that one out for good.
    fn admits_sharing(&self) -> bool {
        match &self.admission {
            LockAdmission::Shared {
                exclusive_waiting, ..
            } => exclusive_waiting.load(Ordering::Acquire) == 0,
            LockAdmission::Exclusive { .. } => false,
        }
    }
}

/// How a command holds an instance's repository lock against the other commands of its process,
/// which take the flock once between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[lore_macro::test_pub]
pub(crate) enum LockSharing {
    /// Shares one holder with the other commands of the process.
    Shared,
    /// Holds the lock alone: waits for every other command of the process on the instance to
    /// release it, and keeps them out until it is done.
    Exclusive,
}

/// The per-directory state that orders holders of one repository lock within the process.
#[derive(Default)]
struct RepositoryLockGate {
    /// Serializes taking the flock, so only one caller at a time reaches into it.
    init: tokio::sync::Mutex<()>,
    /// Read by every shared holder for its life and written by an exclusive one, so an exclusive
    /// holder exists only while no shared one does.
    admission: Arc<tokio::sync::RwLock<()>>,
    /// The callers waiting to hold the lock alone. While any waits, a shared holder admits no more
    /// commands, which queue at `admission` behind it instead.
    exclusive_waiting: Arc<AtomicUsize>,
    /// The callers waiting at `admission` to share the lock, which tests read to tell a caller
    /// waiting there from one waiting on the flock.
    shared_waiting: Arc<AtomicUsize>,
}

/// A caller counted in one of the counts of a [`RepositoryLockGate`]'s waiting callers until it is
/// dropped, as it is once the caller is admitted or gives up.
struct Waiting(Arc<AtomicUsize>);

impl Waiting {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

enum LockAdmission {
    Shared {
        _guard: tokio::sync::OwnedRwLockReadGuard<()>,
        /// The gate's count of callers waiting to hold the lock alone.
        exclusive_waiting: Arc<AtomicUsize>,
    },
    Exclusive {
        _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    },
}

/// Claims `immutable` and then `mutable` for a use of the repository they belong to, which
/// every context over disk-backed stores holds for its lifetime: a command, the creation of
/// a repository, or a mounted filesystem. A store with nothing on disk contributes no guard.
///
/// # Errors
///
/// [`RepositoryError`] if either store's claim cannot be taken.
pub(crate) async fn claim_stores(
    immutable: &Arc<dyn ImmutableStore>,
    mutable: &Arc<dyn MutableStore>,
) -> Result<lore_storage::local::store_lock::StoreHold, RepositoryError> {
    let mut guards = Vec::with_capacity(2);
    if let Some(guard) = immutable
        .clone()
        .hold_for_command()
        .await
        .forward_any::<RepositoryError>("holding the immutable store lock")?
    {
        guards.push(guard);
    }
    if let Some(guard) = mutable
        .clone()
        .hold_for_command()
        .await
        .forward_any::<RepositoryError>("holding the mutable store lock")?
    {
        guards.push(guard);
    }
    Ok(lore_storage::local::store_lock::StoreHold::new(guards))
}

/// A repository's stores and the claims a use of the repository holds on them, as
/// [`claim_opened_stores`] gives them.
pub type ClaimedStores = (
    Arc<dyn ImmutableStore>,
    Arc<crate::store::mutable::MutableStore>,
    lore_storage::local::store_lock::StoreHold,
);

/// Opens the mutable store with `open_mutable` over `immutable`, which was opened under the
/// claim `immutable_opening`, and claims both for a use of the repository as [`claim_stores`]
/// does.
///
/// Each claim a store was opened under is kept until the use's claim on that store has joined
/// it. The store's flock is then never released in between, so the store is current at the
/// use's claim rather than reloading what its opening read, and a use loads each store at
/// most once. The caller opens the immutable store, with [`create_client_immutable_store`] or
/// [`create_immutable_store_at_path`], and passes it straight here: the opening claims then live
/// in this function's future, and no future holds the immutable store's opening arguments twice.
///
/// # Errors
///
/// [`RepositoryError`] if the mutable store cannot be opened or either store claimed.
pub async fn claim_opened_stores<Opening>(
    immutable: Arc<dyn ImmutableStore>,
    immutable_opening: Option<StoreGuard>,
    open_mutable: impl FnOnce(Arc<dyn ImmutableStore>) -> Opening,
) -> Result<ClaimedStores, RepositoryError>
where
    Opening: Future<
        Output = Result<
            (Arc<crate::store::mutable::MutableStore>, Option<StoreGuard>),
            RepositoryError,
        >,
    >,
{
    let (mutable, mutable_opening) = open_mutable(immutable.clone()).await?;
    let stores = claim_stores(&immutable, &(mutable.clone() as Arc<dyn MutableStore>)).await?;
    drop((immutable_opening, mutable_opening));
    Ok((immutable, mutable, stores))
}

static REPOSITORY_LOCK_CACHE: OnceLock<DashMap<PathBuf, Weak<RepositoryLock>>> = OnceLock::new();

/// Per-path gates that serialize first-time flock acquisition for a repository path and order
/// shared and exclusive holders of it; see [`RepositoryLockGate`]. The sync `RwLock` around the
/// map is held only briefly to read or insert a gate; it is never held across an `.await`.
static REPOSITORY_LOCK_GATES: OnceLock<
    std::sync::RwLock<HashMap<PathBuf, Arc<RepositoryLockGate>>>,
> = OnceLock::new();

/// How many callers wait at the gate to share the repository lock of the Lore directory at
/// `dot_path`.
#[cfg(feature = "test-util")]
pub fn shared_callers_waiting(dot_path: &Path) -> usize {
    let key = dot_path
        .canonicalize()
        .unwrap_or_else(|_| dot_path.to_path_buf());
    repository_lock_gate(&key)
        .shared_waiting
        .load(Ordering::Acquire)
}

/// How many callers wait to hold the repository lock of the Lore directory at `dot_path` alone.
#[cfg(feature = "test-util")]
pub fn exclusive_callers_waiting(dot_path: &Path) -> usize {
    let key = dot_path
        .canonicalize()
        .unwrap_or_else(|_| dot_path.to_path_buf());
    repository_lock_gate(&key)
        .exclusive_waiting
        .load(Ordering::Acquire)
}

/// The count of the stores opened past the store cache, per canonical store directory a test names
/// ([`store_opens::count_opens_in`]).
#[cfg(feature = "test-util")]
pub mod store_opens {
    use std::collections::HashMap;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::LazyLock;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use parking_lot::Mutex;

    /// A store a repository opens.
    #[derive(Clone, Copy, Debug)]
    pub(super) enum Store {
        Immutable,
        Mutable,
    }

    /// The opens of each store of one directory since [`count_opens_in`] named it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Opens {
        /// Opens of the immutable store.
        pub immutable: usize,
        /// Opens of the mutable store.
        pub mutable: usize,
    }

    /// The opens counted in each directory [`count_opens_in`] names.
    static OPENS: LazyLock<Mutex<HashMap<PathBuf, Opens>>> = LazyLock::new(Default::default);
    /// Whether [`count_opens_in`] has named a directory, so that a process that names none counts
    /// nothing.
    static WATCHED: AtomicBool = AtomicBool::new(false);

    /// Counts an open of `store` in the directory `key`, where [`count_opens_in`] named it.
    pub(super) fn count(key: &Path, store: Store) {
        if !WATCHED.load(Ordering::Relaxed) {
            return;
        }
        if let Some(opens) = OPENS.lock().get_mut(key) {
            match store {
                Store::Immutable => opens.immutable += 1,
                Store::Mutable => opens.mutable += 1,
            }
        }
    }

    /// Counts the opens of the stores in the directory `path` names from now on, creating the
    /// directory where it is missing, as an open of a store there does: the key is the store's
    /// ([`super::canonical_store_key`]).
    pub fn count_opens_in(path: &Path) {
        OPENS
            .lock()
            .entry(super::canonical_store_key(path))
            .or_default();
        WATCHED.store(true, Ordering::Release);
    }

    /// The opens of the stores in the directory `path` names since [`count_opens_in`] named it,
    /// creating the directory where it is missing, as [`count_opens_in`] does.
    pub fn opens_in(path: &Path) -> Opens {
        OPENS
            .lock()
            .get(&super::canonical_store_key(path))
            .copied()
            .unwrap_or_default()
    }
}

/// The gate of the directory `key` names.
fn repository_lock_gate(key: &Path) -> Arc<RepositoryLockGate> {
    let gates = REPOSITORY_LOCK_GATES.get_or_init(|| std::sync::RwLock::new(HashMap::new()));
    if let Some(existing) = gates
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(key)
    {
        return existing.clone();
    }
    gates
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key.to_path_buf())
        .or_default()
        .clone()
}

/// Where an instance keeps its modified-time records.
#[lore_macro::test_pub]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordsLocation {
    /// In its dot directory, shared by the commands holding its repository lock and its mount.
    DotDirectory,
    /// In memory beside its in-memory stores ([`InMemoryStores`]), shared by every context over
    /// them. Stores that end with the process would leave records on disk that outlive the
    /// revision they describe.
    Memory,
    /// In the mutable store. An SWFS mount presents the recorded times, which it reads from the
    /// store.
    MutableStore,
}

/// Where an instance of `config` keeps its modified-time records, its stores in memory where
/// `in_memory`.
#[lore_macro::test_pub]
fn records_location(config: &RepositoryConfig, in_memory: bool) -> RecordsLocation {
    if config.vfs_type() == VfsType::Swfs {
        RecordsLocation::MutableStore
    } else if in_memory {
        RecordsLocation::Memory
    } else {
        RecordsLocation::DotDirectory
    }
}

/// Acquire (or reuse, via weak-ref cache) the process-local `RepositoryLock`
/// for a repository's dot-directory (`.lore/` or `.urc/`).
///
/// With [`LockSharing::Shared`], overlapping commands in the same process share one
/// `Arc<RepositoryLock>` — the OS-level flock is acquired once and released when the last strong
/// reference drops. With [`LockSharing::Exclusive`], the caller waits until no other holder for
/// the directory is alive in the process and gets one of its own, which no other caller joins;
/// they wait for it instead. An exclusive caller waits for the holders alive when it comes; while
/// it waits, a shared holder admits no more commands, which queue behind it at the gate.
/// Concurrent first-time initializers are serialized per directory so only one thread calls into
/// the OS flock for a given path at a time; others wait, then observe the cached entry. A caller
/// stops with `Cancelled` where the call it serves is cancelled while it waits for another
/// initializer or for the flock, and a shared caller also while it waits at the gate.
///
/// A holder this call creates keeps the instance's modified-time records in the dot directory
/// where `instance_records` is set. A cached holder keeps the choice it was created with.
#[lore_macro::test_pub]
pub(crate) async fn get_or_create_repository_lock(
    dot_path: PathBuf,
    stores: lore_storage::local::store_lock::StoreHold,
    instance_records: bool,
    sharing: LockSharing,
) -> Result<
    (
        Arc<RepositoryLock>,
        lore_storage::local::store_lock::StoreHold,
    ),
    RepositoryError,
> {
    let cache = REPOSITORY_LOCK_CACHE.get_or_init(DashMap::new);

    // Fast path: upgrade an existing weak reference.
    //
    // **The caller's own guards come back with it.** A cached holder owns whichever
    // guards its creator supplied, on whichever store objects that command was using;
    // dropping this caller's would leave it holding the repository flock with no claim
    // of its own, which is the shape the containment exists to prevent.
    if sharing == LockSharing::Shared
        && let Some(holder) = cache.get(&dot_path).and_then(|w| w.upgrade())
        && holder.admits_sharing()
    {
        return Ok((holder, stores));
    }

    // Filed under the directory the path names: a second holder for one directory would
    // take a second flock on it, which excludes the first inside this very process. Bound
    // before the insert below, so no shard guard from the lookup is still held by then.
    let key = dot_path.canonicalize().unwrap_or_else(|_| dot_path.clone());
    if let Some(holder) = cache
        .get(&key)
        .and_then(|w| w.upgrade())
        .filter(|holder| sharing == LockSharing::Shared && holder.admits_sharing())
    {
        cache.insert(dot_path, Arc::downgrade(&holder));
        return Ok((holder, stores));
    }

    let gate = repository_lock_gate(&key);
    let admission = match sharing {
        LockSharing::Shared => {
            let _waiting = Waiting::new(&gate.shared_waiting);
            LockAdmission::Shared {
                _guard: unless_cancelled(gate.admission.clone().read_owned()).await?,
                exclusive_waiting: Arc::clone(&gate.exclusive_waiting),
            }
        }
        LockSharing::Exclusive => {
            let _waiting = Waiting::new(&gate.exclusive_waiting);
            LockAdmission::Exclusive {
                _guard: gate.admission.clone().write_owned().await,
            }
        }
    };

    // Serialize init attempts per directory so only one of them calls into the OS flock.
    let _guard = unless_cancelled(gate.init.lock()).await?;

    // Re-check the cache: another task may have finished initializing while this caller waited at
    // the gate. A shared caller admitted at the gate joins any holder alive, whether or not a
    // caller now waits to hold the lock alone: its admission proves no holder is held alone, and
    // a holder of its own would take a second flock on the directory.
    let admitted = cache
        .get(&key)
        .and_then(|w| w.upgrade())
        .filter(|_| sharing == LockSharing::Shared);
    if let Some(holder) = admitted {
        cache.insert(dot_path, Arc::downgrade(&holder));
        return Ok((holder, stores));
    }

    // The OS flock is taken with non-blocking attempts and async retries,
    // so a contended lock never stalls a runtime thread.
    let lock = unless_cancelled(Box::pin(FSLock::acquire_directory_lock(dot_path.clone())))
        .await?
        .internal("Failed to get exclusive access to repository")?;

    let records = if instance_records {
        Some(crate::records::InstanceRecords::open_canonical(&key).await)
    } else {
        None
    };
    let holder = Arc::new(RepositoryLock {
        records,
        _lock: lock,
        _stores: stores,
        admission,
    });
    if key != dot_path {
        cache.insert(key, Arc::downgrade(&holder));
    }
    cache.insert(dot_path, Arc::downgrade(&holder));
    // Moved into the holder, so the caller keeps nothing of its own here.
    Ok((
        holder,
        lore_storage::local::store_lock::StoreHold::default(),
    ))
}

static IMMUTABLE_STORE_CACHE: OnceLock<DashMap<PathBuf, Weak<dyn ImmutableStore>>> =
    OnceLock::new();

static MUTABLE_STORE_CACHE: OnceLock<DashMap<PathBuf, Weak<crate::store::mutable::MutableStore>>> =
    OnceLock::new();

/// The stores of the in-memory instances of this process, by Lore directory, kept until
/// [`repository_release`]. A cell is empty until a call to [`in_memory_stores`] creates its stores.
static IN_MEMORY_STORES_CACHE: OnceLock<
    DashMap<PathBuf, Arc<tokio::sync::OnceCell<InMemoryStores>>>,
> = OnceLock::new();

/// An instance's in-memory stores, and the modified-time records kept beside them, which end
/// with them.
#[derive(Clone)]
pub struct InMemoryStores {
    pub immutable: Arc<dyn ImmutableStore>,
    pub mutable: Arc<dyn MutableStore>,
    /// The instance's records ([`crate::records::InstanceRecords::in_memory`]).
    pub records: Arc<crate::records::InstanceRecords>,
}

impl InMemoryStores {
    /// New, empty stores and records.
    ///
    /// # Errors
    ///
    /// [`RepositoryError`] if the stores cannot be created.
    async fn create() -> Result<Self, RepositoryError> {
        let (immutable, mutable) = create_client_memory_stores().await?;
        Ok(Self {
            immutable,
            mutable,
            records: crate::records::InstanceRecords::in_memory(),
        })
    }
}

/// The key a store cache files a store under: the directory `path` names, resolved.
///
/// Two spellings of one directory — through a symlink, `/tmp` and `/private/tmp`, a letter
/// case the filesystem folds — must reach one store object. Each object keeps its own
/// in-memory state over a flock shared per directory, so a second object would miss writes
/// the first makes while that flock stays held, and could flush stale buckets over them.
/// Resolving needs the directory, which is created here as the store's constructor would
/// create it; the given path is the key if either step fails, and the constructor then
/// reports why.
///
/// Consulted only once the spelling itself has missed, so a caller that always spells a
/// store the same way pays nothing for it.
fn canonical_store_key(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path)
        .and_then(|()| path.canonicalize())
        .unwrap_or_else(|_| path.to_path_buf())
}

fn get_cached_immutable_store(path: &PathBuf) -> Option<Arc<dyn ImmutableStore>> {
    IMMUTABLE_STORE_CACHE
        .get_or_init(DashMap::new)
        .get(path)
        .and_then(|store| store.upgrade())
}

fn cache_immutable_store(path: PathBuf, store: Arc<dyn ImmutableStore>) {
    if let Some(map) = IMMUTABLE_STORE_CACHE.get() {
        map.insert(path, Arc::downgrade(&store));
    }
}

fn get_cached_mutable_store(path: &PathBuf) -> Option<Arc<crate::store::mutable::MutableStore>> {
    MUTABLE_STORE_CACHE
        .get_or_init(DashMap::new)
        .get(path)
        .and_then(|store| store.upgrade())
}

fn cache_mutable_store(path: PathBuf, store: Arc<crate::store::mutable::MutableStore>) {
    if let Some(map) = MUTABLE_STORE_CACHE.get() {
        map.insert(path, Arc::downgrade(&store));
    }
}

/// Per-path init mutexes for the mutable-store cache. Serialize concurrent
/// first-time construction of a store for the same path so only one caller
/// reaches into `LocalMutableStore::new` (which acquires the on-disk flock).
/// Held only during the double-checked-locking dance in
/// `create_client_mutable_store`; the sync `RwLock` around the map is never
/// held across an `.await`.
static MUTABLE_STORE_INIT_MUTEXES: OnceLock<
    std::sync::RwLock<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
> = OnceLock::new();

/// Per-path init mutexes for the immutable-store cache. Same purpose as
/// `MUTABLE_STORE_INIT_MUTEXES` but for the immutable store construction path.
static IMMUTABLE_STORE_INIT_MUTEXES: OnceLock<
    std::sync::RwLock<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
> = OnceLock::new();

/// The in-memory stores cached for the Lore directory `path`.
pub fn get_cached_in_memory_stores(path: &Path) -> Option<InMemoryStores> {
    IN_MEMORY_STORES_CACHE
        .get_or_init(DashMap::new)
        .get(path)
        .and_then(|cell| cell.get().cloned())
}

/// Caches `stores` for the Lore directory `path` until [`repository_release`].
pub fn cache_in_memory_stores(path: PathBuf, stores: InMemoryStores) {
    IN_MEMORY_STORES_CACHE
        .get_or_init(DashMap::new)
        .insert(path, Arc::new(tokio::sync::OnceCell::from(stores)));
}

/// The in-memory stores cached for the Lore directory `path`, created and cached by a call that
/// finds none. A call made while another creates them waits for that one, so the calls share one
/// set of stores and records until [`repository_release`] removes it or
/// [`cache_in_memory_stores`] replaces it.
///
/// # Errors
///
/// [`RepositoryError`] if the stores cannot be created.
async fn in_memory_stores(path: &Path) -> Result<InMemoryStores, RepositoryError> {
    if let Some(stores) = get_cached_in_memory_stores(path) {
        lore_debug!("Reusing cached in-memory stores");
        return Ok(stores);
    }
    #[cfg(feature = "test-util")]
    crate::test_util::in_memory_stores_missed().await;
    // The `or_default` guard dies at the `;`, so the shard lock is not held across the await.
    #[allow(clippy::disallowed_methods)]
    let cell = IN_MEMORY_STORES_CACHE
        .get_or_init(DashMap::new)
        .entry(path.to_path_buf())
        .or_default()
        .clone();
    cell.get_or_try_init(InMemoryStores::create).await.cloned()
}

/// Spawns a task that keeps `immutable` and `mutable` for `duration`, so a call in that window
/// reaches them through the store caches rather than building them again.
///
/// A process that retains stores ([`crate::store::retain_stores`]) keeps the objects alone, and
/// each store compares its epoch at its next claim. Any other process keeps their claims as well,
/// joined here while the caller's claims still hold the flocks, so the flocks stay held for the
/// window; a store whose claim cannot be joined is kept without one and reloads at its next
/// claim. Not a guarded task, so shutdown does not wait out the window.
pub fn keep_stores_alive(
    immutable: Arc<dyn ImmutableStore>,
    mutable: Arc<dyn MutableStore>,
    duration: Duration,
) {
    let claims = if crate::store::retain_stores() {
        (None, None)
    } else {
        (immutable.try_join_claim(), mutable.try_join_claim())
    };
    lore_base::runtime::LORE_CONTEXT.sync_scope(
        Arc::new(crate::interface::ExecutionContext::default())
            as Arc<dyn std::any::Any + Send + Sync>,
        || {
            lore_base::lore_spawn!(async move {
                tokio::time::sleep(duration).await;
                drop(claims);
                drop(immutable);
                drop(mutable);
            });
        },
    );
}

/// Stop garbage collection for good on every store still live in the caches, so a pass in
/// flight gives up at its next packfile rather than holding shutdown open until it has
/// rewritten the rest of the group, and none follows it. For shutdown, where no further
/// call will be made; a caller that will use the store again wants
/// [`lore_storage::ImmutableStore::stop_gc`] without `terminate`.
pub async fn stop_store_gc() {
    // Collected before awaiting: a `DashMap` guard held across an await blocks every other
    // reader of the cache.
    let mut stores: Vec<Arc<dyn ImmutableStore>> = Vec::new();
    if let Some(cache) = IMMUTABLE_STORE_CACHE.get() {
        stores.extend(cache.iter().filter_map(|entry| entry.value().upgrade()));
    }
    if let Some(cache) = IN_MEMORY_STORES_CACHE.get() {
        stores.extend(
            cache
                .iter()
                .filter_map(|entry| entry.value().get().map(|cached| cached.immutable.clone())),
        );
    }

    // Driven together so every store is asked to stop on the first poll, rather than each
    // waiting out the one before it.
    futures::future::join_all(stores.into_iter().map(|store| store.stop_gc(true))).await;
}

/// Release the cached in-memory stores, and the records kept beside them, for the given
/// repository path.
///
/// Active `RepositoryContext` instances stay valid — they hold their own `Arc` to the
/// stores — and a disk-backed store is freed when the last of them drops.
///
/// # Why only the in-memory cache
///
/// The two families are cached differently and need opposite treatment. The in-memory
/// cache holds `Arc`s: an in-memory store has no disk to fall back to, nothing else
/// ever frees one, and releasing them is the work only this function can do.
///
/// The disk-backed caches hold `Weak`s. They free nothing when removed, expire on
/// their own once the last context drops, and that expiry is what ordinary
/// end-of-operation cleanup already relies on — it never touches the map. Removing
/// them early has exactly one effect: a later open cannot upgrade to a store that is
/// still alive, so it builds a **second** store over the same files. Two stores on one
/// directory overlap entirely, and while the epoch keeps their reads coherent, it does
/// not keep their writes: a reload triggered by one discards whatever the other had
/// not yet flushed.
///
/// Whether retained in-memory state is reused or reloaded is settled at every transition
/// back into use, which is exactly when it matters — so removing the entries early would
/// buy nothing and cost the overlap.
pub fn repository_release(path: impl AsRef<Path>) {
    let path = path.as_ref();
    for dot_dir in [DOT_URC, DOT_LORE] {
        if let Some(cache) = IN_MEMORY_STORES_CACHE.get() {
            cache.remove(&path.join(dot_dir));
        }
    }
}

/// Forwards [`lore_storage::gc_event::GcEventSink`] callbacks to a captured
/// execution context's dispatcher as the public eviction/compaction event
/// series. Carrying the context explicitly (rather than reading task-local
/// state) keeps routing correct when GC passes for different stores run
/// concurrently in one process.
struct GcEventForwarder {
    context: Arc<crate::interface::ExecutionContext>,
}

impl lore_storage::gc_event::GcEventSink for GcEventForwarder {
    fn eviction_begin(&self, target_fragments: u64) {
        self.context
            .dispatcher
            .send(event::LoreEvent::EvictionBegin(
                event::LoreEvictionBeginEventData { target_fragments },
            ));
    }

    fn eviction_progress(&self, evicted: u64) {
        self.context
            .dispatcher
            .send(event::LoreEvent::EvictionProgress(
                event::LoreEvictionProgressEventData { evicted },
            ));
    }

    fn eviction_end(&self, total_evicted: u64) {
        self.context.dispatcher.send(event::LoreEvent::EvictionEnd(
            event::LoreEvictionEndEventData { total_evicted },
        ));
    }

    fn compaction_begin(&self, target_bytes: u64) {
        self.context
            .dispatcher
            .send(event::LoreEvent::CompactionBegin(
                event::LoreCompactionBeginEventData { target_bytes },
            ));
    }

    fn compaction_progress(&self, compacted_bytes: u64) {
        self.context
            .dispatcher
            .send(event::LoreEvent::CompactionProgress(
                event::LoreCompactionProgressEventData { compacted_bytes },
            ));
    }

    fn compaction_end(&self, total_compacted_bytes: u64) {
        self.context
            .dispatcher
            .send(event::LoreEvent::CompactionEnd(
                event::LoreCompactionEndEventData {
                    total_compacted_bytes,
                },
            ));
    }
}

/// Builds a GC event sink bound to the current execution context, if one is
/// active. Returns `None` outside a command, where there is no callback to
/// forward to.
pub(crate) fn gc_event_sink() -> Option<lore_storage::gc_event::GcEventSinkRef> {
    crate::runtime::try_execution_context().map(|context| {
        Arc::new(GcEventForwarder { context }) as lore_storage::gc_event::GcEventSinkRef
    })
}

/// The repository's immutable store, in the shared store its config names or under `dotpath`,
/// with the claim it was opened under as [`create_immutable_store_at_path`] gives it.
pub async fn create_client_immutable_store(
    config: &RepositoryConfig,
    dotpath: impl AsRef<Path>,
    create_options: ImmutableStoreCreateOptions,
    verify_write: bool,
) -> Result<(Arc<dyn ImmutableStore>, Option<StoreGuard>), RepositoryError> {
    let (path, create_options) =
        immutable_store_path_and_options(config, dotpath.as_ref(), create_options).await?;
    create_immutable_store_at_path(path, create_options, verify_write).await
}

/// The path of the repository's immutable store, in the shared store its config names or
/// under `dotpath`, and the GC options `create_options` become for it: a shared store collects
/// to its own limits, as [`crate::shared_store::SharedStoreConfig::gc_options`] gives them.
pub async fn immutable_store_path_and_options(
    config: &RepositoryConfig,
    dotpath: &Path,
    create_options: ImmutableStoreCreateOptions,
) -> Result<(PathBuf, ImmutableStoreCreateOptions), RepositoryError> {
    Ok(
        match get_shared_store_for_repo(config)
            .await
            .forward::<RepositoryError>("Failed to access shared store")?
        {
            Some((path, shared_store_config)) => {
                (path, shared_store_config.gc_options(create_options))
            }
            None => (dotpath.to_owned(), create_options),
        },
    )
}

/// What [`try_hold_immutable_store`] found.
pub enum ImmutableStoreHold {
    /// A hold on the store's lock, which keeps it for this process until it is dropped.
    Held(StoreGuard),
    /// Another process holds the store's lock, or another task of this process is taking it at that
    /// moment.
    Busy,
    /// Nothing to hold: the store's directory, or its lock, can't be found or opened, which the
    /// open then meets as it would without the hold.
    Nothing,
}

/// Takes, without waiting, a hold on the lock of the immutable store that `directory` holds, the
/// one an open opens there ([`PreparedOpen::immutable_store_directory`]). An open while the hold lives
/// joins it, as it joins the hold of another command of this process, and from then on keeps the
/// store with its own claims. The hold is a read through a lock without store state, see
/// [`lore_storage::local::store_lock::StoreLock::without_state`], tried as
/// [`lore_storage::local::store_lock::StoreLock::try_acquire`] tries it.
pub async fn try_hold_immutable_store(directory: &Path) -> ImmutableStoreHold {
    let Ok(lock) =
        lore_storage::local::store_lock::StoreLock::without_state(directory.join("immutable"))
    else {
        return ImmutableStoreHold::Nothing;
    };
    match lock
        .try_acquire(lore_storage::local::store_lock::Intent::Read)
        .await
    {
        Ok(Some(held)) => ImmutableStoreHold::Held(held),
        Ok(None) => ImmutableStoreHold::Busy,
        Err(_) => ImmutableStoreHold::Nothing,
    }
}

/// The client immutable store at `path`, from the store cache or opened here, with the claim
/// it was opened under when this call opened it, `None` when it came from the cache. Options that
/// set GC limits apply to a cached store too.
///
/// A caller keeps that claim until its own claim on the store has joined it, so the store is
/// current at that claim rather than reloading what its opening read: see
/// [`lore_storage::local::immutable_store::LocalImmutableStore::new_claimed`]. A cancel of the call
/// the current task serves stops an open that waits for another open of the store or for its
/// claim.
pub async fn create_immutable_store_at_path(
    path: PathBuf,
    create_options: ImmutableStoreCreateOptions,
    verify_write: bool,
) -> Result<(Arc<dyn ImmutableStore>, Option<StoreGuard>), RepositoryError> {
    // Fast path: upgrade an existing weak reference.
    if let Some(store) = get_cached_immutable_store(&path) {
        return Ok(reuse_cached_immutable_store(store, &create_options));
    }

    // Filed under the directory the path names, so another spelling of it reaches the same
    // store rather than building a second one over the same files.
    let key = canonical_store_key(&path);
    if let Some(store) = get_cached_immutable_store(&key) {
        cache_immutable_store(path, store.clone());
        return Ok(reuse_cached_immutable_store(store, &create_options));
    }

    // Slow path: serialize concurrent first-time initializers per directory so only
    // one caller reaches `LocalImmutableStore::new` (which acquires the on-disk
    // flock). Without this, two overlapping cache misses would both block on
    // the OS flock for the same path.
    let mutexes =
        IMMUTABLE_STORE_INIT_MUTEXES.get_or_init(|| std::sync::RwLock::new(HashMap::new()));
    let init_mutex = {
        if let Some(existing) = mutexes.read().unwrap().get(&key) {
            existing.clone()
        } else {
            let mut w = mutexes.write().unwrap();
            w.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        }
    };

    let _guard = unless_cancelled(init_mutex.lock()).await?;

    // Re-check the cache — another task may have finished while we waited.
    if let Some(store) = get_cached_immutable_store(&key) {
        cache_immutable_store(path, store.clone());
        return Ok(reuse_cached_immutable_store(store, &create_options));
    }

    let (store, opening) = crate::store::immutable::create_claimed(
        Some(path.as_path()),
        create_options,
        false, /* Don't deserialize all buckets on load */
        crate::store::immutable::client_settings(verify_write),
    )
    .await
    .forward::<RepositoryError>("Failed to create local store")?;
    #[cfg(feature = "test-util")]
    store_opens::count(&key, store_opens::Store::Immutable);

    // Let storage-layer load-triggered GC passes obtain a sink bound to the calling
    // command's context (idempotent; first registration wins).
    lore_storage::gc_event::set_gc_event_sink_provider(gc_event_sink);
    lore_storage::maintenance::spawn_gc(&store, &create_options);

    if key != path {
        cache_immutable_store(key, store.clone());
    }
    cache_immutable_store(path, store.clone());

    Ok((store, opening))
}

/// `store` from the store cache, with the GC limits `create_options` sets applied to it.
fn reuse_cached_immutable_store(
    store: Arc<dyn ImmutableStore>,
    create_options: &ImmutableStoreCreateOptions,
) -> (Arc<dyn ImmutableStore>, Option<StoreGuard>) {
    lore_debug!("Reusing cached immutable store");
    lore_storage::maintenance::spawn_gc(&store, create_options);
    (store, None)
}

/// The repository's mutable store, in the shared store its config names or under `dotpath`,
/// with the claim it was opened under as [`create_mutable_store_at_path`] gives it.
pub async fn create_client_mutable_store(
    config: &RepositoryConfig,
    dotpath: impl AsRef<Path>,
    immutable_store: Arc<dyn ImmutableStore>,
) -> Result<(Arc<crate::store::mutable::MutableStore>, Option<StoreGuard>), RepositoryError> {
    let dotpath = dotpath.as_ref().to_owned();

    let path = if let Some(global_path) =
        get_shared_store_path_for_repo(config)
            .await
            .forward::<RepositoryError>("Failed to access shared store")?
    {
        refuse_local_mutable_store(&dotpath)?;
        global_path
    } else {
        dotpath
    };

    create_mutable_store_at_path(path, immutable_store).await
}

/// Refuses the Lore directory `dotpath` of a repository configured to use a shared store while it
/// holds a mutable store of its own, which nothing migrates.
fn refuse_local_mutable_store(dotpath: &Path) -> Result<(), RepositoryError> {
    if dotpath.join("mutable").exists() {
        return Err(RepositoryError::internal(
            "This repository has a local mutable store but is configured to use a shared store. Reclone the repository with `lore clone --use-shared-store` to use the shared mutable store.",
        ));
    }
    Ok(())
}

/// The client mutable store at `path`, from the store cache or opened here, with the claim it
/// was opened under when this call opened it, as [`create_immutable_store_at_path`] describes.
pub async fn create_mutable_store_at_path(
    path: PathBuf,
    immutable_store: Arc<dyn ImmutableStore>,
) -> Result<(Arc<crate::store::mutable::MutableStore>, Option<StoreGuard>), RepositoryError> {
    // Fast path: upgrade an existing weak reference.
    if let Some(store) = get_cached_mutable_store(&path) {
        lore_debug!("Reusing cached mutable store");
        return Ok((store, None));
    }

    // Filed under the directory the path names, for the reason the immutable store's
    // construction gives.
    let key = canonical_store_key(&path);
    if let Some(store) = get_cached_mutable_store(&key) {
        lore_debug!("Reusing cached mutable store");
        cache_mutable_store(path, store.clone());
        return Ok((store, None));
    }

    // Slow path: serialize concurrent first-time initializers per directory so only
    // one caller reaches `LocalMutableStore::new` (which acquires the on-disk
    // flock). Without this, two overlapping cache misses would both block on
    // the OS flock for the same path.
    let mutexes = MUTABLE_STORE_INIT_MUTEXES.get_or_init(|| std::sync::RwLock::new(HashMap::new()));
    let init_mutex = {
        if let Some(existing) = mutexes.read().unwrap().get(&key) {
            existing.clone()
        } else {
            let mut w = mutexes.write().unwrap();
            w.entry(key.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        }
    };

    let _guard = unless_cancelled(init_mutex.lock()).await?;

    // Re-check the cache — another task may have finished while we waited.
    if let Some(store) = get_cached_mutable_store(&key) {
        lore_debug!("Reusing cached mutable store");
        cache_mutable_store(path, store.clone());
        return Ok((store, None));
    }

    let (store, opening) = crate::store::mutable::create_claimed(
        Some(path.as_path()),
        crate::store::mutable::MutableStoreSettings {
            reuse_state_across_holds: crate::store::retain_stores(),
            ..Default::default()
        },
        immutable_store,
    )
    .await
    .forward::<RepositoryError>("Failed to create local store")?;
    #[cfg(feature = "test-util")]
    store_opens::count(&key, store_opens::Store::Mutable);

    if key != path {
        cache_mutable_store(key, store.clone());
    }
    cache_mutable_store(path, store.clone());

    Ok((store, opening))
}

pub async fn create_client_memory_stores()
-> Result<(Arc<dyn ImmutableStore>, Arc<dyn MutableStore>), RepositoryError> {
    let immutable = crate::store::immutable::create(
        None::<&Path>,
        ImmutableStoreCreateOptions::none(),
        false, /* Client does not deserialize all buckets on startup */
        ImmutableStoreSettings {
            protect_local_fragment: true, /* Protect local fragments from eviction */
            ..Default::default()
        },
    )
    .await
    .forward::<RepositoryError>("Failed to create local store")?;
    let mutable: Arc<dyn MutableStore> = crate::store::mutable::create(
        None::<&Path>,
        crate::store::mutable::MutableStoreSettings::default(),
        immutable.clone(),
    )
    .await
    .forward::<RepositoryError>("Failed to create local store")?;
    Ok((immutable, mutable))
}

fn connect(
    repository: RepositoryId,
    globals: &LoreGlobalArgs,
    config: &RepositoryConfig,
    identity: Option<String>,
) -> Result<RemoteFuture, ProtocolError> {
    if globals.offline() {
        return Err(ProtocolError::from(NoRemote));
    }
    connect_remote(
        repository,
        globals.correlation_id.to_string(),
        config,
        identity,
    )
}

/// [`connect`] whatever the command was told about going offline, for a holder that serves past
/// the command that built it.
fn connect_remote(
    repository: RepositoryId,
    correlation_id: String,
    config: &RepositoryConfig,
    identity: Option<String>,
) -> Result<RemoteFuture, ProtocolError> {
    remote_connect(repository, correlation_id, config, identity).map(protocol::shared_connect)
}

/// The wait of [`RepositoryContext::remote`] for a pending connect, which runs to the connect's end.
fn to_its_end(
    connect: RemoteFuture,
) -> impl Future<Output = Result<Result<Arc<Connection>, ProtocolError>, Cancelled>> {
    futures::FutureExt::map(connect, Ok)
}

/// The connection `remote` holds, as [`RepositoryContext::remote`] answers it, waiting for a
/// pending connect through `wait`, which gives up with `Cancelled` where it gives up. Only the
/// connect awaited is promoted, not one armed in its place since.
async fn resolve_remote<Wait>(
    remote: &SharedRemote,
    wait: impl FnOnce(RemoteFuture) -> Wait,
) -> Result<Arc<Connection>, ProtocolError>
where
    Wait: Future<Output = Result<Result<Arc<Connection>, ProtocolError>, Cancelled>>,
{
    // Fast path: resolved states take only the read lock and return immediately.
    let fut = match &*remote.read().await {
        RemoteState::Offline => return Err(ProtocolError::from(NoRemote)),
        RemoteState::Connected(c) => return Ok(c.clone()),
        RemoteState::Failed(e) => return Err(e.clone()),
        RemoteState::Pending(fut) => fut.clone(),
    };

    // Slow path: await the shared future. All concurrent callers awaken together
    // when it resolves.
    let result = wait(fut.clone()).await?;

    // Opportunistically promote to the terminal state so future calls skip the
    // shared future entirely. Racing writers are harmless — the guard makes the
    // second write a no-op.
    let mut guard = remote.write().await;
    if matches!(&*guard, RemoteState::Pending(current) if current.ptr_eq(&fut)) {
        *guard = match &result {
            Ok(c) => RemoteState::Connected(c.clone()),
            Err(ProtocolError::NoRemote(_)) => RemoteState::Offline,
            Err(e) => RemoteState::Failed(e.clone()),
        };
    }
    result
}

/// The connect [`connect_remote`] runs, not yet started.
fn remote_connect(
    repository: RepositoryId,
    correlation_id: String,
    config: &RepositoryConfig,
    identity: Option<String>,
) -> Result<
    impl Future<Output = Result<Arc<Connection>, ProtocolError>> + Send + 'static,
    ProtocolError,
> {
    let remote_url = config.remote_url.clone();
    remote_url.as_ref().inspect(|url| {
        lore_debug!("Using repository config remote: {url}",);
    });
    if remote_url.as_deref().is_none_or(|url| url.is_empty()) {
        return Err(ProtocolError::from(NoRemote));
    }

    let remote_url = remote_url.as_deref().unwrap_or_default().to_string();
    let identity = identity.as_deref().unwrap_or_default().to_string();

    Ok(async move {
        let connection =
            protocol::connect(remote_url.as_str(), identity.as_str(), repository).await?;
        // Pre-warm the session pool so it's ready when the command runs
        if !repository.is_zero() {
            let _ = connection.session_pool(repository, &correlation_id).await;
        }
        Ok(connection)
    })
}

pub fn read_id_from_file(path: PathBuf) -> io::Result<RepositoryId> {
    let mut id = RepositoryId::default();
    // Synchronous read: tiny file, avoids thread hop and queuing behind
    // any store flush tasks still in flight from the previous command.
    std::fs::File::open(path)?.read_exact(id.as_mut_bytes())?;
    Ok(id)
}

/// Open an existing on-disk repository and return a ready-to-use context.
///
/// For `RepositoryAccess::ReadWrite`, acquires the per-path write mutex (via
/// [`RepositoryWriteToken::acquire`]) before the rest of setup so any other
/// in-process writer on the same path blocks until this command completes.
/// Callers that already hold a token (notably the clone flow, which builds
/// multiple contexts in sequence) should use [`load_and_connect_with_token`]
/// instead and pass a shared sibling to avoid re-acquiring the mutex.
pub async fn load_and_connect(
    path: impl AsRef<Path>,
    access: RepositoryAccess,
) -> Result<Arc<RepositoryContext>, RepositoryError> {
    let path = path.as_ref();
    let write_token = if access == RepositoryAccess::ReadWrite {
        Some(RepositoryWriteToken::acquire(path).await)
    } else {
        None
    };
    load_and_connect_with_token(path, access, write_token).await
}

/// Variant of [`load_and_connect`] that takes a pre-acquired write token.
///
/// The `(access, write_token)` pair must match one of:
///
/// - `(ReadOnly, None)` — read-only command, no writes possible.
/// - `(ReadWrite, Some(Client(_)))` — write command, per-path mutex held.
/// - `(NoStore, None)` — read-only on private in-memory stores.
/// - `(NoStore, Some(Client(_)))` — write command on private in-memory
///   stores (e.g. `clone --no-tracking`). The Client mutex is held by the
///   caller for cross-thread exclusion on the destination path; the stores
///   themselves are in-memory.
///
/// Used by commands that construct several contexts in sequence on the same
/// path (currently only clone); they mint one token at the top of the
/// command and hand siblings (via [`RepositoryWriteToken::share`]) to each
/// construction, keeping the per-path write mutex held across the whole
/// flow without deadlocking on re-acquisition.
pub fn load_and_connect_with_token(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + '_ {
    open_repository(path, access, write_token, LockSharing::Shared)
}

/// [`load_and_connect_with_token`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn load_and_connect_with_token_boxed_in_debug(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + Send + '_ {
    load_and_connect_with_token(path, access, write_token)
}

/// Opens the instance at `path` for writing where its Lore directory holds no instance file, which
/// recovers its instance ID from the store, or gives it a new one, as a write command's open does,
/// so that it can then be opened without its stores. Does nothing where the file is there, and in a
/// dry run, which writes no file. The wait for another call of the process that writes to the
/// instance ends at a cancel of the call; the open and its flush run as a write command's do.
///
/// # Errors
///
/// [`RepositoryError`] where the instance cannot be opened, and `Cancelled` where the call is
/// cancelled while it waits for another call of the process that writes to the instance.
pub async fn recover_missing_instance_file(path: &Path) -> Result<(), RepositoryError> {
    let instance_file = get_dot_lore_path(path)
        .forward::<RepositoryError>("finding the Lore directory")?
        .join(INSTANCE);
    if execution_context().globals().dry_run() {
        return Ok(());
    }
    match lore_io::IoDriver::global()
        .symlink_stat(&instance_file)
        .await
    {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        // Any other failure is the plan's own open to report.
        _ => return Ok(()),
    }
    let token = unless_cancelled(RepositoryWriteToken::acquire(path)).await?;
    let repository = Box::pin(load_and_connect_with_token(
        path,
        RepositoryAccess::ReadWrite,
        Some(token),
    ))
    .await?;
    repository
        .flush(lore_storage::FlushOptions::default())
        .await?;
    Ok(())
}

/// Boxed version of [`recover_missing_instance_file`] for cross-crate use, in every build: it opens
/// the instance only where its instance file is missing, a recovery path.
pub fn recover_missing_instance_file_boxed(
    path: &Path,
) -> crate::BoxFuture<'_, Result<(), RepositoryError>> {
    Box::pin(recover_missing_instance_file(path))
}

/// [`load_and_connect_with_token`] for a write command that holds the instance's repository lock
/// alone, keeping out the other commands of its process as well as those of other processes: it
/// waits for the commands of its process that hold the lock, and while it waits, or holds the lock,
/// commands of its process that open the instance wait for it.
pub fn load_and_connect_exclusive(
    path: &Path,
    write_token: RepositoryWriteToken,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + '_ {
    open_repository(
        path,
        RepositoryAccess::ReadWrite,
        Some(write_token),
        LockSharing::Exclusive,
    )
}

/// [`load_and_connect_exclusive`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn load_and_connect_exclusive_boxed_in_debug(
    path: &Path,
    write_token: RepositoryWriteToken,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + Send + '_ {
    load_and_connect_exclusive(path, write_token)
}

/// The first step of [`load_and_connect_with_token`]: the open of the instance at `path` up to its
/// stores, which takes no lock. [`PreparedOpen::finish`] is the rest.
pub fn prepare_open(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
) -> impl Future<Output = Result<PreparedOpen<'_>, RepositoryError>> + '_ {
    prepare_open_holding(path, access, write_token, LockSharing::Shared)
}

/// [`prepare_open`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn prepare_open_boxed_in_debug(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
) -> impl Future<Output = Result<PreparedOpen<'_>, RepositoryError>> + Send + '_ {
    prepare_open(path, access, write_token)
}

/// An open of an instance prepared up to its stores, as [`prepare_open`] gives it: it has read the
/// instance's files, looked up the identity, set up the remote and found the directory of the
/// immutable store it opens, and holds no lock.
pub struct PreparedOpen<'a> {
    path: &'a Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
    sharing: LockSharing,
    dot_path: PathBuf,
    config_path: PathBuf,
    instance_path: PathBuf,
    repository: RepositoryId,
    instance_id: crate::instance::InstanceId,
    config: RepositoryConfig,
    persist_identity: bool,
    remote: Result<protocol::RemoteFuture, ProtocolError>,
    verify_write: bool,
    stores_to_open: StoresToOpen,
}

/// The stores a [`PreparedOpen`] opens.
enum StoresToOpen {
    /// Private stores in memory, for an open without store access.
    Private,
    /// The stores in memory kept for the instance in this process.
    InMemory,
    /// The stores on disk, the immutable store in `directory`, opened with `options`.
    OnDisk {
        directory: PathBuf,
        options: ImmutableStoreCreateOptions,
    },
}

impl<'a> PreparedOpen<'a> {
    /// The directory that holds the immutable store on disk the open opens: the instance's Lore
    /// directory, or the shared store its config names. `None` where its stores are in memory.
    pub fn immutable_store_directory(&self) -> Option<&Path> {
        match &self.stores_to_open {
            StoresToOpen::OnDisk { directory, .. } => Some(directory),
            StoresToOpen::Private | StoresToOpen::InMemory => None,
        }
    }

    /// The rest of the open, as [`load_and_connect_with_token`] describes: opens and claims the
    /// stores, then takes the repository lock.
    pub fn finish(
        self,
    ) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + 'a {
        finish_open(self)
    }

    /// [`Self::finish`] for cross-crate use.
    #[lore_macro::boxed_in_debug]
    pub fn finish_boxed_in_debug(
        self,
    ) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + Send + 'a {
        finish_open(self)
    }
}

/// Opens the repository at `path` as [`load_and_connect_with_token`] describes, holding its
/// repository lock as `sharing` says: [`prepare_open_holding`], then [`finish_open`].
fn open_repository(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
    sharing: LockSharing,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + '_ {
    futures::TryFutureExt::and_then(
        prepare_open_holding(path, access, write_token, sharing),
        finish_open,
    )
}

/// [`prepare_open`] for an open that holds the repository lock as `sharing` says.
async fn prepare_open_holding(
    path: &Path,
    access: RepositoryAccess,
    write_token: Option<RepositoryWriteToken>,
    sharing: LockSharing,
) -> Result<PreparedOpen<'_>, RepositoryError> {
    require_text_root(path)?;
    debug_assert!(
        matches!(
            (&access, &write_token),
            (RepositoryAccess::ReadOnly, None)
                | (
                    RepositoryAccess::ReadWrite,
                    Some(RepositoryWriteToken::Client(_))
                )
                | (
                    RepositoryAccess::NoStore,
                    None | Some(RepositoryWriteToken::Client(_))
                )
        ),
        "write_token kind must match access mode (got access={access:?}, token kind={})",
        match &write_token {
            None => "None",
            Some(RepositoryWriteToken::Client(_)) => "Some(Client)",
            Some(RepositoryWriteToken::Server) => "Some(Server)",
            Some(RepositoryWriteToken::InMemory) => "Some(InMemory)",
        },
    );

    let dot_path =
        get_dot_lore_path(path).forward::<RepositoryError>("finding the Lore directory")?;

    let id_path = dot_path.join(ID);
    let config_path = dot_path.join(CONFIG);

    let repository = read_id_from_file(id_path).internal("Repository not found")?;

    let instance_path = dot_path.join(INSTANCE);
    let instance_id = match crate::instance::InstanceId::read_from_file(instance_path.clone()) {
        Ok(id) => id,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if access == RepositoryAccess::NoStore {
                return Err(RepositoryError::internal(
                    "Repository requires migration, open with disk access first",
                ));
            }
            // Instance ID will be recovered or generated after stores are
            // available. Use a placeholder for now.
            crate::instance::InstanceId::default()
        }
        Err(err) => {
            return Err(err).internal("Repository not found")?;
        }
    };
    let context = execution_context();
    let global = context.globals();
    let mut config = load_config(config_path.as_path())?;

    #[cfg(feature = "test-util")]
    crate::test_util::looking_up_identity().await;
    let mut identity = config.identity.clone();
    let mut identity_resolved_from_auth = false;
    if let Some(given_identity) = global.identity() {
        lore_debug!("Using given identity: {}", given_identity);
        identity = Some(given_identity.to_string());
    } else if let Some(config_identity) = identity.clone() {
        lore_debug!("Using repository config identity: {config_identity}");
    } else if !global.offline()
        && let Some(remote_url) = config.remote_url.as_deref()
        && !remote_url.is_empty()
    {
        // Establish a connection so the transport's `auth_exchange` picks
        // an identity scoped to this repo's auth server (rather than the
        // first cached identity across all servers). The transport caches
        // the connection, so the lazy `connect()` below reuses it rather
        // than reconnecting. Skipped when --offline: the connection would
        // fail and picking blindly from the cache risks the wrong
        // identity.
        match protocol::connect_unless_cancelled(remote_url, "", repository).await {
            Ok(conn) => {
                let resolved = conn.identity();
                if !resolved.is_empty() {
                    lore_debug!("Using cached auth identity: {resolved}");
                    identity = Some(resolved.to_string());
                    identity_resolved_from_auth = true;
                }
            }
            Err(err) if err.is_cancelled() => {
                return Err(err).forward::<RepositoryError>("connecting to resolve the identity");
            }
            Err(_) => {}
        }
    }

    // Recorded here and written once the repository lock is held, below: the file is
    // shared with every other process on the repository, so its write belongs under
    // that lock.
    let persist_identity = identity_resolved_from_auth
        && matches!(access, RepositoryAccess::ReadWrite)
        && !global.dry_run()
        && identity.is_some();
    if persist_identity && let Some(ref auth_identity) = identity {
        config.identity = Some(auth_identity.clone());
    }

    let execution = execution_context();
    if execution.user_id().await.is_empty() && identity.is_some() {
        execution
            .set_user_id(identity.as_deref().unwrap_or_default())
            .await;
    }

    let remote = connect(repository, global, &config, identity);
    #[cfg(feature = "test-util")]
    crate::test_util::opening_connected(&remote).await;

    // Setup data store with loaded configuration
    let config_store = config.store.as_ref();

    let verify_write = config_store
        .and_then(|store| store.verify_write)
        .unwrap_or_default();
    let read_only = access != RepositoryAccess::ReadWrite;

    let options =
        incremental_gc_options(read_only, global.no_gc() || global.dry_run(), config_store);

    let stores_to_open = if access == RepositoryAccess::NoStore {
        StoresToOpen::Private
    } else if global.in_memory() {
        StoresToOpen::InMemory
    } else {
        let (directory, options) =
            immutable_store_path_and_options(&config, dot_path.as_path(), options).await?;
        StoresToOpen::OnDisk { directory, options }
    };

    Ok(PreparedOpen {
        path,
        access,
        write_token,
        sharing,
        dot_path,
        config_path,
        instance_path,
        repository,
        instance_id,
        config,
        persist_identity,
        remote,
        verify_write,
        stores_to_open,
    })
}

/// Upgrades the mutable store of the instance in `dot_path`, opened as `mutable_store` beside
/// `immutable_store`, to the current version, and opens it again to read back what the upgrade
/// wrote. Answers the store read back and what `remote` resolved to, which the upgrade reads from.
///
/// Takes no cancel: the wait for the remote, the claims and the re-creates of the store run under
/// a [`no_cancel`] guard, so the upgrade, once started, runs to its end. Boxed by its caller, as
/// only a mutable store of an earlier version is upgraded.
///
/// **Claimed to write across the whole migration, before the live store is dropped.** The
/// migration rewrites every bucket of every group through a store built by `for_migration`, which
/// has no lock, so on its own it takes no claim and advances no epoch: another process holding
/// state for this directory would read the same epoch before and after, and serve the buckets
/// from before the migration, flushing them back over the migrated files if any were dirty. The
/// claim is a write claim, so the epoch advances up front: a process that dies during the
/// migration has already told every other that its state is stale. It marks nothing dirty, as the
/// rewrite goes straight to disk. The flock belongs to the directory, not to a store object, so
/// the claim outlives the drop of the live store, which gives the upgrade the data on disk to
/// itself, and the store re-created afterwards joins it. It is released only once that store
/// exists, so the directory is never unclaimed between the rewrite and the store that reads it
/// back.
///
/// The store the upgrade runs on is built under that claim, so whether it still needs the upgrade
/// is decided there: another process may have migrated it while this one waited for its claims.
async fn upgrade_mutable_store(
    config: &RepositoryConfig,
    dot_path: &Path,
    immutable_store: &Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    remote: &Result<RemoteFuture, ProtocolError>,
    repository: RepositoryId,
) -> Result<
    (
        Arc<dyn MutableStore>,
        Result<Arc<Connection>, ProtocolError>,
    ),
    RepositoryError,
> {
    let _no_cancel = no_cancel();
    let resolved = match remote {
        Ok(shared) => shared.clone().await,
        Err(err) => Err(err.clone()),
    };

    lore_debug!("Upgrading local mutable store");

    let migrating = {
        let (store, _opening) =
            create_client_mutable_store(config, dot_path, immutable_store.clone()).await?;
        store
            .hold_to_rewrite()
            .await
            .forward_any::<RepositoryError>("claiming the mutable store for its migration")?
    };

    drop(mutable_store);

    let (upgrade_store, upgrade_opening) =
        create_client_mutable_store(config, dot_path, immutable_store.clone()).await?;
    if upgrade_store.needs_upgrade() {
        let remote_conn = resolved.as_ref().ok().ok_or_else(|| {
            RepositoryError::internal(
                "Unable to upgrade local store to current client, need a connection to server",
            )
        })?;
        crate::store::mutable::upgrade(
            &upgrade_store,
            immutable_store.clone(),
            Some(remote_conn),
            repository,
        )
        .await
        .forward::<RepositoryError>("Failed to create local store")?;
    }
    drop((upgrade_store, upgrade_opening));

    let (mutable_store, reopening) =
        create_client_mutable_store(config, dot_path, immutable_store.clone()).await?;
    drop((migrating, reopening));
    lore_debug!("Upgraded local mutable store");
    Ok((mutable_store as Arc<dyn MutableStore>, resolved))
}

/// [`PreparedOpen::finish`].
///
/// Instance ID recovery and instance registration are boxed. They run only for
/// an instance missing its ID file or its registration, and inline they would
/// make every command's future as large as theirs.
///
/// Not an `async fn`, which would hold the prepared open beside the parts it is taken apart into.
#[allow(clippy::manual_async_fn)]
fn finish_open(
    prepared: PreparedOpen<'_>,
) -> impl Future<Output = Result<Arc<RepositoryContext>, RepositoryError>> + '_ {
    let PreparedOpen {
        path,
        access,
        write_token,
        sharing,
        dot_path,
        config_path,
        instance_path,
        repository,
        instance_id,
        mut config,
        persist_identity,
        remote,
        verify_write,
        stores_to_open,
    } = prepared;
    async move {
        let context = execution_context();
        let global = context.globals();

        // Create stores — disk-backed mutable store may need deferred upgrade — and claim them
        // for the command, which holds the claims in its repository lock below. NoStore commands
        // claim nothing: they touch no repository files.
        let mut needs_upgrade = false;
        let records_location = records_location(&config, global.in_memory());
        let mut memory_records = None;
        let (immutable_store, mutable_store, stores) = match stores_to_open {
            StoresToOpen::Private => {
                let (imm, mut_) = create_client_memory_stores().await?;
                (imm, mut_ as Arc<dyn MutableStore>, None)
            }
            StoresToOpen::InMemory => {
                let cached = in_memory_stores(&dot_path).await?;
                let stores = claim_stores(&cached.immutable, &cached.mutable).await?;
                memory_records =
                    (records_location == RecordsLocation::Memory).then_some(cached.records);
                (cached.immutable, cached.mutable, Some(stores))
            }
            StoresToOpen::OnDisk { directory, options } => {
                let (immutable_store, opening) =
                    create_immutable_store_at_path(directory, options, verify_write).await?;
                let (immutable_store, mutable_store, stores) =
                    claim_opened_stores(immutable_store, opening, |immutable_store| {
                        create_client_mutable_store(&config, dot_path.as_path(), immutable_store)
                    })
                    .await?;
                needs_upgrade = mutable_store.needs_upgrade();
                (
                    immutable_store,
                    mutable_store as Arc<dyn MutableStore>,
                    Some(stores),
                )
            }
        };

        // Acquired **after** the stores' claims and contained by them. There are two ways
        // into a store — `lore_storage_open` takes store locks and has no repository lock
        // to put first, and this path takes both — and one pair taken in two orders is a
        // cycle that neither process returns from. The store locks are therefore the
        // outer pair, which is the order both paths can satisfy.
        //
        // The cost is that `id`, `config` and `instance` are read above without the
        // repository flock. `lore_storage_open` already reads the config that way, on
        // the path that runs most often. The one write this function makes to it waits for
        // the lock, below.
        let repo_lock = match stores {
            Some(stores) => Some(
                get_or_create_repository_lock(
                    dot_path.clone(),
                    stores,
                    records_location == RecordsLocation::DotDirectory,
                    sharing,
                )
                .await?,
            ),
            None => None,
        };

        // Read again under the lock, and only the identity changed: the copy above was
        // read before the lock was held, so writing it back whole would undo whatever
        // another process wrote to the file in between.
        if persist_identity && let Ok(mut persisted) = load_config(config_path.as_path()) {
            persisted.identity.clone_from(&config.identity);
            let _ = save_config(config_path.as_path(), &persisted).await;
        }

        // A FUSE working tree is the service's own mount, which the service never reads through: its
        // ignore file is read from the provider serving it, once the mount is found below.
        let filter = if config.vfs_type() == VfsType::Fuse {
            None
        } else {
            Some(load_filter(path)?)
        };

        // Resolve the remote eagerly only when we need it for the mutable store upgrade.
        // Otherwise keep it pending so local-only commands never block on the connect.
        let (mutable_store, resolved_remote_for_upgrade) = if needs_upgrade {
            let (mutable_store, resolved) = Box::pin(upgrade_mutable_store(
                &config,
                &dot_path,
                &immutable_store,
                mutable_store,
                &remote,
                repository,
            ))
            .await?;
            (mutable_store, Some(resolved))
        } else {
            (mutable_store, None)
        };

        // If the mutable store upgrade already forced resolution, we can use the resolved
        // connection to refresh the config with the authoritative remote/identity values.
        if let Some(Ok(ref remote_conn)) = resolved_remote_for_upgrade {
            let remote_url = remote_conn.remote_url();
            let identity = remote_conn.identity();
            if !remote_url.is_empty()
                && (remote_url != config.remote_url.as_deref().unwrap_or_default()
                    || identity != config.identity.as_deref().unwrap_or_default())
            {
                if !remote_url.is_empty() {
                    config.remote_url = Some(remote_url.to_string());
                }
                if !identity.is_empty() {
                    config.identity = Some(identity.to_string());
                }
                if matches!(access, RepositoryAccess::ReadWrite) && !global.dry_run() {
                    let _ = save_config(config_path.as_path(), &config).await;
                }
            }
        }

        // Recover or generate instance ID if the instance file was missing.
        // A zero instance_id means recovery is needed — unless another process recovered it
        // while this one waited for the repository lock, so the file is read again under it.
        let instance_id = if instance_id.is_zero() {
            crate::instance::InstanceId::read_from_file(instance_path.clone())
                .ok()
                .filter(|id| !id.is_zero())
                .unwrap_or(instance_id)
        } else {
            instance_id
        };
        let instance_id = if instance_id.is_zero() {
            let recovered = Box::pin(crate::instance::recover_instance_id(
                repository,
                mutable_store.clone(),
                immutable_store.clone(),
                &path.display().to_string(),
            ))
            .await;
            let id = recovered.unwrap_or_else(|| {
                lore_debug!("No matching instance found, generating new instance ID");
                crate::instance::InstanceId::generate()
            });
            // A dry run uses the ID for this call only. A later command recovers the same ID or
            // generates its own, and registers it.
            if !global.dry_run() {
                id.write_to_file(instance_path).await.internal(
                    "Failed to write local repository state: failed to write instance ID",
                )?;
            }
            lore_debug!("Instance ID set to: {id}");
            id
        } else {
            instance_id
        };

        // Load the mounted filesystem if this is a virtually-backed instance (SWFS or FUSE)
        let filesystem: Option<Arc<dyn FilesystemProvider + 'static>> =
            if config.vfs_type().is_virtual() {
                let mount_manager = MountManagerState::mount_manager().ok_or_else(|| {
                RepositoryError::internal(format!(
                    "Loading a {} repository without using the service; run `lore service start`",
                    config.vfs_type()
                ))
            })?;
                Some(
                    mount_manager
                        .filesystem_provider(path)
                        .forward_any::<RepositoryError>("Unable to find mount for repository")?,
                )
            } else {
                None
            };

        let filter = match filter {
            Some(filter) => filter,
            None => load_held_filter(filesystem.as_deref(), &dot_path).await?,
        };

        // Keep the remote pending so local-only commands finish without waiting on the
        // background connect. The upgrade path above already forced resolution when needed.
        let remote_state = match (resolved_remote_for_upgrade, remote) {
            (Some(resolved), _) => RemoteState::from_result(resolved),
            (None, Ok(remote_fut)) => RemoteState::Pending(remote_fut),
            (None, Err(err)) => RemoteState::from_result(Err(err)),
        };
        let repository = RepositoryContext::new_with_state(
            Some(RepositoryPaths::new(path.to_path_buf(), dot_path.clone())),
            immutable_store,
            mutable_store,
            repository,
            instance_id,
            remote_state,
            filter,
            filesystem,
        );
        let repository = match repo_lock {
            Some((lock, stores)) => repository.with_repository_lock(lock, stores),
            None => repository,
        };
        let repository = repository
            .with_memory_records(memory_records)
            .holding_background_flush(global.no_background_flush());
        let repository = match write_token {
            Some(token) => repository.with_write_token(token),
            None => repository,
        };

        // For now all commands act on local storage by default
        // Commit command will look at the global flag and set this explicitly
        repository.set_disable_upload(true);

        repository.set_disable_cache(cache_disabled(global, &config));
        #[cfg(target_family = "windows")]
        let reads_volume = repository.try_write_token().is_some()
            && !config.vfs_type().is_virtual()
            && !global.dry_run();
        let config_file = config.file.unwrap_or_default();
        repository.set_direct_file_write(config_file.direct_write.unwrap_or_default());
        repository.set_prefetch_tree(
            config
                .sync
                .as_ref()
                .and_then(|sync| sync.prefetch_tree)
                .unwrap_or_default(),
        );

        if global.local() {
            repository.set_disable_upload(true);
        }

        let repository = Arc::new(repository);
        #[cfg(target_family = "windows")]
        if reads_volume {
            repository.set_written_time(volume_written_time(path).await);
        }

        // Instance registration and lazy anchor migrations only run in write-mode
        // contexts — read-only commands shouldn't mutate persistent state during
        // load_and_connect. A read-only invocation that hits a repository needing
        // registration/migration simply defers the work to the next write command.
        // A dry run defers it too: its store discards the migrated anchors, so the
        // migration would remove the legacy anchor files the anchors are read from.
        if repository.try_write_token().is_some() && !global.dry_run() {
            register_instance_and_migrate_anchors(&repository, instance_id, path, &dot_path)
                .await?;
        }

        Ok(repository)
    }
}

/// How the volume that holds the working tree at `path` sets the modified time of a file Lore
/// writes, read from the name of its file system alone: `ReFS` settles it when the handle closes,
/// NTFS keeps the time a write reads on its open handle, and any other file system, and a volume
/// that cannot be read, are unmeasured. A network share answers as the file system its server
/// reports. The volume of the working tree's root answers for the whole tree, a volume mounted
/// inside it included.
#[lore_macro::test_pub]
#[cfg(target_family = "windows")]
async fn volume_written_time(path: &Path) -> WrittenTime {
    match lore_io::IoDriver::global()
        .filesystem_of(path.to_path_buf())
        .await
    {
        Ok(filesystem) => {
            lore_debug!("The working tree {} is on {filesystem}", path.display());
            if filesystem.eq_ignore_ascii_case("ReFS") {
                WrittenTime::SettledAtClose
            } else if filesystem.eq_ignore_ascii_case("NTFS") {
                WrittenTime::KeptAtWrite
            } else {
                WrittenTime::Unmeasured
            }
        }
        Err(err) => {
            lore_debug!(
                "Reading the file system of the working tree {} failed: {err}",
                path.display()
            );
            WrittenTime::Unmeasured
        }
    }
}

/// The write-mode part of [`load_and_connect_with_token`]: registers the
/// instance if needed and moves file-based anchors to the mutable store.
///
/// A function of its own because its locals live across several awaits: kept
/// in [`load_and_connect_with_token`] they would take space in its future while
/// the stores are created as well.
async fn register_instance_and_migrate_anchors(
    repository: &Arc<RepositoryContext>,
    instance_id: crate::instance::InstanceId,
    path: &Path,
    dot_path: &Path,
) -> Result<(), RepositoryError> {
    // Register instance if not already present in the mutable store.
    // This covers both newly generated IDs and pre-existing instances
    // upgrading from a version before instance registration was added.
    // A registration another instance left at this path stays, stale, for a
    // prune: its instance may be one this machine doesn't see.
    let (instance_key, instance_key_type) =
        crate::instance::instance_key(repository.salt(), instance_id);
    let needs_registration = repository
        .read_mutable_store()
        .load(repository.id, instance_key, instance_key_type)
        .await
        .map_or(true, |h| h.is_zero());
    if needs_registration
        && let Err(err) = Box::pin(crate::instance::register_instance(
            repository,
            instance_id,
            &path.display().to_string(),
        ))
        .await
    {
        lore_warn!("Failed to register instance: {err}");
    }

    // Lazy migration: move file-based anchors to the mutable store.
    //
    // Order matters for crash safety: write the new keys, flush the mutable
    // store, then remove the old files. If a crash occurred after removing
    // a file but before the new keys reached disk, the anchor would be lost
    // entirely — file gone, mutable store unchanged. Keeping the old files
    // until the flush returns means a crash mid-migration is recoverable:
    // the next write-mode load reruns the migration from the file.
    let current_anchor_path = dot_path.join(crate::anchor::CURRENT);
    let staged_anchor_path = dot_path.join(crate::anchor::STAGED);
    let mut migrated_current = false;
    let mut migrated_staged = false;

    if current_anchor_path.exists() {
        let (revision, branch) = crate::anchor::deserialize_migrate_old(&current_anchor_path)
            .await
            .internal("Failed to deserialize repository anchor")?;
        crate::instance::store_current_anchor_branch(repository, branch)
            .await
            .forward::<RepositoryError>("Failed to serialize repository anchor")?;
        crate::instance::store_current_anchor(repository, revision)
            .await
            .forward::<RepositoryError>("Failed to serialize repository anchor")?;
        migrated_current = true;
    }
    if staged_anchor_path.exists() {
        match crate::anchor::deserialize_migrate_old(&staged_anchor_path).await {
            Ok((revision, _branch)) => {
                match crate::instance::store_staged_anchor(repository, revision).await {
                    Ok(()) => migrated_staged = true,
                    Err(err) => {
                        lore_warn!("Failed to migrate staged anchor revision: {err}");
                    }
                }
            }
            Err(err) => {
                lore_warn!("Failed to read file-based staged anchor for migration: {err}");
            }
        }
    }

    if migrated_current || migrated_staged {
        repository
            .flush(lore_storage::FlushOptions::SYNC_DATA)
            .await?;
    }

    if migrated_current {
        if let Err(err) = lore_io::IoDriver::global()
            .remove_file(&current_anchor_path)
            .await
        {
            lore_warn!("Failed to remove old current anchor file: {err}");
        }
        lore_debug!("Migrated file-based current anchor to mutable store");
    }
    if migrated_staged {
        if let Err(err) = lore_io::IoDriver::global()
            .remove_file(&staged_anchor_path)
            .await
        {
            lore_warn!("Failed to remove old staged anchor file: {err}");
        }
        lore_debug!("Migrated file-based staged anchor to mutable store");
    }

    Ok(())
}

pub const MAX_NAME_LEN: usize = 1000;
pub const MAX_DESCRIPTION_LEN: usize = 65536;

/// A name is a `/`-separated path of segments, each holding only ASCII
/// alphanumerics, `-`, `_` and `.`.
///
/// Empty and dot-leading segments are rejected. Names round-trip through URLs, and
/// [`parse_url`] refuses a `.` or `..` segment and trims leading and trailing `/`,
/// so a name with such a segment, or with a leading or trailing empty one, makes a
/// repository the server stores fine but no client can address by URL. Dot-leading
/// segments also carry filesystem meaning for tooling that maps a name onto a
/// directory. An empty segment inside a name is rejected too, although [`parse_url`]
/// keeps it.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .find(|c: char| {
                !c.is_ascii_alphanumeric() && (c != '/') && (c != '-') && (c != '_') && (c != '.')
            })
            .is_none()
        && name
            .split('/')
            .all(|segment| !segment.is_empty() && !segment.starts_with('.'))
}

/// Whether a context for an instance with `config` leaves fetched content out of the local
/// store: unless the command asks to cache or the config's `[store] cache_payloads` does, only
/// virtual instances keep it, since their files are read back through the store rather than
/// from disk.
#[lore_macro::test_pub]
fn cache_disabled(global: &LoreGlobalArgs, config: &RepositoryConfig) -> bool {
    let cache_payloads = config
        .store
        .as_ref()
        .and_then(|store| store.cache_payloads)
        .unwrap_or_default();
    !(global.cache() || config.vfs_type().is_virtual() || cache_payloads)
}

/// The stores of the shared store `config` names, made where it is missing as
/// [`crate::shared_store::ensure_shared_store_for_repo`] makes it, opened and claimed for the
/// creation of the instance `instance_id` of `repository` at `path`. Refuses the creation with
/// `InvalidArguments` while a virtual instance is registered at `path`, as registering it would,
/// and fails where the store can't be located or made, before anything is written there. `None`
/// where `config` names no shared store, or one whose config can't be read or names another
/// remote, which the creation reports where it opens the stores later. A store made here stays,
/// with its registration, when the creation fails afterwards, and a later creation over it uses
/// it rather than making another.
async fn open_shared_stores_for_creation(
    config: &RepositoryConfig,
    repository: RepositoryId,
    instance_id: InstanceId,
    path: &Path,
) -> Result<Option<ClaimedStores>, RepositoryError> {
    let Some(store) = crate::shared_store::ensure_shared_store_for_repo(config)
        .await
        .forward::<RepositoryError>("making the shared store the instance uses")?
    else {
        return Ok(None);
    };
    if crate::shared_store::check_shared_store_config(&store, config)
        .await
        .is_err()
    {
        return Ok(None);
    }
    let (immutable_store, opening) =
        create_immutable_store_at_path(store.clone(), ImmutableStoreCreateOptions::none(), true)
            .await?;
    let (immutable_store, mutable_store, stores) =
        claim_opened_stores(immutable_store, opening, |immutable_store| {
            create_mutable_store_at_path(store, immutable_store)
        })
        .await?;
    let registry = Arc::new(RepositoryContext::new_server_context(
        immutable_store.clone(),
        mutable_store.clone(),
        repository,
        allow_all_repositories(),
    ));
    let state = resolve().forward::<RepositoryError>("resolving the external root")?;
    crate::instance::refuse_registered_virtual_instance_at(
        &registry,
        &state,
        instance_id,
        &path.display().to_string(),
    )
    .await
    .forward::<RepositoryError>("checking the instances registered at the path")?;
    Ok(Some((immutable_store, mutable_store, stores)))
}

/// Creates the external directory of the new virtual instance `instance_id` in the external root a
/// resolution finds, as [`create_external_dir`] does, and answers it as its mount records it.
/// Blocking.
fn create_external_record(
    instance_id: InstanceId,
) -> Result<Arc<MountRecord>, crate::global::external_dir::ExternalDirError> {
    let state = resolve()?;
    Ok(Arc::new(MountRecord {
        external_dir: create_external_dir(&state, instance_id)?,
        global: crate::global::external_dir::canonical_global(&state.global)?,
    }))
}

/// Creates a new instance of the repository `repository` at `path`, with `default_branch` as its
/// default branch, writing through `token`. The mount of a new SWFS instance, a cold path, is
/// boxed, so its future doesn't set the size of every creation, and so of every command's
/// dispatch. The shared store is made, where it is missing, before anything is written at `path`,
/// and so before the SWFS mount, which opens it. That store stays when the creation fails
/// afterwards. An instance with its stores in memory makes no shared store.
pub async fn create_local(
    path: &Path,
    token: &RepositoryWriteToken,
    repository: RepositoryId,
    default_branch: BranchId,
    default_branch_name: String,
    mut config: RepositoryConfig,
    no_tracking: bool,
) -> Result<Arc<RepositoryContext>, RepositoryError> {
    require_text_root(path)?;
    let instance_id = InstanceId::generate();
    #[cfg(target_os = "linux")]
    let mount_point_preexisted = path.exists();

    // A FUSE mount serves the instance's stores, so it is mounted once they hold the instance.
    let fuse_mount_manager = if config.vfs_type() == VfsType::Fuse {
        if !cfg!(target_os = "linux") {
            return Err(RepositoryError::internal(
                "FUSE instances are only supported on Linux",
            ));
        }
        if let Some(vfs) = config.vfs.as_mut()
            && vfs.base_time.is_none()
        {
            vfs.base_time = Some(util::time::timestamp());
        }
        Some(
            MountManagerState::mount_manager().ok_or(RepositoryError::internal(
                "Attempting to create a virtual-filesystem instance outside the service",
            ))?,
        )
    } else {
        None
    };

    let swfs_mount_manager = if fuse_mount_manager.is_none() && config.vfs_type().is_virtual() {
        Some(
            MountManagerState::mount_manager().ok_or(RepositoryError::internal(
                "Attempting to create a virtual-filesystem instance outside the service",
            ))?,
        )
    } else {
        None
    };
    if config.vfs_type().is_virtual() {
        lore_base::lore_spawn_blocking!(
            crate::global::external_dir::access::require_shared_for_caller
        )
        .await
        .internal("taking access to the external root")?
        .forward::<RepositoryError>("taking access to the external root")?;
    }
    let in_memory = no_tracking || execution_context().globals().in_memory();
    let shared_stores = if in_memory {
        None
    } else {
        open_shared_stores_for_creation(&config, repository, instance_id, path).await?
    };
    let external = if config.vfs_type().is_virtual() {
        Some(
            lore_base::lore_spawn_blocking!(move || create_external_record(instance_id))
                .await
                .internal("creating the external directory")?
                .forward::<RepositoryError>("Unable to create external directory")?,
        )
    } else {
        None
    };
    let dotpath;
    let filesystem_provider: Option<Arc<dyn FilesystemProvider + 'static>>;
    match (&external, &swfs_mount_manager) {
        (Some(external), Some(mount_manager)) => {
            dotpath = Box::pin(mount_manager.swfs().create_mount(
                path,
                &config,
                repository,
                (instance_id, external.clone()),
            ))
            .await
            .forward_any::<RepositoryError>("Failed to create mount for instance")?;
            filesystem_provider = Some(
                mount_manager
                    .filesystem_provider(path)
                    .forward_any::<RepositoryError>(
                        "Failed to get filesystem provider for fresh mount",
                    )?,
            );
        }
        (Some(external), None) => {
            dotpath = external.external_dir.join(DOT_LORE);
            filesystem_provider = None;
        }
        (None, _) => {
            dotpath = path.join(DOT_LORE);
            filesystem_provider = None;
        }
    }
    let idpath = dotpath.join(ID);

    /*if dotpath.exists() {
        return Err(RepositoryError::from(RepositoryAlreadyExists {
            path: path.display().to_string(),
        }));
    }*/

    let dotpath_display = dotpath.display().to_string();
    lore_io::IoDriver::global()
        .create_dir_all(dotpath.as_path())
        .await
        .internal_with(|| {
            format!("Failed to create repository, unable to create directory {dotpath_display}")
        })?;

    let idpath_display = idpath.display().to_string();
    lore_io::IoDriver::global()
        .write_file_bytes(
            idpath.as_path(),
            bytes::Bytes::copy_from_slice(repository.data()),
            false,
        )
        .await
        .internal_with(|| {
            format!(
                "Failed to write local repository state in created tracking directory {idpath_display}"
            )
        })?;

    let instance_path = dotpath.join(INSTANCE);
    instance_id
        .write_to_file(instance_path)
        .await
        .internal("Failed to write local repository state: failed to write instance ID")?;

    // `create_local` is inherently a write operation — instance registration
    // and default-branch creation below both mutate the mutable store. The
    // caller-supplied token authorizes those writes and keeps the per-path
    // write mutex held for the duration of setup. The stores are claimed for
    // the same duration: creation takes no repository lock, and the writes
    // below run inside this claim rather than each taking one of its own.
    let records_location = records_location(&config, in_memory);
    if records_location == RecordsLocation::DotDirectory {
        crate::records::mark_new_instance(&dotpath, token)
            .await
            .internal("Failed to write local repository state: failed to mark the records")?;
    }
    let (immutable_store, mutable_store, stores, memory_records) = if in_memory {
        let created = InMemoryStores::create().await?;
        if !no_tracking {
            cache_in_memory_stores(dotpath.clone(), created.clone());
        }
        let stores = claim_stores(&created.immutable, &created.mutable).await?;
        (
            created.immutable,
            created.mutable,
            stores,
            (records_location == RecordsLocation::Memory).then_some(created.records),
        )
    } else if let Some((immutable_store, mutable_store, stores)) = shared_stores {
        refuse_local_mutable_store(&dotpath)?;
        (
            immutable_store,
            mutable_store as Arc<dyn MutableStore>,
            stores,
            None,
        )
    } else {
        // Setup the data stores - don't care about eviction/compaction in the new repository
        let (immutable_store, opening) = create_client_immutable_store(
            &config,
            dotpath.as_path(),
            ImmutableStoreCreateOptions::none(),
            true, /* Local store only, no upstream so verify writes */
        )
        .await?;
        let (immutable_store, mutable_store, stores) =
            claim_opened_stores(immutable_store, opening, |immutable_store| {
                create_client_mutable_store(&config, dotpath.as_path(), immutable_store)
            })
            .await?;

        // New store — no data to migrate, needs_upgrade will be false
        (
            immutable_store,
            mutable_store as Arc<dyn MutableStore>,
            stores,
            None,
        )
    };
    let repository = RepositoryContext::new(RepositoryContextCreationArgs {
        paths: Some(RepositoryPaths::new(path.to_path_buf(), dotpath.clone())),
        immutable_store,
        mutable_store,
        id: repository,
        instance_id,
        remote: Err(ProtocolError::from(NoRemote)),
        filter: Arc::default(),
        filesystem_provider,
    })
    .with_store_hold(stores)
    .with_write_token(token.share());
    let repository = Arc::new(repository.with_memory_records(memory_records));

    // Register instance in the mutable store
    crate::instance::register_instance(&repository, instance_id, &path.display().to_string())
        .await
        .forward::<RepositoryError>("registering the new instance")?;

    // Generate default branch. When using a shared global mutable store, the
    // branch may already exist from another instance — skip creation in that case.
    if branch::load_name_to_id(repository.clone(), default_branch_name.as_str())
        .await
        .is_err()
    {
        branch::create(
            repository.clone(),
            token,
            default_branch,
            default_branch_name.as_str(),
            branch::default_category(),
            config.identity.as_deref().unwrap_or_default(),
            util::time::timestamp(),
            vec![],
            false,
            false, /* No need to create linked repositories branches */
        )
        .await
        .forward::<RepositoryError>("Failed to create branch")?;
    }

    // Set the current branch so that subsequent commands know which branch
    // we are on, even though there are no revisions yet (zero revision).
    crate::instance::store_current_anchor_branch(&repository, default_branch)
        .await
        .forward::<RepositoryError>("Failed to serialize repository anchor")?;

    // Serialize config
    let config_path = dotpath.join(CONFIG);
    save_config(config_path, &config).await?;

    // Written before returning, since clone drops this handle and loads the
    // repository afresh from disk; synced only under `--sync-data`.
    let options = crate::runtime::try_execution_context()
        .map_or_default(|context| context.globals().flush_options());
    repository.flush(options).await?;

    #[cfg(target_os = "linux")]
    if let Some(mount_manager) = fuse_mount_manager {
        // The mount serves reads through this context until its first swap.
        repository.set_disable_cache(cache_disabled(execution_context().globals(), &config));
        if let Err(error) = mount_manager
            .fuse()
            .create_mount(
                repository.clone(),
                path,
                &config,
                (
                    instance_id,
                    external.clone().ok_or_else(|| {
                        RepositoryError::internal("a FUSE instance has no external directory")
                    })?,
                ),
            )
            .await
        {
            // The caller gets no instance id to undo, so the instance is undone here.
            if let Err(abandon) = mount_manager
                .fuse()
                .abandon_clone(path, instance_id, !mount_point_preexisted)
                .await
            {
                lore_warn!(
                    "Failed to undo the FUSE instance at {}: {abandon}",
                    path.display()
                );
            }
            return Err(error)
                .forward_any::<RepositoryError>("Failed to create mount for instance");
        }
        let provider = mount_manager
            .filesystem_provider(path)
            .forward_any::<RepositoryError>("Failed to get filesystem provider for fresh mount")?;
        return Ok(Arc::new(RepositoryContext {
            file_system: provider,
            ..repository.inherited()
        }));
    }
    Ok(repository)
}

/// Loads the ignore and view filters for the repository rooted at `root_path`.
///
/// A filter file that cannot be understood fails the load rather than yielding
/// an empty filter: an empty one excludes nothing, so the caller would go on to
/// walk and stage everything the file meant to keep out.
pub fn load_filter(root_path: &Path) -> Result<Arc<filter::Filter>, RepositoryError> {
    let mut ignore_path = root_path.join(DOT_LOREIGNORE);

    // Both formats use .loreignore as the primary ignore file; fall back to
    // legacy .urcignore whenever .loreignore is not present.
    if !ignore_path.exists() {
        let fallback = root_path.join(DOT_URCIGNORE);
        if fallback.exists() {
            ignore_path = fallback;
        }
    }

    let dot_path =
        get_dot_lore_path(root_path).forward::<RepositoryError>("finding the Lore directory")?;
    let filter = filter::load_with_instance_ignore(
        &ignore_path,
        dot_path.join(INSTANCE_IGNORE),
        dot_path.join(VIEW_FILTER),
    )
    .forward::<RepositoryError>("Failed to load repository filter")?;
    Ok(Arc::new(filter))
}

/// The filter of a virtual clone whose working tree `provider` serves: its ignore file read from
/// the provider, since the service never reads through its own mount, then the instance's own
/// ignore rules and its view from `dot_path`, as [`load_filter`] loads an ordinary clone's. An
/// ignore file the provider holds and cannot read fails the load, as one that cannot be understood
/// does: without its rules a walk would take in everything it keeps out. Its content is made
/// local whenever the provider takes a revision, so a command run offline reads it.
async fn load_held_filter(
    provider: Option<&dyn FilesystemProvider>,
    dot_path: &Path,
) -> Result<Arc<filter::Filter>, RepositoryError> {
    let mut ignore = None;
    if let Some(provider) = provider {
        for name in [DOT_LOREIGNORE, DOT_URCIGNORE] {
            if let Some(bytes) = provider
                .read_held_file(&RelativePath::new_from_clean_parts(name, ""))
                .await
                .forward_any_with::<RepositoryError, _>(|| {
                    format!("Failed to read the FUSE instance's {name}")
                })?
            {
                ignore = Some((bytes, name));
                break;
            }
        }
    }
    let filter = filter::load_with_instance_ignore_from(
        ignore
            .as_ref()
            .map(|(bytes, name)| (bytes.as_ref(), Path::new(*name))),
        dot_path.join(INSTANCE_IGNORE),
        dot_path.join(VIEW_FILTER),
    )
    .forward::<RepositoryError>("Failed to load repository filter")?;
    Ok(Arc::new(filter))
}

fn branch_switch_create_recurse(
    repository: Arc<RepositoryContext>,
    token: RepositoryWriteToken,
    branch: BranchId,
    latest: Hash,
    remote_metadata: Hash,
    dry_run: bool,
) -> Pin<Box<dyn Future<Output = Result<(), RepositoryError>> + Send>> {
    Box::pin(async move {
        branch_switch_create(repository, &token, branch, latest, remote_metadata, dry_run).await
    })
}

/// Creates `branch` locally at `latest`, as the remote's metadata `remote_metadata` describes it,
/// its parent first where only the remote holds that too. A cancel stops it before the records of
/// the branch, which run with no cancel ([`no_cancel`]) to their end, and after those of a parent
/// it created.
async fn branch_switch_create(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    latest: Hash,
    remote_metadata: Hash,
    dry_run: bool,
) -> Result<(), RepositoryError> {
    let metadata = branch::load_metadata(repository.clone(), remote_metadata)
        .await
        .forward::<RepositoryError>("Failed to load branch metadata")?;
    let branch_name =
        branch::name(&metadata).forward::<RepositoryError>("Failed to load branch metadata")?;
    let branch_category = branch::default_category();
    let stack = branch::stack(&metadata);
    let parent = stack.first().map_or_default(|parent| parent.branch);

    if !parent.is_zero() && !branch::exist_local(repository.clone(), parent).await {
        let remote = repository
            .remote()
            .await
            .forward::<RepositoryError>("Branch not found")?;
        let parent_status = branch::load_remote(remote, repository.id, parent)
            .await
            .forward::<RepositoryError>("Branch not found")?;
        branch_switch_create_recurse(
            repository.clone(),
            token.share(),
            parent,
            parent_status.latest,
            parent_status.metadata,
            dry_run,
        )
        .await?;
    }

    let user_id = execution_context().user_id().await;

    check_cancelled()?;
    let _records = no_cancel();
    branch::create(
        repository.clone(),
        token,
        branch,
        branch_name,
        branch_category,
        user_id.as_str(),
        util::time::timestamp(),
        stack,
        dry_run,
        true, /* Create linked repositories branches */
    )
    .await
    .forward::<RepositoryError>("Failed to create branch")?;

    // `branch::create` has just seeded the pointer with the branch point; move it
    // on to the tip the remote reports.
    let created_at = branch::load_latest(repository.clone(), branch)
        .await
        .unwrap_or_default();
    branch::store_latest(
        repository.clone(),
        branch,
        created_at,
        latest,
        BranchLatestStatus::Divergent,
    )
    .await
    .forward::<RepositoryError>("Failed to create branch")?;

    lore_debug!("Created branch {} at revision {}", branch_name, latest);

    Ok(())
}

#[derive(Clone, Default, Debug)]
pub struct BranchSwitchOptions {
    /// Optional revision signature
    pub signature: Option<String>,
    /// Keep last local latest revision, do not sync latest revision from remote
    pub local: bool,
    /// Reset local modified files to match the incoming revision
    pub reset: bool,
    /// Search nearest when matching revisions
    pub search_nearest: bool,
    /// Only update anchor tracking without modifying or verifying files
    pub bare: bool,
}

/// Switches the instance to `branch`, carrying the working tree to the revision
/// [`branch_switch_target`] chooses unless the switch is bare, and records the branch's latest, the
/// anchor and the staged anchor, then switches each layer to the branch.
///
/// A cancel of the call stops it where the choice of the revision and the sync stop, before it
/// creates locally a branch only the remote holds, and a bare switch at a check once it has chosen
/// the revision. Past the sync's check after its realize, or the bare switch's check, the records
/// run with no cancel ([`no_cancel`]) to their end, each layer's switch included. The records of a
/// branch the switch creates locally run with no cancel as well.
///
/// Once it has switched, it warns of each file whose uncommitted edit it carried and whose lock the
/// branch it left holds for the caller ([`moves::warn_of_locks_left`]). It warns of none after a
/// reset, which discards the edits.
pub async fn branch_switch(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: String,
    options: BranchSwitchOptions,
) -> Result<Hash, RepositoryError> {
    let context = execution_context();
    let global = context.globals();

    let by_id = Context::from_str(&branch).is_ok();
    let branch = branch::resolve(repository.clone(), branch.as_str())
        .await
        .forward::<RepositoryError>("resolving branch")?;

    let branch_metadata = branch::metadata(repository.clone(), branch.id)
        .await
        .forward::<RepositoryError>("Invalid branch")?;
    let branch_name =
        branch::name(&branch_metadata).forward::<RepositoryError>("Invalid branch")?;

    let branch_stack = branch::stack(&branch_metadata);
    let branch_point = if branch_stack.is_empty() {
        Hash::default()
    } else {
        branch_stack[0].revision
    };

    let (branch_latest_local, branch_latest_remote, branch_location, branch_signature) =
        branch_switch_target(
            &repository,
            token,
            branch.id,
            branch_name,
            branch_point,
            &options,
        )
        .await?;

    // Reject a switch that would discard an actually-staged change; dirty-only
    // tracking is carried forward by rebase_staged_anchor below. --force and
    // --reset intentionally discard the staged state instead.
    if !global.force()
        && !options.reset
        && let Some(staged_revision) = crate::instance::load_staged_revision(&repository)
            .await
            .ok()
            .flatten()
        && !staged_revision.is_zero()
    {
        let state_staged = state::State::deserialize(repository.clone(), staged_revision)
            .await
            .forward::<RepositoryError>("Failed to deserialize staged state")?;
        if state_staged
            .node_has_staged_children(repository.clone(), crate::node::ROOT_NODE)
            .await
            .forward::<RepositoryError>("Failed to check staged nodes")?
        {
            return Err(InvalidArguments {
                reason: "Unable to switch branch when there is a staged state".into(),
            }
            .into());
        }
    }

    if by_id && !global.dry_run() {
        branch::cache_name_mapping(repository.clone(), branch.id, branch_name).await;
    }

    let carried = if options.reset || !moves::warns_of_locks_left(global) {
        None
    } else {
        Box::pin(edits_carried_to(&repository, branch.id)).await
    };

    if !options.bare {
        // Synchronize state to the current local branch latest
        let sync_options = SyncOptions {
            revision: Some(branch_signature.to_string()),
            reset: options.reset,
            forward_changes: global.force(), /* Fast forward and stomp with local changes if forced */
            ..Default::default()
        };
        sync::sync(repository.clone(), token, sync_options)
            .await
            .forward::<RepositoryError>("Failed to synchronize state during branch switch")?;
    } else {
        check_cancelled()?;
    }
    let records = no_cancel();

    if !global.dry_run() {
        // A switch republishes the branch's own local tip; the sync above may have
        // moved the pointer, so compare against what it holds now.
        let stored_latest = branch::load_latest(repository.clone(), branch.id)
            .await
            .unwrap_or_default();
        branch::store_latest(
            repository.clone(),
            branch.id,
            stored_latest,
            branch_latest_local,
            if branch_location == LoreBranchLocation::Local {
                BranchLatestStatus::Divergent
            } else {
                BranchLatestStatus::Convergent
            },
        )
        .await
        .forward::<RepositoryError>("Failed to store the new latest revision for branch")?;

        // Warn if another instance has this branch checked out
        crate::instance::warn_branch_multiple_instance(&repository, branch.id).await;

        crate::instance::store_current_anchor_branch(&repository, branch.id)
            .await
            .forward::<RepositoryError>("Failed to serialize repository anchor")?;
        crate::instance::store_current_anchor(&repository, branch_signature)
            .await
            .forward::<RepositoryError>("Failed to serialize repository anchor")?;

        // The sync above rebased the staged anchor. A bare switch runs none, and leaves the working
        // tree on the previous revision.
        if global.force() {
            let _ = crate::instance::delete_staged_anchor(&repository).await;
        } else if options.bare {
            with_read_operation::<_, RepositoryError, _>(
                repository.file_system(),
                async |operation| {
                    state::rebase_staged_anchor(
                        repository.clone(),
                        &operation,
                        branch_signature,
                        false,
                        false,
                    )
                    .await
                    .forward::<RepositoryError>("Failed to rebase staged anchor")
                },
            )
            .await?;
        }

        if branch_location == LoreBranchLocation::Remote {
            branch::store_last_sync(repository.clone(), branch.id, branch_latest_local).await;
        }

        if !options.bare {
            // Switch layers to follow the main branch
            layer_branch_switch(
                repository.clone(),
                token,
                branch.id,
                branch_name,
                branch_signature,
                options.reset,
            )
            .await?;
        }
    }

    event::LoreEvent::BranchSwitchEnd(LoreBranchSwitchEndEventData {
        branch: LoreBranchSwitchData::new(
            branch.id,
            branch_name,
            branch_latest_local,
            branch_latest_remote,
            branch_signature,
            branch_location,
        ),
    })
    .send();
    drop(records);

    if let Some((left, edited)) = carried {
        Box::pin(moves::warn_of_locks_left(
            &repository,
            edited,
            left,
            branch.id,
        ))
        .await;
    }

    Ok(branch_latest_local)
}

/// The branch the instance of `repository` is on, with the edits it holds there
/// ([`moves::edits_on`]), where a switch to `branch` leaves it; `None` for the branch it is on, and
/// where its anchor can't be read.
async fn edits_carried_to(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Option<(BranchId, Vec<OwningRepository>)> {
    let (_, left) = crate::instance::load_current_anchor(repository)
        .await
        .ok()?;
    if left == branch {
        return None;
    }
    Some((left, moves::edits_on(repository, left).await))
}

/// [`branch_switch`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn branch_switch_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: String,
    options: BranchSwitchOptions,
) -> impl Future<Output = Result<Hash, RepositoryError>> + Send + '_ {
    branch_switch(repository, token, branch, options)
}

/// The revision a switch to `branch_id` lands on, as `(latest local, latest remote, location,
/// signature)`: the given signature, taken on `branch_id` where it names no branch, or the local
/// or remote latest, creating the local branch where only the remote holds it.
///
/// A function of its own because its locals live across several awaits: kept in
/// [`branch_switch`] they would take space in its future while the layers switch as well.
///
/// A read of the remote, or a walk of the history between the two latests, that ends `Cancelled`
/// fails it with `Cancelled`, as does a cancel before it creates the local branch.
#[lore_macro::test_pub]
async fn branch_switch_target(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch_id: BranchId,
    branch_name: &str,
    branch_point: Hash,
    options: &BranchSwitchOptions,
) -> Result<(Hash, Hash, LoreBranchLocation, Hash), RepositoryError> {
    let context = execution_context();
    let global = context.globals();

    let signature = if let Some(revision) = options.signature.as_ref() {
        let (revision, _named_branch) = revision::resolve_revision(
            repository.clone(),
            revision,
            revision::ImpliedBranch::Given(branch_id),
            global.search_location(),
        )
        .await
        .forward::<RepositoryError>("Invalid revision")?;

        let state = state::State::deserialize(repository.clone(), revision)
            .await
            .forward::<RepositoryError>("Invalid revision")?;
        if state.branch(repository.clone()).await != branch_id && revision != branch_point {
            return Err(RepositoryError::internal(
                "Given revision is not on the target branch",
            ));
        }

        revision
    } else {
        Hash::default()
    };

    lore_debug!(
        "Resolved signature {:?} to {}",
        options.signature,
        signature
    );

    let local_head = absent_unless::<_, _, RepositoryError>(
        branch::load_latest(repository.clone(), branch_id).await,
        branch::BranchError::is_cancelled,
        "reading the local latest revision",
    )?;

    let remote_branch = if options.local {
        lore_debug!("Using local latest revision");
        None
    } else {
        match repository.remote().await {
            Ok(remote) => {
                lore_debug!("Loading remote latest revision");
                match branch::load_remote(remote, repository.id, branch_id).await {
                    Ok(remote_head) => Some(remote_head),
                    Err(err) if err.is_branch_not_found() => None,
                    Err(err) if local_head.is_some() && !err.is_cancelled() => {
                        lore_debug!(
                            "Failed to load remote branch latest revision, falling back to local: {err}"
                        );
                        None
                    }
                    Err(err) => {
                        return Err(err).forward::<RepositoryError>(
                            "Failed to load remote branch latest revision",
                        );
                    }
                }
            }
            Err(err) => {
                if local_head.is_some() {
                    lore_debug!("Remote unavailable, switching using local branch state: {err}");
                    None
                } else {
                    return Err(err).forward::<RepositoryError>(
                        "Failed to load remote branch latest revision",
                    );
                }
            }
        }
    };

    if local_head.is_none() && remote_branch.is_none() {
        return Err(RepositoryError::from(BranchNotFound {
            branch: branch_name.to_string(),
        }));
    }

    if let Some(local_head) = local_head {
        let signature_if_local = if signature.is_zero() {
            local_head
        } else {
            signature
        };
        let (latest_local, latest_remote, location, signature) = if let Some(remote_status) =
            remote_branch
        {
            let remote_head = remote_status.latest;
            let signature_if_remote = if signature.is_zero() {
                remote_head
            } else {
                signature
            };
            lore_debug!(
                "Check if remote revision {remote_head} is ahead of local revision {local_head}"
            );
            if let Ok(remote_state) =
                state::State::deserialize(repository.clone(), remote_head).await
            {
                if let Ok(local_state) =
                    state::State::deserialize(repository.clone(), local_head).await
                {
                    if remote_state.revision_number() > local_state.revision_number() {
                        lore_debug!(
                            "Remote revision {} is ahead of local revision {}, check for divergence",
                            remote_state.revision_number(),
                            local_state.revision_number()
                        );
                        if absent_unless::<_, _, RepositoryError>(
                            find::try_is_on_history(
                                repository.clone(),
                                remote_head,
                                local_head,
                                local_state.revision_number(),
                                None,
                            )
                            .await,
                            FindError::is_cancelled,
                            "walking the history from the remote latest to the local one",
                        )? == Some(true)
                        {
                            lore_debug!("Branch is coherent, sync to remote LATEST");
                            (
                                remote_head,
                                remote_head,
                                LoreBranchLocation::Remote,
                                signature_if_remote,
                            )
                        } else {
                            lore_debug!("Branch is divergent, sync to local LATEST");
                            (
                                local_head,
                                remote_head,
                                LoreBranchLocation::Local,
                                signature_if_local,
                            )
                        }
                    } else if remote_state.revision() == local_state.revision() {
                        lore_debug!("Remote and local revision are equal, treat as remote sync");
                        (
                            remote_head,
                            remote_head,
                            LoreBranchLocation::Remote,
                            signature_if_remote,
                        )
                    } else {
                        lore_debug!("Local revision is ahead, sync to local latest");
                        (
                            local_head,
                            remote_head,
                            LoreBranchLocation::Local,
                            signature_if_local,
                        )
                    }
                } else {
                    lore_debug!(
                        "Failed to load local latest revision state, sync to remote latest"
                    );
                    (
                        remote_head,
                        remote_head,
                        LoreBranchLocation::Remote,
                        signature_if_remote,
                    )
                }
            } else {
                lore_debug!("Failed to load remote latest revision state, sync to local latest");
                (
                    local_head,
                    remote_head,
                    LoreBranchLocation::Local,
                    signature_if_local,
                )
            }
        } else {
            lore_debug!("No remote branch available, sync to local latest");
            (
                local_head,
                Hash::default(),
                LoreBranchLocation::Local,
                signature_if_local,
            )
        };

        event::LoreEvent::BranchSwitchBegin(LoreBranchSwitchBeginEventData {
            branch: LoreBranchSwitchData::new(
                branch_id,
                branch_name,
                latest_local,
                latest_remote,
                signature,
                location,
            ),
        })
        .send();

        Ok((latest_local, latest_remote, location, signature))
    } else {
        let Some(remote_status) = remote_branch else {
            return Err(RepositoryError::from(BranchNotFound {
                branch: branch_name.to_string(),
            }));
        };

        let signature = if signature.is_zero() {
            remote_status.latest
        } else {
            signature
        };

        event::LoreEvent::BranchSwitchBegin(LoreBranchSwitchBeginEventData {
            branch: LoreBranchSwitchData::new(
                branch_id,
                branch_name,
                remote_status.latest,
                remote_status.latest,
                signature,
                LoreBranchLocation::Remote,
            ),
        })
        .send();

        branch_switch_create(
            repository.clone(),
            token,
            branch_id,
            remote_status.latest,
            remote_status.metadata,
            global.dry_run(),
        )
        .await?;

        Ok((
            remote_status.latest,
            remote_status.latest,
            LoreBranchLocation::Remote,
            signature,
        ))
    }
}

fn layer_branch_name(branch_name: &str, layer_id: RepositoryId) -> String {
    format!("{}-{}", branch_name, &layer_id.to_string()[..8])
}

async fn layer_branch_switch(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch_id: BranchId,
    branch_name: &str,
    branch_signature: Hash,
    reset: bool,
) -> Result<(), RepositoryError> {
    let layers = layer::list_with_context(repository.clone())
        .await
        .forward::<RepositoryError>("Failed to switch branch in layer")?;

    if layers.is_empty() {
        return Ok(());
    }

    let context = execution_context();
    let global = context.globals();

    let mut layer_updates: Vec<(RepositoryId, String, Hash)> = Vec::new();
    let mut layer_times = Vec::new();

    for (layer, layer_repository) in layers {
        // Check for uncommitted staged changes in layer
        if !layer.staged.is_zero() && layer.staged != layer.current {
            if !global.force() {
                return Err(RepositoryError::internal(
                    "Layer has uncommitted staged changes, commit or use --force",
                ));
            }
            // Force mode: clear staged state
            layer::store_layer_staged(
                repository.clone(),
                token,
                layer.target_path.as_str(),
                layer.repository,
                Hash::default(),
            )
            .await
            .forward::<RepositoryError>("Failed to switch branch in layer")?;
        }

        // Check if branch already exists in layer repo
        let branch_exists = branch::exist_local(layer_repository.clone(), branch_id).await;

        let layer_current = if branch_exists {
            None
        } else {
            let current_revision =
                state::State::deserialize(layer_repository.clone(), layer.current)
                    .await
                    .forward::<RepositoryError>("Failed to deserialize repository state")?;
            let current_branch = current_revision.branch(layer_repository.clone()).await;
            Some((current_revision, current_branch))
        };

        // Skip only the branch creation, not the layer: a layer already on this
        // branch can still be behind the branch latest and needs resolving.
        if let Some((current_revision, current_branch)) = layer_current
            && current_branch != branch_id
        {
            // Create branch in layer repo - mirrors layer_branch_create pattern
            let parent_metadata = branch::metadata(layer_repository.clone(), current_branch)
                .await
                .forward::<RepositoryError>("Failed to load branch metadata")?;
            let mut stack = branch::stack(&parent_metadata);
            stack.insert(
                0,
                BranchPoint {
                    branch: current_branch,
                    revision: current_revision.revision(),
                },
            );

            let user_id = execution_context().user_id().await;

            // Try creating with original name first
            match branch::create(
                layer_repository.clone(),
                token,
                branch_id,
                branch_name,
                branch::default_category(),
                user_id.as_str(),
                util::time::timestamp(),
                stack.clone(),
                false,
                true, /* Create linked repositories branches */
            )
            .await
            {
                Ok(_) => {
                    lore_debug!("Created branch {branch_name} in layer {}", layer.repository);
                }
                Err(err) if err.is_branch_already_exists() => {
                    // Name conflict — check if name maps to the same ID
                    if let Some(existing_id) =
                        branch::find_name_id(layer_repository.clone(), branch_name)
                            .await
                            .forward::<RepositoryError>("looking up the branch name in the layer")?
                    {
                        if existing_id != branch_id {
                            // Different ID, generate unique name with suffix and retry
                            let base_name = layer_branch_name(branch_name, layer.repository);
                            let mut attempt_name = base_name.clone();
                            let mut counter = 2u32;
                            loop {
                                match branch::create(
                                    layer_repository.clone(),
                                    token,
                                    branch_id,
                                    attempt_name.as_str(),
                                    branch::default_category(),
                                    user_id.as_str(),
                                    util::time::timestamp(),
                                    stack.clone(),
                                    false,
                                    true, /* Create linked repositories branches */
                                )
                                .await
                                {
                                    Ok(_) => {
                                        lore_debug!(
                                            "Created branch {attempt_name} in layer {} (name conflict)",
                                            layer.repository
                                        );
                                        break;
                                    }
                                    Err(err) if err.is_branch_already_exists() => {
                                        attempt_name = format!("{base_name}-{counter}");
                                        counter += 1;
                                        if counter > 10 {
                                            return Err(RepositoryError::internal(
                                                "Failed to switch branch in layer",
                                            ));
                                        }
                                    }
                                    Err(_) => {
                                        return Err(RepositoryError::internal(
                                            "Failed to switch branch in layer",
                                        ));
                                    }
                                }
                            }
                        }
                    } else {
                        return Err(RepositoryError::internal(
                            "Failed to switch branch in layer",
                        ));
                    }
                }
                Err(err) => {
                    lore_warn!(
                        "Failed to create branch in layer {}: {err}",
                        layer.repository
                    );
                    continue;
                }
            }
        }

        // Resolve target revision for the layer on the new branch
        let layer_latest = layer::latest_revision(layer_repository.clone(), branch_id)
            .await
            .unwrap_or_default();

        let layer_revision = if layer_latest.is_zero() {
            // No revision on this branch yet, keep current
            layer.current
        } else if layer.metadata.is_some() {
            // Metadata-based matching
            let state_target = state::State::deserialize(repository.clone(), branch_signature)
                .await
                .forward::<RepositoryError>("Failed to deserialize repository state")?;
            match layer::find_revision_match(
                repository.clone(),
                layer_repository.clone(),
                branch_id,
                state_target,
                layer_latest,
                layer.metadata.as_deref(),
            )
            .await
            {
                Ok((revision, _source)) => revision,
                Err(_) => layer_latest,
            }
        } else {
            layer_latest
        };

        // Sync layer files from current to target revision
        if layer_revision != layer.current {
            let mount_path = RelativePath::new_from_initial_path(layer.target_path.as_str())
                .forward::<RepositoryError>("Failed to switch branch in layer")?;
            let source_path = RelativePath::new_from_initial_path(layer.source_path.as_str())
                .forward::<RepositoryError>("Failed to switch branch in layer")?;

            let layer_current = state::State::deserialize(layer_repository.clone(), layer.current)
                .await
                .forward::<RepositoryError>("Failed to deserialize repository state")?;
            let layer_target = state::State::deserialize(layer_repository.clone(), layer_revision)
                .await
                .forward::<RepositoryError>("Failed to deserialize repository state")?;

            let sync_options = SyncOptions {
                reset,
                ..Default::default()
            };

            let modified_times = match Box::pin(layer::sync(
                layer_repository.clone(),
                layer_repository.clone(),
                token,
                layer_current,
                layer_target,
                mount_path.clone(),
                source_path,
                sync_options,
            ))
            .await
            {
                Ok(modified_times) => modified_times,
                Err(err) => {
                    lore_warn!("Failed to sync layer {}: {err}", layer.repository);
                    continue;
                }
            };

            layer_updates.push((layer.repository, layer.target_path.clone(), layer_revision));
            layer_times.push((layer_repository, modified_times));
        }
    }

    // Batch update all layer configs in a single read-modify-write cycle
    let batch: Vec<(RepositoryId, &str, Hash)> = layer_updates
        .iter()
        .map(|(repo, path, hash)| (*repo, path.as_str(), *hash))
        .collect();
    layer::store_layer_current_batch(repository.clone(), token, &batch)
        .await
        .forward::<RepositoryError>("Failed to switch branch in layer")?;
    for (layer_repository, modified_times) in layer_times {
        modified_times.store(layer_repository).await;
    }

    Ok(())
}

pub const METADATA: &str = "repository-metadata";
pub const LIST: &str = "repository-list";

pub const NAME: &str = "name";
pub const DESCRIPTION: &str = "description";
pub const DEFAULT_BRANCH: &str = "default-branch";
pub const DEFAULT_BRANCH_NAME: &str = "default-branch-name";
pub const CREATOR: &str = "creator";
pub const CREATED: &str = "created";

#[derive(Default, Clone, Debug, PartialEq)]
pub struct RepositoryMetadata {
    pub name: String,
    pub description: String,
    pub default_branch: BranchId,
    pub default_branch_name: String,
    pub creator: String,
    pub created: u64,
}

fn mutable_key_type(function: &str) -> KeyType {
    match function {
        METADATA => KeyType::RepositoryMetadata,
        ID => KeyType::RepositoryId,
        _ => KeyType::Untyped,
    }
}

pub fn mutable_key(salt: &[u8], function: &str, repository: RepositoryId) -> (Hash, KeyType) {
    let key = hash::hash_function_arg(salt, function, hex::encode(repository.data()).as_str());
    let key_type = mutable_key_type(function);
    (key, key_type)
}

fn mutable_name_key(salt: &[u8], function: &str, name: &str) -> (Hash, KeyType) {
    let key = hash::hash_function_arg(salt, function, name);
    let key_type = mutable_key_type(function);
    (key, key_type)
}

/// The ids of the repositories the mutable store of `repository` holds, each as `Ok`, then, where
/// the listing gave up part way, its error as the last item.
pub async fn list_local(
    repository: Arc<RepositoryContext>,
) -> Result<impl tokio_stream::Stream<Item = Result<Context, RepositoryError>>, RepositoryError> {
    let stream = repository
        .read_mutable_store()
        .list(
            RepositoryId::default(),
            KeyType::RepositoryId,
            ReadConsistency::Strong,
        )
        .await
        .forward::<RepositoryError>("Failed to list repositories")?;

    Ok(stream.map(|listed| {
        listed
            .map(|(_, id)| id.to_context())
            .forward::<RepositoryError>("Failed to list repositories")
    }))
}

/// The hash of the repository's metadata in the local store, or where the local store holds none
/// it can read, the hash the remote answers, cached in the local store. The local read's failure
/// where the remote can't answer, and `Cancelled` where the call is cancelled while it waits for
/// the connect or while the remote's query waits.
pub async fn metadata_hash(repository: Arc<RepositoryContext>) -> Result<Hash, RepositoryError> {
    let (key, key_type) = mutable_key(repository.salt(), METADATA, repository.id);
    let result = repository
        .read_mutable_store()
        .load(repository.id, key, key_type)
        .await
        .forward::<RepositoryError>("Failed to load repository metadata");
    if result.is_ok() {
        return result;
    }

    if let Some(remote) = absent_unless::<_, _, RepositoryError>(
        repository.remote_unless_cancelled().await,
        ProtocolError::is_cancelled,
        "connecting to the remote",
    )? && let Ok(repository_service) = remote.repository().await
        && let Some(response) = absent_unless::<_, _, RepositoryError>(
            repository_service.query(Some(repository.id), None).await,
            ProtocolError::is_cancelled,
            "querying the remote repository",
        )?
    {
        let _ = metadata_store_hash(repository.clone(), response.metadata).await;
        return Ok(response.metadata);
    }

    result
}

/// The default branch of `repository`, read from the local store or the remote.
///
/// A refusal of the caller's credentials fails as that refusal, and a cancel while it waits for the
/// connect or for the remote's query as `Cancelled`: [`metadata_hash`] reports any other failure
/// of its remote query as the local miss.
#[lore_macro::test_pub]
pub(crate) async fn default_branch(
    repository: &Arc<RepositoryContext>,
) -> Result<BranchId, RepositoryError> {
    let hash = match metadata_hash(repository.clone()).await {
        Ok(hash) => hash,
        Err(err) if err.is_cancelled() => return Err(err),
        Err(err) => {
            let answer = async {
                repository
                    .remote_unless_cancelled()
                    .await?
                    .repository()
                    .await?
                    .query(Some(repository.id), None)
                    .await
            }
            .await;
            return match answer {
                Err(failed) if refused_or_cancelled(&failed) => {
                    Err(failed).forward::<RepositoryError>("querying repository metadata")
                }
                _ => Err(err),
            };
        }
    };
    Ok(metadata(repository.clone(), hash).await?.default_branch)
}

/// The repository a read names, read through the instance of `repository`, and the branch a
/// revision specifier naming no branch is taken on in it.
///
/// No ID, or the instance's own, reads the instance's repository, where such a specifier is taken
/// on the branch the instance is on. Any other repository has no current branch in the instance,
/// so the specifier is taken on its default branch. The ID is not checked against the links.
///
/// The context for another repository connects at its first use, so a read the local store
/// serves doesn't wait for the remote.
pub(crate) fn read_target(
    repository: Arc<RepositoryContext>,
    id: Option<RepositoryId>,
) -> (Arc<RepositoryContext>, revision::ImpliedBranch) {
    match id {
        Some(id) if id != repository.id => (
            repository.to_mounted_context_on_first_use(id, MountKind::Link),
            revision::ImpliedBranch::Default,
        ),
        _ => (repository, revision::ImpliedBranch::Current),
    }
}

pub async fn metadata_store(
    repository: Arc<RepositoryContext>,
    metadata: RepositoryMetadata,
) -> Result<Hash, RepositoryError> {
    let mut repository_metadata = Metadata::new();
    repository_metadata
        .set_string(NAME, metadata.name.as_str())
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    repository_metadata
        .set_string(DESCRIPTION, metadata.description.as_str())
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    repository_metadata
        .set_context(DEFAULT_BRANCH, metadata.default_branch)
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    repository_metadata
        .set_string(DEFAULT_BRANCH_NAME, metadata.default_branch_name.as_str())
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    repository_metadata
        .set_string(CREATOR, metadata.creator.as_str())
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    repository_metadata
        .set_u64(CREATED, metadata.created)
        .forward::<RepositoryError>("Failed to store repository metadata")?;

    let metadata_hash = repository_metadata
        .serialize(repository)
        .await
        .forward::<RepositoryError>("Failed to store repository metadata")?;
    Ok(metadata_hash)
}

pub async fn metadata_store_hash(
    repository: Arc<RepositoryContext>,
    metadata: Hash,
) -> Result<(), RepositoryError> {
    let (key, key_type) = mutable_key(repository.salt(), METADATA, repository.id);
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| RepositoryError::from(WriteRequired))?;
    handle
        .store(repository.id, key, metadata, key_type)
        .await
        .forward::<RepositoryError>("Failed to store repository metadata")
}

/// Swaps the repository's metadata pointer from `expected` to `metadata`, answering the hash the
/// pointer held, which equals `expected` when the swap is made. A pointer of a repository without
/// metadata holds zero. A context without write access fails with [`WriteRequired`].
pub async fn metadata_swap_hash(
    repository: Arc<RepositoryContext>,
    expected: Hash,
    metadata: Hash,
) -> Result<Hash, RepositoryError> {
    let (key, key_type) = mutable_key(repository.salt(), METADATA, repository.id);
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| RepositoryError::from(WriteRequired))?;
    handle
        .compare_and_swap(repository.id, key, expected, metadata, key_type)
        .await
        .forward::<RepositoryError>("swapping the repository metadata pointer")
}

/// The repository's name, description, default branch and creation, read from the repository
/// metadata blob `metadata` names, as [`RepositoryMetadata::from_metadata`] reads them. A blob that
/// lacks one it requires, or holds it as something else, fails as [`Damaged`].
pub async fn metadata(
    repository: Arc<RepositoryContext>,
    metadata: Hash,
) -> Result<RepositoryMetadata, RepositoryError> {
    let metadata = Metadata::deserialize(repository, metadata)
        .await
        .forward::<RepositoryError>("reading the repository metadata")?;
    RepositoryMetadata::from_metadata(&metadata).map_err(|err| {
        RepositoryError::internal_with_context(
            Damaged::caused_by(err),
            "the repository metadata lacks a value it requires",
        )
    })
}

impl RepositoryMetadata {
    /// The repository's name, description, default branch and creation, read from `metadata`, a
    /// loaded repository metadata blob. `description` is optional: absent, or holding bytes that
    /// aren't UTF-8, it reads as empty, so a metadata write that drops it leaves the repository
    /// readable. Every other key read is required.
    pub fn from_metadata(metadata: &Metadata) -> Result<Self, RepositoryError> {
        Ok(RepositoryMetadata {
            name: metadata
                .get_string(NAME)
                .forward::<RepositoryError>("Failed to deserialize repository metadata")?
                .to_string(),
            description: metadata
                .get_string(DESCRIPTION)
                .map_or_default(str::to_string),
            default_branch: metadata
                .get_context(DEFAULT_BRANCH)
                .forward::<RepositoryError>("Failed to deserialize repository metadata")?,
            default_branch_name: metadata
                .get_string(DEFAULT_BRANCH_NAME)
                .forward::<RepositoryError>("Failed to deserialize repository metadata")?
                .to_string(),
            creator: metadata
                .get_string(CREATOR)
                .forward::<RepositoryError>("Failed to deserialize repository metadata")?
                .to_string(),
            created: metadata
                .get_u64(CREATED)
                .forward::<RepositoryError>("Failed to deserialize repository metadata")?,
        })
    }
}

pub async fn store_name_to_id(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
    id: RepositoryId,
) -> Result<(), RepositoryError> {
    // Store the name -> ID lookup
    let (key, key_type) = mutable_name_key(repository.salt(), ID, name.as_ref());
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| RepositoryError::from(WriteRequired))?;
    handle
        .store(
            RepositoryId::default(),
            key,
            Hash::from_context(id.into()),
            key_type,
        )
        .await
        .forward::<RepositoryError>("Failed to store repository metadata")
}

/// The outcome of [`bind_name_to_id`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameBind {
    /// The name was unbound, and the call bound it to the ID.
    Bound,
    /// The name already mapped to the ID, and is left as it is.
    AlreadyBound,
    /// The name maps to this other ID, and is left as it is.
    HeldByOther(RepositoryId),
}

/// Binds `name` to `id` with a compare-and-swap of the name's mapping, only when the name is
/// unbound or already bound to `id`. A zero `id` fails with [`InvalidArguments`].
pub async fn bind_name_to_id(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
    id: RepositoryId,
) -> Result<NameBind, RepositoryError> {
    if id.is_zero() {
        return Err(RepositoryError::from(InvalidArguments {
            reason: format!(
                "the repository id binding the name {} is zero",
                name.as_ref()
            ),
        }));
    }
    let value = Hash::from_context(id.into());
    let held = swap_name_to_id(repository, name.as_ref(), Hash::default(), value).await?;
    Ok(if held.is_zero() {
        NameBind::Bound
    } else if held == value {
        NameBind::AlreadyBound
    } else {
        NameBind::HeldByOther(RepositoryId::from(held.to_context()))
    })
}

/// Clears the mapping of `name` with a compare-and-swap, only when it still maps to `id`. A
/// mapping to another ID, or none, is left as it is.
pub async fn unbind_name_to_id(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
    id: RepositoryId,
) -> Result<(), RepositoryError> {
    let expected = Hash::from_context(id.into());
    swap_name_to_id(repository, name.as_ref(), expected, Hash::default()).await?;
    Ok(())
}

/// Swaps the mapping of `name` from `expected` to `value`, answering the value the mapping held.
/// An unbound name holds zero.
async fn swap_name_to_id(
    repository: Arc<RepositoryContext>,
    name: &str,
    expected: Hash,
    value: Hash,
) -> Result<Hash, RepositoryError> {
    let (key, key_type) = mutable_name_key(repository.salt(), ID, name);
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| RepositoryError::from(WriteRequired))?;
    handle
        .compare_and_swap(RepositoryId::default(), key, expected, value, key_type)
        .await
        .forward_with::<RepositoryError, _>(|| format!("swapping the id of repository name {name}"))
}

/// The outcome of [`metadata_set_name`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataSwap {
    /// The repository's metadata pointer refers to this blob, the copy with the new name.
    Updated(Hash),
    /// The metadata pointer held `current`, neither the expected hash nor the copy, and is left as
    /// it is. A zero `current` means the repository has no metadata. Another key, or the name, may
    /// have changed: the name in the blob `current` names tells which.
    Lost { current: Hash },
}

/// Writes a copy of the metadata blob `expected` with `name` as its name and every other key
/// kept, and swaps the repository's metadata pointer from `expected` to the copy. A pointer that
/// already refers to the copy counts as updated. A zero `expected` fails with
/// [`RepositoryNotFound`], and a copy larger than the metadata size limit with [`Oversized`].
pub async fn metadata_set_name(
    repository: Arc<RepositoryContext>,
    expected: Hash,
    name: impl AsRef<str>,
) -> Result<MetadataSwap, RepositoryError> {
    if expected.is_zero() {
        return Err(RepositoryError::from(RepositoryNotFound {
            repository: repository.id.to_string(),
        }));
    }
    if repository.try_write_mutable_store().is_none() {
        return Err(RepositoryError::from(WriteRequired));
    }
    let updated = {
        let mut metadata =
            Metadata::deserialize(repository.clone(), expected)
                .await
                .forward::<RepositoryError>("reading the repository metadata to rename")?;
        metadata
            .set_string(NAME, name.as_ref())
            .forward::<RepositoryError>("setting the repository name")?;
        let options = crate::immutable::write_options_from_repository(repository.clone())
            .with_local_cache_priority();
        metadata
            .serialize_borrowed(repository.clone(), options)
            .await
            .forward::<RepositoryError>("writing the renamed repository metadata")?
    };
    let current = metadata_swap_hash(repository, expected, updated).await?;
    if current == expected || current == updated {
        Ok(MetadataSwap::Updated(updated))
    } else {
        Ok(MetadataSwap::Lost { current })
    }
}

pub async fn id_from_name(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
) -> Result<RepositoryId, RepositoryError> {
    let name = name.as_ref();
    let (key, key_type) = mutable_name_key(repository.salt(), ID, name);
    let id = repository
        .read_mutable_store()
        .load(RepositoryId::default(), key, key_type)
        .await
        .forward::<RepositoryError>("looking the repository's name up")?;
    Ok(RepositoryId::from(id.to_context()))
}

pub fn repository_id(repository_path: impl AsRef<str>) -> Result<RepositoryId, RepositoryError> {
    let Ok(path) = util::path::make_absolute(repository_path) else {
        return Err(RepositoryError::internal("Invalid repository path"));
    };

    let dot_path =
        get_dot_lore_path(&path).forward::<RepositoryError>("finding the Lore directory")?;
    let id_path = dot_path.join(ID);

    Ok(read_id_from_file(id_path).internal("Repository not found")?)
}

pub fn repository_remote(repository_path: impl AsRef<str>) -> Result<String, RepositoryError> {
    let Ok(path) = util::path::make_absolute(repository_path) else {
        return Err(RepositoryError::internal("Invalid repository path"));
    };

    let dot_path =
        get_dot_lore_path(&path).forward::<RepositoryError>("finding the Lore directory")?;
    let config_path = dot_path.join(CONFIG);

    let Ok(config) = load_config(config_path) else {
        return Err(RepositoryError::internal("Invalid repository path"));
    };

    Ok(config.remote_url.unwrap_or_default())
}

/// Run a full eviction and compaction pass over the repository's store with the caps it
/// collects to, with the whole index loaded for eviction. Fails with `Cancelled` where the cancel
/// of the call stopped the pass before its end.
pub async fn gc(repository: Arc<RepositoryContext>) -> Result<(), RepositoryError> {
    let dot_path = repository.dot_dir_path()?;
    let config_path = dot_path.join(CONFIG);

    let config = load_config(config_path.as_path())?;

    // Collecting evicts and compacts the store's files, which no dry run may change.
    if crate::runtime::try_execution_context().is_some_and(|context| context.globals().dry_run()) {
        return Ok(());
    }

    let (_, options) = immutable_store_path_and_options(
        &config,
        dot_path,
        config.store.clone().unwrap_or_default().to_options(),
    )
    .await?;
    let sync_data = crate::runtime::try_execution_context()
        .is_some_and(|context| context.globals().sync_data());
    let max_size = options.max_size.unwrap_or_default();
    let max_capacity = options.max_capacity.unwrap_or_default();
    if max_capacity > 0
        && let Err(err) = repository.immutable_store().load_index().await
    {
        lore_warn!("Garbage collection could not load the whole store index: {err}");
    }
    crate::store::gc_waiting_for_store(
        repository.immutable_store(),
        max_size,
        max_capacity,
        sync_data,
        gc_event_sink(),
    )
    .await
    .forward_any::<RepositoryError>("collecting garbage in the repository's store")
}

/// [`gc`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn gc_stacked_in_debug(
    repository: Arc<RepositoryContext>,
) -> impl Future<Output = Result<(), RepositoryError>> + Send + 'static {
    gc(repository)
}

/// The repository named `name`, or whose id `name` is, on the remote at `remote_url`, as
/// `identity`. The waits for the connect and for the remote's repository service give way to a
/// cancel of the call, with `Cancelled`; the connect runs on as the library's work, and a later call
/// takes the connection it establishes.
// TODO(vri): Upgrade and return connection
pub async fn resolve_by_name(
    remote_url: &str,
    name: &str,
    identity: &str,
) -> Result<RepositoryData, RepositoryError> {
    let connection = protocol::connect_unless_cancelled(
        remote_url,
        identity,
        RepositoryId::default(), /* No repository */
    )
    .await
    .forward_with::<RepositoryError, _>(|| {
        format!("Failed to connect to remote repository {remote_url}")
    })?;

    let repository_service = unless_cancelled(connection.repository())
        .await?
        .forward_with::<RepositoryError, _>(|| {
            format!("Failed to connect to remote repository {remote_url}")
        })?;

    match repository_service.query(None, Some(name)).await {
        Ok(data) => Ok(data),
        Err(err) if err.is_not_found() => {
            // Fallback path in case it's an ID
            let id = RepositoryId::from_str(name).unwrap_or_default();
            if id.is_zero() {
                return Err(RepositoryError::from(NotFound));
            }
            repository_service
                .query(Some(id), None)
                .await
                .forward::<RepositoryError>("Repository not found")
        }
        Err(err) => Err(err).forward::<RepositoryError>("Repository not found"),
    }
}
