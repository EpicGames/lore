// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod create;
pub mod diff;
pub mod info;
pub mod latest;
pub mod merge;
pub mod push;
#[cfg(not(feature = "test-util"))]
pub(crate) mod record;
#[cfg(feature = "test-util")]
pub mod record;
pub mod reset;
pub mod scope_report;

use std::cmp::PartialEq;
use std::collections::HashMap;
use std::collections::HashSet;
use std::pin::Pin;
use std::str;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;

use bytes::Bytes;
use dashmap::DashMap;
use dashmap::Entry;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryFutureExt;
use lore_base::lore_spawn;
use lore_base::text::fold_eq;
use lore_base::types::BranchMetadata;
use lore_base::types::BranchPoint;
use lore_error_set::prelude::*;
use lore_transport::BranchRecord;
use lore_transport::Connection;
use lore_transport::MatchedProtocolError;
use lore_transport::ProtocolError;
use record::Branches;
use serde::Serialize;
use tokio::join;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use zerocopy::Immutable;

use crate::branch;
use crate::change;
use crate::change::FileAction;
use crate::change::NodeChange;
use crate::commit;
use crate::errors::*;
use crate::event;
use crate::find;
use crate::hash;
use crate::history;
use crate::immutable;
use crate::immutable::ReadFromImmutable;
use crate::immutable::WriteToImmutable;
use crate::immutable::read_options_from_repository;
use crate::interface::LoreArray;
use crate::interface::LoreBranchLocation;
use crate::interface::LoreBranchPoint;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::link;
use crate::lore::*;
use crate::lore_debug;
use crate::lore_drain_tasks;
use crate::lore_error;
use crate::lore_info;
use crate::lore_limit_drain_tasks;
use crate::lore_trace;
use crate::lore_warn;
use crate::metadata;
use crate::metadata::Metadata;
use crate::metadata::MetadataEntries;
use crate::metadata::MetadataError;
use crate::metadata::MetadataType;
use crate::node::NodeBlock;
use crate::node::NodeDelta;
use crate::node::NodeFlags;
use crate::node::ROOT_NODE;
use crate::repository;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::revision;
use crate::revision::Diff3Summary;
use crate::revision::DiffItem;
use crate::revision::DiffResult;
use crate::runtime::CancellationCheck;
use crate::runtime::check_cancelled;
use crate::runtime::try_execution_context;
use crate::scope;
use crate::state;
use crate::state::Mark;
use crate::state::State;
use crate::state::StateData;
use crate::state::StateError;
use crate::store::KeyType;
use crate::store::ReadConsistency;
use crate::store::StoreError;
use crate::util;
use crate::util::path::RelativePath;
use crate::util::serde::u8_as_bool;

/// Event data reported when a branch is created.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchCreateEventData {
    /// Name of the created branch.
    pub name: LoreString,
    /// Latest revision the new branch points at.
    pub latest: Hash,
    /// Set when creating the branch also produced a new commit.
    #[serde(with = "u8_as_bool")]
    pub is_commit: u8,
}

/// Event data reported when a branch is archived, or on a dry run would be.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchArchiveEventData {
    /// Name of the archived branch.
    pub name: LoreString,
    /// Set when the archive changes the branch's names in the local store.
    #[serde(with = "u8_as_bool")]
    pub local: u8,
    /// Set when the remote accepted the archive of the branch, or on a dry run holds the branch
    /// live.
    #[serde(with = "u8_as_bool")]
    pub remote: u8,
}

/// Event data reported at the start of a branch listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchListBeginEventData {
    /// Location the listed branches come from.
    pub location: LoreBranchLocation,
}

/// Event data reported for each branch in a branch listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchListEntryEventData {
    /// Location this branch comes from.
    pub location: LoreBranchLocation,
    /// Branch identifier.
    pub id: BranchId,
    /// Branch name.
    pub name: LoreString,
    /// Branch category.
    pub category: LoreString,
    /// Latest revision the branch points at.
    pub latest: Hash,
    /// Stack of branch points this branch was created from.
    pub stack: LoreArray<LoreBranchPoint>,
    /// Identifier of the user who created the branch.
    pub creator: LoreString,
    /// Branch creation time in milliseconds since the Unix epoch, or zero if unavailable.
    pub created: u64,
    /// Set when this branch is the current branch.
    #[serde(with = "u8_as_bool")]
    pub is_current: u8,
    /// Set when this branch has been archived.
    #[serde(with = "u8_as_bool")]
    pub archived: u8,
}

/// Event data reported at the end of a branch listing.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchListEndEventData {
    /// Location the listed branches came from.
    pub location: LoreBranchLocation,
    /// Number of branches that were listed.
    pub count: u64,
}

/// Event data reported at the start of a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffBeginEventData {
    /// Identifier of the source branch of the diff.
    pub source_branch: BranchId,
    /// Name of the source branch.
    pub source_branch_name: LoreString,
    /// Revision of the source branch used in the diff.
    pub source_revision: Hash,
    /// Identifier of the target branch of the diff.
    pub target_branch: BranchId,
    /// Name of the target branch.
    pub target_branch_name: LoreString,
    /// Revision of the target branch used in the diff.
    pub target_revision: Hash,
    /// Base revision the 3-way diff was resolved against.
    pub base_revision: Hash,
}

/// Event data describing a single changed node in a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffNodeData {
    /// File action applied to the node.
    pub action: LoreFileAction,
    /// Path of the node.
    pub path: LoreString,
    /// Set when the change was merged automatically.
    #[serde(with = "u8_as_bool")]
    pub automerged: u8,
    /// Previous path of the node when it was moved or copied. Empty otherwise.
    pub from_path: LoreString,
}

impl LoreBranchDiffNodeData {
    #[lore_macro::test_pub]
    fn new(node_change: &NodeChange) -> Self {
        let is_directory_or_link = if node_change.action == FileAction::Delete {
            !node_change.from.flags.contains(NodeFlags::File)
        } else {
            !node_change.to.flags.contains(NodeFlags::File)
        };
        let display_path = |path: &str| -> LoreString {
            if is_directory_or_link {
                format!("{path}/").into()
            } else {
                path.into()
            }
        };
        Self {
            action: LoreFileAction::from(node_change.action),
            path: display_path(node_change.path().as_str()),
            automerged: node_change.flags.is_conflict_automerged().into(),
            from_path: node_change
                .move_source()
                .map_or_default(|path| display_path(path.as_str())),
        }
    }
}

/// Event data reported at the start of the change section of a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffChangeBeginEventData {
    /// Number of changes that follow.
    pub changes_count: usize,
}

/// Event data reporting a single change in a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffChangeEventData {
    /// The changed node.
    pub change: LoreBranchDiffNodeData,
}

/// Event data reported at the end of the change section of a branch diff.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffChangeEndEventData {
    /// Unused placeholder field.
    pub _unused: u32,
}

/// Event data reported at the start of the conflict section of a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffConflictBeginEventData {
    /// Number of conflicts that follow.
    pub conflicts_count: usize,
}

/// Event data reporting a single conflict in a branch diff.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffConflictEventData {
    /// The change on the source side of the conflict.
    pub source_change: LoreBranchDiffNodeData,
    /// The change on the target side of the conflict.
    pub target_change: LoreBranchDiffNodeData,
}

/// Event data reported at the end of the conflict section of a branch diff.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffConflictEndEventData {
    /// Unused placeholder field.
    pub _unused: u32,
}

/// Event data reported at the end of a branch diff.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchDiffEndEventData {
    /// Unused placeholder field.
    pub _unused: u32,
}

/// Event data reported when a branch is protected.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchProtectEventData {
    /// Name of the protected branch.
    pub name: LoreString,
}

/// Event data reported when a branch is unprotected.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchUnprotectEventData {
    /// Name of the unprotected branch.
    pub name: LoreString,
}

#[error_set(clone)]
pub enum BranchError {
    Cancelled,
    LinkPinsDiverge,
    BranchNotFound,
    BranchAlreadyExists,
    DeleteProtected,
    DeleteCurrent,
    DeleteDefault,
    Divergent,
    MaxHistorySearchDepth,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    FileNotFound,
    RevisionNotFound,
    LayerNotFound,
    WriteRequired,
    Oversized,
    InvalidPath,
    InvalidArguments,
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
    NotConnected,
    AlreadyLinked,
    BranchAdvanced,
    Conflict,
    IdenticalMetadata,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    NotALayer,
    NotALink,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

pub const MAX_DIVERGENT_HISTORY_LENGTH: usize = 500;

#[derive(Clone, Debug, Default, IntoBytes, FromBytes, Immutable)]
pub struct BranchLatestHistory {
    pub revision: Hash,
    pub previous: Hash,
}

// From conversions for BranchPoint and BranchMetadata are in lore-transport.

// BranchMetadata::new() is in lore-transport.

#[derive(Debug, Default, Clone)]
pub struct BranchList(pub Vec<BranchMetadata>);

pub const LATEST: &str = "branch-head";
pub const LATEST_STATUS: &str = "branch-head-status";
pub const LATEST_HISTORY: &str = "branch-head-history";
pub const LAST_SYNC: &str = "branch-last-sync";
pub const METADATA: &str = "branch-metadata";
pub const REVISION_NUMBER_STEP: &str = "branch-revision-number-step-v2";
pub const REVISION_LIST_STEP: &str = "branch-revision-list-step";
pub const DEFAULT_HISTORY_STEP_SIZE: u64 = 100;

/// Magic identifier at the start of every cached revision-list blob.
/// Bytes spell "RLSC" (Revision-LiSt-Cache) on disk in little-endian
/// byte order, so a hex dump of the first four bytes reads
/// `52 4C 53 43` — easy to eyeball in storage tools.
pub const CACHED_REVISION_LIST_MAGIC: u32 = u32::from_le_bytes(*b"RLSC");

/// On-disk format version of the cached revision-list blob. Bump when
/// the header or item layout changes. Blobs with a different version
/// are discarded on load and rebuilt via backfill — there is no
/// in-place migration.
pub const CACHED_REVISION_LIST_VERSION: u32 = 1;

/// "functions" passed to `mutable_key_type` that may exist in the Mutable Store that are no longer
/// referenced by the codebase, and can be removed without data loss.
///
/// These are not guaranteed to exist and depend on the versions of `lore-server` that have been
/// used against the Mutable Store
pub const ORPHANED_MUTABLE_STORE_KEY_TYPE_FUNCTIONS: [&str; 1] = [
    // a revision step acceleration key, that had a bug which meant step boundaries were prematurely
    // sealed and legitimate revisions could not be found in boundaries where they should have been
    "branch-revision-number-step",
];

/// Fixed-size header at the start of every cached revision-list blob.
/// The remainder of the blob is a packed array of `CachedRevisionItem`.
/// 8 bytes, 4-byte aligned — fits inside the natural 8-byte alignment
/// of the items that follow.
#[repr(C)]
#[derive(Copy, Clone, Default, IntoBytes, FromBytes, Immutable)]
pub struct CachedRevisionListHeader {
    pub magic: u32,
    pub version: u32,
}

/// Item stored in the persistent revision list cache. Mirrors the
/// `RevisionItem` proto with fixed-size fields suitable for zerocopy
/// serialization. Each cached list contains up to `step_size` of these,
/// preceded by a single [`CachedRevisionListHeader`].
#[repr(C)]
#[derive(Copy, Clone, Default, IntoBytes, FromBytes, Immutable)]
pub struct CachedRevisionItem {
    pub number: u64,
    pub signature: Hash,
    pub metadata: Hash,
    pub state: StateData,
}

pub const NAME: &str = "name";
pub const CATEGORY: &str = "category";
pub const PARENT_DEPRECATED: &str = "parent";
pub const BRANCH_POINT_DEPRECATED: &str = "branch-point";
pub const PROTECT: &str = "protect";
pub const CREATOR: &str = "creator";
pub const CREATED: &str = "created";
/// The time of the branch's last restore, in milliseconds since the Unix epoch, which an archive
/// removes.
pub const RESTORED: &str = "restored";
/// The time of the branch's last archive, in milliseconds since the Unix epoch. An archive and a
/// settle set it. A restore's first swap sets it where the metadata doesn't say the branch is
/// archived, and keeps it otherwise.
pub const ARCHIVED: &str = "archived";
/// The name a claim of a name for a record with metadata claims, set before the claim and removed
/// when the write finishes: a claim in progress, or one that stopped.
pub const RESTORING: &str = "restoring";
/// The name a settled claim had claimed, or a write left behind, which may still map to the
/// record: the record's next archive releases it again, and its next claim releases it and removes
/// the entry before it records itself.
pub const RELEASED: &str = "released";
pub const STACK: &str = "stack";
pub const ID: &str = "id";
/// The id of the branch's scope, a 16-byte binary value that only the branch's creation writes, and
/// in an instance's local metadata the branch's first push. The server's metadata records it only
/// for a scope other than the default scope of the repository. An instance's local metadata records
/// the scope a create names, the default scope included, and the scope the server assigned where
/// it isn't the default.
pub const SCOPE: &str = "scope";

pub const CATEGORY_DEFAULT: &str = "";
pub const CATEGORY_PERSONAL: &str = "personal";

pub const DEFAULT_DEFAULT_NAME: &str = "main";

fn mutable_key_type(function: &str) -> KeyType {
    match function {
        METADATA => KeyType::BranchMetadata,
        ID => KeyType::BranchId,
        LATEST => KeyType::BranchLatestPointer,
        scope::METADATA => KeyType::ScopeMetadata,
        scope::ID => KeyType::ScopeId,
        _ => KeyType::Untyped,
    }
}

/// The key of the `function` value of `branch` in the mutable store of `repository`, hashed with
/// `salt`, and the key type `function` takes.
pub fn mutable_key(
    salt: &[u8],
    function: &str,
    repository: RepositoryId,
    branch: BranchId,
) -> (Hash, KeyType) {
    let key = hash_branch_function(salt, function, repository, branch, "");
    let key_type = mutable_key_type(function);
    (key, key_type)
}

/// Hashes `salt`, `function`, the lower-case hex of `repository` and of `branch`, then `suffix`,
/// encoding the hex on the stack.
fn hash_branch_function(
    salt: &[u8],
    function: &str,
    repository: RepositoryId,
    branch: BranchId,
    suffix: &str,
) -> Hash {
    let mut repository_digits = [0u8; 32];
    let mut branch_digits = [0u8; 32];
    hash::hash_function_strs_slice(
        salt,
        function,
        &[
            util::to_hex_str(repository.data(), &mut repository_digits),
            util::to_hex_str(branch.data(), &mut branch_digits),
            suffix,
        ],
    )
}

/// The key of the mapping of `name`, lowercased, under `function`, hashed with `salt`, and the key
/// type `function` takes.
pub(crate) fn mutable_name_key(salt: &[u8], function: &str, name: &str) -> (Hash, KeyType) {
    let key = hash::hash_function_arg(salt, function, name.to_lowercase().as_str());
    let key_type = mutable_key_type(function);
    (key, key_type)
}

/// Key for the revision skip pointer at the step boundary that contains `revision_number`, as
/// [`step_key`] gives it. The pointer names a revision numbered at most the boundary.
pub fn revision_step_key(
    salt: &[u8],
    repository: RepositoryId,
    branch: BranchId,
    revision_number: u64,
    step_size: u64,
) -> (Hash, KeyType) {
    step_key(
        salt,
        REVISION_NUMBER_STEP,
        repository,
        branch,
        revision_number,
        step_size,
    )
}

/// Key for the cached revision list at the step boundary `B` that contains `revision_number`, as
/// [`step_key`] gives it. The cached list contains up to `step_size` items in segment
/// `(B - step_size, B]`.
pub fn revision_list_step_key(
    salt: &[u8],
    repository: RepositoryId,
    branch: BranchId,
    revision_number: u64,
    step_size: u64,
) -> (Hash, KeyType) {
    step_key(
        salt,
        REVISION_LIST_STEP,
        repository,
        branch,
        revision_number,
        step_size,
    )
}

/// The key of the `function` value of `branch` at the step boundary that contains
/// `revision_number`, `B = revision_number.div_ceil(step_size) * step_size`, and its key type: the
/// boundary's decimal digits follow the ids in the hash, encoded on the stack.
///
/// The boundary saturates: a revision number within a step of `u64::MAX` cannot exist, so the
/// clamped boundary is a key that never matches rather than an overflow panic on a number taken
/// straight from a request.
fn step_key(
    salt: &[u8],
    function: &str,
    repository: RepositoryId,
    branch: BranchId,
    revision_number: u64,
    step_size: u64,
) -> (Hash, KeyType) {
    let boundary = revision_number
        .div_ceil(step_size)
        .saturating_mul(step_size);
    let mut digits = [0u8; 20];
    let key = hash_branch_function(
        salt,
        function,
        repository,
        branch,
        util::to_decimal_str(boundary, &mut digits),
    );
    (key, mutable_key_type(function))
}

/// The branch id derived from `name`: the first 16 bytes of the hash of `name` as given. The
/// name's mapping key lowercases the name, so `Main` and `main` share a mapping but derive
/// different ids.
#[lore_macro::test_pub]
fn fallback_id(name: &str) -> Context {
    let hash = Hash::hash_buffer(name.as_bytes());
    let data: [u8; 16] = hash.data()[0..16].try_into().unwrap();
    Context::from(data)
}

/// The `function` value of `branch` in the mutable store of `repository`, reporting an absent
/// value, or one that holds zero, as [`BranchNotFound`].
#[lore_macro::test_pub]
#[inline]
pub(crate) fn mutable_load(
    repository: Arc<RepositoryContext>,
    function: &str,
    branch: BranchId,
) -> impl Future<Output = Result<Hash, BranchError>> {
    load_record_key(repository, function, branch, |value, branch| {
        value.ok_or_else(|| {
            BranchError::from(BranchNotFound {
                branch: branch.to_string(),
            })
        })
    })
}

/// The `function` value of `branch` in the mutable store of `repository`: `None` where the key is
/// absent or holds zero, read from the store's answer, so an absence builds no [`BranchError`].
#[inline]
pub fn mutable_value(
    repository: Arc<RepositoryContext>,
    function: &str,
    branch: BranchId,
) -> impl Future<Output = Result<Option<Hash>, BranchError>> {
    load_record_key(repository, function, branch, |value, _| Ok(value))
}

/// What `answer` makes of the record `id` and its `function` value in the mutable store of
/// `repository`: the value, or `None` where the key is absent or holds zero, read from the store's
/// answer, so the store's absence reaches `answer` as `None`.
///
/// `answer` captures nothing at its callers, so it adds nothing to the future.
pub(crate) async fn load_record_key<T, E: record::RecordError>(
    repository: Arc<RepositoryContext>,
    function: &str,
    id: Context,
    answer: impl FnOnce(Option<Hash>, Context) -> Result<T, E>,
) -> Result<T, E> {
    let repository_id = repository.id;
    let (key, key_type) = mutable_key(repository.salt(), function, repository_id, id);
    let value = match repository
        .read_mutable_store()
        .load(repository_id, key, key_type)
        .await
    {
        Ok(value) if value.is_zero() => None,
        Ok(value) => {
            lore_trace!("Load {function} of {id} repository {repository_id}: {value}");
            Some(value)
        }
        Err(err) if err.is_address_not_found() || err.is_payload_not_found() => None,
        Err(err) => {
            return Err(err).forward::<E>("Failed to load data from mutable store");
        }
    };
    answer(value, id)
}

async fn mutable_store(
    repository: Arc<RepositoryContext>,
    function: &str,
    branch: BranchId,
    value: Hash,
) -> Result<(), BranchError> {
    let (key, key_type) = mutable_key(repository.salt(), function, repository.id, branch);
    lore_trace!(
        "Store {function} = {value} for branch {branch} repository {}",
        repository.id
    );
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| BranchError::from(WriteRequired))?;
    handle
        .store(repository.id, key, value, key_type)
        .await
        .forward::<BranchError>("Failed to store data in mutable store")
}

pub async fn mutable_delete(
    repository: Arc<RepositoryContext>,
    function: &str,
    branch: BranchId,
) -> Result<(), BranchError> {
    let (key, key_type) = mutable_key(repository.salt(), function, repository.id, branch);
    lore_debug!(
        "Delete {function} for branch {branch} repository {}",
        repository.id
    );
    let handle = repository
        .try_write_mutable_store()
        .ok_or_else(|| BranchError::from(WriteRequired))?;
    handle
        .store(repository.id, key, Hash::default(), key_type)
        .await
        .forward::<BranchError>("Failed to delete data from mutable store")
}

/// Swaps the `function` value of `branch` from `expect` to `value`, answering the value it held.
#[inline]
pub fn mutable_try_store(
    repository: Arc<RepositoryContext>,
    function: &str,
    branch: BranchId,
    expect: Hash,
    value: Hash,
) -> impl Future<Output = Result<Hash, BranchError>> + use<> {
    let (key, key_type) = mutable_key(repository.salt(), function, repository.id, branch);
    lore_debug!("Store {function} = {value} for branch {branch}");
    record::swap_key(repository, key, key_type, expect, value)
}

/// Claims `name` for branch `id` with a compare-and-swap of the name's mapping from `expected`,
/// the value the caller read: zero for an absent mapping or an archived name. The claim succeeds
/// when the mapping holds `expected` or already names `id`. A mapping that holds anything else is
/// left as it is, and the claim fails with [`BranchAlreadyExists`]. A zero `id` fails with
/// [`InvalidArguments`].
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn claim_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    expected: Context,
    id: BranchId,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        let held = swap_claim(repository, name, expected, id)?
            .await?
            .to_context();
        if held == expected || held == id {
            return Ok(());
        }
        lore_debug!("Name {name} maps to {held}, not {expected} or {id}, so it stays unchanged");
        Err(BranchError::from(BranchAlreadyExists {
            branch: name.to_string(),
        }))
    }
}

/// The swap of the mapping of `name` from `expected` to `id`, which answers the value the mapping
/// held, zero for none. A zero `id` fails with [`InvalidArguments`] before the swap starts. A plain
/// `fn` answering the swap's own future, so a caller awaiting it holds its arguments once.
fn swap_claim(
    repository: Arc<RepositoryContext>,
    name: &str,
    expected: Context,
    id: BranchId,
) -> Result<impl Future<Output = Result<Hash, BranchError>> + use<>, BranchError> {
    if id.is_zero() {
        return Err(BranchError::from(InvalidArguments {
            reason: format!("the branch id claiming the name {name} is zero"),
        }));
    }
    Ok(record::swap_mapping::<Branches>(
        repository,
        name,
        Hash::from_context(expected),
        Hash::from_context(id),
    ))
}

/// Releases `name` from branch `expected` with a compare-and-swap of the name's mapping to zero. A
/// mapping that names another branch, or none, is left as it is, and the release fails with
/// [`BranchNotFound`], as it does for a zero `expected`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn release_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    expected: BranchId,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        if !expected.is_zero() {
            let held = record::swap_mapping::<Branches>(
                repository,
                name,
                Hash::from_context(expected),
                Hash::default(),
            )
            .await?;
            if held == Hash::from_context(expected) {
                return Ok(());
            }
            lore_debug!(
                "Name {name} maps to {}, not {expected}, so it stays unchanged",
                held.to_context()
            );
        }
        Err(BranchError::from(BranchNotFound {
            branch: name.to_string(),
        }))
    }
}

/// Claims `name` for `branch` unless another branch holds it, answering whether the name maps to
/// `branch`. A mapping that names another branch with metadata is left as it is, as is one another
/// writer changes between the read and the claim, other than to `branch`, and both answer `false`.
/// A mapping to an id without metadata is stale, and the claim replaces it. A read that fails
/// other than as not found fails.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn claim_name_unless_held(
    repository: Arc<RepositoryContext>,
    name: &str,
    branch: BranchId,
) -> impl Future<Output = Result<bool, BranchError>> {
    async move {
        let claimed = match unclaimed_name_mapping(repository.clone(), name, branch).await {
            Ok(expected) => claim_name(repository, name, expected, branch).await,
            Err(err) => Err(err),
        };
        match claimed {
            Ok(()) => Ok(true),
            Err(err) if err.is_branch_already_exists() => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// The id `name` maps to: `name` itself when it parses as a non-zero id, else the mapping in the
/// local store, then the remote's, then the id derived from `name` when the local store holds a
/// latest revision for it and no metadata that says it is archived or names it otherwise. A failed
/// read of the local mapping fails the lookup without asking the remote. A remote that refuses the
/// caller fails it too, as do a cancel of the call and a failed read of the derived id's latest,
/// metadata key or metadata blob, and a name found nowhere answers `BranchNotFound`. A mapping
/// found at the remote, or a derived one, is cached as `load_name_to_id_unmapped` describes.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn load_name_to_id(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
) -> impl Future<Output = Result<Context, BranchError>> {
    futures::FutureExt::map(load_name_to_id_located(repository, name), |found| {
        found.map(|(id, _from_remote)| id)
    })
}

/// The id `name` maps to, as [`load_name_to_id`] looks it up, `None` where it finds no branch. A
/// lookup that fails otherwise fails.
///
/// Returns the lookup's future with its answer mapped, without a future of its own.
pub(crate) fn find_name_id(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<Option<Context>, BranchError>> {
    futures::FutureExt::map(load_name_to_id(repository, name), |found| {
        absent_unless(
            found,
            |err: &BranchError| !err.is_branch_not_found(),
            "looking up the branch name",
        )
    })
}

/// The id `name` maps to, as [`load_name_to_id`] looks it up, and whether the remote's mapping
/// answered it rather than the name itself, the local store's mapping or the derived id.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn load_name_to_id_located(
    repository: Arc<RepositoryContext>,
    name: impl AsRef<str>,
) -> impl Future<Output = Result<(Context, bool), BranchError>> {
    async move {
        if let Ok(id) = Context::from_str(name.as_ref())
            && !id.is_zero()
        {
            return Ok((id, false));
        }

        if let Some(held) = local_mapped_id(repository.clone(), name.as_ref()).await? {
            return Ok((held, false));
        }

        load_name_to_id_unmapped(repository, name.as_ref()).await
    }
}

/// The id `name` maps to where the local store holds no mapping for it: the remote's mapping, then
/// the id derived from `name` when the local store holds a latest revision for it and no metadata
/// that says it is archived or names it otherwise. A remote that refuses the caller fails the
/// lookup, as do a cancel of the call and a failed read of the derived id's latest, metadata key or
/// metadata blob, and a name found at neither answers `BranchNotFound`.
///
/// A mapping found at the remote, or a derived one, is cached in the local store with a claim from
/// none, so a mapping another writer made after the caller's read stays. The remote's mapping is
/// claimed only after the remote's metadata of its branch is cached ([`cache_remote_metadata`]). A
/// failed write is ignored.
///
/// Of the remote's record it keeps only the id and metadata across its awaits, and of the
/// fallback's answer only the id. Answers with the id whether the remote's mapping answered it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn load_name_to_id_unmapped(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<(Context, bool), BranchError>> {
    async move {
        if let Some(remote) = absent_unless_refused::<_, _, BranchError>(
            repository.remote_unless_cancelled().await,
            "connecting to the remote",
        )? && let Some(revision_service) = absent_unless_refused::<_, _, BranchError>(
            remote.revision_unless_cancelled(repository.id).await,
            "connecting to the remote revision service",
        )? && let Some((branch, metadata)) = absent_unless_refused::<_, _, BranchError>(
            revision_service
                .branch_query(None, Some(name))
                .await
                .map(|record| (record.id, record.metadata)),
            "querying the remote for the branch name",
        )? && !branch.is_zero()
        {
            if cache_remote_metadata(repository.clone(), branch, metadata)
                .await
                .is_ok()
            {
                let _ = claim_name(repository.clone(), name, Context::default(), branch).await;
            }
            return Ok((branch, true));
        }

        if let Some(id) = live_fallback_id(repository.clone(), name).await? {
            let _ = claim_name(repository.clone(), name, Context::default(), id).await;
            return Ok((id, false));
        }

        Err(BranchError::from(BranchNotFound {
            branch: name.to_string(),
        }))
    }
}

/// Looks `name`, the name of `branch`, up as [`load_name_to_id`] does, which caches in the local
/// store a mapping only the remote holds, with the remote's metadata: a live branch the local store
/// hadn't mapped then lists locally, as a lookup by its name leaves it, and an archived one, which
/// the remote maps no name to, stays archived. A lookup that fails or finds another branch is
/// logged and changes nothing else.
pub(crate) async fn cache_name_mapping(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
) {
    match load_name_to_id(repository, name).await {
        Ok(held) if held == branch => {}
        Ok(held) => lore_debug!("Branch name {name} maps to {held}, not {branch}"),
        Err(err) => lore_debug!("Failed to look up the name {name} of branch {branch}: {err}"),
    }
}

/// The id derived from `name`, where the local store holds a latest revision for that id and no
/// metadata of the id that says the branch has left `name` ([`leaves_name`]). An archive keeps a
/// branch's latest and metadata and removes only its name's mapping, and a restore under another
/// name keeps the id, so only the metadata tells whether the branch still holds `name`. A branch
/// without a metadata key, or whose blob the local store doesn't hold, reads as live, as does one
/// an older version archived, whose metadata doesn't say so.
///
/// A failed read of the latest, the metadata key or the blob fails: unread metadata can't tell
/// whether the branch holds `name`.
///
/// The blob is read from the local store alone ([`local_metadata_blob`]), and only that read is
/// boxed: a cold path that only a legacy derived id with a latest and a metadata key takes. Inline,
/// it would make every future awaiting a name lookup as large as the read's.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn live_fallback_id(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<Option<BranchId>, BranchError>> + '_ {
    let id = fallback_id(name);
    async move {
        if id.is_zero()
            || mutable_value(repository.clone(), LATEST, id)
                .await?
                .is_none()
        {
            return Ok(None);
        }
        let Some(metadata_hash) = mutable_value(repository.clone(), METADATA, id).await? else {
            return Ok(Some(id));
        };
        let metadata = Box::pin(local_metadata_blob(repository, metadata_hash)).await?;
        Ok(match metadata {
            Some(metadata) if leaves_name(&metadata, name) => None,
            _ => Some(id),
        })
    }
}

/// Whether `metadata`, the metadata of the id derived from `name`, says the branch has left `name`:
/// it is archived ([`is_archived`]), or it names the branch otherwise, as a restore under another
/// name leaves it, compared regardless of case, as the name's mapping key is ([`fold_eq`]).
/// Metadata without a name says neither.
fn leaves_name(metadata: &Metadata, name: &str) -> bool {
    is_archived(metadata) || branch::name(metadata).is_ok_and(|held| !fold_eq(held, name))
}

/// The branch a name names in the local store, by its mapping or by the id derived from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedBranch {
    /// The name's mapping holds the id.
    Mapped(BranchId),
    /// The name has no mapping, or an entry holding zero that an older version wrote, and the id
    /// derived from the name has a latest revision and no metadata that says it is archived or
    /// names it otherwise.
    Derived(BranchId),
}

impl NamedBranch {
    /// The branch the name names.
    pub fn branch(self) -> BranchId {
        match self {
            Self::Mapped(id) | Self::Derived(id) => id,
        }
    }

    /// The value the name's mapping holds, zero for a derived id: the `expected` value of a
    /// [`claim_name`] of the name.
    pub fn mapping(self) -> Context {
        match self {
            Self::Mapped(id) => id,
            Self::Derived(_) => Context::default(),
        }
    }
}

/// Looks up the branch `name` names in the local store alone, writing nothing: the id the name's
/// mapping holds or, for a name with no mapping (an archived name included), the id derived from
/// the name when that id has a latest revision and no metadata that says it is archived or names
/// it otherwise. `None` when neither names a branch. A failed read is an error, not `None`.
pub async fn lookup_name_local_unwritten(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> Result<Option<NamedBranch>, BranchError> {
    if let Some(held) = local_mapped_id(repository.clone(), name).await? {
        return Ok(Some(NamedBranch::Mapped(held)));
    }
    Ok(live_fallback_id(repository, name)
        .await?
        .map(NamedBranch::Derived))
}

/// The value a claim of `name` for `claimant` swaps from, as the name's mapping holds it in the
/// local store alone, zero for none ([`lookup_name_local_unwritten`]). The name is held where its
/// mapping, or for a name without one the id derived from it, names a branch other than
/// `claimant` that has a metadata key, whatever its metadata says, and is stale where that branch
/// has none. `claimant` is zero for a branch with a new id.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// [`BranchAlreadyExists`] naming `name` where another branch holds it, and a failed read.
#[allow(clippy::manual_async_fn)]
pub fn local_claim_expected(
    repository: Arc<RepositoryContext>,
    name: &str,
    claimant: BranchId,
) -> impl Future<Output = Result<Context, BranchError>> {
    async move {
        let Some(named) = lookup_name_local_unwritten(repository.clone(), name).await? else {
            return Ok(Context::default());
        };
        if named.branch() != claimant
            && mutable_value(repository, METADATA, named.branch())
                .await?
                .is_some()
        {
            return Err(BranchError::from(BranchAlreadyExists {
                branch: name.to_string(),
            }));
        }
        Ok(named.mapping())
    }
}

/// The value the mapping of `name` holds in the local store, zero for none. A read that fails other
/// than as not found fails.
///
/// Returns the read's future, without a future of its own.
fn local_name_mapping(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<Context, BranchError>> {
    record::name_mapping::<Branches>(repository, name)
}

/// The id the mapping of `name` holds in the local store, `None` for a name without one. A read
/// that fails other than as not found fails.
///
/// Returns the read's future with its answer mapped, without a future of its own.
fn local_mapped_id(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<Option<Context>, BranchError>> {
    futures::FutureExt::map(local_name_mapping(repository, name), |held| {
        held.map(|held| (!held.is_zero()).then_some(held))
    })
}

/// Strict local-only name-to-ID lookup. Checks only the mutable store for the
/// name-to-ID mapping. No remote query, no `fallback_id` derivation. A name without a mapping
/// fails with [`BranchNotFound`].
///
/// Returns the read's future with its answer mapped, without a future of its own.
pub fn load_name_to_id_local(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> impl Future<Output = Result<Context, BranchError>> {
    futures::FutureExt::map(local_mapped_id(repository, name), move |held| {
        held?.ok_or_else(|| {
            BranchError::from(BranchNotFound {
                branch: name.to_string(),
            })
        })
    })
}

/// The remote's answers to branch queries, by repository and branch, kept for a call that arms
/// them ([`crate::interface::ExecutionContext::keep_remote_branches`]).
pub(crate) type RemoteBranches = parking_lot::Mutex<
    HashMap<
        (RepositoryId, BranchId),
        Arc<tokio::sync::OnceCell<Result<BranchStatus, BranchError>>>,
    >,
>;

/// `branch` of `repository` on the remote, answered once per call that keeps the remote's answers.
/// A transient failure isn't kept, so the next asker asks again.
pub async fn load_remote(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<BranchStatus, BranchError> {
    let Some(kept) = try_execution_context().and_then(|context| context.remote_branches()) else {
        return query_remote(remote, repository, branch).await;
    };
    let key = (repository, branch);
    let cell = kept.lock().entry(key).or_default().clone();
    let answer = cell
        .get_or_init(|| Box::pin(query_remote(remote, repository, branch)))
        .await
        .clone();
    if answer
        .as_ref()
        .is_err_and(|err| !err.is_branch_not_found() && !is_refusal(err))
    {
        kept.lock().remove(&key);
    }
    answer
}

/// Drops the answer the call keeps for `branch` of `repository`, after the call changed it.
pub(crate) fn forget_remote(repository: RepositoryId, branch: BranchId) {
    if let Some(kept) = try_execution_context().and_then(|context| context.remote_branches()) {
        kept.lock().remove(&(repository, branch));
    }
}

async fn query_remote(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<BranchStatus, BranchError> {
    let revision = remote
        .revision_unless_cancelled(repository)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?;
    let response = revision
        .branch_query(Some(branch), None)
        .await
        .map_matched_err("Failed to get information from remote", |m| match m {
            MatchedProtocolError::NotFound(_) => BranchError::from(BranchNotFound {
                branch: branch.to_string(),
            }),
            other => other.forward::<BranchError>("Failed to get information from remote"),
        })?;
    Ok(BranchStatus {
        id: branch,
        latest: response.latest,
        metadata: response.metadata,
        local: false,
        deleted: response.deleted,
    })
}

/// The latest revision of `branch` on the remote, `None` where the remote lacks it. Unlike
/// [`load_remote_latest`], a failed query is returned rather than read as a missing branch.
pub async fn remote_latest_if_present(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<Option<Hash>, BranchError> {
    match load_remote(remote, repository, branch).await {
        Ok(status) => Ok(Some(status.latest)),
        Err(err) if err.is_branch_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// What the remote answered for a branch's latest revision.
#[lore_macro::test_pub]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RemoteLatest {
    /// The remote latest revision, `None` where the branch isn't on the remote or the query failed.
    pub latest: Option<Hash>,
    /// The repository has a remote and the command isn't offline.
    pub configured: bool,
    /// The connection to the remote succeeded.
    pub connected: bool,
    /// The remote answered the query, which proves the caller may read the repository.
    pub authorized: bool,
    /// No valid login reached the remote, at the connect or at the query.
    pub unauthenticated: bool,
}

/// The remote's latest revision for a branch. A failure to reach the remote or to query it is
/// reported in the returned [`RemoteLatest`], so a remote that can't answer never fails a local
/// read; transport connect timeouts bound the wait. A branch query that ends `Cancelled` fails it
/// with `Cancelled`.
#[lore_macro::test_pub]
pub(crate) async fn resolve_remote_latest(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<RemoteLatest, Traced<Cancelled>> {
    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(err) if err.is_no_remote() => return Ok(RemoteLatest::default()),
        Err(err) => {
            lore_debug!("Remote connection failed: {err}");
            return Ok(RemoteLatest {
                configured: true,
                unauthenticated: err.is_not_authenticated(),
                ..RemoteLatest::default()
            });
        }
    };

    let (latest, authorized, unauthenticated) =
        match load_remote(remote, repository.id, branch).await {
            Ok(status) => (Some(status.latest), true, false),
            Err(err) if err.is_branch_not_found() => (None, true, false),
            Err(err) if err.is_cancelled() => {
                return Err(Cancelled.chain_err_from(err, "querying the remote branch"));
            }
            Err(err) => {
                lore_debug!("Remote branch query failed: {err}");
                (None, false, err.is_not_authenticated())
            }
        };
    Ok(RemoteLatest {
        latest,
        configured: true,
        connected: true,
        authorized,
        unauthenticated,
    })
}

/// The latest revision of `branch` in the local store, or zero where the branch has metadata but no
/// latest. A read that fails, a refusal of the caller and a cancel of the call among them, fails,
/// but a value the local store lacks and the remote doesn't answer for reads as absent.
pub async fn load_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Hash, BranchError> {
    if branch.is_zero() {
        return Ok(Hash::default());
    }
    match mutable_load(repository.clone(), LATEST, branch).await {
        Ok(head) => Ok(head),
        Err(err) if err.is_branch_not_found() => {
            // In case no revision is yet pushed return a zero hash
            match metadata_hash(repository, branch).await {
                Ok(_metadata) => Ok(Hash::default()),
                Err(failed) if is_absent(&failed) => Err(err),
                Err(failed) => Err(failed),
            }
        }
        Err(err) => Err(err),
    }
}

/// Reads the latest revision of `branch` from the mutable store alone, reporting an absent value
/// as `BranchNotFound` even for a branch that exists.
pub fn load_latest_local(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Hash, BranchError>> {
    mutable_load(repository, LATEST, branch)
}

pub async fn load_latest_divergent(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<bool, BranchError> {
    if branch.is_zero() {
        return Ok(false);
    }
    Ok(mutable_value(repository, LATEST_STATUS, branch)
        .await?
        .is_some())
}

/// The last synchronized revision stored for `branch`, without the branch point [`load_last_sync`]
/// answers where none is stored. Zero where none is stored or it cannot be read.
pub async fn load_stored_last_sync(repository: Arc<RepositoryContext>, branch: BranchId) -> Hash {
    mutable_load(repository, LAST_SYNC, branch)
        .await
        .unwrap_or_default()
}

pub async fn load_last_sync(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Hash, BranchError> {
    if let Ok(revision) = mutable_load(repository.clone(), LAST_SYNC, branch).await {
        return Ok(revision);
    }

    if let Ok(metadata) = metadata_local(repository.clone(), branch).await
        && let Ok(branch_metadata) = branch_metadata(repository.clone(), branch, &metadata).await
        && let Some(parent) = branch_metadata.branch_point()
    {
        Ok(parent.revision)
    } else {
        Err(BranchError::from(BranchNotFound {
            branch: branch.to_string(),
        }))
    }
}

/// The latest revision of `branch` on the remote. A failed branch query, other than a refusal or a
/// cancel of the call, is reported as [`BranchNotFound`].
pub async fn load_remote_latest(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<Hash, BranchError> {
    remote
        .revision_unless_cancelled(repository)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?
        .branch_query(Some(branch), None)
        .await
        .map(|response| response.latest)
        .map_err(|err| {
            remote_lookup_failure(err, &branch.to_string(), "querying the remote branch")
        })
}

/// The latest revision of `branch` on the remote where it holds the branch, even where the local
/// history is ahead of it, and the local latest otherwise. Zero where neither holds the branch.
/// The remote's refusal of the caller is returned rather than read as no branch.
pub async fn load_latest_preferring_remote(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Hash, BranchError> {
    if let Some(remote) = absent_unless_refused::<_, _, BranchError>(
        repository.remote().await,
        "connecting to the remote",
    )? && let Some(status) = absent_unless_refused::<_, _, BranchError>(
        load_remote(remote, repository.id, branch).await,
        "loading the remote branch latest",
    )? {
        return Ok(status.latest);
    }
    Ok(load_latest_local(repository.clone(), branch)
        .await
        .unwrap_or_default())
}

/// Whether a branch's local latest is known to be on the remote's history line for the branch: the
/// remote latest, or a revision the remote latest reaches along first parents.
#[derive(PartialEq)]
pub enum BranchLatestStatus {
    /// The local latest isn't known to be on the remote's history line for the branch, as after a
    /// commit the remote doesn't have yet.
    Divergent,
    /// The local latest is known to be on the remote's history line for the branch.
    Convergent,
}

/// Advance a branch's local latest pointer from `previous` to `latest`.
///
/// The pointer write is a compare-and-swap against `previous`: when the stored
/// tip is anything else the branch advanced under the caller and
/// [`BranchError::BranchAdvanced`] is returned having written nothing. Creating
/// a branch passes `Hash::default()`. A caller deliberately overwriting a tip it
/// has not tracked reads it with [`load_latest`] and passes that.
///
/// On a client, the latest status is then stored: `latest` where `status` is
/// divergent, and where it is convergent the status is cleared with a
/// compare-and-swap from `previous`, so a status another writer stores for its
/// own latest after the pointer write stays. The latest history is then stored;
/// a failure to store it is logged as a warning and does not fail the call.
pub async fn store_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    previous: Hash,
    latest: Hash,
    status: BranchLatestStatus,
) -> Result<(), BranchError> {
    let stored = mutable_try_store(repository.clone(), LATEST, branch, previous, latest).await?;
    if stored != previous {
        lore_debug!(
            "Branch {branch} advanced to {stored} while storing latest {latest} (expected {previous})"
        );
        return Err(BranchAdvanced::SYNC.into());
    }

    // Server does not store latest status or history
    if execution_context().is_server() {
        return Ok(());
    }

    let _ = match status {
        BranchLatestStatus::Divergent => {
            mutable_store(repository.clone(), LATEST_STATUS, branch, latest).await
        }
        BranchLatestStatus::Convergent => {
            clear_divergent_status(repository.clone(), branch, previous).await
        }
    };
    if let Err(err) = store_latest_history(repository.clone(), branch, latest).await {
        lore_warn!(
            "Failed to store the latest history of branch {branch} of repository {} at {latest}: {err}",
            repository.id
        );
    }
    Ok(())
}

pub async fn store_last_sync(repository: Arc<RepositoryContext>, branch: BranchId, revision: Hash) {
    let _ = mutable_store(repository, LAST_SYNC, branch, revision).await;
}

/// Swaps the stored last synchronized revision of `branch` from `expected` to `revision`, an
/// absent one holding zero. Answers whether it held `expected`.
pub async fn swap_last_sync(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    expected: Hash,
    revision: Hash,
) -> Result<bool, BranchError> {
    mutable_try_store(repository, LAST_SYNC, branch, expected, revision)
        .await
        .map(|held| held == expected)
}

/// Stores `latest`, a revision on the history the remote holds for `branch`, as the branch's local
/// latest in place of `previous`, convergent, and as its last synchronized revision: what a sync, a
/// clone and a push record once the remote answers for a revision.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn store_synced_latest(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    previous: Hash,
    latest: Hash,
) -> impl Future<Output = Result<(), BranchError>> + '_ {
    async move {
        store_latest(
            repository.clone(),
            branch,
            previous,
            latest,
            BranchLatestStatus::Convergent,
        )
        .await?;
        store_last_sync(repository.clone(), branch, latest).await;
        Ok(())
    }
}

/// Whether `latest` is `revision` or on its history, so `revision` holds every revision `latest`
/// holds ([`find::try_is_on_recent_history`]). A walk that cannot decide answers `false`, a cancel
/// of the call included.
pub fn is_on_history_of(
    repository: &Arc<RepositoryContext>,
    latest: Hash,
    revision: Hash,
) -> impl Future<Output = bool> + '_ {
    futures::FutureExt::map(
        is_on_history_unless_cancelled(repository, latest, revision),
        |on_history| on_history.unwrap_or(false),
    )
}

/// Whether `latest` is `revision` or on its history, so `revision` holds every revision `latest`
/// holds ([`find::try_is_on_recent_history`]). A walk that cannot decide answers `false`. A cancel
/// of the call that stops the walk fails it with `Cancelled`, so that the cancel is not read as an
/// answer.
pub(crate) async fn is_on_history_unless_cancelled(
    repository: &Arc<RepositoryContext>,
    latest: Hash,
    revision: Hash,
) -> Result<bool, BranchError> {
    if latest == revision {
        return Ok(true);
    }
    match find::try_is_on_recent_history(repository, revision, latest).await {
        Ok(on_history) => Ok(on_history),
        Err(err) if err.is_cancelled() => {
            Err(err).forward::<BranchError>("walking the history of a revision")
        }
        Err(err) => {
            lore_debug!("{latest} not found on the history of {revision}: {err}");
            Ok(false)
        }
    }
}

/// Records `revision`, a revision the remote holds on `branch`, as the branch's local latest in
/// sync with the remote ([`store_synced_latest`]) over `latest`, the local latest the caller read,
/// where `latest` is on its history ([`is_on_history_of`]), so the record drops nothing `latest`
/// holds. Answers whether it recorded `revision`. A local latest another command moves meanwhile
/// stays.
pub async fn advance_latest(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    latest: Hash,
    revision: Hash,
) -> Result<bool, BranchError> {
    if !is_on_history_of(repository, latest, revision).await {
        return Ok(false);
    }
    match store_synced_latest(repository, branch, latest, revision).await {
        Ok(()) => Ok(true),
        Err(err) if err.is_branch_advanced() => {
            lore_debug!("Not recording {revision} as the latest of {branch}, it moved on");
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// Clears the divergent latest status of `branch` with a compare-and-swap from `latest`, the local
/// latest the caller read, so a status another writer stores for its own latest after that read
/// stays.
pub fn clear_divergent_status(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    latest: Hash,
) -> impl Future<Output = Result<(), BranchError>> + use<> {
    mutable_try_store(repository, LATEST_STATUS, branch, latest, Hash::default())
        .map(|stored| stored.map(drop))
}

/// Records `branch`, whose local latest the caller read as `latest`, the remote latest, in sync
/// with the remote: stores `latest` as its last synchronized revision and, where its latest status
/// is `divergent`, clears the status ([`clear_divergent_status`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn record_in_sync(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    latest: Hash,
    divergent: bool,
) -> impl Future<Output = Result<(), BranchError>> + '_ {
    async move {
        store_last_sync(repository.clone(), branch, latest).await;
        if divergent {
            clear_divergent_status(repository.clone(), branch, latest).await?;
        }
        Ok(())
    }
}

pub async fn load_latest_history(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    hash: Option<Hash>,
) -> Result<BranchLatestHistory, BranchError> {
    let hash = if let Some(hash) = hash {
        hash
    } else {
        mutable_load(repository.clone(), LATEST_HISTORY, branch).await?
    };

    BranchLatestHistory::read_from_immutable(
        repository.clone(),
        Address::zero_context_hash(hash),
        read_options_from_repository(&repository).no_remote(),
    )
    .await
    .forward::<BranchError>("Failed to load branch latest history")
}

pub async fn store_latest_history(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    new_latest: Hash,
) -> Result<(), BranchError> {
    // Server does not store latest history
    if execution_context().is_server() || new_latest.is_zero() {
        return Ok(());
    }

    // TODO(mjansson): Only record head pointer jumps, i.e force push operations. Otherwise
    //                 the revision list is already the head pointer list
    let old_history_latest = mutable_load(repository.clone(), LATEST_HISTORY, branch)
        .await
        .unwrap_or(Hash::default());

    // A LATEST is stored on commit and push, so this prevents adjacent duplicates in the history chain
    let old_history_latest_entry = BranchLatestHistory::read_from_immutable(
        repository.clone(),
        Address::zero_context_hash(old_history_latest),
        read_options_from_repository(&repository).no_remote(),
    )
    .await
    .unwrap_or_default();

    if old_history_latest_entry.revision == new_latest {
        return Ok(());
    }

    let entry = BranchLatestHistory {
        revision: new_latest,
        previous: old_history_latest,
    };

    let address = entry
        .write_to_immutable(
            repository.clone(),
            Context::default(),
            immutable::write_options_from_repository(repository.clone()).no_remote_write(),
        )
        .await
        .forward::<BranchError>("Failed to write branch latest history")?;

    mutable_store(repository, LATEST_HISTORY, branch, address.hash).await
}

/// The metadata hash of `branch`, as [`load_local_or_remote`] reads it.
pub fn metadata_hash(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Hash, BranchError>> {
    futures::FutureExt::map(
        load_local_or_remote(repository, BranchValue::Metadata, branch),
        |read| read.map(|(hash, _local)| hash),
    )
}

/// A value of a branch [`load_local_or_remote`] reads: one byte, so a future reading it holds no
/// key name or function pointer across its awaits.
#[derive(Clone, Copy)]
enum BranchValue {
    Metadata,
    Latest,
}

impl BranchValue {
    /// The function of the value's key in the mutable store.
    fn function(self) -> &'static str {
        match self {
            Self::Metadata => METADATA,
            Self::Latest => LATEST,
        }
    }

    /// The value in the remote's status of the branch.
    fn remote(self, status: &BranchStatus) -> Hash {
        match self {
            Self::Metadata => status.metadata,
            Self::Latest => status.latest,
        }
    }
}

/// The `value` of `branch` in the local store and `true`, or where the local store holds none it
/// can read, the non-zero value the remote's status of the branch holds and `false`. Only a
/// refusal by the remote and a cancel of the call fail in place of the local read: no remote, one
/// that can't be reached, and one without the value answer the local read's error.
async fn load_local_or_remote(
    repository: Arc<RepositoryContext>,
    value: BranchValue,
    branch: BranchId,
) -> Result<(Hash, bool), BranchError> {
    let result = mutable_load(repository.clone(), value.function(), branch).await;
    if let Ok(local) = result {
        return Ok((local, true));
    }

    if let Some(remote) = absent_unless_refused::<_, _, BranchError>(
        repository.remote_unless_cancelled().await,
        "connecting to the remote",
    )? && let Some(status) = absent_unless_refused::<_, _, BranchError>(
        load_remote(remote, repository.id, branch).await,
        "loading the remote branch",
    )? && !value.remote(&status).is_zero()
    {
        return Ok((value.remote(&status), false));
    }

    result.map(|local| (local, true))
}

/// Stores `hash` as the metadata hash of `branch` in the local mutable store, over whatever the key
/// holds. Tests only: every other metadata write is a compare-and-swap.
#[lore_macro::test_pub]
#[allow(dead_code)]
async fn mutable_store_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    hash: Hash,
) -> Result<(), BranchError> {
    mutable_store(repository, METADATA, branch, hash).await
}

#[derive(Debug, Clone, Default)]
pub struct BranchStatus {
    /// Branch ID
    pub id: BranchId,
    /// Latest revision
    pub latest: Hash,
    /// Metadata hash
    pub metadata: Hash,
    /// Flag indicating data was local
    pub local: bool,
    /// Flag indicating branch has been deleted (name→id mapping removed)
    pub deleted: bool,
}

/// Resolve either a ID or a name given as a string to a branch metadata hash.
///
/// Honors the global `--local` / `--remote` flags: with `--local` only the
/// local mutable store is consulted (no remote calls), with `--remote` only
/// the remote is consulted, and otherwise the default behavior of preferring
/// local with remote fallback applies.
pub async fn resolve(
    repository: Arc<RepositoryContext>,
    branch: &str,
) -> Result<BranchStatus, BranchError> {
    let context = execution_context();
    let globals = context.globals();
    if globals.remote() {
        return resolve_remote(repository, branch).await;
    }
    if globals.local() {
        return resolve_local(repository, branch).await;
    }
    resolve_default(repository, branch).await
}

/// [`resolve`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn resolve_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    branch: &'a str,
) -> impl Future<Output = Result<BranchStatus, BranchError>> + Send + 'a {
    resolve(repository, branch)
}

/// Strict local-only branch resolution. No remote calls at any step.
async fn resolve_local(
    repository: Arc<RepositoryContext>,
    branch: &str,
) -> Result<BranchStatus, BranchError> {
    // Track the name lookup result so `check_local_deleted` can reuse it
    // instead of looking up the same name again.
    let (id, name_lookup) = if let Ok(id) = Context::from_str(branch) {
        (id, None)
    } else {
        let id = load_name_to_id_local(repository.clone(), branch).await?;
        (id, Some((branch, id)))
    };

    let metadata = mutable_load(repository.clone(), METADATA, id)
        .await
        .forward::<BranchError>("loading branch metadata locally")?;
    let latest = mutable_load(repository.clone(), LATEST, id)
        .await
        .unwrap_or_default();
    let deleted = check_local_deleted(repository, id, metadata, name_lookup).await;
    Ok(BranchStatus {
        id,
        latest,
        metadata,
        local: true,
        deleted,
    })
}

/// Detects whether the local `name -> id` mapping still points at this
/// branch. An archive releases the mapping with a compare-and-swap to zero
/// ([`archive_record`]), which removes it, so a branch archived locally is
/// observable here as a mapping that names another branch, or none. Returns
/// `false` when the metadata can't be deserialized or has no name — defensive
/// defaults; the deleted bit is best-effort and reflects what we can prove.
///
/// `name_lookup` is an optional pre-computed `(name, id)` from a prior
/// `load_name_to_id_local` call — reused when the metadata's name matches,
/// to avoid hitting the mutable store twice for the same key.
async fn check_local_deleted(
    repository: Arc<RepositoryContext>,
    id: BranchId,
    metadata_hash: Hash,
    name_lookup: Option<(&str, BranchId)>,
) -> bool {
    let Ok(metadata) = load_metadata(repository.clone(), metadata_hash).await else {
        return false;
    };
    let Ok(branch_name) = name(&metadata) else {
        return false;
    };
    let mapped = match name_lookup {
        Some((cached_name, cached_id)) if cached_name == branch_name => cached_id,
        _ => match load_name_to_id_local(repository, branch_name).await {
            Ok(mapped) => mapped,
            Err(_) => return true,
        },
    };
    mapped != id
}

/// Strict remote-only branch resolution. Queries the remote by id when the
/// input parses as a `Context`, otherwise by name.
async fn resolve_remote(
    repository: Arc<RepositoryContext>,
    branch: &str,
) -> Result<BranchStatus, BranchError> {
    let remote = repository.remote_unless_cancelled().await.map_err(|err| {
        remote_lookup_failure(err, branch, "connecting to remote for branch lookup")
    })?;
    let service = remote
        .revision_unless_cancelled(repository.id)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?;
    let response = if let Ok(id) = Context::from_str(branch) {
        service.branch_query(Some(id), None).await
    } else {
        service.branch_query(None, Some(branch)).await
    };
    queried_status(response, branch)
}

/// `err`, the failure of a lookup of `branch` on the remote, with `context` on its trace, as the
/// lookup's failure. A refusal of the credentials and a cancel of the call pass on; any other
/// failure is `BranchNotFound`, as the branch is unknown without an answer of the remote.
#[lore_macro::test_pub]
fn remote_lookup_failure(err: ProtocolError, branch: &str, context: &str) -> BranchError {
    if refused_or_cancelled(&err) {
        return err.forward(context);
    }
    BranchError::BranchNotFound(
        BranchNotFound {
            branch: branch.to_string(),
        }
        .chain_err_from(err, context),
    )
}

/// The status of `branch` from the remote's `response` to a query for it. A branch the remote does
/// not hold is `BranchNotFound`, a refusal of the credentials and a cancel of the call pass on, and
/// any other failure is internal.
#[lore_macro::test_pub]
fn queried_status(
    response: Result<lore_transport::BranchQueryResponse, ProtocolError>,
    branch: &str,
) -> Result<BranchStatus, BranchError> {
    match response {
        Ok(response) => Ok(BranchStatus {
            id: response.id,
            latest: response.latest,
            metadata: response.metadata,
            local: false,
            deleted: response.deleted,
        }),
        Err(ProtocolError::NotFound(_)) => Err(BranchError::from(BranchNotFound {
            branch: branch.to_string(),
        })),
        Err(err) if refused_or_cancelled(&err) => Err(err.forward("querying branch on remote")),
        Err(err) => Err(BranchError::internal_with_context(
            err,
            "Failed to get information from remote",
        )),
    }
}

/// Default branch resolution: prefer local, fall back to remote. A name lookup that fails other
/// than as not found fails the resolution, as a refusal or a failed read of the name's mapping or
/// of the derived id's latest or metadata does ([`load_name_to_id`]). A cancel of the call fails it
/// too, the read of a branch's latest included.
///
/// `load_name_to_id` opportunistically writes the discovered name->id and
/// metadata mappings to the local mutable store via `try_write_mutable_store`;
/// in a read-only context (e.g. `branch info`) those writes silently no-op,
/// so the cache is only populated when the caller holds a write token
/// (clone, branch switch, branch create, push, sync). Resolution itself does
/// not request a write token — it inherits whatever the caller already has.
async fn resolve_default(
    repository: Arc<RepositoryContext>,
    branch: &str,
) -> Result<BranchStatus, BranchError> {
    let id = if let Ok(id) = Context::from_str(branch) {
        id
    } else if let Some(id) = find_name_id(repository.clone(), branch).await? {
        id
    } else {
        let remote = repository.remote_unless_cancelled().await.map_err(|err| {
            remote_lookup_failure(err, branch, "connecting to remote for branch lookup")
        })?;
        let response = remote
            .revision_unless_cancelled(repository.id)
            .await
            .forward::<BranchError>("Failed to connect to remote revision service")?
            .branch_query(None, Some(branch))
            .await;
        return queried_status(response, branch);
    };

    if let Some(metadata) = absent_unless_refused::<_, _, BranchError>(
        metadata_hash(repository.clone(), id).await,
        "loading the branch metadata hash",
    )? {
        let latest = absent_unless::<_, _, BranchError>(
            load_latest(repository.clone(), id).await,
            BranchError::is_cancelled,
            "loading the branch latest",
        )?
        .unwrap_or_default();
        let deleted = check_local_deleted(repository.clone(), id, metadata, None).await;
        return Ok(BranchStatus {
            id,
            latest,
            metadata,
            local: true,
            deleted,
        });
    }

    if let Some(remote) = absent_unless_refused::<_, _, BranchError>(
        repository.remote_unless_cancelled().await,
        "connecting to the remote",
    )? && let Some(status) = absent_unless_refused::<_, _, BranchError>(
        load_remote(remote, repository.id, id).await,
        "loading the remote branch",
    )? {
        return Ok(status);
    }

    Ok(BranchStatus {
        id,
        ..Default::default()
    })
}

/// The branch metadata blob `hash` names, read through `repository`. Where no remote is in reach, a
/// failed or corrupt local read fails with its own error in every context, and only a blob the
/// store doesn't hold is `AddressNotFound`.
///
/// Returns the read's future with the error mapped onto its output, without a future of its own.
#[inline]
pub fn load_metadata(
    repository: Arc<RepositoryContext>,
    hash: Hash,
) -> impl Future<Output = Result<Metadata, BranchError>> {
    futures::FutureExt::map(strict_metadata(repository, hash), |read| {
        read.forward::<BranchError>("Failed to deserialize branch metadata")
    })
}

/// The metadata blob `hash` names, a branch's or the repository's, as [`load_metadata`] reads it.
///
/// Returns the read's future, without a future of its own.
#[inline]
fn strict_metadata(
    repository: Arc<RepositoryContext>,
    hash: Hash,
) -> impl Future<Output = Result<Metadata, MetadataError>> {
    let options = immutable::read_options_from_repository(&repository)
        .with_cache()
        .with_strict_local();
    Metadata::deserialize_with(repository, hash, options)
}

/// The metadata of `branch`, read through `repository` from the local store alone: the value of its
/// metadata key, and the blob that value names. `None` where the key is absent or holds zero, as
/// after a create that lost its name claim, or names a blob the local store doesn't hold.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed or corrupt read.
#[allow(clippy::manual_async_fn)]
pub fn local_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Option<(Hash, Metadata)>, BranchError>> {
    async move {
        let Some(metadata_hash) = mutable_value(repository.clone(), METADATA, branch).await? else {
            return Ok(None);
        };
        Ok(local_metadata_blob(repository, metadata_hash)
            .await?
            .map(|metadata| (metadata_hash, metadata)))
    }
}

/// The branch metadata blob `metadata_hash`, read through `repository` from the local store alone.
/// `None` where the local store doesn't hold it.
///
/// Returns the read's future with the answer mapped onto its output, without a future of its own.
///
/// # Errors
///
/// A failed or corrupt read.
#[inline]
pub fn local_metadata_blob(
    repository: Arc<RepositoryContext>,
    metadata_hash: Hash,
) -> impl Future<Output = Result<Option<Metadata>, BranchError>> {
    let options = immutable::read_options_from_repository(&repository)
        .no_remote()
        .with_strict_local();
    futures::FutureExt::map(
        Metadata::deserialize_with(repository, metadata_hash, options),
        |read| match read {
            Ok(metadata) => Ok(Some(metadata)),
            Err(err) if err.is_address_not_found() => Ok(None),
            Err(err) => Err(err).forward::<BranchError>("reading the branch metadata"),
        },
    )
}

/// The metadata of `branch`, read locally, or on the remote where the instance holds none it can
/// read. Keeping the remote's metadata hash locally is best effort, a compare-and-swap from the
/// value the local read found, so a context that cannot write still reads the remote's metadata,
/// and metadata another writer stored locally since that read stays. The remote's refusal of the
/// caller, and a cancel of the call, are returned.
pub async fn metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Metadata, BranchError> {
    let (local_metadata, expected) =
        match load_local_or_remote(repository.clone(), BranchValue::Metadata, branch).await {
            Ok((hash, local)) => {
                let expected = if local { hash } else { Hash::default() };
                (load_metadata(repository.clone(), hash).await, expected)
            }
            Err(err) => (Err(err), Hash::default()),
        };
    match local_metadata {
        Err(err) if !refused_or_cancelled(&err) => {
            Box::pin(remote_metadata(repository, branch, expected, err)).await
        }
        local_metadata => local_metadata,
    }
}

/// [`metadata`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn metadata_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Metadata, BranchError>> + Send + 'static {
    metadata(repository, branch)
}

/// The remote's metadata of `branch`, for a [`metadata`] read whose local read failed with
/// `local`, which it answers where there is no remote or the remote doesn't hold the branch. It
/// keeps the remote's metadata hash in the local metadata key, best effort, with a
/// compare-and-swap from `expected`.
///
/// A cold path, which [`metadata`] boxes: it runs only where the local store holds no metadata of
/// the branch it can read. Inline, it would make every future awaiting a metadata read hold the
/// remote's round trip and `local`.
async fn remote_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    expected: Hash,
    local: BranchError,
) -> Result<Metadata, BranchError> {
    if let Some(remote) = absent_unless_refused::<_, _, BranchError>(
        repository.remote_unless_cancelled().await,
        "connecting to the remote",
    )? && let Some(status) = absent_unless_refused::<_, _, BranchError>(
        load_remote(remote, repository.id, branch).await,
        "loading the remote branch",
    )? {
        let _ = mutable_try_store(
            repository.clone(),
            METADATA,
            branch,
            expected,
            status.metadata,
        )
        .await;
        return load_metadata(repository, status.metadata).await;
    }

    Err(local)
}

pub async fn metadata_local(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Metadata, BranchError> {
    let hash = metadata_hash(repository.clone(), branch).await?;
    load_metadata(repository, hash).await
}

pub fn metadata_populate(
    metadata: &mut Metadata,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    stack: Vec<BranchPoint>,
) -> Result<(), BranchError> {
    metadata
        .set_binary(ID, branch.data())
        .forward::<BranchError>("Failed to populate branch ID metadata")?;
    metadata
        .set_string(NAME, name)
        .forward::<BranchError>("Failed to populate branch name metadata")?;
    metadata
        .set_string(CATEGORY, category)
        .forward::<BranchError>("Failed to populate branch category metadata")?;
    metadata
        .set_string(CREATOR, creator)
        .forward::<BranchError>("Failed to populate branch creator metadata")?;
    metadata
        .set_u64(CREATED, created)
        .forward::<BranchError>("Failed to populate branch created metadata")?;
    metadata
        .set_bool(PROTECT, false)
        .forward::<BranchError>("Failed to populate branch protect metadata")?;

    if !stack.is_empty() {
        metadata
            .set_binary(STACK, stack.as_bytes())
            .forward::<BranchError>("Failed to populate branch stack metadata")?;
    }

    // Compatibility with older clients not using the branch stack
    if let Some(parent) = stack.first() {
        let _ = metadata.set_context(PARENT_DEPRECATED, parent.branch);
        let _ = metadata.set_hash(BRANCH_POINT_DEPRECATED, parent.revision);
    }

    Ok(())
}

/// Backfill descriptive metadata fields (CATEGORY/CREATOR/CREATED) that are
/// missing from an existing branch metadata blob. Used by `branch::create`'s
/// restore paths to upgrade partial / legacy metadata so subsequent reads
/// observe a complete record.
fn patch_missing_metadata_fields(
    metadata: &mut Metadata,
    category: &str,
    creator: &str,
    created: u64,
) -> Result<(), BranchError> {
    if metadata.get_string(CATEGORY).is_err() {
        metadata
            .set_string(CATEGORY, category)
            .forward::<BranchError>("Failed to patch CATEGORY metadata")?;
    }
    if metadata.get_string(CREATOR).is_err() {
        metadata
            .set_string(CREATOR, creator)
            .forward::<BranchError>("Failed to patch CREATOR metadata")?;
    }
    if metadata.get_u64(CREATED).is_err() {
        metadata
            .set_u64(CREATED, created)
            .forward::<BranchError>("Failed to patch CREATED metadata")?;
    }
    Ok(())
}

pub async fn exist_local(repository: Arc<RepositoryContext>, branch: BranchId) -> bool {
    mutable_load(repository, METADATA, branch).await.is_ok()
}

pub async fn exist_remote(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> bool {
    load_remote(remote, repository, branch)
        .await
        .is_ok_and(|status| !status.metadata.is_zero())
}

pub fn default_category() -> &'static str {
    CATEGORY_DEFAULT
}

pub fn personal_category() -> &'static str {
    CATEGORY_PERSONAL
}

/// The id of the branch `metadata` describes.
pub fn id(metadata: &Metadata) -> Result<BranchId, BranchError> {
    metadata
        .get_binary(ID)
        .map(BranchId::from)
        .forward::<BranchError>("reading branch id from metadata")
}

pub fn name(metadata: &Metadata) -> Result<&str, BranchError> {
    metadata
        .get_string(NAME)
        .forward::<BranchError>("reading branch name from metadata")
}

/// The name of `branch`, or `None` where it cannot be read.
pub async fn read_name(repository: Arc<RepositoryContext>, branch: BranchId) -> Option<String> {
    let metadata = metadata(repository, branch).await.ok()?;
    name(&metadata).ok().map(str::to_owned)
}

/// The name of `branch` for a message, or its id where its name cannot be read.
pub async fn display_name(repository: Arc<RepositoryContext>, branch: BranchId) -> String {
    read_name(repository, branch)
        .await
        .unwrap_or_else(|| branch.to_string())
}

pub fn category(metadata: &Metadata) -> Result<&str, BranchError> {
    metadata
        .get_string(CATEGORY)
        .forward::<BranchError>("reading branch category from metadata")
}

pub fn stack(metadata: &Metadata) -> Vec<BranchPoint> {
    if let Ok(stack) = metadata.get_binary(STACK) {
        return stack_from_bytes(stack);
    }

    let parent = metadata.get_context(PARENT_DEPRECATED).unwrap_or_default();
    if parent.is_zero() {
        return vec![];
    }

    let branch_point = metadata
        .get_hash(BRANCH_POINT_DEPRECATED)
        .unwrap_or_default();

    vec![BranchPoint {
        branch: parent,
        revision: branch_point,
    }]
}

/// The stack of a branch created at `branch_point` on the branch `parent` describes:
/// `branch_point`, then the stack of `parent`.
pub fn child_stack(branch_point: BranchPoint, parent: &Metadata) -> Vec<BranchPoint> {
    let mut stack = stack(parent);
    stack.insert(0, branch_point);
    stack
}

#[allow(clippy::uninit_vec)]
fn stack_from_bytes(bytes: &[u8]) -> Vec<BranchPoint> {
    let count = bytes.len() / size_of::<BranchPoint>();
    let mut stack: Vec<BranchPoint> = Vec::with_capacity(count);

    // Safety: We have verified the input size as number of aligned elements,
    //         and always copy data to correctly initialize the elements in
    //         the target vector. Never writes outside of vec boundaries as
    //         number of elements is used to calculate the size to copy.
    unsafe {
        stack.set_len(count);
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            stack.as_mut_ptr().cast(),
            size_of::<BranchPoint>() * count,
        );
    }

    stack
}

pub fn creator(metadata: &Metadata) -> Result<&str, BranchError> {
    metadata
        .get_string(CREATOR)
        .forward::<BranchError>("reading branch creator from metadata")
}

/// Whether the creator filter `filter` keeps a branch created by `creator`: with no filter, every
/// branch, and otherwise those whose creator equals it exactly, compared case-sensitively.
pub fn creator_matches(filter: Option<&str>, creator: &str) -> bool {
    filter.is_none_or(|filter| filter == creator)
}

/// Whether the creator filter `filter` keeps the branch `metadata` describes, as
/// [`creator_matches`] compares, with an empty creator for a blob without one, as older clients
/// wrote. Reads the creator only where `filter` names one, since a read of an entry the blob
/// doesn't hold builds an error.
pub fn metadata_creator_matches(filter: Option<&str>, metadata: &Metadata) -> bool {
    filter.is_none_or(|filter| creator_matches(Some(filter), creator(metadata).unwrap_or_default()))
}

pub fn created(metadata: &Metadata) -> u64 {
    metadata.get_u64(CREATED).unwrap_or_default()
}

/// Whether `metadata` marks its branch protected.
pub fn protected(metadata: &Metadata) -> bool {
    metadata.get_bool(PROTECT).unwrap_or_default()
}

/// The scope of the branch of `repository` that `metadata` describes: the id it records under
/// [`SCOPE`] ([`recorded_scope`]), and the default scope's ([`scope::default_scope_id`]) where it
/// records none.
///
/// # Errors
///
/// Metadata that fails to read.
pub fn scope(metadata: &Metadata, repository: RepositoryId) -> Result<scope::ScopeId, BranchError> {
    Ok(recorded_scope(metadata)?.unwrap_or_else(|| scope::default_scope_id(repository)))
}

/// The scope `metadata` records under [`SCOPE`] ([`scope_id`]), `None` where it records none.
///
/// # Errors
///
/// Metadata that fails to read.
pub fn recorded_scope(metadata: &Metadata) -> Result<Option<scope::ScopeId>, BranchError> {
    Ok(metadata
        .find_typed(SCOPE)
        .forward_any::<BranchError>("reading the branch scope")?
        .and_then(|(value, _)| scope_id(value)))
}

/// The scope id a [`SCOPE`] value holds, read as a branch name mapping's value is: its first 16
/// bytes, whatever its type, and `None` where the value is shorter or they are zero.
fn scope_id(value: &[u8]) -> Option<scope::ScopeId> {
    Some(scope::ScopeId::from(value)).filter(|scope| !scope.is_zero())
}

/// The scope of `branch` in `repository`, as [`scope_and_liveness_of`] reads it. `None` where the
/// branch has no metadata. Every call reads the metadata.
///
/// # Errors
///
/// A failed or corrupt read, and a metadata blob the immutable store doesn't hold.
pub fn scope_of(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Option<scope::ScopeId>, BranchError>> {
    scope_and_liveness_of(repository, branch).map_ok(|probed| probed.map(|probed| probed.scope))
}

/// The scope of `branch` in `repository`, as [`scope`] reads it from the branch's metadata, whose
/// key is read from the mutable store of `repository`, and whether the metadata says the branch is
/// live ([`is_archived`]). `None` where the branch has no metadata. Every call reads the metadata.
///
/// # Errors
///
/// A failed or corrupt read, and a metadata blob the immutable store doesn't hold.
async fn scope_and_liveness_of(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Option<InheritedScope>, BranchError> {
    let repository_id = repository.id;
    let Some(hash) = mutable_value(repository.clone(), METADATA, branch).await? else {
        return Ok(None);
    };
    let metadata = load_metadata(repository, hash).await?;
    Ok(Some(InheritedScope {
        scope: scope(&metadata, repository_id)?,
        from_live_branch: !is_archived(&metadata),
    }))
}

/// The scope a new branch inherits from its stack ([`inherited_scope`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritedScope {
    /// The scope.
    pub scope: scope::ScopeId,
    /// Whether the branch of the stack the scope is taken from is live. A purge is refused while
    /// a live branch is in the scope, apart from a create while the purge runs. For a stack
    /// with no branch the server holds, the scope is the default scope, which no branch gives.
    pub from_live_branch: bool,
}

/// The number of branches of a stack, parent first, that [`inherited_scope`] and
/// [`local_inherited_scope`] read.
pub const INHERITED_SCOPE_PROBES: usize = 64;

/// The scope a new branch of `repository` with `stack` inherits: that of the first branch of the
/// stack, parent first, that has metadata, live or archived ([`scope_and_liveness_of`]), as
/// [`first_scope_in_stack`] walks the stack, and whether that branch is live. A stacked branch's
/// stack is its parent's stack with the parent in front, so a branch that reaches the server before
/// its parent takes the scope of its nearest ancestor the server holds. Each branch without
/// metadata costs one read, so [`INHERITED_SCOPE_PROBES`] caps the reads a client's stack can make.
///
/// # Errors
///
/// A read that fails.
pub fn inherited_scope(
    repository: Arc<RepositoryContext>,
    stack: &[BranchPoint],
) -> impl Future<Output = Result<InheritedScope, BranchError>> + '_ {
    let default = InheritedScope {
        scope: scope::default_scope_id(repository.id),
        from_live_branch: false,
    };
    first_scope_in_stack(stack, default, move |branch| {
        scope_and_liveness_of(repository.clone(), branch)
    })
}

/// The scope that a new branch of `repository` with `stack` inherits, as far as the instance knows
/// from its local store alone, which a branch shows until the server creates it
/// ([`first_scope_in_stack`]): a branch of the stack whose local metadata records a scope answers
/// it, and one the instance has synchronized with the remote ([`load_stored_last_sync`]), which the
/// server holds, answers the default scope where its metadata records none. A branch pushed by a
/// client that predates scopes, or one whose first push failed to record the scope the server
/// assigned it, can show the default scope where the server assigned another; only the display is
/// affected.
///
/// # Errors
///
/// A local read that fails.
pub fn local_inherited_scope(
    repository: Arc<RepositoryContext>,
    stack: &[BranchPoint],
) -> impl Future<Output = Result<scope::ScopeId, BranchError>> + '_ {
    let default = scope::default_scope_id(repository.id);
    first_scope_in_stack(stack, default, move |branch| {
        local_known_scope(repository.clone(), branch)
    })
}

/// The scope of `branch` the local store knows: the one its local metadata records, the default
/// scope where it records none and the branch has a stored last synchronized revision, and `None`
/// otherwise, as for a branch the server doesn't hold yet.
async fn local_known_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Option<scope::ScopeId>, BranchError> {
    if let Some((_, metadata)) = local_metadata(repository.clone(), branch).await?
        && let Some(scope) = recorded_scope(&metadata)?
    {
        return Ok(Some(scope));
    }
    let repository_id = repository.id;
    Ok((!load_stored_last_sync(repository, branch).await.is_zero())
        .then(|| scope::default_scope_id(repository_id)))
}

/// The first scope `probe` answers for a branch of `stack`, parent first, among the first
/// [`INHERITED_SCOPE_PROBES`], and `default` where it answers none of those.
///
/// # Errors
///
/// The first error `probe` answers.
pub(crate) async fn first_scope_in_stack<Scope, Probe, Probed>(
    stack: &[BranchPoint],
    default: Scope,
    mut probe: Probe,
) -> Result<Scope, BranchError>
where
    Probe: FnMut(BranchId) -> Probed,
    Probed: Future<Output = Result<Option<Scope>, BranchError>>,
{
    for point in stack.iter().take(INHERITED_SCOPE_PROBES) {
        if let Some(scope) = probe(point.branch).await? {
            return Ok(scope);
        }
    }
    Ok(default)
}

/// Records `scope` in `metadata` under [`SCOPE`], the default scope included, and removes the key
/// for `None`, which a branch without [`SCOPE`] reads as the default scope.
fn record_scope(metadata: &mut Metadata, scope: Option<scope::ScopeId>) -> Result<(), BranchError> {
    if let Some(scope) = scope {
        return metadata
            .set_binary(SCOPE, scope.data())
            .forward::<BranchError>("Failed to populate branch scope metadata");
    }
    metadata.remove_key(SCOPE);
    Ok(())
}

/// Whether `scope` names a scope other than the one `metadata`, the metadata of a branch of
/// `repository`, records ([`scope`]). A scope a create inherits names none.
fn changes_scope(
    repository: RepositoryId,
    metadata: &Metadata,
    scope: CreateScope,
) -> Result<bool, BranchError> {
    let CreateScope::Named(named) = scope else {
        return Ok(false);
    };
    Ok(named.unwrap_or_else(|| scope::default_scope_id(repository))
        != self::scope(metadata, repository)?)
}

/// The descriptive fields of `branch` that `metadata` holds, with its latest revision: among them
/// the scope that [`SCOPE`] records ([`scope_id`]).
///
/// # Errors
///
/// A latest revision that fails to read.
pub async fn branch_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    metadata: &Metadata,
) -> Result<BranchMetadata, BranchError> {
    let head = load_latest(repository.clone(), branch).await?;
    let mut name = String::default();
    let mut category = String::default();
    let mut parent = Context::default();
    let mut branch_point = Hash::default();
    let mut creator = String::default();
    let mut created = 0u64;
    let mut stack = vec![];
    let mut scope = None;
    metadata.walk(|key, value, _value_type| {
        if key.eq(NAME.as_bytes()) {
            name = String::from_utf8_lossy(value).to_string();
        } else if key.eq(CATEGORY.as_bytes()) {
            category = String::from_utf8_lossy(value).to_string();
        } else if key.eq(PARENT_DEPRECATED.as_bytes()) {
            parent = value.into();
        } else if key.eq(BRANCH_POINT_DEPRECATED.as_bytes()) {
            branch_point = value.into();
        } else if key.eq(CREATOR.as_bytes()) {
            creator = String::from_utf8_lossy(value).to_string();
        } else if key.eq(CREATED.as_bytes()) {
            created = u64::from_le_bytes(value.try_into().unwrap_or_default());
        } else if key.eq(STACK.as_bytes()) {
            stack = stack_from_bytes(value);
        } else if key.eq(SCOPE.as_bytes()) {
            scope = scope_id(value);
        }
    });

    if stack.is_empty() && !parent.is_zero() {
        stack.push(BranchPoint {
            branch: parent,
            revision: branch_point,
        });
    }

    Ok(BranchMetadata {
        scope,
        ..BranchMetadata::new(branch, name, category, head, creator, created, stack)
    })
}

pub const MAX_NAME_LEN: usize = 1000;

pub fn is_valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return false;
    }
    if let Ok(id) = Context::from_str(name)
        && !id.is_zero()
    {
        return false;
    }
    true
}

/// [`create_at`] naming no scope, returning the branch it made.
///
/// Not an `async fn`, which would hold a second copy of its arguments beside the future of
/// [`create_at`]. An `async` block awaiting that future would hold it twice.
#[allow(clippy::too_many_arguments)]
pub fn create(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    stack: Vec<BranchPoint>,
    dry_run: bool,
    create_linked: bool,
) -> impl Future<Output = Result<Context, BranchError>> {
    futures::FutureExt::map(
        create_at(
            repository,
            token,
            branch,
            name,
            category,
            creator,
            created,
            stack,
            CreateScope::Inherited,
            dry_run,
            create_linked,
        ),
        |created| created.map(|created| created.branch),
    )
}

/// The scope a create gives its branch, which [`create_at`] records under [`SCOPE`]. `None` records
/// none, which a branch reads as the default scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateScope {
    /// A scope the create names, which a restore records as a new branch does.
    Named(Option<scope::ScopeId>),
    /// The scope a new branch inherits, recorded as none. A restore keeps the scope the branch
    /// holds.
    Inherited,
    /// The scope a new branch inherits on the server, which holds the scopes
    /// ([`inherited_scope`]). A restore keeps the scope the branch holds. A create fails with
    /// [`NotFound`] where the scope a restore keeps, or the scope a new branch inherits from an
    /// archived branch, is purged or marked for purging when the create checks it
    /// ([`scope::is_unpurged`]).
    InheritedUnpurged(InheritedScope),
}

impl CreateScope {
    /// The scope the record of a new branch of `repository` holds, `None` for the default scope.
    fn recorded(self, repository: RepositoryId) -> Option<scope::ScopeId> {
        match self {
            Self::Named(scope) => scope,
            Self::Inherited => None,
            Self::InheritedUnpurged(inherited) => {
                (inherited.scope != scope::default_scope_id(repository)).then_some(inherited.scope)
            }
        }
    }
}

/// Fails with [`NotFound`] naming scope `id` of `repository` where a purge removed the scope or has
/// marked it ([`scope::is_unpurged`]). The default scope answers with no read, and any other with a
/// read of the scope's metadata key and, where the key holds metadata, one immutable store read of
/// the metadata.
async fn refuse_purged_scope(
    repository: Arc<RepositoryContext>,
    id: scope::ScopeId,
) -> Result<(), BranchError> {
    if scope::is_unpurged(repository, id)
        .await
        .forward_any::<BranchError>("checking that the branch's scope isn't purged")?
    {
        return Ok(());
    }
    let mut err = BranchError::from(NotFound);
    err.push_context(format!("scope {id}"));
    Err(err)
}

/// A branch [`create_at`] made, and where it left the instance.
pub struct CreatedBranch {
    pub branch: BranchId,
    /// The latest revision stored for the branch. Zero where an existing branch was restored.
    pub head: Hash,
    /// The staged state based on `head`, where linked branches repinned or rebased it.
    pub staged: Option<Hash>,
    /// Set where an existing branch was restored rather than created.
    pub restored: bool,
}

/// [`create`], reporting the head it stored and the staged state rebased onto it.
///
/// The steps, in order:
/// 1. Restore `branch` where it has metadata (`restore_existing_branch`), which reads the value
///    its claim of `name` swaps from itself, and may settle a pending restore of the branch, or
///    release a name its metadata marks released, before a check refuses it.
/// 2. Otherwise find the value the claim of `name` swaps from (`name_claim_expected`). A branch the
///    name names with metadata refuses the create.
/// 3. Check the parent, create the linked branches (`create_linked_branches`), and outside a dry
///    run write the record (`create_record`), claiming the name from that value. A record that
///    fails to write deletes the linked branches.
///
/// The record holds the scope `scope` gives the new branch, as `create_record` records it. A
/// restore records a scope the create names ([`CreateScope::Named`]), and keeps the scope the
/// branch holds otherwise. With [`CreateScope::InheritedUnpurged`], a restore whose kept scope is
/// purged or marked for purging when the create checks it, and a new branch that inherits such a
/// scope from an archived branch, fail with [`NotFound`] before anything is written
/// ([`refuse_purged_scope`]). The check doesn't hold off a purge's mark: a create that checks
/// before the mark writes its record in the scope whatever the purge does next.
///
/// A name that isn't valid, or a zero `branch`, fails with [`InvalidArguments`] before anything is
/// written. In step 3, a parent that is zero, the branch itself, or a personal branch, or a zero
/// parent revision on a branch other than the default branch, fails with [`InvalidArguments`] too.
/// A parent whose metadata fails to read fails the create with the read's error, while one that
/// has none is taken as it is, and so is one whose metadata pointer the local store lacks and the
/// remote doesn't answer.
#[allow(clippy::too_many_arguments)]
pub async fn create_at(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    stack: Vec<BranchPoint>,
    scope: CreateScope,
    dry_run: bool,
    create_linked: bool,
) -> Result<CreatedBranch, BranchError> {
    check_create_arguments(branch, name)?;

    if restore_existing_branch(
        repository.clone(),
        branch,
        name,
        category,
        creator,
        created,
        scope,
        dry_run,
    )
    .await?
    {
        return Ok(CreatedBranch {
            branch,
            head: Hash::default(),
            staged: None,
            restored: true,
        });
    }
    if let CreateScope::InheritedUnpurged(inherited) = scope
        && !inherited.from_live_branch
    {
        refuse_purged_scope(repository.clone(), inherited.scope).await?;
    }

    let name_expected = name_claim_expected(repository.clone(), name, BranchId::default()).await?;
    #[cfg(feature = "test-util")]
    crate::test_util::branch_step(crate::test_util::BranchStep::CreateNameRead).await;

    let mut head = stack.first().map_or_default(|parent| parent.revision);

    let mut tasks = JoinSet::new();

    // Validate parent branch and revision (parallel, read-only checks)
    lore_spawn!(tasks, {
        let repository = repository.clone();
        let stack = stack.clone();
        async move {
            if let Some(parent) = stack.first() {
                if parent.branch.is_zero() {
                    lore_error!("Branch cannot have zero parent");
                    return Err(BranchError::from(InvalidArguments {
                        reason: "the parent branch id is zero".to_string(),
                    }));
                }
                if parent.branch == branch {
                    lore_error!("Branch cannot have itself as parent");
                    return Err(BranchError::from(InvalidArguments {
                        reason: format!("branch {branch} is its own parent"),
                    }));
                }

                match branch::metadata(repository, parent.branch).await {
                    Ok(parent_metadata) => {
                        let parent_category = branch::category(&parent_metadata)
                            .unwrap_or(branch::default_category());
                        if parent_category == branch::personal_category() {
                            lore_error!("Branch cannot have a personal branch as parent");
                            return Err(BranchError::from(InvalidArguments {
                                reason: format!("the parent branch {} is personal", parent.branch),
                            }));
                        }
                    }
                    Err(err) if is_absent(&err) => lore_warn!(
                        "Could not get branch metadata to check for branch category, parent does not exist"
                    ),
                    Err(err) => return Err(err),
                }
            }

            Ok(())
        }
    });

    lore_spawn!(tasks, {
        let repository = repository.clone();
        let stack = stack.clone();
        async move {
            if let Some(parent) = stack.first() {
                if parent.revision.is_zero() {
                    let metadata_hash = repository::metadata_hash(repository.clone())
                        .await
                        .forward::<BranchError>(
                        "Failed to load repository metadata for parent validation",
                    )?;
                    let metadata = repository::metadata(repository.clone(), metadata_hash)
                        .await
                        .forward::<BranchError>(
                            "Failed to load repository metadata for parent validation",
                        )?;
                    if !parent.branch.is_zero() && parent.branch != metadata.default_branch {
                        lore_error!("Zero parent revision but parent branch is not default branch");
                        return Err(BranchError::from(InvalidArguments {
                            reason: format!(
                                "the parent revision is zero on {}, which isn't the default branch",
                                parent.branch
                            ),
                        }));
                    }
                } else {
                    /* TODO(mjansson): Fix verifying that branch point is on the expected branch.
                                       Just a simple state load and check won't work if we're
                                       branching from the same revision as the parent branch point
                    if let Ok(state) = State::deserialize(repository.clone(), parent.revision).await
                    {
                        if state.branch(repository).await != parent.branch {
                            lore_error!("Parent revision is not on parent branch");
                            return Err(BranchError::internal("Invalid parent"));
                        }
                    } else {
                        lore_warn!(
                            "Unable to deserialize parent revision to verify branch association"
                        );
                    }
                    */
                }
            }
            Ok(())
        }
    });

    // Ensure all checks succeeded
    lore_drain_tasks!(tasks, BranchError::internal("Task failed"))?;

    let mut is_commit = false;
    let mut staged = None;

    let mut linked = None;
    if !head.is_zero()
        && create_linked
        && let Some(created_linked) = cascade_from_instance(
            &LinkCascade {
                token,
                branch,
                name,
                category,
                dry_run,
            },
            &repository,
            head,
        )
        .await?
    {
        lore_debug!(
            "Created linked branches, new latest {}",
            created_linked.head
        );

        is_commit = created_linked.head != head;
        head = created_linked.head;
        staged = created_linked.staged;
        linked = Some(created_linked);
    }

    if !dry_run {
        lore_debug!("Creating branch {name} {branch} with stack {stack:?} at signature {head}");
        #[cfg(feature = "test-util")]
        crate::test_util::branch_step(crate::test_util::BranchStep::CreateUnrestored).await;

        let recorded = create_record(
            repository.clone(),
            branch,
            name,
            category,
            creator,
            created,
            stack,
            scope.recorded(repository.id),
            head,
            BranchLatestStatus::Divergent,
            name_expected,
        )
        .await;

        if let Some(linked) = linked {
            if recorded.is_ok() {
                linked.report(branch);
            } else {
                delete_linked_branches(linked.created, branch).await;
            }
        }
        recorded?;
    }

    if !head.is_zero() {
        event::LoreEvent::BranchCreate(LoreBranchCreateEventData {
            name: name.into(),
            latest: head,
            is_commit: is_commit as u8,
        })
        .send();
    }

    Ok(CreatedBranch {
        branch,
        head,
        staged,
        restored: false,
    })
}

/// Fails where a dry run of a create of `branch` at `head`, the instance's current revision, is
/// refused for the pins of the instance's links ([`create_linked_branches`]). Creates no branch and
/// moves no link.
pub(crate) async fn check_linked_branches(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    name: &str,
    category: &str,
    head: Hash,
) -> Result<(), BranchError> {
    let cascade = LinkCascade {
        token,
        branch,
        name,
        category,
        dry_run: true,
    };
    cascade_from_instance(&cascade, repository, head)
        .await
        .map(drop)
}

/// [`create_at`] for cross-crate use on a per-request path.
#[allow(clippy::too_many_arguments)]
#[lore_macro::stacked_in_debug]
pub extern "C" fn create_at_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    token: &'a RepositoryWriteToken,
    branch: BranchId,
    name: &'a str,
    category: &'a str,
    creator: &'a str,
    created: u64,
    stack: Vec<BranchPoint>,
    scope: CreateScope,
    dry_run: bool,
    create_linked: bool,
) -> impl Future<Output = Result<CreatedBranch, BranchError>> + Send + 'a {
    create_at(
        repository,
        token,
        branch,
        name,
        category,
        creator,
        created,
        stack,
        scope,
        dry_run,
        create_linked,
    )
}

/// Fails with [`InvalidArguments`] where `name` isn't a valid branch name ([`is_valid_name`]) or
/// `branch`, the id of the new branch, is zero: the checks [`create_at`] makes before it reads
/// anything.
pub fn check_create_arguments(branch: BranchId, name: &str) -> Result<(), BranchError> {
    if !is_valid_name(name) {
        return Err(BranchError::from(InvalidArguments {
            reason: format!("the branch name {name:?} is not valid"),
        }));
    }
    check_new_branch_id(branch, name)
}

/// Fails with [`InvalidArguments`] where `branch`, the id of the new branch `name`, is zero.
fn check_new_branch_id(branch: BranchId, name: &str) -> Result<(), BranchError> {
    if branch.is_zero() {
        return Err(BranchError::from(InvalidArguments {
            reason: format!("the id of the new branch {name} is zero"),
        }));
    }
    Ok(())
}

/// The value a create claims `name` from: the value of the name's mapping in the local store, zero
/// for none. A branch the name names with metadata fails with [`BranchAlreadyExists`], unless it is
/// `adoptable`, the branch a dry-run restore reads as freeing the name; zero for none. One without
/// metadata is a stale mapping, which the claim swaps from.
///
/// The mapping is read once, and a read that fails other than as not found fails. Where it holds
/// none, the name is looked up at the remote, then as the derived id (`load_name_to_id_unmapped`).
/// A lookup that finds no branch answers zero, and a refusal or a failed read of the derived id's
/// latest or metadata fails. A lookup that finds a branch caches it, which may change the mapping,
/// so the mapping is then read again (`unclaimed_name_mapping`). The claim's compare-and-swap
/// refuses a mapping made after the value is read.
async fn name_claim_expected(
    repository: Arc<RepositoryContext>,
    name: &str,
    adoptable: BranchId,
) -> Result<Context, BranchError> {
    let mapped = local_name_mapping(repository.clone(), name).await?;
    let found = if mapped.is_zero() {
        match load_name_to_id_unmapped(repository.clone(), name).await {
            Ok((found, _from_remote)) => found,
            Err(err) if err.is_branch_not_found() => return Ok(Context::default()),
            Err(err) => return Err(err),
        }
    } else {
        mapped
    };
    if found == adoptable {
        return Ok(mapped);
    }
    if has_value(repository.clone(), BranchValue::Metadata, found).await? {
        lore_debug!("Branch name {name} already exists with ID {found}");
        return Err(BranchError::from(BranchAlreadyExists {
            branch: name.to_string(),
        }));
    }
    lore_debug!("Stale name mapping for {name} -> {found}, metadata missing");
    if mapped.is_zero() {
        unclaimed_name_mapping(repository, name, found).await
    } else {
        Ok(mapped)
    }
}

/// The value the mapping of `name` holds in the local store, zero for none: the value a claim of
/// the name swaps from. A mapping that names a branch with metadata, as one another writer
/// claimed after the caller's lookup does, fails with [`BranchAlreadyExists`]. A mapping to
/// `unchecked` isn't checked: an id the caller found to have no metadata, or the branch claiming
/// the name. A read that fails other than as not found fails.
async fn unclaimed_name_mapping(
    repository: Arc<RepositoryContext>,
    name: &str,
    unchecked: BranchId,
) -> Result<Context, BranchError> {
    let held = local_name_mapping(repository.clone(), name).await?;
    if !held.is_zero()
        && held != unchecked
        && has_value(repository, BranchValue::Metadata, held).await?
    {
        lore_debug!("Branch name {name} maps to {held}, claimed after its lookup");
        return Err(BranchError::from(BranchAlreadyExists {
            branch: name.to_string(),
        }));
    }
    Ok(held)
}

/// Whether `branch` has `value`, as [`load_local_or_remote`] reads it. A read that fails other
/// than with [`BranchNotFound`] fails.
async fn has_value(
    repository: Arc<RepositoryContext>,
    value: BranchValue,
    branch: BranchId,
) -> Result<bool, BranchError> {
    match load_local_or_remote(repository, value, branch).await {
        Ok(_) => Ok(true),
        Err(err) if err.is_branch_not_found() => Ok(false),
        Err(err) => Err(err).forward::<BranchError>("reading a value of a branch"),
    }
}

/// Restores `branch` under `name` where it has metadata, answering whether it has. Metadata that
/// reads as not found answers `false`, and any other failure to read it fails the restore.
///
/// The restore reads the metadata and makes its checks ([`check_restore`]), then writes in three
/// steps, so that one that stops part way leaves a record of what it held. It swaps the metadata
/// from the value it read to one that names `name` as [`RESTORING`], with [`ARCHIVED`] set where
/// the metadata reads as live, then claims `name` from the value its mapping held
/// ([`name_claim_expected`]), then finishes ([`finish_restore`]). Of restores of one branch that
/// race, one makes the first swap, and the others, which find the metadata changed and a restore
/// recorded, fail with [`BranchAlreadyExists`] naming the branch before they claim anything. A
/// metadata change of another kind sends the restore back to its read.
///
/// A claim that finds the mapping holding another branch, or a value it didn't read, fails with
/// [`BranchAlreadyExists`] naming `name`, and the first swap is set back. One that finds the
/// mapping naming the branch keeps it: once a restore has recorded itself no other can finish, so
/// that mapping is a claim a settled restore made after its settle, and the recorded restore takes
/// it as its own. A branch without a latest revision is restored by the claim alone, so a restore
/// of one that names another scope than the branch's fails with [`BranchAlreadyExists`] naming the
/// branch, as one that renames it does. A swap or claim that fails other than as described may have
/// landed, and is left for a later restore or archive to settle. A dry run makes the checks alone,
/// and stores nothing.
///
/// The first swap records a scope `scope` names ([`CreateScope::Named`]) as the branch's. With
/// [`CreateScope::InheritedUnpurged`], a restore whose kept scope is purged or marked for purging
/// when it checks the scope fails with [`NotFound`] before it writes anything
/// ([`refuse_purged_scope`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn, clippy::too_many_arguments)]
fn restore_existing_branch(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    scope: CreateScope,
    dry_run: bool,
) -> impl Future<Output = Result<bool, BranchError>> {
    async move {
        let mut yields = false;
        loop {
            let plan =
                match check_restore(repository.clone(), branch, name, dry_run, yields).await? {
                    RestoreCheck::Absent => return Ok(false),
                    RestoreCheck::Settled => {
                        yields = true;
                        continue;
                    }
                    RestoreCheck::Planned(plan) => plan,
                };
            if !plan.latest && changes_scope(repository.id, &plan.metadata, scope)? {
                lore_debug!("Branch {branch} has no latest revision, so its scope isn't changed");
                return Err(BranchError::from(BranchAlreadyExists {
                    branch: branch.to_string(),
                }));
            }
            if matches!(scope, CreateScope::InheritedUnpurged(_)) {
                refuse_purged_scope(
                    repository.clone(),
                    self::scope(&plan.metadata, repository.id)?,
                )
                .await?;
            }
            if dry_run {
                return Ok(true);
            }
            #[cfg(feature = "test-util")]
            crate::test_util::branch_step(crate::test_util::BranchStep::RestoreChecked).await;
            let RestorePlan {
                read,
                read_locally,
                mut metadata,
                name_expected,
                latest,
                renamed,
            } = plan;
            if !latest {
                let held = swap_claim(repository, name, name_expected, branch)?
                    .await?
                    .to_context();
                return claimed_name(name, name_expected, held).map(|()| true);
            }

            let expected =
                record::expected::<Branches>(repository.clone(), branch, read, read_locally).await;
            metadata.remove_key(RELEASED);
            if let CreateScope::Named(named) = scope {
                record_scope(&mut metadata, named)?;
            }
            metadata
                .set_string(RESTORING, name)
                .forward::<BranchError>("Failed to record the restore in branch metadata")?;
            if !is_archived(&metadata) {
                record::stamp_time::<BranchError>(&mut metadata, ARCHIVED)?;
                metadata.remove_key(RESTORED);
            }
            let archived = metadata.get_u64(ARCHIVED).ok();
            let recorded = match record::swap_metadata::<Branches>(
                repository.clone(),
                branch,
                expected,
                &metadata,
            )
            .await
            {
                Ok(recorded) => recorded,
                Err(err) if err.is_branch_already_exists() => {
                    yields = true;
                    continue;
                }
                Err(err) => return Err(err),
            };
            #[cfg(feature = "test-util")]
            crate::test_util::branch_step(crate::test_util::BranchStep::RestoreRecorded).await;

            let held = swap_claim(repository.clone(), name, name_expected, branch)?
                .await?
                .to_context();
            if held != branch
                && let Err(err) = claimed_name(name, name_expected, held)
            {
                record::revert_metadata::<Branches>(repository, branch, recorded, expected).await;
                return Err(err);
            }
            #[cfg(feature = "test-util")]
            crate::test_util::branch_step(crate::test_util::BranchStep::RestoreNameClaimed).await;

            return finish_restore(
                repository, branch, name, category, creator, created, recorded, metadata, renamed,
                archived,
            )
            .await
            .map(|()| true);
        }
    }
}

/// What [`check_restore`] found of the metadata of a branch to restore.
enum RestoreCheck {
    /// The branch has no metadata.
    Absent,
    /// A pending restore was settled, and the metadata is to be read again.
    Settled,
    /// The restore goes on as the plan says.
    Planned(RestorePlan),
}

/// What a restore that passed [`check_restore`] goes on with.
struct RestorePlan {
    /// The metadata hash the check read.
    read: Hash,
    /// Whether `read` came from the local store.
    read_locally: bool,
    /// The metadata `read` names, without the pending restore a dry run reads as settled.
    metadata: Metadata,
    /// The value the claim swaps the name's mapping from ([`name_claim_expected`]).
    name_expected: Context,
    /// Whether the branch has a latest revision, or its metadata records an archive or a restore.
    latest: bool,
    /// Whether the metadata names the branch other than the name it is restored under.
    renamed: bool,
}

/// Reads the metadata of `branch` for a restore under `name`, and makes the restore's checks.
///
/// Metadata that holds a [`RESTORING`] entry belongs to a restore in progress, or one that
/// stopped: the restore takes it over ([`settle_pending_restore`]) and reads again. One that
/// `yields`, as a restore that lost its first swap or settled a pending restore does, fails with
/// [`BranchAlreadyExists`] naming the branch instead: that restore started since. Metadata that
/// names a [`RELEASED`] name, the claim of a settled restore, which may still map to the branch,
/// has the name released first ([`unmarked`]), and the first swap removes the entry, so
/// a restore that stopped part way leaves no name a later restore of the branch, under any name,
/// can't free, while the entry stays.
///
/// The metadata says whether the branch is archived ([`is_archived`]). One it says is live is,
/// where its name maps to it, as [`load_name_to_id`] looks it up, and the check fails with
/// [`BranchAlreadyExists`] naming it; otherwise an older version archived it, which removed the
/// name and kept [`RESTORED`]. Where the metadata names the branch other than `name`, or not at
/// all, the restore renames it: the old name must not map to it, as that lookup, made once, finds,
/// or the check fails with [`BranchAlreadyExists`] naming the old name. A lookup that fails other
/// than as not found fails.
///
/// Metadata without [`ARCHIVED`] or [`RESTORED`] predates them, or belongs to a create that
/// hasn't finished. Such a branch without a latest revision, as [`load_local_or_remote`] reads it,
/// is one whose create hasn't stored it yet, as a create stores it only once it has claimed its
/// name ([`create_record`]), or one made from an empty default branch and archived by an older
/// version: it is restored only under the name its metadata holds, and a rename fails with
/// [`BranchAlreadyExists`] naming the branch. The latest revision is read before the lookup of the
/// old name, so a create that stores it between the two has claimed its name before the lookup.
///
/// A dry run reads a pending restore as settled and a [`RELEASED`] name as released, so that name
/// may map to the branch, as the claim of `name` or as the old name.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn check_restore(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    dry_run: bool,
    yields: bool,
) -> impl Future<Output = Result<RestoreCheck, BranchError>> {
    async move {
        let (read, read_locally) =
            match load_local_or_remote(repository.clone(), BranchValue::Metadata, branch).await {
                Ok(read) => read,
                Err(err) if err.is_branch_not_found() => return Ok(RestoreCheck::Absent),
                Err(err) => return Err(err),
            };
        let mut metadata = load_metadata(repository.clone(), read).await?;
        #[cfg(feature = "test-util")]
        crate::test_util::branch_step(crate::test_util::BranchStep::RestoreMetadataRead).await;
        let mut freed = None;
        if let Some(pending) = restoring(&metadata) {
            if yields {
                lore_debug!("A restore of {branch} under {pending} recorded itself first");
                return Err(BranchError::from(BranchAlreadyExists {
                    branch: branch.to_string(),
                }));
            }
            if !dry_run {
                let pending = pending.to_string();
                let settled = settle_pending_restore(
                    repository.clone(),
                    branch,
                    read,
                    read_locally,
                    metadata,
                    &pending,
                )
                .await?;
                record::Settled::check_release(settled)?;
                return Ok(RestoreCheck::Settled);
            }
            freed = Some(pending.to_string());
            metadata.remove_key(RESTORING);
        }
        if let Some(marked) = released(&metadata) {
            if dry_run {
                freed = Some(marked.to_string());
            } else {
                release_unless(repository.clone(), branch, marked, unmarked).await?;
            }
        }
        let freed_name = |held: &str| freed.as_deref().is_some_and(|freed| fold_eq(freed, held));
        let adoptable = if freed_name(name) {
            branch
        } else {
            BranchId::default()
        };
        let existing_name = branch::name(&metadata).unwrap_or("").to_string();
        let stamped = metadata.get_u64(ARCHIVED).is_ok() || metadata.get_u64(RESTORED).is_ok();
        let live = stamped && !is_archived(&metadata);
        if live {
            refuse_live_old_name(repository.clone(), branch, &existing_name).await?;
            lore_debug!("Branch {branch} reads as live, but an older version archived it");
        }
        let name_expected = name_claim_expected(repository.clone(), name, adoptable).await?;
        let latest = stamped || has_value(repository.clone(), BranchValue::Latest, branch).await?;

        let renamed = existing_name != name;
        match existing_name.as_str() {
            _ if renamed && !latest => {
                lore_debug!("Branch {branch} has no latest revision, so it isn't renamed {name}");
                return Err(BranchError::from(BranchAlreadyExists {
                    branch: branch.to_string(),
                }));
            }
            "" => lore_info!("Restoring branch with partial metadata as '{name}' ({branch})"),
            old_name if renamed => {
                if !live && !freed_name(old_name) {
                    refuse_live_old_name(repository.clone(), branch, old_name).await?;
                }
                lore_info!("Restoring deleted branch '{old_name}' as '{name}' ({branch})");
            }
            _ => lore_info!("Restoring deleted branch '{name}' ({branch})"),
        }
        Ok(RestoreCheck::Planned(RestorePlan {
            read,
            read_locally,
            metadata,
            name_expected,
            latest,
            renamed,
        }))
    }
}

/// Finishes the restore of `branch` under `name` that recorded itself as `recorded`, holding
/// `metadata` with [`ARCHIVED`] at `archived`, and claimed the name: a swap from the record to
/// `metadata` without [`RESTORING`], named `name` where `renamed`, with missing descriptive fields
/// filled in from `category`, `creator` and `created`, and [`RESTORED`] set to the time now, which
/// says the branch is live.
///
/// A final swap that finds the metadata changed reads it again. Where it still holds the record,
/// with the [`ARCHIVED`] time the first swap left, a protect or a metadata edit changed it, and the
/// final swap is made again from it. Otherwise a takeover settled the record, as it moves that
/// time on, and the restore fails with [`BranchAlreadyExists`] naming the branch; the claim is
/// released where the metadata then neither records a restore under `name` nor names the branch
/// live under it, as one made after a takeover released the name is. A read that fails fails the
/// restore and leaves the record for a later restore or archive to settle. A final swap that fails
/// otherwise, and left the metadata holding its value, has finished the restore.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn, clippy::too_many_arguments)]
fn finish_restore(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    mut recorded: Hash,
    mut metadata: Metadata,
    renamed: bool,
    archived: Option<u64>,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        loop {
            metadata.remove_key(RESTORING);
            if renamed {
                metadata
                    .set_string(NAME, name)
                    .forward::<BranchError>("Failed to update branch name metadata")?;
            }
            patch_missing_metadata_fields(&mut metadata, category, creator, created)?;
            record::stamp_time::<BranchError>(&mut metadata, RESTORED)?;
            let finished =
                record::serialize_metadata::<BranchError>(repository.clone(), &metadata).await?;
            match record::swap_metadata_key::<Branches>(
                repository.clone(),
                branch,
                recorded,
                finished,
            )
            .await
            {
                Ok(_) => return Ok(()),
                Err(err) if err.is_branch_already_exists() => {
                    let Some((current, current_metadata)) =
                        restore_record(repository.clone(), branch, name, archived).await?
                    else {
                        record::release_unrecorded_claim::<Branches>(
                            repository,
                            branch,
                            name,
                            (),
                            metadata_local,
                        )
                        .await;
                        return Err(err);
                    };
                    lore_debug!("Branch {branch} changed since its restore recorded itself");
                    recorded = current;
                    metadata = current_metadata;
                }
                Err(err) => {
                    return match mutable_load(repository, METADATA, branch).await {
                        Ok(held) if held == finished => Ok(()),
                        _ => Err(err),
                    };
                }
            }
        }
    }
}

/// The local metadata of `branch` and its hash, where it still holds the record of the restore
/// under `name` whose first swap left [`ARCHIVED`] at `archived`: a settle moves that time on, so
/// metadata that holds both was changed by a protect or a metadata edit alone. `None` where it
/// holds another record or none. A read that fails fails.
async fn restore_record(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    archived: Option<u64>,
) -> Result<Option<(Hash, Metadata)>, BranchError> {
    let current = mutable_load(repository.clone(), METADATA, branch).await?;
    let metadata = load_metadata(repository, current).await?;
    let held = restoring(&metadata) == Some(name) && metadata.get_u64(ARCHIVED).ok() == archived;
    Ok(held.then_some((current, metadata)))
}

/// The name a restore of the branch `metadata` describes has recorded as the one it claims, as
/// [`RESTORING`] holds it: a restore in progress, or one that stopped.
pub fn restoring(metadata: &Metadata) -> Option<&str> {
    metadata.get_string(RESTORING).ok()
}

/// The name a settled restore of the branch `metadata` describes had claimed, as [`RELEASED`]
/// holds it, which may still map to the branch.
pub(crate) fn released(metadata: &Metadata) -> Option<&str> {
    metadata.get_string(RELEASED).ok()
}

/// Settles the restore recorded in `metadata`, the metadata of `branch` a read found as `read`,
/// which claims `pending`, as [`record::settle`] does. The swap expects the local metadata key to
/// hold the value [`record::expected`] answers, and moves [`ARCHIVED`] on: a restore's
/// record says the branch is archived.
///
/// Returns the settle's future, without a future of its own.
fn settle_pending_restore<'a>(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    read: Hash,
    read_locally: bool,
    metadata: Metadata,
    pending: &'a str,
) -> impl Future<Output = Result<Option<record::Settled<BranchError>>, BranchError>> + 'a {
    record::settle::<Branches>(
        repository,
        branch,
        read,
        read_locally,
        metadata,
        pending,
        metadata_local,
    )
}

/// Caches `remote`, the remote's metadata hash of `branch`, in the local metadata key, and answers
/// the value the cache replaced there, zero for none.
///
/// Where the local store holds metadata, the cache first settles a restore it records
/// ([`RESTORING`]), or releases the name it marks [`RELEASED`], as a restore or an archive does.
/// Otherwise nothing would free the name a stopped local restore claimed once the remote's metadata
/// replaced the record. The cache then swaps the key from the value it left. A local write made
/// after that, such as a settle's, stays, and the cache fails with [`BranchAlreadyExists`] naming
/// the branch. Local metadata whose blob can't be read is replaced. A write that fails fails.
///
/// The settle runs on a cache miss, and is boxed: inline, it would make every future awaiting a
/// name lookup as large as its own, whether or not the lookup caches anything.
pub(crate) async fn cache_remote_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    remote: Hash,
) -> Result<Hash, BranchError> {
    let local = match mutable_load(repository.clone(), METADATA, branch).await {
        Ok(read) => Box::pin(settle_local_restore(repository.clone(), branch, read)).await?,
        Err(err) if err.is_branch_not_found() => Hash::default(),
        Err(err) => return Err(err),
    };
    record::swap_metadata_key::<Branches>(repository, branch, local, remote).await
}

/// Writes the local record of `branch` that a sync brings in from the remote: `metadata`, the
/// remote's metadata hash, whose blob the local store holds, cached in the local metadata key as
/// [`cache_remote_metadata`] caches it, then, with `claim`, the mapping of `name` to `branch`,
/// claimed from the value [`local_claim_expected`] reads after the cache, whose settle may release
/// the name. Sends no event and writes no latest revision.
///
/// A claim that fails sets the metadata key back from `metadata` to the value the cache replaced,
/// zero where there was none, which removes the key, as a create that loses its claim does.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// [`BranchAlreadyExists`] naming `branch` where another writer changed the metadata key after the
/// cache read it, and naming `name` where another branch holds it; a failed read or write.
#[allow(clippy::manual_async_fn)]
pub fn bring_in_record(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    metadata: Hash,
    claim: bool,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        let replaced = cache_remote_metadata(repository.clone(), branch, metadata).await?;
        if !claim {
            return Ok(());
        }
        let claimed = match local_claim_expected(repository.clone(), name, branch).await {
            Ok(expected) => claim_name(repository.clone(), name, expected, branch).await,
            Err(err) => Err(err),
        };
        if claimed.is_err() {
            record::revert_metadata::<Branches>(repository, branch, metadata, replaced).await;
        }
        claimed
    }
}

/// Settles a restore the local metadata of `branch`, which the local key holds as `read`, records,
/// or releases the name it marks released, as [`cache_remote_metadata`] describes, answering the
/// value the local metadata key then holds.
async fn settle_local_restore(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    mut read: Hash,
) -> Result<Hash, BranchError> {
    loop {
        let Ok(metadata) = load_metadata(repository.clone(), read).await else {
            return Ok(read);
        };
        let Some(pending) = restoring(&metadata).map(str::to_string) else {
            if let Some(marked) = released(&metadata) {
                release_unless(repository, branch, marked, unmarked).await?;
            }
            return Ok(read);
        };
        if let Some(settled) =
            settle_pending_restore(repository.clone(), branch, read, true, metadata, &pending)
                .await?
        {
            settled.released?;
            return Ok(settled.metadata);
        }
        read = match mutable_load(repository.clone(), METADATA, branch).await {
            Ok(read) => read,
            Err(err) if err.is_branch_not_found() => return Ok(Hash::default()),
            Err(err) => return Err(err),
        };
    }
}

/// Releases `name` from `branch` unless the branch's metadata, read again first with
/// [`metadata_local`], `keeps` it, as [`record::release_unless`] does.
///
/// Returns the release's future, without a future of its own.
fn release_unless(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    keeps: fn(&Metadata, &str) -> bool,
) -> impl Future<Output = Result<bool, BranchError>> {
    record::release_unless::<Branches>(repository, branch, name, keeps, (), metadata_local)
}

/// Whether `metadata` records a restore under `name` or names its branch live under it, compared
/// as [`restores_name`] and [`names_record`] compare: the mapping of `name` to the branch then
/// belongs to that restore.
pub(crate) fn holds_name(metadata: &Metadata, name: &str) -> bool {
    restores_name(metadata, name) || (!is_archived(metadata) && names_record(metadata, name))
}

/// Whether `metadata` names its branch `name`, or records a restore under it, archived or not, as
/// a create or a restore that holds the name's mapping leaves it. A mapping of `name` to the
/// branch it doesn't account for is a claim that no create or restore of the branch holds. A
/// restore leaves one when it claims its name after its settle and after a later restore removed
/// the [`RELEASED`] mark, and then stops.
fn accounts_for_name(metadata: &Metadata, name: &str) -> bool {
    restores_name(metadata, name) || names_record(metadata, name)
}

/// Whether `metadata` records a restore under `name` ([`RESTORING`]), compared regardless of case,
/// as the name's mapping key is ([`fold_eq`]).
pub(crate) fn restores_name(metadata: &Metadata, name: &str) -> bool {
    restoring(metadata).is_some_and(|held| fold_eq(held, name))
}

/// Whether `metadata` names its record `name`, compared regardless of case, as the name's mapping
/// key is ([`fold_eq`]).
pub(crate) fn names_record(metadata: &Metadata, name: &str) -> bool {
    branch::name(metadata).is_ok_and(|held| fold_eq(held, name))
}

/// Whether `metadata` no longer marks `name` [`RELEASED`], so a release of a marked name keeps it
/// ([`release_unless`]). A restore removes the mark after it releases the name, and
/// so does a lookup that caches the remote's metadata over the local one
/// ([`cache_remote_metadata`]). Metadata without the mark may since name the branch under `name`,
/// live or archived.
pub(crate) fn unmarked(metadata: &Metadata, name: &str) -> bool {
    released(metadata) != Some(name)
}

/// Whether `metadata` says its branch is archived: it holds an [`ARCHIVED`] time and no
/// [`RESTORED`] time, as an archive leaves it. Metadata with neither predates them, or belongs to
/// a create that hasn't finished, and says nothing.
pub(crate) fn is_archived(metadata: &Metadata) -> bool {
    metadata.get_u64(ARCHIVED).is_ok() && metadata.get_u64(RESTORED).is_err()
}

/// Fails with [`BranchAlreadyExists`] naming `old_name` where it maps to `branch`, as
/// [`load_name_to_id`] looks it up: the branch is live under it, so a restore can't rename it. A
/// lookup that fails other than as not found fails.
async fn refuse_live_old_name(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    old_name: &str,
) -> Result<(), BranchError> {
    if find_name_id(repository, old_name).await? == Some(branch) {
        lore_debug!("Branch ID {branch} already exists under name '{old_name}'");
        return Err(BranchError::from(BranchAlreadyExists {
            branch: old_name.to_string(),
        }));
    }
    Ok(())
}

/// Fails with [`BranchAlreadyExists`] naming `name` unless `held`, the id a claim of `name` from
/// `expected` found, is `expected`: only then did the claim write the mapping.
fn claimed_name(name: &str, expected: Context, held: Context) -> Result<(), BranchError> {
    if held == expected {
        return Ok(());
    }
    lore_debug!("Name {name} maps to {held}, not {expected}, so the restore doesn't hold it");
    Err(BranchError::from(BranchAlreadyExists {
        branch: name.to_string(),
    }))
}

/// Writes the record of a new branch: its metadata, which holds `scope` where it is set, the
/// default scope included ([`record_scope`]), swapped into the metadata key of `branch` from zero,
/// then the mapping of `name` to `branch`, claimed from `name_expected`, then `latest` as its
/// latest revision with `status`. Sends no event. The latest revision comes last, once the name is
/// claimed: a restore that renames a branch refuses one without a latest revision, so it can't
/// rename a branch whose create is between its metadata and its claim (`check_restore`).
///
/// A metadata key that holds any value but zero, as another create of `branch` leaves it, is left
/// as it is, and the write fails with [`BranchAlreadyExists`] naming `branch`, claiming nothing and
/// writing no latest revision.
///
/// `name_expected` is the value the caller read from the mapping: zero for none, or the id of a
/// stale mapping, whose branch has no metadata. A failed claim swaps the metadata key back to zero,
/// which removes it, writes no latest revision, and fails with the claim's error:
/// [`BranchAlreadyExists`] where the mapping holds another value. A claim that landed before its
/// error is left as a stale mapping, to a branch without metadata. A zero `branch` fails with
/// [`InvalidArguments`] and writes nothing.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn, clippy::too_many_arguments)]
pub fn create_record(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    category: &str,
    creator: &str,
    created: u64,
    stack: Vec<BranchPoint>,
    scope: Option<scope::ScopeId>,
    latest: Hash,
    status: BranchLatestStatus,
    name_expected: Context,
) -> impl Future<Output = Result<(), BranchError>> {
    async move {
        check_new_branch_id(branch, name)?;
        let metadata_hash = {
            let mut metadata = Metadata::new();
            metadata_populate(
                &mut metadata,
                branch,
                name,
                category,
                creator,
                created,
                stack,
            )?;
            record_scope(&mut metadata, scope)?;
            metadata
                .serialize(repository.clone())
                .await
                .forward::<BranchError>("Failed to serialize branch metadata")?
        };
        let held = mutable_try_store(
            repository.clone(),
            METADATA,
            branch,
            Hash::default(),
            metadata_hash,
        )
        .await?;
        if !held.is_zero() {
            lore_debug!("Branch {branch} has metadata {held}, so {name} is not claimed for it");
            return Err(BranchError::from(BranchAlreadyExists {
                branch: branch.to_string(),
            }));
        }
        #[cfg(feature = "test-util")]
        crate::test_util::branch_step(crate::test_util::BranchStep::CreateMetadataStored).await;

        if let Err(err) = claim_name(repository.clone(), name, name_expected, branch).await {
            record::revert_metadata::<Branches>(repository, branch, metadata_hash, Hash::default())
                .await;
            return Err(err);
        }
        #[cfg(feature = "test-util")]
        crate::test_util::branch_step(crate::test_util::BranchStep::CreateNameClaimed).await;

        store_latest(repository, branch, Hash::default(), latest, status).await
    }
}

/// A link row the cascade repins.
#[derive(Clone, Copy)]
struct CascadeMount {
    link: state::LinkReference,
    /// The position of the staged state holding the row, `None` for a row of the committed one.
    staged: Option<usize>,
}

impl CascadeMount {
    /// The state holding the row: `state`, or one of `staged`, the states staged on it.
    fn holder<'a>(&self, state: &'a Arc<State>, staged: &'a [Arc<State>]) -> &'a Arc<State> {
        self.staged.map_or(state, |position| &staged[position])
    }
}

/// The auto-following links `staged`, states staged on `state`, and `state` hold, grouped by linked
/// repository.
///
/// The staged states' rows come first, so a group's first row is the pin the next commit takes.
/// A row of `state` that a staged state removes or remounts stays in its group, so the link is
/// on the new branch once the change is unstaged.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn cascade_mounts(
    repository: &Arc<RepositoryContext>,
    state: &State,
    staged: &[Arc<State>],
) -> impl Future<Output = Result<Vec<(RepositoryId, Vec<CascadeMount>)>, BranchError>> {
    async move {
        let mut mounts = Vec::new();
        // Counted rather than iterated, so the future holds no iterator beside `staged`.
        let mut position = 0;
        while let Some(state_staged) = staged.get(position) {
            let links = state_staged
                .link_list(repository.clone())
                .await
                .forward::<BranchError>("listing staged links")?;
            mounts.extend(links.into_iter().map(|link| CascadeMount {
                link,
                staged: Some(position),
            }));
            position += 1;
        }
        let links = state
            .link_list(repository.clone())
            .await
            .forward::<BranchError>("listing links")?;
        mounts.extend(
            links
                .into_iter()
                .map(|link| CascadeMount { link, staged: None }),
        );
        Ok(link::group_by(
            mounts.into_iter().filter(|mount| mount.link.auto_follows()),
            |mount| mount.link.repository,
        ))
    }
}

/// The branch a cascade makes in linked repositories.
struct LinkCascade<'a> {
    token: &'a RepositoryWriteToken,
    branch: BranchId,
    name: &'a str,
    category: &'a str,
    dry_run: bool,
}

/// A linked repository a cascade makes its branch in.
#[lore_macro::test_pub]
struct CascadeRepository {
    reached: link::ReachedRepository,
    /// The position in `reached.reaches` of the link whose pin the branch starts at.
    start: usize,
    /// The revision the branch starts at: that pin, or the committed revision it builds on
    /// ([`link::WalkedPin::base`]).
    revision: Hash,
}

impl CascadeRepository {
    #[lore_macro::test_pub]
    fn start(&self) -> &link::LinkReach {
        &self.reached.reaches[self.start]
    }

    /// The pins holding uncommitted changes to the revision the branch starts at.
    fn staged_pins(&self) -> impl Iterator<Item = &link::WalkedPin> {
        self.reached.changes_to(self.revision)
    }

    /// A leading link holding uncommitted changes to another revision than the branch starts at, with
    /// that revision.
    fn changes_off_start(&self) -> Option<(&link::LinkReach, Hash)> {
        let mut leading = self.reached.reaches.iter().filter(|reach| reach.leads);
        leading.find_map(|reach| {
            let base = self.reached.base_of(reach.pin)?;
            (base != reach.pin && base != self.revision).then_some((reach, base))
        })
    }

    /// The links the repository's outcome is reported under: those the next commit keeps, or, where
    /// it keeps none, those that lead.
    fn report_reaches(&self) -> impl Iterator<Item = &link::LinkReach> {
        let kept = self.reached.reaches.iter().any(|reach| reach.kept);
        let leading = self.reached.reaches.iter().filter(|reach| reach.leads);
        leading.filter(move |reach| reach.kept || !kept)
    }

    #[lore_macro::test_pub]
    fn mounts(&self) -> String {
        self.report_reaches()
            .map(|reach| reach.place.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A branch a cascade made in a linked repository, which a failure deletes.
struct LinkedBranch {
    repository: RepositoryId,
    remote: Arc<Connection>,
}

/// What [`create_linked_branches`] left.
struct LinkedBranches {
    /// The branch's latest revision.
    head: Hash,
    /// The staged state based on `head`, where the repins changed it.
    staged: Option<Hash>,
    /// The branches made in linked repositories.
    created: Vec<LinkedBranch>,
    outcomes: Vec<(CascadeRepository, link::LinkBranchOutcome)>,
}

impl LinkedBranches {
    fn unchanged(head: Hash) -> Self {
        Self {
            head,
            staged: None,
            created: Vec::new(),
            outcomes: Vec::new(),
        }
    }

    /// Reports how each linked repository's branch was resolved, once the whole create succeeded.
    fn report(&self, branch: BranchId) {
        for (linked, outcome) in &self.outcomes {
            for path in linked
                .report_reaches()
                .filter_map(|reach| reach.place.mount_path())
            {
                link::report_branch_outcome(
                    path.as_str(),
                    linked.reached.repository,
                    branch,
                    outcome.revision,
                    outcome.reused,
                );
            }
        }
    }
}

/// [`create_linked_branches`] over the links of the instance's current revision, `head`, and of the
/// state staged on it, or `None` where the instance's revisions can't be read.
async fn cascade_from_instance(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    head: Hash,
) -> Result<Option<LinkedBranches>, BranchError> {
    let Ok((state, state_staged, current_branch)) =
        State::deserialize_current_and_staged(repository.clone()).await
    else {
        return Ok(None);
    };
    create_linked_branches(
        cascade,
        repository,
        &state,
        state_staged.as_ref(),
        current_branch,
        head,
    )
    .await
    .map(Some)
}

/// Creates the cascade's branch in the repositories `state_staged` and `state` link, at every
/// depth, and moves each link that names an explicit branch onto it.
///
/// Where each branch starts, [`linked_starts`] says.
///
/// Every link row is repinned in the state holding it, so a link the staged state moves or removes
/// stays on the new branch once unstaged. A row at the revision a branch starts at moves to the
/// revision repinning the links below it, and a row holding changes staged on that revision moves
/// to them rebased onto the new one.
///
/// Repinning `state` writes a revision on top of `current_latest`, which is returned as the
/// branch's latest, and `state_staged` is rebased onto it. A dry run makes these checks and stops
/// before the creates.
///
/// A repository that refuses the caller is skipped, with the repositories linked only below it,
/// and a link following its parent there keeps following it, at its pin. A failing create
/// starts no more, deletes the branches made, and returns its error naming its links. The other
/// failures are logged.
async fn create_linked_branches(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    state_staged: Option<&Arc<State>>,
    current_branch: BranchId,
    current_latest: Hash,
) -> Result<LinkedBranches, BranchError> {
    let staged = state_staged.map_or(&[][..], std::slice::from_ref);
    let groups = cascade_mounts(repository, state, staged).await?;
    let repositories = linked_starts(
        cascade,
        repository,
        (state, state_staged),
        &groups,
        current_branch,
    )
    .await?;
    if repositories.is_empty() || cascade.dry_run {
        return Ok(LinkedBranches::unchanged(current_latest));
    }

    let creates = repositories
        .iter()
        .map(|linked| {
            link::skip_denied(
                (linked.reached.repository, &linked.start().place),
                create_cascade_branch(cascade, linked),
            )
        })
        .collect();
    let results = link::join_links_until_failure(creates).await;
    let reachable = link::reachable_around(
        repositories.iter().map(|linked| &linked.reached),
        link::denied,
    );

    let mut outcomes = Vec::with_capacity(results.len());
    let mut created = Vec::new();
    let mut orphaned = Vec::new();
    let mut failures = Vec::new();
    let mut branched = Vec::with_capacity(results.len());
    for (linked, result) in repositories.into_iter().zip(results) {
        match result {
            Ok(Some((remote, outcome))) => {
                let made = (!outcome.reused).then_some(LinkedBranch {
                    repository: linked.reached.repository,
                    remote,
                });
                if !reachable.contains(&linked.reached.repository) {
                    orphaned.extend(made);
                    continue;
                }
                created.extend(made);
                outcomes.push(outcome);
                branched.push(linked);
            }
            Ok(None) => {}
            Err(err) => failures.push((err, linked)),
        }
    }
    delete_linked_branches(orphaned, cascade.branch).await;
    let repositories = branched;
    if let Some((first, mounts)) = log_cascade_failures(cascade, failures) {
        delete_linked_branches(created, cascade.branch).await;
        return Err(first).forward_with::<BranchError, _>(|| {
            format!(
                "creating branch {} in the linked repository at {mounts}",
                cascade.name
            )
        });
    }

    let index: HashMap<RepositoryId, usize> = repositories
        .iter()
        .enumerate()
        .map(|(position, linked)| (linked.reached.repository, position))
        .collect();
    match store_cascade_repins(
        cascade,
        repository,
        (state, staged),
        &groups,
        (&repositories, &index),
        &outcomes,
        current_latest,
    )
    .await
    {
        Ok((head, staged)) => Ok(LinkedBranches {
            head,
            staged: staged.into_iter().next().flatten(),
            created,
            outcomes: repositories.into_iter().zip(outcomes).collect(),
        }),
        Err(err) => {
            delete_linked_branches(created, cascade.branch).await;
            Err(err)
        }
    }
}

/// The repositories that `groups`, the links of `state` and of `state_staged`, staged on it, reach
/// at every depth, each with the revision the cascade's branch starts at there.
///
/// A branch starts at the newest of the pins its repository is linked at by the next commit or by
/// the revision another of the branches starts at ([`choose_start`]). A link the uncommitted changes
/// to the revision holding it replace is followed but doesn't choose the pin; one they remove does,
/// so that it can follow the new branch once they are undone. A repository that only replaced links
/// reach starts at the newest of their pins. Uncommitted changes below a link leave it at a staged
/// revision, which only the instance holds, and which counts as the committed revision they build
/// on.
///
/// Fails with [`InvalidArguments`] where the pins to choose from diverged ([`diverged_links`]), and
/// where the remote lacks the revision a branch would start at or, as far as the local store knows,
/// one below it ([`require_held_start`]), and where a branch couldn't hold the commit of uncommitted
/// changes below a link ([`reject_changes_off_repinned_starts`]).
async fn linked_starts(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    (state, state_staged): (&Arc<State>, Option<&Arc<State>>),
    groups: &[(RepositoryId, Vec<CascadeMount>)],
    current_branch: BranchId,
) -> Result<Vec<CascadeRepository>, BranchError> {
    let rows = {
        let merged_onto = match state_staged {
            Some(state_staged) => link::pins_before_merges(repository, state_staged)
                .await
                .forward::<BranchError>("reading the link merge state")?,
            None => HashMap::new(),
        };
        let staged = state_staged.map_or(&[][..], std::slice::from_ref);
        let mut rows = Vec::new();
        for (_link_id, mounts) in groups {
            let replaced = mounts.iter().any(|mount| mount.staged.is_some());
            for mount in mounts {
                let staged_row = mount.staged.is_some();
                rows.push((
                    mount.holder(state, staged).as_ref(),
                    mount.link,
                    staged_row == replaced,
                    merged_onto
                        .get(&mount.link.local_node)
                        .filter(|_pin| staged_row)
                        .copied(),
                ));
            }
        }
        rows
    };
    let first_level = link::reach_links(repository, rows, current_branch)
        .await
        .forward::<BranchError>("reading the links")?;
    let mut walk = link::LinkWalk::new(repository.id);
    let level = walk.add(repository, first_level).await;
    walk.follow(level)
        .await
        .forward::<BranchError>("walking the nested links")?;
    if !walk.reached.is_empty() && is_pushed(repository, current_branch, state.revision()).await {
        walk.mark_pushed((repository.id, state.revision()));
    }
    let settled = if walk.reached.iter().all(starts_by_kept_links) {
        HashMap::new()
    } else {
        Box::pin(settle_starts(&mut walk)).await?
    };
    let starts = walk
        .into_reached()
        .into_iter()
        .filter(link::ReachedRepository::is_led)
        .map(async |reached| {
            let mut linked = CascadeRepository {
                reached,
                start: 0,
                revision: Hash::default(),
            };
            {
                let start = match settled.get(&linked.reached.repository) {
                    Some(&start) => start,
                    None => choose_start(&linked.reached).await?,
                };
                if let Some(links) = start.diverged {
                    return Err(diverged_links(&linked.reached, links));
                }
                (linked.start, linked.revision) = (start.link, start.revision);
            }
            link::skip_denied(
                (linked.reached.repository, &linked.start().place),
                require_held_start(cascade, &linked),
            )
            .await?;
            Ok::<_, BranchError>(linked)
        })
        .collect();
    let repositories = link::try_join_links(starts).await?;
    reject_changes_off_repinned_starts(&repositories)?;
    Ok(repositories)
}

/// Fails with [`InvalidArguments`], naming two links, where one of them holds uncommitted changes to
/// another revision than the branch starts at in one of `repositories`, and the cascade writes a
/// revision at that start ([`repinned_starts`]). The commit of the changes and that revision would be
/// on two lines of the branch, neither of them pushed, which no push takes and no merge joins.
fn reject_changes_off_repinned_starts(
    repositories: &[CascadeRepository],
) -> Result<(), BranchError> {
    let mut repinned = None;
    for (position, linked) in repositories.iter().enumerate() {
        let Some((changed, base)) = linked.changes_off_start() else {
            continue;
        };
        if repinned.get_or_insert_with(|| repinned_starts(repositories))[position] {
            return Err(BranchError::from(InvalidArguments {
                reason: format!(
                    "the uncommitted change below the link at {} is made on revision {base} of \
                     repository {}, and the branch would start at another one, which the link at {} \
                     pins and whose links the create would move onto the branch, so the commit of \
                     the change couldn't be pushed. Pin the link at {} to revision {base} with \
                     `lore link update <path> --pin <revision>`, or, where it's removed already, \
                     commit its removal, and create the branch again",
                    changed.place,
                    linked.reached.repository,
                    linked.start().place,
                    linked.start().place
                ),
            }));
        }
    }
    Ok(())
}

/// Which of `repositories` the cascade writes a revision in at the branch's start, where each takes
/// the branch: those whose start holds a link that names a branch, or that pins another of them at a
/// start it writes one at. One that would refuse the branch or holds it already counts too, as only a
/// request tells.
fn repinned_starts(repositories: &[CascadeRepository]) -> Vec<bool> {
    let mut repinned = vec![false; repositories.len()];
    let mut found = true;
    while found {
        found = false;
        for (position, linked) in repositories.iter().enumerate() {
            for reach in &linked.reached.reaches {
                let moves =
                    reach.names_branch || (repinned[position] && reach.pin == linked.revision);
                let holder = repositories.iter().position(|holder| {
                    moves && (holder.reached.repository, holder.revision) == reach.holder
                });
                if let Some(holder) = holder.filter(|&holder| !repinned[holder]) {
                    (repinned[holder], found) = (true, true);
                }
            }
        }
    }
    repinned
}

/// Whether the local store says that the remote holds `revision`, which an instance is at on `branch`:
/// the branch isn't ahead of the remote, and `revision` is its latest. An instance at another one, as
/// where another instance over the same store moved the branch, may be at one that wasn't pushed. A
/// failed read says nothing.
async fn is_pushed(repository: &Arc<RepositoryContext>, branch: BranchId, revision: Hash) -> bool {
    load_latest_divergent(repository.clone(), branch)
        .await
        .is_ok_and(|ahead| !ahead)
        && load_latest_local(repository.clone(), branch)
            .await
            .is_ok_and(|latest| latest == revision)
}

/// Whether the next commit's links alone choose where the cascade's branches start as far as
/// `reached` goes: they link it, and no uncommitted change to a revision of it removes a link that
/// the revision holds. False too where the walk didn't follow the links of such a revision.
fn starts_by_kept_links(reached: &link::ReachedRepository) -> bool {
    let keeps_links = |changed: &link::WalkedPin| {
        changed.base == changed.pin
            || reached
                .pins
                .iter()
                .find(|walked| walked.pin == changed.base)
                .is_some_and(|base| {
                    base.followed && base.linked.iter().all(|&linked| changed.links(linked))
                })
    };
    reached.is_led() && reached.pins.iter().all(keeps_links)
}

/// Settles where the cascade's branch starts in each repository `walk` reached, by repository, from
/// the outermost link inward.
///
/// Each pass chooses the start of the repositories whose leading links the last one changed
/// ([`choose_start`]). It then follows the links of each revision chosen as a start from where the
/// uncommitted changes to it are, and finds the links that the starts make lead
/// ([`link::LinkWalk::lead`]). Once those don't change, the outermost repositories without a start,
/// which only revisions no branch starts at link, start by every link to them, and the passes go
/// on. A repository that only the revision below a change links, where the branch came to start at
/// another and no link pins that revision, is left without a leading link and a start.
///
/// The passes come to the same starts in any order of the repositories. A start depends only on those
/// of the repositories linking its own, and a revision links only revisions made before it. So each
/// pass makes one more start final, also where links form a cycle, until the next repositories that
/// start by every link. Only starts at diverged pins, each taken at the higher numbered one here, can
/// go on changing. Once the passes since then outnumber the repositories and the revisions read, the
/// create is refused for them.
///
/// Its caller boxes it, as few creates come after such a change.
async fn settle_starts(
    walk: &mut link::LinkWalk,
) -> Result<HashMap<RepositoryId, Start>, BranchError> {
    let mut starts = HashMap::new();
    let mut refusal = None;
    let mut unsettled: Vec<usize> = (0..walk.reached.len())
        .filter(|&position| walk.reached[position].is_led())
        .collect();
    let mut passes = 0;
    loop {
        let start_of =
            |repository: RepositoryId| starts.get(&repository).map(|start: &Start| start.revision);
        if unsettled.is_empty() {
            unsettled = walk.keep_outermost_unled(start_of);
            passes = 0;
        }
        if unsettled.is_empty() {
            return Ok(starts);
        }
        let bound = walk
            .reached
            .iter()
            .map(|reached| 1 + reached.pins.len())
            .sum::<usize>();
        if passes > bound {
            return Err(refusal.unwrap_or_else(|| {
                BranchError::internal("the starts of the linked branches don't settle")
            }));
        }
        passes += 1;

        unsettled.retain(|&position| {
            let reached = &walk.reached[position];
            if !reached.is_led() {
                starts.remove(&reached.repository);
            }
            reached.is_led()
        });
        let choices = unsettled
            .iter()
            .map(|&position| choose_start(&walk.reached[position]))
            .collect();
        let chosen = link::try_join_links(choices).await?;
        let mut bases = Vec::with_capacity(chosen.len());
        for (&position, start) in unsettled.iter().zip(chosen) {
            let reached = &walk.reached[position];
            if let Some(links) = start.diverged {
                refusal = Some(diverged_links(reached, links));
            }
            bases.push((position, start.revision));
            starts.insert(reached.repository, start);
        }
        walk.follow_bases(bases)
            .await
            .forward::<BranchError>("walking the links of the revisions the branches start at")?;
        unsettled = walk.lead(|holder| starts.get(&holder).map(|start| start.revision));
    }
}

/// An open merge writes its rows back on a resolve or an abort, so they follow the new branch, and
/// move with the pins `moved` names, as the staged rows do.
///
/// Only a create over an open merge of links has rows to write, so the write is boxed rather than
/// held by every create over links.
async fn follow_merge_entries(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    groups: &[(RepositoryId, Vec<CascadeMount>)],
    moved: &MovedPins,
) -> Result<(), BranchError> {
    let followed: Vec<RepositoryId> = groups.iter().map(|(link_id, _)| *link_id).collect();
    let mut entries = state_staged
        .deserialize_link_merge_state(repository.clone())
        .await
        .forward::<BranchError>("Failed to deserialize link merge state")?;
    let mut changed = false;
    for entry in &mut entries {
        changed |= entry.follow_parent_branch(&followed);
        for row in [&mut entry.base, &mut entry.source, &mut entry.target] {
            if row.auto_follows()
                && let Some(&pin) = moved.get(&(row.repository, row.signature))
            {
                row.signature = pin;
                changed = true;
            }
        }
    }
    if changed {
        Box::pin(state_staged.serialize_link_merge_state(repository.clone(), &entries))
            .await
            .forward::<BranchError>("Failed to serialize link merge state")?;
    }
    Ok(())
}

/// Where a cascade's branch starts in a repository.
#[derive(Clone, Copy)]
struct Start {
    /// The position in [`link::ReachedRepository::reaches`] of the link whose pin it starts at.
    link: usize,
    /// The committed revision that pin is or builds on ([`link::WalkedPin::base`]).
    revision: Hash,
    /// The positions of two links to choose from whose pins diverged, so no branch holds both.
    diverged: Option<(usize, usize)>,
}

/// Where the cascade's branch starts in `reached`: at the newest of the committed revisions that the
/// pins of its leading links are or build on.
async fn choose_start(reached: &link::ReachedRepository) -> Result<Start, BranchError> {
    let mut candidates = leading_links(reached);
    let Some(first) = candidates.next() else {
        return Err(BranchError::internal(format!(
            "no link leads to repository {}",
            reached.repository
        )));
    };
    let start = Start {
        link: first,
        revision: pinned_base(reached, first)?,
        diverged: None,
    };
    for candidate in candidates {
        if pinned_base(reached, candidate)? != start.revision {
            return Box::pin(newest_start(reached, start)).await;
        }
    }
    Ok(start)
}

/// The positions in `reached.reaches` of the links that lead.
fn leading_links(reached: &link::ReachedRepository) -> impl Iterator<Item = usize> {
    (0..reached.reaches.len()).filter(|&position| reached.reaches[position].leads)
}

/// The committed revision the pin of the link at `position` of `reached.reaches` is or builds on.
fn pinned_base(reached: &link::ReachedRepository, position: usize) -> Result<Hash, BranchError> {
    let pin = reached.reaches[position].pin;
    reached
        .base_of(pin)
        .ok_or_else(|| BranchError::internal(format!("revision {pin} was not read")))
}

/// [`choose_start`] where the links pin or build on several revisions, from `start`, that of the
/// first link. Its caller boxes it, as few repositories are linked so. Of two revisions on lines
/// that diverged it takes the higher numbered one, and names the links.
///
/// A walk that spends its budget before it reaches the older revision proves neither, and the
/// higher numbered one is taken. Each revision is compared once, however many links pin or build on
/// it: a later start is newer on the line that holds it.
async fn newest_start(
    reached: &link::ReachedRepository,
    mut start: Start,
) -> Result<Start, BranchError> {
    let mut number = number_and_metadata(reached, start.revision).await?.0;
    let mut compared = vec![start.revision];
    for candidate in leading_links(reached) {
        let revision = pinned_base(reached, candidate)?;
        if compared.contains(&revision) {
            continue;
        }
        compared.push(revision);
        let candidate_number = number_and_metadata(reached, revision).await?.0;
        let (newer, newer_number, older, older_number) = if candidate_number > number {
            (revision, candidate_number, start.revision, number)
        } else {
            (start.revision, number, revision, candidate_number)
        };
        let search = if newer_number == older_number {
            HistoryLineSearch::Diverged
        } else {
            find_revision_in_history_line(
                reached.context.clone(),
                newer,
                newer_number,
                older,
                older_number,
            )
            .await?
        };
        if search == HistoryLineSearch::Diverged {
            start.diverged.get_or_insert((start.link, candidate));
        }
        if candidate_number > number {
            (start.link, start.revision, number) = (candidate, revision, candidate_number);
        }
    }
    Ok(start)
}

/// The refusal of a create for `links`, the positions of two links to the repository `reached` that
/// pin revisions on lines that diverged.
fn diverged_links(reached: &link::ReachedRepository, links: (usize, usize)) -> BranchError {
    BranchError::from(InvalidArguments {
        reason: format!(
            "the links at {} and {} pin revisions of repository {} on lines that diverged. Pin them \
             on one line with `lore link update <path> --pin <revision>`, or remove one, and commit \
             that or the removal of a link already removed, then create the branch again",
            reached.reaches[links.0].place, reached.reaches[links.1].place, reached.repository
        ),
    })
}

/// The number of `revision`, a committed revision a pin of `reached` is or builds on, and the hash of
/// its metadata, read where no link pins it.
async fn number_and_metadata(
    reached: &link::ReachedRepository,
    revision: Hash,
) -> Result<(u64, Hash), BranchError> {
    if let Some(walked) = reached.pins.iter().find(|walked| walked.pin == revision) {
        return Ok((walked.number, walked.metadata));
    }
    let state = State::deserialize(reached.context.clone(), revision)
        .await
        .forward_with::<BranchError, _>(|| link::unreachable(reached.repository))?;
    Ok((state.revision_number(), state.metadata_hash()))
}

/// What the local store says of the revision a cascade's branch starts at.
struct StoredStart {
    number: u64,
    /// The branch the revision was committed on, or that of the link where the store doesn't say.
    branch: BranchId,
    /// Whether the store records that the remote holds the revision.
    recorded: bool,
    /// Whether `branch` is ahead of the remote, as a commit leaves it until a push.
    ahead: bool,
}

/// Fails with [`InvalidArguments`], naming the branch to push, where the remote lacks the revision
/// the cascade's branch starts at in `linked` or, as far as the local store knows, one below it, as
/// after a commit made offline: a branch there would name a revision no one else can read. A
/// repository that holds the branch already is given none, so it passes.
///
/// A revision that one the instance pushed links needs no read ([`link::WalkedPin::pushed`]). Of any
/// other the local store says whether the remote holds it, and whether the branch it was committed
/// on, which a link pinned to it by hand needn't follow, is ahead of the remote. Only where it holds
/// none or the branch is ahead is the remote asked. The metadata that names the branch is read from
/// the local store alone, where each commit made over the store writes its own. Of a branch the store
/// holds no latest of, or one reset below the start, it doesn't say that it's ahead, so a start there
/// passes whether or not the revisions below it are pushed.
async fn require_held_start(
    cascade: &LinkCascade<'_>,
    linked: &CascadeRepository,
) -> Result<(), BranchError> {
    let mut pins = linked.reached.pins.iter();
    if pins.any(|walked| walked.pushed && walked.pin == linked.revision) {
        return Ok(());
    }
    let context = &linked.reached.context;
    let (number, metadata) = number_and_metadata(&linked.reached, linked.revision).await?;
    let branch = local_metadata_blob(context.clone(), metadata)
        .await
        .ok()
        .flatten()
        .and_then(|metadata| metadata.get_branch().ok())
        .unwrap_or_else(|| linked.start().branch);
    let stored = StoredStart {
        number,
        branch,
        recorded: immutable::is_recorded_durable(
            context,
            Address::zero_context_hash(linked.revision),
        )
        .await,
        ahead: load_latest_divergent(context.clone(), branch).await?,
    };
    if stored.recorded && !stored.ahead {
        return Ok(());
    }
    Box::pin(ask_for_held_start(cascade, linked, stored)).await
}

/// [`require_held_start`] where the local store, which says `stored`, doesn't answer. Its caller
/// boxes it, as few creates ask. An online commit uploads itself and not the unpushed revisions
/// below it, so those are looked for too ([`push::revision_peer_lacks`]), unless the remote's branch
/// has the revision ([`remote_branch_has`]). The remote's answer that it holds the revision is
/// recorded, so the next create doesn't ask for it.
async fn ask_for_held_start(
    cascade: &LinkCascade<'_>,
    linked: &CascadeRepository,
    stored: StoredStart,
) -> Result<(), BranchError> {
    let (context, revision) = (&linked.reached.context, linked.revision);
    let held = stored.recorded
        || link::remote_holds_any(context, vec![revision])
            .await
            .forward::<BranchError>("asking for the revision a linked branch starts at")?;
    if held && !stored.recorded {
        push::mark_stored_durable(context, Address::zero_context_hash(revision)).await;
    }
    let lacking = if !held {
        Some(revision)
    } else if stored.ahead && !remote_branch_has(context, revision, &stored).await? {
        push::revision_peer_lacks(context, stored.branch, revision)
            .await
            .forward_any::<BranchError>("asking for what a linked branch's start builds on")?
    } else {
        None
    };
    let Some(lacking) = lacking else {
        return Ok(());
    };
    if holds_remotely(context, cascade.branch).await? {
        return Ok(());
    }
    Err(BranchError::from(InvalidArguments {
        reason: format!(
            "for the link at {}, the branch would start at revision {revision} of repository {}, \
             and the remote doesn't hold revision {lacking}, which that is or builds on. Push \
             branch {} of that repository with `lore push`, and create the branch again",
            linked.start().place,
            context.id,
            display_name(context.clone(), stored.branch).await
        ),
    }))
}

/// Whether the remote's branch that `revision` was committed on has it, so that the remote holds its
/// history: one request, however far the branch has moved on, where a search for the unpushed
/// revisions would read the branch back to `revision`. The latest of a branch that is ahead isn't
/// asked for, as the remote's has yet to come to it.
async fn remote_branch_has(
    context: &Arc<RepositoryContext>,
    revision: Hash,
    stored: &StoredStart,
) -> Result<bool, BranchError> {
    let latest = load_latest_local(context.clone(), stored.branch).await;
    if latest.is_ok_and(|latest| latest == revision) {
        return Ok(false);
    }
    let listed = find::listed_number(context, stored.branch, stored.number)
        .await
        .forward::<BranchError>("asking for the revision a linked branch starts at by number")?;
    Ok(listed == Some(revision))
}

/// Connects to the linked repository and creates the cascade's branch there, at the revision it
/// starts at, returning the connection a rollback deletes it through.
async fn create_cascade_branch(
    cascade: &LinkCascade<'_>,
    linked: &CascadeRepository,
) -> Result<(Arc<Connection>, link::LinkBranchOutcome), BranchError> {
    let remote = linked
        .reached
        .context
        .remote()
        .await
        .forward_with::<BranchError, _>(|| link::unreachable(linked.reached.repository))?;
    let outcome = link::create_branch(
        linked.reached.context.clone(),
        remote.clone(),
        cascade.branch,
        cascade.name,
        cascade.category,
        linked.start().branch,
        linked.revision,
    )
    .await
    .forward::<BranchError>("creating the linked branch")?;
    Ok((remote, outcome))
}

/// The nearest branch of the stack `holder_metadata` gives a branch that `linked` lacks, with its
/// metadata in `linked`: the branch a link following that branch reads. `None` where `linked`
/// holds none of them.
pub(crate) async fn nearest_held_parent(
    linked: &Arc<RepositoryContext>,
    holder_metadata: &Metadata,
) -> Result<Option<(BranchId, Metadata)>, BranchError> {
    for parent in stack(holder_metadata) {
        if let Some(held) = absent_unless_refused::<_, _, BranchError>(
            metadata(linked.clone(), parent.branch).await,
            "loading the linked branch metadata",
        )? {
            return Ok(Some((parent.branch, held)));
        }
    }
    Ok(None)
}

/// Whether `repository` holds a copy of the metadata of `branch`, archived or not.
async fn holds_locally(repository: &Arc<RepositoryContext>, branch: BranchId) -> bool {
    mutable_load(repository.clone(), METADATA, branch)
        .await
        .is_ok()
}

/// Whether `repository` holds `branch`: a copy of its metadata ([`holds_locally`]), or the remote's
/// record of it, not deleted there. The remote's not-found reads as absent, as does no remote to
/// ask, offline or with none configured; a remote that can't be reached fails. A branch the remote
/// holds that an offline answer misses is refused as diverged by the push that would publish it.
#[lore_macro::test_pub]
pub(crate) async fn holds(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<bool, BranchError> {
    Ok(holds_locally(repository, branch).await || holds_remotely(repository, branch).await?)
}

/// [`holds`], asking the remote alone.
async fn holds_remotely(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<bool, BranchError> {
    let remote = match repository.remote().await {
        Ok(remote) => remote,
        Err(ProtocolError::NoRemote(_)) => return Ok(false),
        Err(err) => return Err(err).forward::<BranchError>("connecting to the remote"),
    };
    match load_remote(remote, repository.id, branch).await {
        Ok(status) => Ok(!status.deleted && !status.metadata.is_zero()),
        Err(BranchError::BranchNotFound(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// The metadata of `branch` for a link `holder` holds that follows it: `holder`'s, or, where
/// `holder` is a linked repository that can't give it, the instance root's. `None` where neither
/// holds it. A cancel of the call while it reads `holder`'s fails it, rather than reading the
/// root's in its place.
async fn followed_metadata(
    holder: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Option<Metadata>, BranchError> {
    let read = metadata(holder.clone(), branch).await;
    let read =
        if holder.id != holder.root_id() && read.as_ref().is_err_and(|err| !err.is_cancelled()) {
            metadata(holder.to_link_context(holder.root_id()).await, branch).await
        } else {
            read
        };
    absent_unless_refused::<_, _, BranchError>(read, "loading the branch metadata")
}

/// The branch a link following `holder_branch`, held by `holder`, reads in `linked`:
/// `holder_branch`, or, where `linked` lacks it, the nearest branch of its stack that `linked`
/// holds. Where `linked` or `holder` refuses the caller, `holder_branch`.
pub(crate) async fn following_read_branch(
    holder: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    holder_branch: BranchId,
) -> Result<BranchId, BranchError> {
    let read = async {
        if holds(linked, holder_branch).await? {
            return Ok(holder_branch);
        }
        nearest_read_branch(holder, linked, holder_branch).await
    };
    read_unless_refused(read.await, linked, holder_branch)
}

/// [`following_read_branch`] where `linked` is known to lack `holder_branch`.
pub(crate) async fn lacking_read_branch(
    holder: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    holder_branch: BranchId,
) -> Result<BranchId, BranchError> {
    read_unless_refused(
        nearest_read_branch(holder, linked, holder_branch).await,
        linked,
        holder_branch,
    )
}

/// The nearest branch of the stack of `holder_branch`, held by `holder`, that `linked` holds, else
/// `holder_branch`.
async fn nearest_read_branch(
    holder: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    holder_branch: BranchId,
) -> Result<BranchId, BranchError> {
    let Some(holder_metadata) = followed_metadata(holder, holder_branch).await? else {
        return Ok(holder_branch);
    };
    Ok(nearest_held_parent(linked, &holder_metadata)
        .await?
        .map_or(holder_branch, |(parent, _)| parent))
}

/// `read`, or `holder_branch` where it failed with a refusal of the caller.
fn read_unless_refused(
    read: Result<BranchId, BranchError>,
    linked: &Arc<RepositoryContext>,
    holder_branch: BranchId,
) -> Result<BranchId, BranchError> {
    match read {
        Err(err) if is_refusal(&err) => {
            lore_debug!(
                "Reading branch {holder_branch} of linked repository {}: {err}",
                linked.id
            );
            Ok(holder_branch)
        }
        read => read,
    }
}

/// The branches links following `holder_branch`, held by `holder`, read in each of `linked`
/// ([`following_read_branch`]), by repository, each looked up once,
/// [`link::MAX_CONCURRENT_LINK_TASKS`] at once.
pub(crate) async fn following_read_branches<'a>(
    holder: &Arc<RepositoryContext>,
    holder_branch: BranchId,
    linked: impl IntoIterator<Item = &'a Arc<RepositoryContext>>,
) -> Result<HashMap<RepositoryId, BranchId>, BranchError> {
    let mut seen = HashSet::new();
    let distinct: Vec<&Arc<RepositoryContext>> = linked
        .into_iter()
        .filter(|linked| seen.insert(linked.id))
        .collect();
    let read = link::try_join_links(
        distinct
            .iter()
            .map(|linked| following_read_branch(holder, linked, holder_branch))
            .collect(),
    )
    .await?;
    Ok(distinct
        .into_iter()
        .map(|linked| linked.id)
        .zip(read)
        .collect())
}

/// The branch the link `row` reads where the repository holding it is on `holder_branch`: the
/// branch the row names, or, where it follows `holder_branch`, the one `following` gives its
/// repository ([`following_read_branches`]).
pub(crate) fn row_read_branch(
    row: &state::LinkReference,
    holder_branch: BranchId,
    following: &HashMap<RepositoryId, BranchId>,
) -> BranchId {
    match following.get(&row.repository) {
        Some(&read) if row.is_tracking() => read,
        _ => row.resolve_branch(holder_branch),
    }
}

/// The branch the link `row` reads in `linked`, where `holder`, the repository holding it, is on
/// `holder_branch`: the branch the row resolves to, or, where it follows `holder_branch`,
/// [`following_read_branch`].
pub(crate) async fn link_read_branch(
    holder: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    row: &state::LinkReference,
    holder_branch: BranchId,
) -> Result<BranchId, BranchError> {
    if !row.is_tracking() {
        return Ok(row.resolve_branch(holder_branch));
    }
    following_read_branch(holder, linked, holder_branch).await
}

/// Makes `branch` in `linked` for a commit through a link following it, where neither `linked` nor
/// its remote holds it: at `pin`, the revision the commit builds on, under the name and category
/// `holder`, the repository holding the link, gives it ([`followed_metadata`]), and from the
/// nearest branch of its stack that `linked` holds. A push publishes it, as it publishes a branch
/// made locally. Nothing is made in a dry run, or where neither `holder` nor the root holds
/// `branch`. Answers whether it made the branch, which [`take_back_followed_branch`] removes again.
#[lore_macro::test_pub]
pub(crate) async fn make_followed_branch(
    holder: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    branch: BranchId,
    pin: Hash,
) -> Result<bool, BranchError> {
    if execution_context().globals().dry_run() || holds_locally(linked, branch).await {
        return Ok(false);
    }
    let Some(holder_metadata) = followed_metadata(holder, branch).await? else {
        return Ok(false);
    };
    if holds_remotely(linked, branch).await? {
        return Ok(false);
    }
    let name = name(&holder_metadata)?;
    let stack = match nearest_held_parent(linked, &holder_metadata).await? {
        Some((parent, parent_metadata)) => child_stack(
            BranchPoint {
                branch: parent,
                revision: pin,
            },
            &parent_metadata,
        ),
        None => Vec::new(),
    };
    let name_expected = name_claim_expected(linked.clone(), name, BranchId::default()).await?;
    create_record(
        linked.clone(),
        branch,
        name,
        category(&holder_metadata).unwrap_or(default_category()),
        execution_context().user_id().await.as_str(),
        crate::util::time::timestamp(),
        stack,
        None,
        pin,
        BranchLatestStatus::Divergent,
        name_expected,
    )
    .await?;
    Ok(true)
}

/// Removes `branch`, which [`make_followed_branch`] made in `linked` at `pin` for a commit that
/// then failed: its name, latest and metadata. A branch another commit moved past `pin` is left as
/// it is. A removal that fails is logged.
#[lore_macro::test_pub]
pub(crate) async fn take_back_followed_branch(
    linked: &Arc<RepositoryContext>,
    branch: BranchId,
    pin: Hash,
) {
    match mutable_try_store(linked.clone(), LATEST, branch, pin, Hash::default()).await {
        Ok(stored) if stored == pin => {}
        Ok(stored) => {
            lore_debug!("Left branch {branch}, which another commit moved to {stored}");
            return;
        }
        Err(err) => {
            lore_warn!(
                "Failed to remove branch {branch} from linked repository {}: {err}",
                linked.id
            );
            return;
        }
    }
    match metadata_local(linked.clone(), branch).await {
        Ok(made) => match name(&made) {
            Ok(name) => {
                if let Err(err) = release_name(linked.clone(), name, branch).await {
                    lore_debug!("Failed to release the name of branch {branch}: {err}");
                }
            }
            Err(err) => lore_debug!("Failed to read the name of branch {branch}: {err}"),
        },
        Err(err) => lore_debug!("Failed to read branch {branch} to take it back: {err}"),
    }
    for function in [LATEST, METADATA] {
        if let Err(err) = mutable_delete(linked.clone(), function, branch).await {
            lore_warn!(
                "Failed to remove branch {branch} from linked repository {}: {err}",
                linked.id
            );
        }
    }
}

/// The first of `failures`, with the paths of its links, having logged each other failure on a
/// line of its own. None where nothing failed.
fn log_cascade_failures(
    cascade: &LinkCascade<'_>,
    failures: Vec<(BranchError, CascadeRepository)>,
) -> Option<(BranchError, String)> {
    let mut failures = failures.into_iter();
    let (first, first_linked) = failures.next()?;
    for (err, linked) in failures {
        lore_error!(
            "Failed to create branch {} in the linked repository at {}: {err}",
            cascade.name,
            linked.mounts()
        );
    }
    Some((first, first_linked.mounts()))
}

/// The pins of linked repositories a cascade moved, each to the revision its links move to.
type MovedPins = HashMap<(RepositoryId, Hash), Hash>;

/// Repins the links of every repository the cascade made its branch in, each after the
/// repositories its revisions link, then those of `state` and the states `staged` on it, returning
/// the head and staged states [`repin_links`] leaves there.
///
/// A holder's revisions are read again here rather than kept from the walk, so the cascade holds no
/// state of a repository between the walk and its repins. A reused branch keeps its own history,
/// so the links below it are left as they are.
async fn store_cascade_repins(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    (state, staged): (&Arc<State>, &[Arc<State>]),
    groups: &[(RepositoryId, Vec<CascadeMount>)],
    (repositories, index): (&[CascadeRepository], &HashMap<RepositoryId, usize>),
    outcomes: &[link::LinkBranchOutcome],
    current_latest: Hash,
) -> Result<(Hash, Vec<Option<Hash>>), BranchError> {
    let mut moved = MovedPins::new();
    // Scoped so the future does not hold the lists across the repins below.
    {
        let mut linked = Vec::with_capacity(repositories.len());
        let mut changed = Vec::with_capacity(repositories.len());
        for (holder, outcome) in repositories.iter().zip(outcomes) {
            let below: Vec<usize> = holder
                .reached
                .pins
                .iter()
                .filter(|walked| !outcome.reused && walked.base == holder.revision)
                .flat_map(|walked| &walked.linked)
                .filter_map(|repository| index.get(repository).copied())
                .collect();
            let reconciles = holder.staged_pins().any(|walked| walked.reconciles);
            changed.push(!below.is_empty() || (reconciles && !outcome.reused));
            linked.push(below);
        }
        if changed.contains(&true) {
            // Few linked repositories hold links or a pending merge, so their repins are boxed
            // rather than held by every create over links.
            Box::pin(repin_holders(
                cascade,
                (repositories, index),
                (&linked, &changed),
                &mut moved,
            ))
            .await?;
        }
    }
    for state_staged in staged {
        follow_merge_entries(repository, state_staged, groups, &moved).await?;
    }

    repin_links(
        cascade,
        repository,
        (state, staged),
        groups,
        (index, &moved),
        current_latest,
    )
    .await
}

/// Repins the links each of `repositories` that `changed` is set for holds at the revision its
/// branch starts at and at the changes staged on it ([`repin_holder`]), in the levels
/// [`repin_levels`] orders `linked` in, the repositories of a level at once, and records each pin
/// that moves in `moved`.
async fn repin_holders(
    cascade: &LinkCascade<'_>,
    (repositories, index): (&[CascadeRepository], &HashMap<RepositoryId, usize>),
    (linked, changed): (&[Vec<usize>], &[bool]),
    moved: &mut MovedPins,
) -> Result<(), BranchError> {
    for level in repin_levels(linked) {
        let work = level
            .into_iter()
            .filter(|&position| changed[position])
            .map(|position| repin_holder(cascade, &repositories[position], (index, &*moved)))
            .collect();
        for pins in link::try_join_links(work).await? {
            moved.extend(pins);
        }
    }
    Ok(())
}

/// Repins the links `holder` holds at the revision its branch starts at and at each pin holding
/// changes staged on it, returning each of those pins that moves.
///
/// A pending merge of the diverged history of the link's branch takes the revision the branch
/// starts at as its first parent, so the new branch's first-parent line reaches its branch point.
async fn repin_holder(
    cascade: &LinkCascade<'_>,
    holder: &CascadeRepository,
    (index, moved): (&HashMap<RepositoryId, usize>, &MovedPins),
) -> Result<MovedPins, BranchError> {
    let context = &holder.reached.context;
    let revision = holder.revision;
    let (state, staged) = futures::future::try_join(
        State::deserialize(context.clone(), revision),
        Box::pin(link::try_join_links(
            holder
                .staged_pins()
                .map(|walked| State::deserialize_staged(context.clone(), walked.pin, revision))
                .collect(),
        )),
    )
    .await
    .forward_with::<BranchError, _>(|| {
        format!(
            "deserializing the revision linked at {}",
            holder.start().place
        )
    })?;
    let groups = cascade_mounts(context, &state, &staged).await?;
    for state_staged in &staged {
        if state_staged.reconciles_divergent_history(revision) {
            state_staged.reparent_replacing(revision, revision);
        }
        follow_merge_entries(context, state_staged, &groups, moved).await?;
    }
    let (head, restaged) = repin_links(
        cascade,
        context,
        (&state, &staged),
        &groups,
        (index, moved),
        revision,
    )
    .await?;
    Ok(holder
        .staged_pins()
        .zip(restaged)
        .filter_map(|(walked, restaged)| Some((walked.pin, restaged?)))
        .chain((head != revision).then_some((revision, head)))
        .map(|(pin, moved)| ((context.id, pin), moved))
        .collect())
}

/// The positions of `linked`, where `linked[i]` lists the positions the revision at `i` links, in
/// levels: each after every position it links. A link cycle is cut where the walk first meets it.
#[lore_macro::test_pub]
fn repin_levels(linked: &[Vec<usize>]) -> Vec<Vec<usize>> {
    fn level_of(
        position: usize,
        linked: &[Vec<usize>],
        levels: &mut [Option<usize>],
        visiting: &mut [bool],
    ) -> usize {
        if let Some(level) = levels[position] {
            return level;
        }
        visiting[position] = true;
        let mut level = 0;
        for &below in &linked[position] {
            if !visiting[below] {
                level = level.max(level_of(below, linked, levels, visiting) + 1);
            }
        }
        visiting[position] = false;
        levels[position] = Some(level);
        level
    }

    let mut levels = vec![None; linked.len()];
    let mut visiting = vec![false; linked.len()];
    let mut ordered: Vec<Vec<usize>> = Vec::new();
    for position in 0..linked.len() {
        let level = level_of(position, linked, &mut levels, &mut visiting);
        if ordered.len() <= level {
            ordered.resize_with(level + 1, Vec::new);
        }
        ordered[level].push(position);
    }
    ordered
}

/// Repins the links of `groups` onto the cascade's branch, moving those at a pin `moved` names, and
/// stores what that changes: `state` as a revision, and the states `staged` on it. Answers as
/// [`store_repinned_states`] does, with no entry for `staged` where nothing changes.
///
/// Only a row that names an explicit branch, or whose revision moves, leaves a state to write, so
/// the writes are boxed rather than held by every create over links.
async fn repin_links(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    (state, staged): (&Arc<State>, &[Arc<State>]),
    groups: &[(RepositoryId, Vec<CascadeMount>)],
    (index, moved): (&HashMap<RepositoryId, usize>, &MovedPins),
    current_latest: Hash,
) -> Result<(Hash, Vec<Option<Hash>>), BranchError> {
    for (link_id, mounts) in groups {
        if !index.contains_key(link_id) {
            continue;
        }
        for mount in mounts {
            let signature = moved
                .get(&(*link_id, mount.link.signature))
                .copied()
                .unwrap_or(mount.link.signature);
            if mount.link.is_tracking() && signature == mount.link.signature {
                continue;
            }
            let holder = mount.holder(state, staged);
            link::update_link_pin_by_node(
                holder,
                repository.clone(),
                mount.link.repository,
                BranchId::default(),
                signature,
                mount.link.local_node,
            )
            .await
            .forward_with::<BranchError, _>(|| {
                format!(
                    "repinning the link to repository {} onto branch {}",
                    mount.link.repository, cascade.name
                )
            })?;
            // The repin revision lists the links it stages. A staged state's next commit would
            // list a staged link again, so it takes the rehashed directories instead
            // ([`adopt_rehashed_directories`]).
            if mount.staged.is_none() {
                holder
                    .node_mark(
                        repository,
                        mount.link.local_node,
                        Mark::staged(NodeFlags::Staged, true),
                    )
                    .await
                    .forward::<BranchError>("staging a repinned link")?;
            }
        }
    }

    if !state.is_dirty() && !staged.iter().any(|state_staged| state_staged.is_dirty()) {
        return Ok((current_latest, Vec::new()));
    }
    Box::pin(store_repinned_states(
        cascade,
        repository,
        (state, staged),
        current_latest,
    ))
    .await
}

/// Writes the repins `state` holds as a revision on top of `current_latest`, and each of `staged`
/// rebased onto that revision. Returns that revision, and one entry per state of `staged`, in order:
/// the staged state it's stored as, or `None` where it's unchanged.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn store_repinned_states(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    (state, staged): (&Arc<State>, &[Arc<State>]),
    current_latest: Hash,
) -> impl Future<Output = Result<(Hash, Vec<Option<Hash>>), BranchError>> {
    async move {
        let (head, delta) = if state.is_dirty() {
            store_repin_revision(cascade, repository, state, current_latest).await?
        } else {
            (current_latest, Bytes::new())
        };

        let mut restaged = Vec::with_capacity(staged.len());
        for state_staged in staged {
            if head != current_latest {
                if state_staged.is_staged_on(current_latest) {
                    let delta = delta.as_type_slice::<NodeDelta>();
                    adopt_rehashed_directories(repository, state, state_staged, delta).await?;
                }
                state_staged.reparent_replacing(current_latest, head);
            } else if !state_staged.is_dirty() {
                restaged.push(None);
                continue;
            }
            restaged.push(Some(
                state_staged
                    .serialize(repository.clone(), cascade.token)
                    .await
                    .forward::<BranchError>("Failed to serialize staged state")?,
            ));
        }

        Ok((head, restaged))
    }
}

/// Writes the repins `state` holds as a revision on top of `current_latest`, answering it and its
/// node delta: the moved links, which `state` holds staged, and the directories above them.
async fn store_repin_revision(
    cascade: &LinkCascade<'_>,
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    current_latest: Hash,
) -> Result<(Hash, Bytes), BranchError> {
    let metadata = commit::prepare_commit_metadata(
        repository.clone(),
        Metadata::new(),
        cascade.branch,
        format!("Repin links onto branch {}", cascade.name),
        &MetadataEntries::default(),
    )
    .await
    .forward::<BranchError>("Failed setting revision metadata")?;

    state.set_parent_other(Hash::default());
    state.set_parent_self(current_latest);

    state.set_metadata_hash(
        metadata
            .serialize(repository.clone())
            .await
            .forward::<BranchError>("Failed to write revision metadata")?,
    );

    let delta = commit::record_staged_tree(repository.clone(), state.clone())
        .await
        .forward::<BranchError>("Failed to record the repinned links")?;

    let head = state
        .serialize_committed(repository.clone(), cascade.token)
        .await
        .forward::<BranchError>("Failed to serialize revision state")?;
    Ok((head, delta))
}

/// Gives each directory of `delta` but the root, the node delta of `committed`, the hash and size
/// `committed` holds for it in `staged`, a staged state built on the same tree, where `staged`
/// tracks the directory, wherever the working tree moved it, and stages nothing below it. A commit
/// of `staged` rehashes only the directories it stages, the root among them.
async fn adopt_rehashed_directories(
    repository: &Arc<RepositoryContext>,
    committed: &State,
    staged: &State,
    delta: &[NodeDelta],
) -> Result<(), BranchError> {
    for change in delta {
        if change.node == ROOT_NODE {
            continue;
        }
        let rehashed = committed
            .node(repository.clone(), change.node)
            .await
            .forward::<BranchError>("reading a rehashed directory")?;
        if !rehashed.is_directory() {
            continue;
        }
        let block = staged
            .block(repository.clone(), NodeBlock::index(change.node))
            .await
            .forward::<BranchError>("reading a staged directory")?;
        staged.node_change_owned(&block, change.node, |node| {
            let tracked = node.is_directory()
                && !node.is_staged()
                && !node.is_dirty_add()
                && !node.is_dirty_copy();
            if tracked {
                node.set_hash_and_size(rehashed.address.hash, rehashed.size);
            }
            tracked
        });
    }
    Ok(())
}

/// Deletes the branches a failed cascade made in linked repositories.
async fn delete_linked_branches(created: Vec<LinkedBranch>, branch: BranchId) {
    futures::stream::iter(created)
        .for_each_concurrent(link::MAX_CONCURRENT_LINK_TASKS, |made| async move {
            if let Err(err) = delete_remote(made.remote, made.repository, branch).await {
                lore_warn!(
                    "Failed to remove branch {branch} from linked repository {}: {err}",
                    made.repository
                );
            }
        })
        .await;
}

/// Access to the branch cascade for the crate's tests.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::BranchError;
    use super::CascadeRepository;
    use super::LinkCascade;
    use super::MovedPins;
    use super::cascade_mounts;
    use super::repin_links;
    use crate::link;
    use crate::lore::BranchId;
    use crate::lore::Hash;
    use crate::lore::RepositoryId;
    use crate::repository::RepositoryContext;
    use crate::repository::RepositoryWriteToken;
    use crate::state::State;

    /// A cascade making `branch`, writing through `token`.
    fn cascade(token: &RepositoryWriteToken, branch: BranchId) -> LinkCascade<'_> {
        LinkCascade {
            token,
            branch,
            name: "",
            category: "",
            dry_run: false,
        }
    }

    /// The size of the future that repins a cascade's links in `state`.
    pub fn repin_links_future_size(
        repository: &Arc<RepositoryContext>,
        token: &RepositoryWriteToken,
        state: &Arc<State>,
    ) -> usize {
        size_of_val(&repin_links(
            &cascade(token, BranchId::default()),
            repository,
            (state, &[]),
            &[],
            (&HashMap::new(), &MovedPins::new()),
            Hash::default(),
        ))
    }

    /// `reached` with where a cascade's branch starts there.
    pub async fn cascade_start(
        reached: link::ReachedRepository,
    ) -> Result<CascadeRepository, BranchError> {
        let start = super::choose_start(&reached).await?;
        if let Some(links) = start.diverged {
            return Err(super::diverged_links(&reached, links));
        }
        Ok(CascadeRepository {
            reached,
            start: start.link,
            revision: start.revision,
        })
    }

    /// The repositories the links of `state`, a revision of `branch`, and of `state_staged`, staged
    /// on it, reach, each with where a cascade's branch starts there, as a branch create settles
    /// them.
    pub async fn linked_starts(
        repository: &Arc<RepositoryContext>,
        token: &RepositoryWriteToken,
        (state, state_staged): (&Arc<State>, Option<&Arc<State>>),
        branch: BranchId,
    ) -> Result<Vec<CascadeRepository>, BranchError> {
        let staged = state_staged.map_or(&[][..], std::slice::from_ref);
        let groups = cascade_mounts(repository, state, staged).await?;
        super::linked_starts(
            &cascade(token, BranchId::from([1; 16])),
            repository,
            (state, state_staged),
            &groups,
            branch,
        )
        .await
    }

    /// Checks that the remote holds the revision a cascade's branch starts at in `linked`.
    pub async fn require_held_start(
        token: &RepositoryWriteToken,
        linked: &CascadeRepository,
    ) -> Result<(), BranchError> {
        super::require_held_start(&cascade(token, BranchId::from([1; 16])), linked).await
    }

    /// Repins the links `state` and the states `staged` on it hold to `linked` onto `branch`,
    /// moving those at `from` to `to`, and stores what that changes, as a cascade does.
    pub async fn repin_links_to(
        repository: &Arc<RepositoryContext>,
        token: &RepositoryWriteToken,
        branch: BranchId,
        (state, staged): (&Arc<State>, &[Arc<State>]),
        linked: RepositoryId,
        (from, to): (Hash, Hash),
    ) -> Result<(Hash, Vec<Option<Hash>>), BranchError> {
        let groups = cascade_mounts(repository, state, staged).await?;
        repin_links(
            &cascade(token, branch),
            repository,
            (state, staged),
            &groups,
            (
                &HashMap::from([(linked, 0)]),
                &MovedPins::from([((linked, from), to)]),
            ),
            state.revision(),
        )
        .await
    }

    /// Writes the repins `state` holds as a revision of `branch` on top of `current_latest`, and
    /// each of `staged` rebased onto it, as a cascade does once it repinned the links.
    pub async fn store_repinned_states(
        repository: &Arc<RepositoryContext>,
        token: &RepositoryWriteToken,
        branch: BranchId,
        (state, staged): (&Arc<State>, &[Arc<State>]),
        current_latest: Hash,
    ) -> Result<(Hash, Vec<Option<Hash>>), BranchError> {
        super::store_repinned_states(
            &cascade(token, branch),
            repository,
            (state, staged),
            current_latest,
        )
        .await
    }
}

/// Archives `branch`, named `name`, whose metadata the metadata key holds locally as `expected`.
/// It swaps the metadata from `expected` to `metadata` with [`ARCHIVED`] set past the time it
/// holds and [`RESTORED`] removed, which says the branch is archived, then releases the name from
/// the branch with a compare-and-swap of the name's mapping, as [`record::archive`] does. A
/// metadata key that holds another value is left as it is, and the archive fails with
/// [`BranchAlreadyExists`] naming the branch, releasing nothing. A mapping that names another
/// branch, or none, is left as it is, and the archive fails with [`BranchNotFound`]. The branch
/// keeps its latest revision. Sends no event.
///
/// The swap comes first, so a restore that read the metadata before it can't finish once the name
/// is released. A restore that reads it after can, where the name no longer maps to the branch,
/// and the release then leaves the name with it. `metadata` must hold no pending restore
/// ([`RESTORING`]): a caller settles one first, as [`delete`] does. A [`RELEASED`] entry stays.
///
/// Returns the archive's future with its answer mapped, without a future of its own.
pub fn archive_record(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    name: &str,
    expected: Hash,
    metadata: Metadata,
) -> impl Future<Output = Result<(), BranchError>> {
    futures::FutureExt::map(
        record::archive::<Branches>(repository, branch, name, expected, metadata),
        move |archived| match archived {
            Ok(true) => Ok(()),
            Ok(false) => Err(BranchError::from(BranchNotFound {
                branch: name.to_string(),
            })),
            Err(err) => Err(err),
        },
    )
}

/// Archives `branch` as [`archive_local`] does, and answers the name it archived and whether the
/// archive changes the branch's names in the local store ([`ArchivedName`]). Refuses the current
/// branch too, and fails with [`BranchNotFound`] where [`archive_local`] answers
/// [`Archived::Already`]. Sends no event.
///
/// A client's dry run makes the checks but archives nothing. That relies on `repository` being
/// built by `RepositoryContext::new_with_state`, or derived from a context it built, as every
/// context of the CLI's archive is: its store then discards the mapping the lookup caches for a
/// name only the remote or the derived id maps, so a release would find no mapping and fail.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn delete(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<ArchivedName, BranchError>> {
    async move {
        // Do not allow deleting the current branch
        let is_current = crate::instance::load_current_anchor(&repository)
            .await
            .is_ok_and(|(_revision, current_branch)| current_branch == branch);
        if is_current {
            return Err(BranchError::from(DeleteCurrent {
                branch: display_name(repository, branch).await,
            }));
        }

        let (archived, name, local) = archive_loop(
            repository.clone(),
            branch,
            repository::discards_mutable_writes(),
        )
        .await?;
        if archived == Archived::Already {
            return Err(BranchError::from(BranchNotFound { branch: name }));
        }
        Ok(ArchivedName { name, local })
    }
}

/// [`delete`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn delete_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<ArchivedName, BranchError>> + Send + 'static {
    delete(repository, branch)
}

/// What [`delete`] archived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchivedName {
    /// The name the branch was archived under.
    pub name: String,
    /// Whether the archive changes the branch's names in the local store: the local store's
    /// mapping of the name, or the id derived from it, names the branch, or the archive settled a
    /// restore there. A name only the remote's mapping names is archived on the remote alone.
    pub local: bool,
}

/// Sends [`LoreEvent::BranchArchive`](event::LoreEvent::BranchArchive) for the branch archived
/// under `name`, with where the archive reached it: the local store, the remote, or both.
pub fn send_archived(name: String, local: bool, remote: bool) {
    event::LoreEvent::BranchArchive(LoreBranchArchiveEventData {
        name: name.into(),
        local: u8::from(local),
        remote: u8::from(remote),
    })
    .send();
}

/// What [`archive_local`] found a branch to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Archived {
    /// The call archived the branch.
    Now,
    /// The branch was archived already: once a stopped restore is settled and a [`RELEASED`] name
    /// released, its name doesn't map to it.
    Already,
}

/// Whether `metadata` records a restore in progress or one that stopped ([`RESTORING`]), or a name a
/// settled restore had claimed ([`RELEASED`]), which an archive of its branch settles or releases.
pub fn holds_pending_name(metadata: &Metadata) -> bool {
    restoring(metadata).is_some() || released(metadata).is_some()
}

/// Whether [`archive_local`] would change the names of `branch` in the local store of
/// `repository`: the store holds its metadata, and the name the metadata records, or the name its
/// [`RESTORING`] or [`RELEASED`] entry records, names the branch there, by the name's mapping or
/// the id derived from it ([`lookup_name_local_unwritten`]). Writes nothing.
///
/// # Errors
///
/// A failed or corrupt read.
pub async fn archives_locally(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<bool, BranchError> {
    let Some((_, metadata)) = local_metadata(repository.clone(), branch).await? else {
        return Ok(false);
    };
    for held in [
        name(&metadata).ok(),
        restoring(&metadata),
        released(&metadata),
    ]
    .into_iter()
    .flatten()
    {
        if lookup_name_local_unwritten(repository.clone(), held)
            .await?
            .is_some_and(|named| named.branch() == branch)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Archives `branch` with [`archive_record`]. Refuses a protected branch, the default branch and a
/// branch without a branch point, and fails where the metadata those checks read fails to read.
/// Checks no current anchor and sends no event. The name in the branch's metadata must map to the
/// branch, as [`load_name_to_id`] looks it up, and otherwise the branch is archived already. A
/// remote that refuses the lookup, or a failed read of the name's mapping or of the derived id's
/// latest or metadata, fails the archive with that error. A branch whose local store maps its name
/// to nothing, and whose name the remote's mapping or the id derived from the name maps to it, is
/// archived again: the lookup caches that mapping and the remote's metadata. Metadata that says the
/// branch is archived while its name maps to it, as an older version's restore or an archive that
/// stopped between its swap and its release leaves it, is archived the same way.
///
/// Metadata that records a restore in progress, or one that stopped ([`RESTORING`]), is settled
/// ([`settle_pending_restore`]): the archive swaps the record out and releases the name it names,
/// then reads again. A branch whose name then maps to it, as one an older version restored while
/// the record stayed, is archived as above. A metadata key that changed since the archive read it,
/// as a restore, a protect or a metadata edit leaves it, sends the archive back to its read. A
/// [`RELEASED`] name other than the branch's own, which a settled restore had claimed, is released
/// before the lookup ([`unmarked`]) where the archive settled none itself, and the entry stays for
/// the next restore to release again and remove. A branch whose name doesn't map to it then answers
/// [`Archived::Already`], unless this archive's settle released a name that mapped to the branch,
/// the claim of the restore it settled: the branch read as live under that name, and answers
/// [`Archived::Now`]. So of two archives that settle one restore, one archives the branch, and an
/// archive that settles a restore stopped before its claim answers [`Archived::Already`], as does
/// one that releases only a [`RELEASED`] name, the claim of a restore settled before.
///
/// The archive reads the mapping of the branch's own name before each settle. A failed read fails
/// the archive before it releases any name, so a later archive can still answer [`Archived::Now`].
/// Once a settle has released a claim, a read that fails, other than as refused or cancelled, counts
/// as the name mapping to the branch. A lookup that fails after a settle released the last name that
/// mapped to the branch answers [`Archived::Now`] where nothing changed the metadata since
/// ([`reads_as_unmapped`]). Otherwise it fails the archive with its error. A call the store throttles
/// once a settle has swapped the record out fails the archive as internal ([`not_to_retry`]).
/// Whether the branch is the default one is read once, before any settle.
///
/// Returns the archive's future with its answer, without a future of its own.
pub fn archive_local(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Archived, BranchError>> {
    futures::FutureExt::map(archive_loop(repository, branch, false), |archived| {
        archived.map(|(archived, _, _)| archived)
    })
}

/// The error of an archive that a call which failed with `err` ends after a settle wrote: an internal
/// error for one the store throttled, and `err` for any other. An archive sent again can find that
/// the restore's claim was the last name of the branch, and answer [`Archived::Already`].
fn not_to_retry(err: BranchError) -> BranchError {
    if err.is_slow_down() {
        BranchError::internal_with_context(err, "archiving a branch whose restore was settled")
    } else {
        err
    }
}

/// What the settles of an archive left of the names that mapped to its branch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettledNames {
    /// It settled no restore.
    Unsettled,
    /// It settled restores and released no claim.
    Unclaimed,
    /// It released a claim. `own_name_held` says whether the branch's own name may map to it: it did
    /// at the last settle, other than by the claim that settle released, or another writer changed
    /// the metadata since.
    Released { own_name_held: bool },
}

impl SettledNames {
    /// Whether a settle released a claim.
    fn released(self) -> bool {
        matches!(self, Self::Released { .. })
    }

    /// What is known of the names once another writer changed the branch's metadata.
    fn changed(self) -> Self {
        if self.released() {
            Self::Released {
                own_name_held: true,
            }
        } else {
            self
        }
    }

    /// The error of an archive that fails with `err`: `err` itself, or, once it settled a restore,
    /// what [`not_to_retry`] makes of it.
    fn failure(self, err: BranchError) -> BranchError {
        if self == Self::Unsettled {
            err
        } else {
            not_to_retry(err)
        }
    }

    /// Whether the settles released the last name that mapped to the branch, and nothing changed its
    /// metadata since.
    fn all_released(self) -> bool {
        matches!(
            self,
            Self::Released {
                own_name_held: false
            }
        )
    }
}

/// [`archive_local`] with the branch's name and whether the archive changes the branch's names in
/// the local store, as [`ArchivedName::local`] says, which stops before each write where
/// `discards`, as a client's dry run does, answering [`Archived::Now`]. A dry run that finds a
/// restore to settle reads the mapping of the branch's own name, as the archive does before the
/// settle, and answers whether the local store holds the metadata the settle would swap.
///
/// Not an `async fn`, which would hold a second copy of its arguments. It copies the name a restore
/// claims from the metadata after it reads the mapping of the branch's own name, so the future holds
/// no copy across the read. The hash a settle wrote is kept where the hash the archive reads is,
/// until the next read compares the two, so the future holds one hash.
#[allow(clippy::manual_async_fn)]
fn archive_loop(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    discards: bool,
) -> impl Future<Output = Result<(Archived, String, bool), BranchError>> {
    async move {
        let mut read = Hash::default();
        let mut names = SettledNames::Unsettled;
        let archived = loop {
            let (read_locally, branch_metadata) = {
                let (found, read_locally, branch_metadata) =
                    archivable_metadata(&repository, branch)
                        .await
                        .map_err(|err| names.failure(err))?;
                if read.is_zero() {
                    refuse_default(&repository, branch, &branch_metadata).await?;
                }
                if found != read {
                    names = names.changed();
                }
                read = found;
                (read_locally, branch_metadata)
            };
            let branch_name = name(&branch_metadata).unwrap_or_default().to_string();
            if branch_name.is_empty() {
                return Err(BranchError::from(BranchNotFound {
                    branch: branch.to_string(),
                }));
            }
            #[cfg(feature = "test-util")]
            crate::test_util::branch_step(crate::test_util::BranchStep::ArchiveMetadataRead).await;
            if restoring(&branch_metadata).is_some() {
                let held = match local_name_mapping(repository.clone(), &branch_name).await {
                    Ok(held) => held == branch,
                    Err(err) if names.released() && !refused_or_cancelled(&err) => true,
                    Err(err) => return Err(names.failure(err)),
                };
                if discards {
                    break (Archived::Now, branch_name, read_locally);
                }
                let pending = restoring(&branch_metadata).unwrap_or_default().to_string();
                let own_name_held = held && !fold_eq(&pending, &branch_name);
                if let Some(settled) = settle_pending_restore(
                    repository.clone(),
                    branch,
                    read,
                    read_locally,
                    branch_metadata,
                    &pending,
                )
                .await
                .map_err(|err| names.failure(err))?
                {
                    read = settled.metadata;
                    names = if settled.released.map_err(not_to_retry)? || names.released() {
                        SettledNames::Released { own_name_held }
                    } else {
                        SettledNames::Unclaimed
                    };
                }
                continue;
            }
            if names == SettledNames::Unsettled
                && !discards
                && let Some(marked) = released(&branch_metadata)
                && !fold_eq(marked, &branch_name)
            {
                release_unless(repository.clone(), branch, marked, unmarked).await?;
            }

            let (mapped, from_remote) =
                match load_name_to_id_located(repository.clone(), &branch_name).await {
                    Ok((held, from_remote)) => (held == branch, from_remote),
                    Err(err) if reads_as_unmapped(&err, names.all_released()) => (false, false),
                    Err(err) => return Err(names.failure(err)),
                };
            if !mapped {
                if names.released() {
                    break (Archived::Now, branch_name, true);
                }
                break (Archived::Already, branch_name, false);
            }
            // The remote's mapping may name the id derived from the name, whose metadata the local
            // store holds and the archive swaps there.
            let local = names.released()
                || !from_remote
                || (read_locally && branch == fallback_id(&branch_name));
            #[cfg(feature = "test-util")]
            crate::test_util::branch_step(crate::test_util::BranchStep::ArchiveLookedUp).await;
            if discards {
                break (Archived::Now, branch_name, local);
            }
            let expected =
                record::expected::<Branches>(repository.clone(), branch, read, read_locally).await;
            match archive_record(
                repository.clone(),
                branch,
                &branch_name,
                expected,
                branch_metadata,
            )
            .await
            {
                Ok(()) => break (Archived::Now, branch_name, local),
                Err(err) if err.is_branch_already_exists() => {
                    lore_debug!(
                        "Branch {branch} changed since the archive read it as {branch_name}"
                    );
                    names = names.changed();
                }
                Err(err) => return Err(names.failure(err)),
            }
        };
        Ok(archived)
    }
}

/// Whether an archive takes `err`, which its lookup of the branch's own name failed with, as the
/// name mapping to nothing. It does where the lookup found no branch, and where `names_released`
/// says that this archive's settles released every name that mapped to the branch, and that the
/// metadata it then read is what its last settle wrote. A restore changes the metadata before it
/// claims a name, so only one settled before its claim can map a name to the branch there, as it can
/// right after a lookup. Failing would lose the answer [`Archived::Now`]: a later archive, with no
/// claim left to release, can answer [`Archived::Already`]. A refusal or a cancel of the call fails
/// the archive.
fn reads_as_unmapped(err: &BranchError, names_released: bool) -> bool {
    err.is_branch_not_found() || (names_released && !refused_or_cancelled(err))
}

/// The name an archive's refusal of `branch`, whose metadata is `metadata`, names: its name, or its
/// ID where it has none.
fn refused_name(branch: BranchId, metadata: &Metadata) -> String {
    match name(metadata).unwrap_or_default() {
        "" => branch.to_string(),
        named => named.to_string(),
    }
}

/// Refuses, as [`archive_local`] does, to archive `branch` where its metadata, `metadata`, marks it
/// protected ([`DeleteProtected`]) or records no branch point ([`DeleteDefault`]). Reads nothing:
/// a check of two fields of the metadata the caller holds.
pub fn refuse_unarchivable(branch: BranchId, metadata: &Metadata) -> Result<(), BranchError> {
    if protected(metadata) {
        return Err(BranchError::from(DeleteProtected {
            branch: refused_name(branch, metadata),
        }));
    }
    if stack(metadata).is_empty() {
        return Err(BranchError::from(DeleteDefault {
            branch: refused_name(branch, metadata),
        }));
    }
    Ok(())
}

/// Refuses, as [`archive_local`] does, to archive `branch`, whose metadata is `metadata`, where it
/// is the repository's default branch ([`DeleteDefault`]). Reads the repository's metadata pointer
/// and its blob, and fails where either fails to read. A repository without metadata, or whose
/// metadata the store doesn't hold or names no default branch, refuses nothing, and nor does one
/// whose pointer the local store lacks and the remote doesn't answer.
pub async fn refuse_default(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    metadata: &Metadata,
) -> Result<(), BranchError> {
    let repository_metadata = match repository::metadata_hash(repository.clone()).await {
        Ok(hash) => strict_metadata(repository.clone(), hash)
            .await
            .forward::<BranchError>("reading the repository metadata"),
        Err(err) => Err(err).forward::<BranchError>("reading the repository metadata pointer"),
    };
    let default_branch = match repository_metadata {
        Ok(repository_metadata) => repository_metadata.get_context(repository::DEFAULT_BRANCH),
        Err(err) if is_absent(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    match default_branch {
        Ok(default_branch) if default_branch == branch => Err(BranchError::from(DeleteDefault {
            branch: refused_name(branch, metadata),
        })),
        Err(err) if !err.is_file_not_found() => {
            Err(err).forward::<BranchError>("reading the repository's default branch")
        }
        _ => Ok(()),
    }
}

/// The metadata of `branch`, as [`load_local_or_remote`] reads it, with its hash and whether the
/// read was local, where the metadata lets [`archive_local`] archive the branch. A protected branch
/// and one without a branch point are refused ([`refuse_unarchivable`]). A branch without metadata
/// fails with [`BranchNotFound`] naming the branch, as does one whose metadata pointer the local
/// store lacks and the remote doesn't answer. A failed read of the metadata fails with its own
/// error, and metadata the store doesn't hold with `AddressNotFound`.
async fn archivable_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<(Hash, bool, Metadata), BranchError> {
    let (read, read_locally) =
        load_local_or_remote(repository.clone(), BranchValue::Metadata, branch).await?;
    let branch_metadata = load_metadata(repository.clone(), read).await?;
    refuse_unarchivable(branch, &branch_metadata)?;
    Ok((read, read_locally, branch_metadata))
}

/// Whether the remote holds `branch` live, which [`delete_remote`] would archive. Sends only a
/// query.
pub async fn remote_holds_live(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<bool, BranchError> {
    match load_remote(remote, repository, branch).await {
        Ok(status) => Ok(!status.deleted),
        Err(err) if err.is_branch_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Archives `branch` on the remote of `repository` with [`delete_remote`], and answers whether
/// the remote accepted the archive. A repository with no remote, or whose remote does not have the
/// branch, has nothing to archive there and answers `false`. A dry run sends no archive: it
/// answers whether the remote holds the branch live ([`remote_holds_live`]), and fails where the
/// query fails, as the archive would.
pub async fn archive_remote(
    repository: &RepositoryContext,
    branch: BranchId,
) -> Result<bool, BranchError> {
    lore_debug!(
        "Attempt archive of branch {branch} on the remote of {}",
        repository.id
    );
    let remote = match repository
        .remote()
        .await
        .forward::<BranchError>("Failed to connect to remote")
    {
        Ok(remote) => remote,
        Err(err) if err.is_no_remote() => {
            lore_debug!("No remote to archive the branch on: {err}");
            return Ok(false);
        }
        Err(err) => return Err(err),
    };
    if execution_context().globals().dry_run() {
        return remote_holds_live(remote, repository.id, branch).await;
    }
    match delete_remote(remote, repository.id, branch).await {
        Ok(()) => Ok(true),
        Err(err) if err.is_branch_not_found() => {
            lore_debug!("No remote branch to archive: {err}");
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// [`archive_remote`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn archive_remote_stacked_in_debug<'a>(
    repository: &'a RepositoryContext,
    branch: BranchId,
) -> impl Future<Output = Result<bool, BranchError>> + Send + 'a {
    archive_remote(repository, branch)
}

/// Archives `branch` in the local store of `repository` with [`delete`], then awaits the archive on
/// the remote that `remote` makes, and sends
/// [`LoreEvent::BranchArchive`](event::LoreEvent::BranchArchive) once the local archive succeeds,
/// with where the archive reaches the branch. A failed remote archive reports the branch as not
/// reached there, except on a dry run, which sends no event: it has no place to report. Answers
/// both archives' results.
///
/// Takes the remote archive as a closure, called once the local archive is done, so that its
/// future and the local archive's don't both take room in this one's.
pub async fn archive_reporting<Remote: Future<Output = Result<bool, BranchError>>>(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    remote: impl FnOnce() -> Remote,
) -> (Result<(), BranchError>, Result<bool, BranchError>) {
    let local_archive = delete(repository, branch).await;
    let remote_archive = remote().await;
    let local_archive = local_archive.map(|archived| match &remote_archive {
        Ok(remote) => send_archived(archived.name, archived.local, *remote),
        Err(_) if execution_context().globals().dry_run() => {}
        Err(_) => send_archived(archived.name, archived.local, false),
    });
    (local_archive, remote_archive)
}

pub async fn delete_remote(
    remote: Arc<Connection>,
    repository: RepositoryId,
    branch: BranchId,
) -> Result<(), BranchError> {
    let remote = remote
        .revision(repository)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?;

    let deleted = remote.branch_delete(branch).await;
    forget_remote(repository, branch);
    // The service answers NOT_FOUND here for one reason only, and callers
    // distinguish the missing-branch case to decide whether to skip. Left as the
    // transport's generic NotFound it is indistinguishable from a real failure.
    match deleted {
        Err(err) if err.is_not_found() => Err(BranchError::BranchNotFound(
            BranchNotFound {
                branch: branch.to_string(),
            }
            .chain_err_from(err, "branch missing on remote"),
        )),
        result => result.forward::<BranchError>("Failed to delete branch on remote"),
    }
}

pub async fn protect(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<(), BranchError> {
    set_protect(repository, branch, true).await?;
    Ok(())
}

/// [`protect`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn protect_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<(), BranchError>> + Send + 'static {
    protect(repository, branch)
}

pub async fn unprotect(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<(), BranchError> {
    set_protect(repository, branch, false).await?;
    Ok(())
}

/// [`unprotect`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn unprotect_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<(), BranchError>> + Send + 'static {
    unprotect(repository, branch)
}

pub fn require_online_for_protect() -> Result<(), BranchError> {
    if execution_context().globals().offline() {
        let mut error = BranchError::from(NoRemote);
        error.push_context("branch protect and unprotect need the remote, and --offline is set");
        return Err(error);
    }
    Ok(())
}

/// Toggles `PROTECT` in the local metadata store with a compare-and-swap from the value read, so a
/// protect never puts back metadata an archive or a restore swapped since; one that finds it
/// changed reads again.
async fn set_protect_local(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    value: bool,
) -> Result<(), BranchError> {
    loop {
        let (read, read_locally) =
            load_local_or_remote(repository.clone(), BranchValue::Metadata, branch).await?;
        let mut branch_metadata = load_metadata(repository.clone(), read).await?;
        #[cfg(feature = "test-util")]
        crate::test_util::branch_step(crate::test_util::BranchStep::ProtectMetadataRead).await;
        branch_metadata
            .set_bool(PROTECT, value)
            .forward::<BranchError>("Failed to update branch protect metadata")?;
        let expected =
            record::expected::<Branches>(repository.clone(), branch, read, read_locally).await;
        match record::swap_metadata::<Branches>(
            repository.clone(),
            branch,
            expected,
            &branch_metadata,
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(err) if err.is_branch_already_exists() => {}
            Err(err) => return Err(err),
        }
    }
}

/// Toggles `PROTECT` on the branch metadata via `BranchMetadataSet` on the remote. Refuses
/// `--offline` with [`NoRemote`], updates only the local store when no remote is configured
/// (local-only repository or server-side context), and returns any other remote connect failure.
async fn set_protect(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    value: bool,
) -> Result<(), BranchError> {
    require_online_for_protect()?;

    match repository.remote().await {
        Ok(_) => {
            crate::metadata::branch::set(
                repository.clone(),
                branch,
                &[PROTECT.as_bytes()],
                &[if value { &[1u8] } else { &[0u8] }],
                &[crate::metadata::MetadataType::Boolean],
            )
            .await
            .forward_with::<BranchError, _>(|| {
                if value {
                    "Failed to protect branch on remote".to_string()
                } else {
                    "Failed to unprotect branch on remote".to_string()
                }
            })?;
        }
        Err(err) if err.is_no_remote() => {
            set_protect_local(&repository, branch, value).await?;
        }
        Err(err) => {
            return Err(err).forward_with::<BranchError, _>(|| {
                if value {
                    "Failed to connect to remote to protect branch".to_string()
                } else {
                    "Failed to connect to remote to unprotect branch".to_string()
                }
            });
        }
    }

    let metadata_hash = metadata_hash(repository.clone(), branch).await?;
    let branch_metadata = load_metadata(repository, metadata_hash)
        .await
        .forward::<BranchError>("Failed to load branch metadata")?;

    if value {
        event::LoreEvent::BranchProtect(LoreBranchProtectEventData {
            name: name(&branch_metadata)?.into(),
        })
        .send();
    } else {
        event::LoreEvent::BranchUnprotect(LoreBranchUnprotectEventData {
            name: name(&branch_metadata)?.into(),
        })
        .send();
    }

    Ok(())
}

/// The ids of the live branches of `repository`, those a name maps to, each as `Ok`, then, where
/// the listing gave up part way, its error as the last item.
pub async fn list(
    repository: Arc<RepositoryContext>,
) -> Result<impl tokio_stream::Stream<Item = Result<Context, BranchError>>, BranchError> {
    let stream = repository
        .read_mutable_store()
        .list(repository.id, KeyType::BranchId, ReadConsistency::Strong)
        .await
        .forward::<BranchError>("Failed to list branches from store")?;

    Ok(stream.map(|listed| {
        listed
            .map(|(_, id)| id.to_context())
            .forward::<BranchError>("Failed to list branches from store")
    }))
}

/// Removes the branches the mappings of `repository` name, as the teardown of a repository does:
/// swaps each mapping from the id it holds to zero, whatever name the branch's metadata holds, and
/// removes the latest and metadata keys of that id, each mapping as the listing reads it. A
/// mapping that changed since the listing is left as it is. A write that fails is logged and the
/// rest go on; a listing that fails part way is logged, and the mappings it didn't reach are left.
pub async fn purge_mapped_branches(repository: Arc<RepositoryContext>) {
    let purged: Result<(), StoreError> = async {
        let mut mappings = repository
            .read_mutable_store()
            .list(repository.id, KeyType::BranchId, ReadConsistency::Strong)
            .await?;
        loop {
            let Some(mapping) = mappings.next().await else {
                return Ok(());
            };
            let (key, id) = mapping?;
            purge_mapped_branch(&repository, key, id).await;
        }
    }
    .await;
    if let Err(err) = purged {
        lore_debug!(
            "Failed to list the branch names of {}: {err}",
            repository.id
        );
    }
}

/// Swaps the mapping `key` from `id` to zero and removes the latest and metadata keys of `id`,
/// logging each write that fails.
async fn purge_mapped_branch(repository: &Arc<RepositoryContext>, key: Hash, id: Hash) {
    let branch = id.to_context();
    if let Err(err) = record::swap_key::<BranchError>(
        repository.clone(),
        key,
        KeyType::BranchId,
        id,
        Hash::default(),
    )
    .await
    {
        lore_debug!("Failed to release a name of branch {branch}: {err}");
    }
    for function in [LATEST, METADATA] {
        if let Err(err) = mutable_delete(repository.clone(), function, branch).await {
            lore_debug!("Failed to remove the {function} key of branch {branch}: {err}");
        }
    }
}

/// The records of the live branches of `repository` at the remote.
pub async fn list_remote(
    remote: Arc<Connection>,
    repository: RepositoryId,
) -> Result<Vec<BranchRecord>, BranchError> {
    let remote = remote
        .revision(repository)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?;

    let response = remote
        .branch_list(None, false)
        .await
        .forward::<BranchError>("Failed to list branches on remote")?;

    Ok(response.list)
}

/// Return `None` when remote enumeration exceeds the caller's branch budget.
pub(crate) async fn list_remote_bounded(
    remote: Arc<Connection>,
    repository: RepositoryId,
    limit: usize,
) -> Result<Option<Vec<BranchRecord>>, BranchError> {
    let remote = remote
        .revision(repository)
        .await
        .forward::<BranchError>("Failed to connect to remote revision service")?;
    let response = remote
        .branch_list_bounded(limit)
        .await
        .forward::<BranchError>("Failed to list branches on remote")?;
    Ok(response.map(|response| response.list))
}

/// Emit the local branches, followed by the archived local branches when `archived` is set, or
/// the remote's branches alone when `remote` is set.
pub async fn list_output(
    repository: Arc<RepositoryContext>,
    remote: bool,
    archived: bool,
) -> Result<(), BranchError> {
    if remote {
        return list_remote_output(repository).await;
    }

    // List local branches
    event::LoreEvent::BranchListBegin(LoreBranchListBeginEventData {
        location: LoreBranchLocation::Local,
    })
    .send();

    let (_current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<BranchError>("Failed to deserialize current revision anchor")?;

    let active_ids = Arc::new(dashmap::DashSet::<BranchId>::new());
    let count = Arc::new(AtomicUsize::new(0));
    const MAX_TASKS: usize = 100;
    let mut tasks = JoinSet::new();
    let mut metadata_stream = list(repository.clone()).await?;
    let listed = loop {
        let id = match metadata_stream.next().await {
            None => break Ok(()),
            Some(Ok(id)) => id,
            Some(Err(err)) => break Err(err),
        };
        let repository = repository.clone();
        let count = count.clone();
        let active_ids = active_ids.clone();
        lore_spawn!(tasks, async move {
            if archived {
                active_ids.insert(id);
            }

            let metadata_hash = metadata_hash(repository.clone(), id).await?;
            let metadata = load_metadata(repository.clone(), metadata_hash).await?;

            let name = branch::name(&metadata)?;
            let category = branch::category(&metadata).unwrap_or(branch::default_category());
            let latest = branch::load_latest(repository.clone(), id)
                .await
                .unwrap_or_default();
            let stack = branch::stack(&metadata);
            let creator = branch::creator(&metadata)?;
            let created = branch::created(&metadata);

            event::LoreEvent::BranchListEntry(LoreBranchListEntryEventData {
                location: LoreBranchLocation::Local,
                id,
                name: name.into(),
                category: category.into(),
                latest,
                stack: LoreArray::<LoreBranchPoint>::from_vec(
                    stack
                        .iter()
                        .map(|parent| LoreBranchPoint {
                            branch: parent.branch,
                            revision: parent.revision,
                        })
                        .collect(),
                ),
                creator: creator.into(),
                created,
                is_current: (id == current_branch) as u8,
                archived: 0,
            })
            .send();

            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

            Ok(())
        });

        let _ = lore_limit_drain_tasks!(tasks, MAX_TASKS, BranchError::internal("Task failed"));
    };

    let _ = lore_drain_tasks!(tasks, BranchError::internal("Task failed"));
    listed?;

    event::LoreEvent::BranchListEnd(LoreBranchListEndEventData {
        location: LoreBranchLocation::Local,
        count: count.load(std::sync::atomic::Ordering::Relaxed) as u64,
    })
    .send();

    // List archived local branches
    if archived {
        event::LoreEvent::BranchListBegin(LoreBranchListBeginEventData {
            location: LoreBranchLocation::Local,
        })
        .send();

        let mut all_metadata = repository
            .read_mutable_store()
            .list(
                repository.id,
                KeyType::BranchMetadata,
                ReadConsistency::Strong,
            )
            .await
            .forward::<BranchError>("Failed to list branch metadata from store")?;

        let archived_count = Arc::new(AtomicUsize::new(0));
        let mut archived_tasks = JoinSet::new();
        let listed = loop {
            let value = match all_metadata.next().await {
                None => break Ok(()),
                Some(Ok((_key, value))) => value,
                Some(Err(err)) => {
                    break Err(err)
                        .forward::<BranchError>("Failed to list branch metadata from store");
                }
            };
            let repository = repository.clone();
            let archived_count = archived_count.clone();
            let active_ids = active_ids.clone();
            lore_spawn!(archived_tasks, async move {
                let metadata = load_metadata(repository.clone(), value).await;
                let Ok(metadata) = metadata else {
                    return Ok(());
                };

                let Ok(id) = branch::id(&metadata) else {
                    return Ok(());
                };

                if active_ids.contains(&id) {
                    return Ok(());
                }

                let name = branch::name(&metadata)?;
                let category = branch::category(&metadata).unwrap_or(branch::default_category());
                let stack = branch::stack(&metadata);
                let creator = branch::creator(&metadata)?;
                let created = branch::created(&metadata);

                event::LoreEvent::BranchListEntry(LoreBranchListEntryEventData {
                    location: LoreBranchLocation::Local,
                    id,
                    name: name.into(),
                    category: category.into(),
                    latest: Hash::default(),
                    stack: LoreArray::<LoreBranchPoint>::from_vec(
                        stack
                            .iter()
                            .map(|parent| LoreBranchPoint {
                                branch: parent.branch,
                                revision: parent.revision,
                            })
                            .collect(),
                    ),
                    creator: creator.into(),
                    created,
                    is_current: 0,
                    archived: 1,
                })
                .send();

                archived_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                Ok(())
            });

            let _ = lore_limit_drain_tasks!(
                archived_tasks,
                MAX_TASKS,
                BranchError::internal("Task failed")
            );
        };

        let _ = lore_drain_tasks!(archived_tasks, BranchError::internal("Task failed"));
        listed?;

        event::LoreEvent::BranchListEnd(LoreBranchListEndEventData {
            location: LoreBranchLocation::Local,
            count: archived_count.load(std::sync::atomic::Ordering::Relaxed) as u64,
        })
        .send();
    }

    Ok(())
}

/// Emit the remote's branch list. A missing connection or a failed listing is an error.
async fn list_remote_output(repository: Arc<RepositoryContext>) -> Result<(), BranchError> {
    let remote = repository
        .remote()
        .await
        .forward::<BranchError>("connecting to the remote")?;
    let list = list_remote(remote, repository.id).await?;

    event::LoreEvent::BranchListBegin(LoreBranchListBeginEventData {
        location: LoreBranchLocation::Remote,
    })
    .send();

    for entry in &list {
        let id = entry.id;
        let name = &entry.name;
        let category = &entry.category;
        let latest = entry.latest;
        let creator = &entry.creator;
        let created = entry.created;
        let stack = &entry.stack;

        event::LoreEvent::BranchListEntry(LoreBranchListEntryEventData {
            location: LoreBranchLocation::Remote,
            id,
            name: name.into(),
            category: category.into(),
            latest,
            creator: creator.into(),
            created,
            stack: LoreArray::<LoreBranchPoint>::from_vec(
                stack.iter().map(LoreBranchPoint::from).collect(),
            ),
            is_current: 0,
            archived: 0,
        })
        .send();
    }

    event::LoreEvent::BranchListEnd(LoreBranchListEndEventData {
        location: LoreBranchLocation::Remote,
        count: list.len() as u64,
    })
    .send();

    Ok(())
}

#[derive(Debug)]
pub struct RevisionListItem {
    pub revision: Hash,
    pub revision_number: u64,
    pub parent_self: Hash,
    pub parent_other: Hash,
    pub parent_self_revision_number: Option<u64>,
    pub parent_other_revision_number: Option<u64>,
    pub metadata: Metadata,
}

impl From<&RevisionListItem> for lore_proto::Revision {
    fn from(revision: &RevisionListItem) -> Self {
        let mut proto_revision = lore_proto::Revision {
            id: revision.revision.into(),
            commit_message: String::default(),
            timestamp: 0,
            created_by: String::default(),
            committed_by: String::default(),
            metadata: Vec::default(),
            parent_self: if revision.parent_self.is_zero() {
                None
            } else {
                Some(revision.parent_self.into())
            },
            parent_other: if revision.parent_other.is_zero() {
                None
            } else {
                Some(revision.parent_other.into())
            },
            number: revision.revision_number,
            parent_self_number: revision.parent_self_revision_number,
            parent_other_number: revision.parent_other_revision_number,
        };
        revision.metadata.walk(|key, value, value_type| {
            let key = std::str::from_utf8(key).unwrap_or("<binary>");
            match key {
                metadata::MESSAGE => {
                    proto_revision.commit_message =
                        std::str::from_utf8(value).unwrap_or("<binary>").to_string();
                }
                metadata::TIMESTAMP => {
                    if value.len() == std::mem::size_of::<u64>() {
                        proto_revision.timestamp = u64::from_le_bytes(value.try_into().unwrap());
                    }
                }
                metadata::CREATED_BY => {
                    if let Ok(value) = std::str::from_utf8(value) {
                        proto_revision.created_by = value.to_string();
                    }
                }
                metadata::COMMITTED_BY => {
                    if let Ok(value) = std::str::from_utf8(value) {
                        proto_revision.committed_by = value.to_string();
                    }
                }
                _ => {
                    let metadata =
                        as_lore_proto_metadata(String::from(key), value, value_type).ok();
                    if let Some(metadata) = metadata {
                        proto_revision.metadata.push(metadata);
                    }
                }
            }
        });

        proto_revision
    }
}

fn as_lore_proto_metadata(
    key: String,
    value: &[u8],
    value_type: MetadataType,
) -> Result<lore_proto::Metadata, MetadataError> {
    let metadata_type = match value_type {
        MetadataType::Address => lore_proto::MetadataType::Address,
        MetadataType::Boolean => lore_proto::MetadataType::Boolean,
        MetadataType::Context => lore_proto::MetadataType::Context,
        MetadataType::Hash => lore_proto::MetadataType::Hash,
        MetadataType::Numeric => lore_proto::MetadataType::Numeric,
        MetadataType::String => lore_proto::MetadataType::String,
        MetadataType::Binary => lore_proto::MetadataType::Binary,
    };
    let value = match value_type {
        MetadataType::Address => Metadata::to_address(value).map(|val| format!("{val}"))?,
        MetadataType::Boolean => Metadata::to_bool(value).map(|val| format!("{val}"))?,
        MetadataType::Context => Metadata::to_context(value).map(|val| format!("{val}"))?,
        MetadataType::Hash => Metadata::to_hash(value).map(|val| format!("{val}"))?,
        MetadataType::Numeric => Metadata::to_u64(value).map(|val| format!("{val}"))?,
        MetadataType::String => Metadata::to_string(value).map(|val| val.to_string())?,
        MetadataType::Binary => format!("<Binary, {} bytes>", value.len()),
    };

    Ok(lore_proto::Metadata {
        key,
        value,
        metadata_type: metadata_type.into(),
    })
}

pub struct RevisionListResult {
    pub revisions: Vec<RevisionListItem>,
    pub has_more: bool,
}

/// Calculate the list of revisions from latest up to the branch point.
///
/// When both `source` and `target` are provided, `branch` may be `None`. When `source` is
/// provided without `target`, the branch is derived from the source revision so `branch` may
/// also be `None`. When `source` is absent, `branch` must be `Some` so the latest revision
/// can be resolved.
pub async fn list_revisions(
    repository: Arc<RepositoryContext>,
    branch: Option<Context>,
    limit: Option<usize>,
    source: Option<Hash>,
    target: Option<Hash>,
) -> Result<RevisionListResult, BranchError> {
    let start_revision_id = if let Some(s) = source {
        s
    } else {
        let b = branch.ok_or_else(|| {
            BranchError::from(InvalidArguments {
                reason: "branch argument is required when source is not provided".into(),
            })
        })?;
        load_latest(repository.clone(), b).await?
    };
    let final_revision_id = if let Some(t) = target {
        t
    } else {
        let b = if let Some(b) = branch {
            b
        } else {
            let state = State::deserialize(repository.clone(), start_revision_id)
                .await
                .forward::<BranchError>("Failed to deserialize revisions state")?;
            state.branch(repository.clone()).await
        };
        let branch_metadata = metadata(repository.clone(), b).await?;
        stack(&branch_metadata)
            .first()
            .map_or_default(|parent| parent.revision)
    };
    let limit = limit.unwrap_or(100);

    let mut walk_count: usize = 1;
    let mut result = RevisionListResult {
        revisions: vec![],
        has_more: false,
    };

    // Loop from source (defaults at latest) until the branch point (or if we hit the limit)
    let mut current_id = start_revision_id;
    lore_debug!("Looping from {} to {}", current_id, final_revision_id);
    while current_id != final_revision_id && !current_id.is_zero() && walk_count <= limit {
        let current_state = State::deserialize(repository.clone(), current_id)
            .await
            .forward::<BranchError>("Failed to deserialize revision state")?;

        let metadata = Metadata::deserialize(repository.clone(), current_state.metadata_hash())
            .await
            .forward::<BranchError>("Failed to deserialize revision metadata")?;

        lore_trace!(
            "current rev {current_id} final {final_revision_id} walk_count {walk_count} limit {limit}"
        );
        let parent_other_revision_number = if !current_state.parent_other().is_zero() {
            let parent_other_state =
                State::deserialize(repository.clone(), current_state.parent_other())
                    .await
                    .forward::<BranchError>("Failed to deserialize parent_other state")?;
            Some(parent_other_state.revision_number())
        } else {
            None
        };

        // The previous item's parent_self is this item, so fill in its revision number.
        if let Some(prev) = result.revisions.last_mut() {
            prev.parent_self_revision_number = Some(current_state.revision_number());
        }

        result.revisions.push(RevisionListItem {
            revision: current_id,
            revision_number: current_state.revision_number(),
            parent_self: current_state.parent_self(),
            parent_other: current_state.parent_other(),
            parent_self_revision_number: None,
            parent_other_revision_number,
            metadata,
        });
        current_id = current_state.parent_self();
        walk_count += 1;
    }

    // The last item's parent_self may point outside this page; resolve it if non-zero.
    if let Some(last) = result.revisions.last_mut()
        && !last.parent_self.is_zero()
    {
        let parent_state = State::deserialize(repository.clone(), last.parent_self)
            .await
            .forward::<BranchError>("Failed to deserialize parent_self state")?;
        last.parent_self_revision_number = Some(parent_state.revision_number());
    }

    if current_id != final_revision_id && !current_id.is_zero() {
        result.has_more = true;
    }

    Ok(result)
}

/// [`list_revisions`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub extern "C" fn list_revisions_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: Option<Context>,
    limit: Option<usize>,
    source: Option<Hash>,
    target: Option<Hash>,
) -> impl Future<Output = Result<RevisionListResult, BranchError>> + Send + 'static {
    list_revisions(repository, branch, limit, source, target)
}

/// Streaming 3-way branch diff over `revision::diff3`. When
/// `auto_resolve` is set, each `DiffItem::Conflict` is re-emitted as
/// `DiffItem::Resolved` if the per-conflict text-merge succeeds —
/// processed inline rather than buffered, so memory stays bounded at
/// one conflict's worth of file realisation regardless of total
/// conflict count. `link_settlement` says what settles two links both
/// sides put at one path.
#[allow(clippy::too_many_arguments)]
pub async fn diff3(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
    tx: mpsc::Sender<Result<DiffItem, BranchError>>,
) -> Result<Diff3Summary, BranchError> {
    Box::pin(diff3_with_source_cap(
        repository,
        source_branch,
        source_revision,
        target_branch,
        target_revision,
        path,
        include_same,
        auto_resolve,
        None,
        None,
        graft_view,
        link_settlement,
        tx,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn diff3_with_source_cap(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    source_cap: Option<usize>,
    history_walk_concurrency: Option<usize>,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
    tx: mpsc::Sender<Result<DiffItem, BranchError>>,
) -> Result<Diff3Summary, BranchError> {
    lore_debug!(
        "Branch diff branch {source_branch} revision {source_revision} -> branch {target_branch} revision {target_revision}"
    );

    // Boxed: a cold path, run once a diff, whose history walks would otherwise make the diff's
    // future as large as theirs.
    let (base_revision, merges) = Box::pin(resolve_diff3_base_and_merges(
        repository.clone(),
        source_branch,
        source_revision,
        target_branch,
        target_revision,
    ))
    .await?;

    diff3_with_base(
        repository,
        base_revision,
        merges,
        source_revision,
        target_revision,
        path,
        include_same,
        auto_resolve,
        source_cap,
        history_walk_concurrency,
        graft_view,
        link_settlement,
        tx,
    )
    .await
}

/// The 3-way diff of `source_revision` and `target_revision` against `base_revision`.
///
/// `base_revision` and `merges` must come from one [`resolve_diff3_base_and_merges`] call for
/// the same two revisions: `merges` is what that base's search proved, and describes no other
/// base.
#[allow(clippy::too_many_arguments)]
pub async fn diff3_with_base(
    repository: Arc<RepositoryContext>,
    base_revision: Hash,
    merges: revision::MergesAcross,
    source_revision: Hash,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    source_cap: Option<usize>,
    history_walk_concurrency: Option<usize>,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
    tx: mpsc::Sender<Result<DiffItem, BranchError>>,
) -> Result<Diff3Summary, BranchError> {
    lore_debug!(
        "Revision diff base {base_revision} source {source_revision} target {target_revision}"
    );

    // Base resolution refuses to answer a zero base, so reaching it is a bug rather than a
    // repository state. Refuse anyway: the alternative is a diff against the empty tree that
    // conflicts on every path on both sides.
    if base_revision.is_zero() {
        lore_error!(
            "Asked for a 3-way diff of revision {source_revision} and revision {target_revision} against a zero base"
        );
        return Err(BranchError::from(Divergent));
    }

    let summary = Diff3Summary {
        base: base_revision,
        source: source_revision,
        target: target_revision,
    };

    let (inner_tx, inner_rx) = mpsc::channel::<Result<DiffItem, StateError>>(256);
    let driver = std::pin::pin!(revision::diff3_with_source_cap(
        repository,
        base_revision,
        source_revision,
        target_revision,
        path,
        include_same,
        source_cap,
        history_walk_concurrency,
        graft_view,
        merges,
        link_settlement,
        inner_tx,
    ));
    relay_revision_diff3(driver, inner_rx, auto_resolve, &tx).await?;

    Ok(summary)
}

/// [`diff3_with_base`] for cross-crate use on a per-request path.
#[allow(clippy::too_many_arguments)]
#[lore_macro::stacked_in_debug]
pub fn diff3_with_base_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    base_revision: Hash,
    merges: revision::MergesAcross,
    source_revision: Hash,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    source_cap: Option<usize>,
    history_walk_concurrency: Option<usize>,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
    tx: mpsc::Sender<Result<DiffItem, BranchError>>,
) -> impl Future<Output = Result<Diff3Summary, BranchError>> + Send + 'static {
    diff3_with_base(
        repository,
        base_revision,
        merges,
        source_revision,
        target_revision,
        path,
        include_same,
        auto_resolve,
        source_cap,
        history_walk_concurrency,
        graft_view,
        link_settlement,
        tx,
    )
}

/// Relays the items of the three-way diff `driver` makes through
/// [`emit_diff_item_with_auto_resolve`].
///
/// A function of its own because its items live across several awaits: kept in
/// the caller's body they would take space in its future beside the diff. The
/// caller pins the diff, which takes the caller's arguments rather than a copy
/// of them. Each item is relayed after the
/// `select!` that received it, and a diff that outlives the channel is awaited
/// after the loop, so no item is held twice.
#[lore_macro::test_pub]
async fn relay_revision_diff3(
    mut driver: Pin<&mut impl Future<Output = Result<Diff3Summary, StateError>>>,
    mut inner_rx: mpsc::Receiver<Result<DiffItem, StateError>>,
    auto_resolve: bool,
    tx: &mpsc::Sender<Result<DiffItem, BranchError>>,
) -> Result<(), BranchError> {
    let mut driven = false;
    loop {
        let item = tokio::select! {
            biased;
            item = inner_rx.recv() => match item {
                Some(item) => item,
                None => break,
            },
            result = &mut driver, if !driven => {
                result.forward::<BranchError>("Failed to calculate branch diff")?;
                driven = true;
                continue;
            }
        };
        let item = item.forward::<BranchError>("Failed to calculate branch diff")?;
        emit_diff_item_with_auto_resolve(item, auto_resolve, tx).await?;
    }
    if !driven {
        driver
            .await
            .forward::<BranchError>("Failed to calculate branch diff")?;
    }

    Ok(())
}

/// Per-`DiffItem` step of `branch::diff3`'s auto-resolve drain. Kept
/// sequential, so that the stream holds one conflict's sides at a time. A
/// conflict it resolves is sent as `DiffItem::Resolved`, holding the source
/// side's change and the change it resolves to.
///
/// The text merge is boxed. Only a conflict with auto-resolve on reaches it,
/// and inline it would make the step as large as the merge for every item.
///
/// Not an `async fn`, which would hold a second copy of its arguments. A
/// resolved conflict replaces the item in place, so the item is held once.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn emit_diff_item_with_auto_resolve(
    mut item: DiffItem,
    auto_resolve: bool,
    tx: &mpsc::Sender<Result<DiffItem, BranchError>>,
) -> impl Future<Output = Result<(), BranchError>> + '_ {
    async move {
        if auto_resolve
            && let DiffItem::Conflict(pair) = &mut item
            && let Some(resolved) = Box::pin(try_auto_resolve_conflict(&pair.0, &pair.1)).await?
        {
            pair.1 = resolved;
            if let DiffItem::Conflict(pair) = item {
                item = DiffItem::Resolved(pair);
            }
        }
        let permit = tx
            .reserve()
            .await
            .map_err(|_closed| Internal::msg("diff3 channel closed"))?;
        permit.send(Ok(item));
        Ok(())
    }
}

/// The change the conflict between `change_from` and `change_to` resolves to where its text merges
/// cleanly by [`crate::merge::TextRules::Lossy`]. It carries the mode [`change::merged_mode`] gives
/// the file.
///
/// A side whose content can't be read leaves the conflict, so that a diff still reports it.
#[lore_macro::test_pub]
async fn try_auto_resolve_conflict(
    change_from: &NodeChange,
    change_to: &NodeChange,
) -> Result<Option<NodeChange>, BranchError> {
    let Some(conflict) =
        crate::merge::text_conflict(change_from, change_to, crate::merge::TextRules::Lossy)
            .await
            .forward::<BranchError>("reading a conflict's nodes")?
    else {
        return Ok(None);
    };
    match crate::merge::merge_conflict_as_text(&conflict).await {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(None),
        Err(err) => {
            lore_debug!(
                "Auto resolve of {} failed, the conflict remains: {err}",
                change_to.path()
            );
            return Ok(None);
        }
    }
    let mut to = change_to.to.clone();
    if let Some(mode) = change::merged_mode(change_from, change_to) {
        to.mode = mode;
    }
    Ok(Some(NodeChange {
        action: change_to.action,
        flags: change_to.flags | change::Flags::ConflictAutomerged,
        from: change_to.from.clone(),
        to,
    }))
}

/// Extends `stack` with the stack of the branch it ends on, until that branch names none: a branch
/// made in a linked repository names its parent alone.
#[lore_macro::test_pub]
async fn complete_stack(
    repository: &Arc<RepositoryContext>,
    stack: &mut Vec<BranchPoint>,
) -> Result<(), BranchError> {
    while let Some(last) = stack.last().map(|point| point.branch) {
        let further = diff3_stack(repository, last, "ancestor").await?;
        let looped = further
            .iter()
            .any(|point| stack.iter().any(|seen| seen.branch == point.branch));
        if further.is_empty() || looped {
            return Ok(());
        }
        stack.extend(further);
    }
    Ok(())
}

/// The stack of `branch` from its metadata, read locally or on the remote, and empty when it can't
/// be read. The remote's refusal of the caller is returned rather than read as no stack. `side`
/// names the branch in the log.
async fn diff3_stack(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    side: &str,
) -> Result<Vec<BranchPoint>, BranchError> {
    let Some(branch_metadata) = absent_unless_refused::<_, _, BranchError>(
        metadata(repository.clone(), branch).await,
        "loading branch metadata",
    )?
    else {
        lore_debug!("No local or remote {side} branch metadata available");
        return Ok(Vec::new());
    };
    let stack = stack(&branch_metadata);
    lore_debug!("Loaded metadata for {side} branch {branch}, found stack {stack:?}");
    Ok(stack)
}

/// Resolve the common-ancestor base revision for a 3-way diff between two
/// branches' tips. Performs the branch-stack walking, branch-point
/// matching, and divergence detection that `diff3_collect` would otherwise
/// run internally — exposed as a standalone function so callers that need
/// to know the base **before** consuming the diff stream (e.g. the v1
/// `RevisionDiff` gRPC handler, which carries the resolved base in its
/// response header) can compute it up front and pass it into
/// `diff3_streaming` without duplicating the work.
///
/// Two branches resolve in two steps.
/// `find_common_ancestor_from_branch_points` reads the stacks for the branch
/// both sides descend from and the revision on it each side branched at, and
/// answers a candidate from those. `search_common_ancestor_from_merges` then walks
/// both histories down to the candidate, and answers the newest revision both
/// walks reach:
///
/// * the candidate, where both walks reach it;
/// * a newer revision, where a merge has already carried one branch into the
///   other, which the branch points cannot show;
/// * a revision numbered at or below the candidate, where both walks stop on it.
///
/// With one exception, described below, the base is a revision both walks
/// reached, so both histories hold it. A committed revision is numbered above
/// each of its parents. So where the walks read both histories and reach no
/// revision in common, at most one side's history holds the candidate. If one
/// side's history holds it, that side made changes on its way to the
/// candidate that the other side does not have. With the candidate as the base,
/// the other side appears to have undone those changes, and a merge could revert
/// them. The resolve therefore fails with `BranchError::Divergent`. The refused
/// candidates include the older of two branch points, which
/// `find_common_ancestor_from_branch_points` answers where it finds no revision
/// the two share.
///
/// Stacks that share no branch are first extended by `complete_stack`. Stacks that
/// still share none fail with `BranchError::InvalidArguments`. Every branch
/// descends from the default branch, so such stacks are an invalid branch
/// configuration, not a history the search failed on.
///
/// Two revisions of one branch take as their candidate the revision where their
/// history lines meet, where `find_common_revision_in_history_lines` finds one.
/// Otherwise the candidate is the branch's branch point. Where the branch has no
/// branch point either, there is no candidate, and the walks search the whole of
/// both histories.
///
/// The exception is a side whose revision is a state numbered 0 that has a
/// parent. A walk stops on a state numbered 0 and does not read its parents, so
/// the walk from such a side leaves that side's history unread.
/// [`State::reparent_onto`] and a merge give a staged state the number 0, and a
/// link's pin can be a staged state. Where the walks reach no revision in common,
/// the resolve keeps the candidate as the base if each side either reached the
/// candidate or its revision is such a state. It fails as above if neither holds
/// for a side, or if there is no candidate.
///
/// A revision committed on a staged state has a state numbered 0 in its history.
/// A link merge committed over a change staged inside the link leaves one. A walk
/// from that revision stops on the state numbered 0, or, where the revision is
/// numbered at or below the candidate, on the revision itself: a commit numbers a
/// revision one above its highest-numbered parent, and a staged parent counts as
/// 0. Either way the walk does not read the history below the state numbered 0,
/// and does not excuse that side. Where the walks reach no revision in common and
/// no other walk of that side reaches the candidate, the resolve fails, although
/// that history can hold the candidate.
///
/// Never returns the zero revision.
pub fn resolve_diff3_base(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
) -> impl Future<Output = Result<Hash, BranchError>> + Send {
    futures::FutureExt::map(
        resolve_diff3_base_and_merges(
            repository,
            source_branch,
            source_revision,
            target_branch,
            target_revision,
        ),
        |resolved| resolved.map(|(base, _merges)| base),
    )
}

/// [`resolve_diff3_base`], also answering what the search for the base proved about merges
/// between the two branches: [`revision::MergesAcross::NoneAboveBase`] where the branches differ
/// and no merge in the repository joins them above the base. Where either history holds a state
/// numbered 0 that has a parent, `NoneAboveBase` can be answered without proof. Where one of the
/// two revisions is such a state, that answer is on purpose: with it, a 3-way diff skips, for each
/// conflict in the repository, the check of whether either side's change was already merged into
/// the other. That check compares revision numbers, and would read a side's change last made in a
/// state numbered 0 as merged wherever it finds a merge from that side.
pub async fn resolve_diff3_base_and_merges(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
) -> Result<(Hash, revision::MergesAcross), BranchError> {
    lore_debug!(
        "Resolve diff base between source branch {source_branch} revision {source_revision} and target branch {target_branch} revision {target_revision}"
    );

    let candidate = if source_branch != target_branch {
        let mut source_stack = diff3_stack(&repository, source_branch, "source").await?;
        let mut target_stack = diff3_stack(&repository, target_branch, "target").await?;
        let mut completed = false;
        let candidate = loop {
            let found = find_common_ancestor_from_branch_points(
                repository.clone(),
                source_branch,
                source_revision,
                &source_stack,
                target_branch,
                target_revision,
                &target_stack,
            )
            .await?;
            if found.is_some() || completed {
                break found;
            }
            Box::pin(async {
                complete_stack(&repository, &mut source_stack).await?;
                complete_stack(&repository, &mut target_stack).await
            })
            .await?;
            completed = true;
        };
        let Some(candidate) = candidate else {
            return Err(InvalidArguments {
                reason: format!(
                    "source branch {source_branch} and target branch {target_branch} have no common branch in their branch stacks"
                ),
            }
            .into());
        };

        lore_debug!("Branch points give base candidate {candidate}");

        candidate
    } else {
        let branch_point = diff3_stack(&repository, source_branch, "source")
            .await?
            .first()
            .map(|parent| parent.revision);
        let candidate = Box::pin(find_common_revision_in_history_lines(
            repository.clone(),
            source_revision,
            target_revision,
        ))
        .await?
        .or(branch_point)
        .unwrap_or_default();

        lore_debug!("History lines give base candidate {candidate}");

        candidate
    };

    // Boxed: a cold path, run once a diff, whose walks would otherwise make every caller's future
    // as large as theirs.
    let search = Box::pin(search_common_ancestor_from_merges(
        repository.clone(),
        source_branch,
        source_revision,
        target_branch,
        target_revision,
        candidate,
    ))
    .await?;
    let base_revision = match search.found {
        Some(found) => found,
        None if search.floor_unrefuted && !candidate.is_zero() => candidate,
        None => {
            return Err(BranchError::from(Divergent)).forward_with::<BranchError, _>(|| {
                let above_candidate = if candidate.is_zero() {
                    String::new()
                } else {
                    format!(" at or above candidate {candidate}")
                };
                format!(
                    "resolving the diff base of branch {source_branch} revision {source_revision} and branch {target_branch} revision {target_revision}, which share no revision{above_candidate}"
                )
            });
        }
    };
    // A branch's own history merges into itself, so the search proves nothing between a branch
    // and itself.
    let merges = if search.none_above_floor && source_branch != target_branch {
        revision::MergesAcross::NoneAboveBase
    } else {
        revision::MergesAcross::Unknown
    };

    lore_debug!(
        "Resolved diff base {base_revision} for source branch {source_branch} revision {source_revision} and target branch {target_branch} revision {target_revision}"
    );

    Ok((base_revision, merges))
}

/// [`resolve_diff3_base_and_merges`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub extern "C" fn resolve_diff3_base_and_merges_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
) -> impl Future<Output = Result<(Hash, revision::MergesAcross), BranchError>> + Send + 'static {
    resolve_diff3_base_and_merges(
        repository,
        source_branch,
        source_revision,
        target_branch,
        target_revision,
    )
}

/// `diff3` minus the streaming wrapper. Resolves the common ancestor
/// from branch points and then uses `revision::diff3_collect` to calculate
/// the set of changes between branches with respect to the common ancestor
/// as the base revision. Auto-resolve runs over the full conflict set if
/// `auto_resolve` is true.
#[allow(clippy::too_many_arguments)]
pub async fn diff3_collect(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
) -> Result<DiffResult, BranchError> {
    diff3_collect_with_graft(
        repository,
        source_branch,
        source_revision,
        target_branch,
        target_revision,
        path,
        include_same,
        auto_resolve,
        None,
        revision::LinkSettlement::Tree,
    )
    .await
}

/// `diff3_collect` that may adopt whole out-of-view subtrees.
///
/// `graft_view` decides which subtrees the view excludes. `None` disables
/// adoption and gives the unmodified walk. `link_settlement` says what
/// settles two links both sides put at one path.
#[allow(clippy::too_many_arguments)]
pub fn diff3_collect_with_graft(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
) -> impl Future<Output = Result<DiffResult, BranchError>> {
    futures::FutureExt::map(
        diff3_collect_into(
            repository,
            source_branch,
            source_revision,
            target_branch,
            target_revision,
            path,
            include_same,
            auto_resolve,
            graft_view,
            link_settlement,
            revision::Dropped,
        ),
        |collected| collected.map(|(diff, _)| diff),
    )
}

/// [`diff3_collect_with_graft`] for cross-crate use on a per-request path.
#[allow(clippy::too_many_arguments)]
#[lore_macro::stacked_in_debug]
pub extern "C" fn diff3_collect_with_graft_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
) -> impl Future<Output = Result<DiffResult, BranchError>> + Send + 'static {
    diff3_collect_with_graft(
        repository,
        source_branch,
        source_revision,
        target_branch,
        target_revision,
        path,
        include_same,
        auto_resolve,
        graft_view,
        link_settlement,
    )
}

/// `diff3_collect_with_graft`, also answering `resolved_sources`, extended with the source side's
/// change of each conflict the auto-resolve resolves, in the order of the changes they resolve to.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) async fn diff3_collect_into<S: Extend<NodeChange>>(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    path: Option<RelativePath>,
    include_same: bool,
    auto_resolve: bool,
    graft_view: Option<Arc<crate::filter::Filter>>,
    link_settlement: revision::LinkSettlement,
    mut resolved_sources: S,
) -> Result<(DiffResult, S), BranchError> {
    let (summary, items) = crate::util::collect_stream::collect_stream_with_summary(|tx| {
        diff3(
            repository,
            source_branch,
            source_revision,
            target_branch,
            target_revision,
            path,
            include_same,
            auto_resolve,
            graft_view,
            link_settlement,
            tx,
        )
    })
    .await?;
    let diff = revision::diff_result_from_summary_and_items(summary, items, &mut resolved_sources);
    Ok((diff, resolved_sources))
}

/// Where two branches meet according to their branch stacks.
#[lore_macro::test_pub]
#[derive(Debug)]
struct SharedBranchPoint {
    /// Branch both sides descend from.
    branch: BranchId,
    /// Revision on the shared branch the source side descends from.
    source_point: Hash,
    /// Revision on the shared branch the target side descends from.
    target_point: Hash,
}

/// Candidate for the common ancestor of two branches, from their branch points.
///
/// The branch stacks name the branch both sides descend from and the revision on
/// it each side branched at, matched on branch id alone. From those two points:
///
/// * the same revision on both sides is the answer;
/// * otherwise only the higher numbered one can reach the other by following
///   parents, so that line is followed back to the lower one;
/// * failing that the branch was rewritten and the two points sit on lines that
///   only meet further down, so both lines are followed past the lower point;
/// * failing that, within the search depth, the lower branch point is returned.
///
/// The last case is a guess, not a proven ancestor. The two points can be further
/// apart on one line than the search depth, which happens on a busy default
/// branch. The lower point is then the ancestor. The line under one of the points
/// can also have been rewritten. The lower point can then be in only one of the
/// two histories.
///
/// `None` only when the stacks name no branch in common. Every branch is created
/// from another, so that is an invalid branch configuration rather than a history
/// the search failed on, and the caller treats it as fatal.
#[lore_macro::test_pub]
async fn find_common_ancestor_from_branch_points(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    source_stack: &[BranchPoint],
    target_branch: BranchId,
    target_revision: Hash,
    target_stack: &[BranchPoint],
) -> Result<Option<Hash>, BranchError> {
    lore_debug!(
        "Find common ancestor from branch points of source branch {source_branch} revision {source_revision} and target branch {target_branch} revision {target_revision}"
    );

    let Some(shared) = find_shared_branch_point(
        source_branch,
        source_revision,
        source_stack,
        target_branch,
        target_revision,
        target_stack,
    ) else {
        return Ok(None);
    };
    if shared.source_point == shared.target_point {
        lore_debug!(
            "Found common branch {} in the branch stacks, both sides at branch point {}",
            shared.branch,
            shared.source_point
        );
        return Ok(Some(shared.source_point));
    }

    let (source_number, target_number) = join!(
        revision_number_or_zero(repository.clone(), shared.source_point),
        revision_number_or_zero(repository.clone(), shared.target_point)
    );
    lore_debug!(
        "Found common branch {} in the branch stacks, source branch point {} -> {source_number} and target branch point {} -> {target_number}",
        shared.branch,
        shared.source_point,
        shared.target_point
    );
    // Only the higher numbered point can reach the other, a revision's number
    // being one past its parents'. On equal numbers the source is taken as the
    // newer and so the target as the older, by definition rather than by
    // measurement: neither reaches the other, and the target is the side being
    // diffed into.
    let (newer_point, newer_number, older_point, older_number) = if source_number >= target_number {
        (
            shared.source_point,
            source_number,
            shared.target_point,
            target_number,
        )
    } else {
        (
            shared.target_point,
            target_number,
            shared.source_point,
            source_number,
        )
    };

    // TODO(mjansson): By keeping branch epochs and sequentially force push, we can
    //                 avoid trying to detect divergence here if branch points are known
    //                 to be from the same epoch
    let line_search = if source_number == target_number {
        // Two revisions of one number are never one another's ancestor, so the
        // points are divergent on the numbers alone and following the line would
        // spend its whole budget establishing that.
        HistoryLineSearch::Diverged
    } else {
        Box::pin(find_revision_in_history_line(
            repository.clone(),
            newer_point,
            newer_number,
            older_point,
            older_number,
        ))
        .await?
    };

    match line_search {
        HistoryLineSearch::Reached => return Ok(Some(older_point)),
        HistoryLineSearch::Diverged => {
            if let Some(shared_revision) = Box::pin(find_common_revision_in_history_lines(
                repository,
                newer_point,
                older_point,
            ))
            .await?
            {
                lore_debug!("Branch point lines meet at {shared_revision}");
                return Ok(Some(shared_revision));
            }
        }
        HistoryLineSearch::Exhausted => {
            lore_debug!("Skipping the search for where the lines meet, the budget is spent");
        }
    }

    lore_warn!(
        "Found no revision shared by branch point {newer_point} -> {newer_number} and branch point {older_point} -> {older_number} on common branch {}, using {older_point} -> {older_number} as the base candidate",
        shared.branch
    );

    Ok(Some(older_point))
}

/// Match the two branch stacks to find the branch they share and the revision on
/// it each side descends from. `None` means the stacks share no branch, which
/// cannot happen for branches created from one another.
///
/// A branch is its own shared branch when the other side's stack names it: the
/// point on that side is then its tip, since the branch carries all of its own
/// history.
#[lore_macro::test_pub]
fn find_shared_branch_point(
    source_branch: BranchId,
    source_revision: Hash,
    source_stack: &[BranchPoint],
    target_branch: BranchId,
    target_revision: Hash,
    target_stack: &[BranchPoint],
) -> Option<SharedBranchPoint> {
    if let Some(source_parent) = source_stack
        .iter()
        .find(|source_parent| source_parent.branch == target_branch)
    {
        return Some(SharedBranchPoint {
            branch: target_branch,
            source_point: source_parent.revision,
            target_point: target_revision,
        });
    }

    for target_parent in target_stack.iter() {
        if target_parent.branch == source_branch {
            return Some(SharedBranchPoint {
                branch: source_branch,
                source_point: source_revision,
                target_point: target_parent.revision,
            });
        }

        if let Some(source_parent) = source_stack
            .iter()
            .find(|source_parent| source_parent.branch == target_parent.branch)
        {
            return Some(SharedBranchPoint {
                branch: target_parent.branch,
                source_point: source_parent.revision,
                target_point: target_parent.revision,
            });
        }
    }

    None
}

async fn revision_number_or_zero(repository: Arc<RepositoryContext>, revision: Hash) -> u64 {
    match State::deserialize(repository, revision).await {
        Ok(state) => state.revision_number(),
        Err(err) => {
            lore_warn!("Could not read revision {revision} to bound a history search: {err}");
            0
        }
    }
}

/// Outcome of following one history line back to a revision.
#[lore_macro::test_pub]
#[derive(Debug, PartialEq, Eq)]
enum HistoryLineSearch {
    /// The line reached the revision, so the two are on one line.
    Reached,
    /// The line passed below the revision's number without reaching it, so the
    /// two are on lines that split somewhere further down.
    Diverged,
    /// The walk stopped at its revision budget, which proves neither.
    Exhausted,
}

/// Follow `newer_revision`'s history line back to `older_revision` to establish
/// that the two sit on one line, which makes the older one their base.
///
/// Self parents only. A revision merged in from elsewhere is not on this line,
/// and `search_common_ancestor_from_merges` is what reaches those.
///
/// Only this direction can succeed: a revision's number is one past its parents',
/// so a walk backwards never reaches a higher numbered revision. The walk stops
/// once the line drops below `older_revision_number`, and after
/// `MAX_DIVERGENT_HISTORY_LENGTH` revisions. It fails where a batch of the line
/// fails to load, as [`find::batch_load_history`] describes.
///
/// The two ways of not finding it are worth telling apart.
/// [`HistoryLineSearch::Diverged`] is a result: the line went past where the
/// revision would have been. [`HistoryLineSearch::Exhausted`] is an absence of
/// one, and searching the two lines for where they meet - which is bounded the
/// same way - cannot do better from there.
#[lore_macro::test_pub]
async fn find_revision_in_history_line(
    repository: Arc<RepositoryContext>,
    newer_revision: Hash,
    newer_revision_number: u64,
    older_revision: Hash,
    older_revision_number: u64,
) -> Result<HistoryLineSearch, BranchError> {
    lore_debug!(
        "Follow {newer_revision} -> {newer_revision_number} back to {older_revision} -> {older_revision_number}"
    );

    if newer_revision == older_revision {
        return Ok(HistoryLineSearch::Reached);
    }

    let mut line = load_history_line(repository.clone(), newer_revision).await?;
    let mut scanned = 0;

    let cancellation = CancellationCheck::current();
    loop {
        cancellation.check()?;
        if line[scanned..]
            .iter()
            .any(|&(_, revision)| revision == older_revision)
        {
            lore_debug!(
                "Revision {older_revision} -> {older_revision_number} is on the line from {newer_revision}"
            );
            return Ok(HistoryLineSearch::Reached);
        }
        scanned = line.len();

        if history_reached_floor(&line, older_revision_number) {
            lore_debug!(
                "Line from {newer_revision} passed revision number {older_revision_number} without reaching {older_revision}"
            );
            return Ok(HistoryLineSearch::Diverged);
        }

        if line.len() >= MAX_DIVERGENT_HISTORY_LENGTH {
            lore_warn!(
                "Reached maximum history depth of {MAX_DIVERGENT_HISTORY_LENGTH} following {newer_revision} back to {older_revision}"
            );
            return Ok(HistoryLineSearch::Exhausted);
        }

        if load_additional_history(repository.clone(), &mut line).await? {
            lore_debug!(
                "Line from {newer_revision} ran out without reaching {older_revision} -> {older_revision_number}"
            );
            return Ok(HistoryLineSearch::Diverged);
        }
    }
}

/// Follow both history lines back until they meet, for the case where neither
/// revision is on the other's line because the branch under them was rewritten.
///
/// Self parents only, on both sides, so the revision found is where the two lines
/// converge rather than the newest revision the two can reach through merges.
///
/// The lines meet as [`history::meet`] describes, each loaded a batch at a time
/// and capped at `MAX_DIVERGENT_HISTORY_LENGTH`. A batch is loaded only for a
/// line `meet` waits on, with every revision passed, which is the line whose
/// oldest revision has the higher number, or both at equal numbers. `Ok(None)`
/// means a line ended, or reached the cap, before the lines met. A line whose
/// revision numbers do not decrease fails the search, as does a batch that fails
/// to load, as [`find::batch_load_history`] describes. The two lines' loads run
/// to their end before a failure of either is returned, as each can be writing
/// the states it read to the local store.
#[lore_macro::test_pub]
async fn find_common_revision_in_history_lines(
    repository: Arc<RepositoryContext>,
    self_revision: Hash,
    other_revision: Hash,
) -> Result<Option<Hash>, BranchError> {
    lore_debug!("Follow {self_revision} and {other_revision} back until the lines meet");

    // Both lines are fetched at once. Each is a round trip when the history is not
    // cached, and neither depends on the other.
    let (self_line, other_line) = join!(
        load_history_line(repository.clone(), self_revision),
        load_history_line(repository.clone(), other_revision)
    );
    let (mut self_line, mut other_line) = (self_line?, other_line?);

    let mut self_ended = false;
    let mut other_ended = false;
    let mut self_loaded = 0;
    let mut other_loaded = 0;
    let mut passed = (0, 0);

    let cancellation = CancellationCheck::current();
    loop {
        cancellation.check()?;
        for (line, loaded) in [(&self_line, self_loaded), (&other_line, other_loaded)] {
            if let Some((number, revision)) =
                history::out_of_order(|index| line.get(index).copied(), loaded)
            {
                return Err(BranchError::internal(format!(
                    "the history line is out of order at revision {revision}, numbered {number}"
                )));
            }
        }
        self_loaded = self_line.len();
        other_loaded = other_line.len();

        if let Some((shared, _)) = history::meet(
            |index| self_line.get(index).copied(),
            |index| other_line.get(index).copied(),
            &mut passed,
        ) {
            return Ok(self_line.get(shared).map(|&(_, revision)| revision));
        }

        let self_waits = passed.0 == self_line.len();
        let other_waits = passed.1 == other_line.len();
        if (self_waits && self_ended) || (other_waits && other_ended) {
            return Ok(None);
        }
        if (self_waits && self_line.len() >= MAX_DIVERGENT_HISTORY_LENGTH)
            || (other_waits && other_line.len() >= MAX_DIVERGENT_HISTORY_LENGTH)
        {
            lore_warn!(
                "Reached maximum history depth of {MAX_DIVERGENT_HISTORY_LENGTH} following {self_revision} and {other_revision} back to a shared revision"
            );
            return Ok(None);
        }

        // Two round trips that need not wait on each other, where both lines wait.
        let (self_batch, other_batch) = join!(
            async {
                if self_waits {
                    self_ended =
                        load_additional_history(repository.clone(), &mut self_line).await?;
                }
                Ok::<_, BranchError>(())
            },
            async {
                if other_waits {
                    other_ended =
                        load_additional_history(repository.clone(), &mut other_line).await?;
                }
                Ok::<_, BranchError>(())
            }
        );
        self_batch?;
        other_batch?;
    }
}

/// Load a line of revisions from `revision` backward through self parents, each
/// with its revision number. Falls back to a walk that reads each state as
/// `repository` reads it, from the remote where it has one, when the batch load
/// comes back empty, as where the store lacks `revision` and the remote cannot
/// list its line. Fails where the batch load does, as [`find::batch_load_history`]
/// describes.
#[lore_macro::test_pub]
async fn load_history_line(
    repository: Arc<RepositoryContext>,
    revision: Hash,
) -> Result<Vec<(u64, Hash)>, BranchError> {
    let mut history = find::batch_load_history(repository.clone(), revision)
        .await
        .forward::<BranchError>("loading the first batch of a history line")?;
    if !history.is_empty() {
        // The caller extends this a batch at a time up to the search depth, so
        // take the growth in one allocation rather than a copy per doubling.
        history.reserve(MAX_DIVERGENT_HISTORY_LENGTH.saturating_sub(history.len()));
        return Ok(history);
    }

    lore_debug!(
        "Found no revision from {revision} in a batch, reading the line's states one at a time"
    );

    let mut history = Vec::new();
    let Ok(mut state_iter) = state::State::deserialize(repository.clone(), revision).await else {
        return Ok(history);
    };
    history.push((state_iter.revision_number(), revision));

    while history.len() < find::BATCH_COUNT && !state_iter.parent_self().is_zero() {
        let revision_next = state_iter.parent_self();
        let Ok(state_next) = state::State::deserialize(repository.clone(), revision_next).await
        else {
            break;
        };
        history.push((state_next.revision_number(), revision_next));
        state_iter = state_next;
    }

    Ok(history)
}

/// Whether the oldest revision of `history` is numbered at or below
/// `floor_revision_number`. An empty line counts as reached.
#[lore_macro::test_pub]
fn history_reached_floor(history: &[(u64, Hash)], floor_revision_number: u64) -> bool {
    history
        .last()
        .is_none_or(|&(number, _)| number <= floor_revision_number)
}

/// Extend a line with the next batch of older revisions. Returns whether the line
/// ran out: nothing below its oldest revision could be loaded. Fails where the
/// batch load does, as [`find::batch_load_history`] describes.
#[lore_macro::test_pub]
async fn load_additional_history(
    repository: Arc<RepositoryContext>,
    history: &mut Vec<(u64, Hash)>,
) -> Result<bool, BranchError> {
    let Some(&(_, last)) = history.last() else {
        return Ok(true);
    };

    let additional = find::batch_load_history(repository.clone(), last)
        .await
        .forward::<BranchError>("loading the next batch of a history line")?;
    let fresh = find::below(&additional, last);
    if fresh.is_empty() {
        return Ok(true);
    }

    history.extend_from_slice(fresh);
    Ok(false)
}

struct WalkVisit {
    source: bool,
    target: bool,
}

/// State shared by every walker of one `search_common_ancestor_from_merges` search.
struct AncestorWalk {
    /// Which of the two walks has reached each revision. A revision reached by
    /// both is a common ancestor.
    visited: DashMap<Hash, WalkVisit>,
    /// Highest-numbered revision reached by both walks. Never seeded with the
    /// caller's floor, so a search that finds nothing stays distinguishable from
    /// one that finds the floor.
    common: RwLock<Option<(u64, Hash)>>,
    /// Revision the walks stop at, the caller's candidate. Zero searches the
    /// whole history.
    floor_revision: Hash,
    /// Revision number of [`Self::floor_revision`], which the walks may not go
    /// below.
    floor_revision_number: u64,
    /// First read failure that cut a walk short, kept so the search can report
    /// an incomplete history rather than an absent common ancestor.
    failure: RwLock<Option<StateError>>,
    /// The source's and the target's revisions, in that order: where the walk
    /// [`search_common_ancestor_from_merges`] spawns for each side starts, as
    /// opposed to the walks spawned for a merge's other parent.
    starts: [Hash; 2],
    /// One flag for each side, source first. A side's flag is set where its
    /// revision in [`Self::starts`] is a state numbered 0 that has a parent and
    /// the side's walk stops there, unless another walk reached that revision
    /// first. The walks then met there, and the search does not read the flag.
    /// The walk does not read that state's parents, so the history below the
    /// state is unread. [`State::reparent_onto`] and a merge give a staged state
    /// the number 0.
    started_on_staged: [AtomicBool; 2],
    /// The permits of the walks' pagers to request pages ahead, as [`find::lines_ahead`] gives
    /// them.
    lines_ahead: Arc<Semaphore>,
}

impl AncestorWalk {
    fn new(floor_revision: Hash, floor_revision_number: u64, starts: [Hash; 2]) -> Self {
        Self {
            visited: DashMap::new(),
            common: RwLock::new(None),
            floor_revision,
            floor_revision_number,
            failure: RwLock::new(None),
            starts,
            started_on_staged: [AtomicBool::new(false), AtomicBool::new(false)],
            lines_ahead: find::lines_ahead(),
        }
    }

    /// Keeps `err` as the failure the search reports, unless an earlier walk failed first.
    async fn record_failure(&self, err: StateError) {
        let mut failure = self.failure.write().await;
        if failure.is_none() {
            *failure = Some(err);
        }
    }

    async fn prune_at_or_below(&self) -> u64 {
        match *self.common.read().await {
            Some((found_revision_number, _found_revision)) => {
                std::cmp::max(found_revision_number, self.floor_revision_number)
            }
            None => self.floor_revision_number,
        }
    }

    /// If `revision` is the side's revision in [`Self::starts`], and its `state` is numbered 0 and
    /// has a parent, sets the side's flag in [`Self::started_on_staged`]: the target's when
    /// `is_target` is true, and the source's otherwise. Called where a walk stops on `state`
    /// without reading its parents. A state with no parent has no history below it to leave
    /// unread.
    fn record_start_on_staged(&self, revision: Hash, state: &State, is_target: bool) {
        let side = usize::from(is_target);
        if revision == self.starts[side]
            && state.revision_number() == 0
            && !(state.parent_self().is_zero() && state.parent_other().is_zero())
        {
            self.started_on_staged[side].store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Waits for every walk of `tasks`. A walk that panicked or was cancelled left history
    /// unwalked, so it counts as a failure to read it.
    async fn join(&self, tasks: &mut JoinSet<()>) {
        while let Some(joined) = tasks.join_next().await {
            if let Err(err) = joined {
                let mut failure = self.failure.write().await;
                if failure.is_none() {
                    *failure = Some(StateError::internal_with_context(
                        err,
                        "Failed to walk a history line for a common ancestor",
                    ));
                }
            }
        }
    }
}

async fn find_ancestor_walker(
    repository: Arc<RepositoryContext>,
    revision_start: Hash,
    walk: Arc<AncestorWalk>,
    is_target: bool,
) {
    let mut tasks = JoinSet::new();

    let mut revision = revision_start;
    let mut pager: find::LinePager =
        find::LinePager::new(repository.clone(), walk.lines_ahead.clone());
    let mut below = u64::MAX;
    let cancellation = CancellationCheck::current();
    while revision != Hash::default() {
        // The search checks for cancellation itself once every walk has joined.
        if cancellation.check().is_err() {
            break;
        }
        // Read the line a page at a time rather than a revision per request, no further down than
        // the walks prune: the floor, or the newest common ancestor found so far. A refused page
        // leaves each state to be read on its own below.
        if pager.paging() {
            let floor = walk.prune_at_or_below().await;
            if pager.page_in(revision, below, floor).await.is_err() {
                break;
            }
        }
        let state = match state::State::deserialize(repository.clone(), revision).await {
            Ok(state) => state,
            Err(err) => {
                lore_warn!("Could not deserialize state for {revision} - aborting walk: {err}");
                walk.record_failure(err).await;
                break;
            }
        };

        // Guard scope is this statement and no arm awaits, so the concurrent
        // sibling walkers sharing `visited` cannot build a wait cycle.
        #[allow(clippy::disallowed_methods)]
        let both_visited = match walk.visited.entry(revision) {
            Entry::Occupied(mut visited) => {
                let visited = visited.get_mut();
                if is_target {
                    // If encountering a circular dependency, iteration can stop.
                    if visited.target {
                        break;
                    }
                    visited.target = true;
                } else {
                    // If encountering a circular dependency, iteration can stop.
                    if visited.source {
                        break;
                    }
                    visited.source = true;
                }
                visited.source && visited.target
            }
            Entry::Vacant(entry) => {
                entry.insert(WalkVisit {
                    source: !is_target,
                    target: is_target,
                });
                false
            }
        };

        let state_revision = state.revision();
        let state_revision_number = state.revision_number();

        if both_visited {
            let mut common = walk.common.write().await;

            if let Some((found_revision_number, _found_revision)) = *common {
                if state_revision_number > found_revision_number {
                    *common = Some((state_revision_number, state_revision));
                }
            } else {
                *common = Some((state_revision_number, state_revision));
            }

            break;
        }

        if state_revision_number <= walk.prune_at_or_below().await {
            walk.record_start_on_staged(revision, &state, is_target);
            break;
        }

        if revision == walk.floor_revision {
            break;
        }

        let parent_other = state.parent_other();
        if parent_other != Hash::default() {
            lore_spawn!(tasks, {
                let repository = repository.clone();
                let walk = walk.clone();
                async move {
                    find_ancestor_walker_recurse(repository, parent_other, walk, is_target).await;
                }
            });
        }

        below = state_revision_number;
        revision = state.parent_self();
    }

    pager.finish().await;
    walk.join(&mut tasks).await;
}

fn find_ancestor_walker_recurse(
    repository: Arc<RepositoryContext>,
    revision_start: Hash,
    walk: Arc<AncestorWalk>,
    is_target: bool,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(find_ancestor_walker(
        repository,
        revision_start,
        walk,
        is_target,
    ))
}

/// What [`search_common_ancestor_from_merges`] found.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MergeSearch {
    /// The newest revision both walks reached, where they reached one.
    found: Option<Hash>,
    /// Whether no read failed, the floor's state was read, and the newest revision both walks
    /// reached, if any, has the floor's number. A committed revision is numbered above each of its
    /// parents, so each revision either side made since the floor is numbered above it, and a
    /// merge that took one into the other would leave it on both histories. Neither side holds
    /// one, so no merge in this repository joins them above the floor, whose number the base then
    /// has. That proof does not hold where either history holds a state numbered 0 that has a
    /// parent: a walk does not read below such a state, and a revision committed on one can be
    /// numbered at or below the floor. It proves nothing of the repositories links mount.
    none_above_floor: bool,
    /// Whether the walks found no revision in common, and each side either reached the floor or
    /// started on a state numbered 0 that has a parent. A walk does not read the parents of
    /// such a state, so the floor can be in the unread history below it. Where this is set,
    /// `none_above_floor` is no proof that no merge joins the histories.
    floor_unrefuted: bool,
}

/// Walk both branches' histories backwards for the newest revision reachable
/// from both, which is the best available 3-way base.
///
/// Both parents, so a revision merged in from elsewhere counts as reachable. That
/// is what lets this improve on a branch point: a merge that already carried one
/// branch into the other leaves a revision newer than where they parted.
///
/// `floor_revision` is a floor, not an answer: the walks stop there and prune any
/// revision at or below its revision number. A walk therefore stops on a state
/// numbered 0 and does not read its parents. The answer's `floor_unrefuted` says
/// whether, with no revision in common, each side either reached the floor or
/// started on such a state. Pass `Hash::default()` to search with no floor.
///
/// Answers the newest revision both walks reached. Where none is numbered above
/// the floor, that revision is the floor or another revision numbered at or below
/// it. Answers none where the walks never met. Also answers whether the walks
/// proved that no merge joins the two histories above the floor. Returns `Err`
/// when a revision state could not be read and no common ancestor was found, so a
/// transient read failure is never reported as an absent common ancestor.
#[lore_macro::test_pub]
async fn search_common_ancestor_from_merges(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    target_branch: BranchId,
    target_revision: Hash,
    floor_revision: Hash,
) -> Result<MergeSearch, BranchError> {
    let mut tasks = JoinSet::new();

    let floor = match State::deserialize(repository.clone(), floor_revision).await {
        Ok(state) => Some(state.revision_number()),
        Err(err) => {
            // Leaves the search unbounded, which still answers correctly but walks
            // both histories to their root revisions.
            lore_warn!(
                "Could not read floor revision {floor_revision} to bound the common ancestor search: {err}"
            );
            None
        }
    };
    let floor_revision_number = floor.unwrap_or(0);

    lore_debug!(
        "Find common ancestor from merges of source branch {source_branch} revision {source_revision} and target branch {target_branch} revision {target_revision}, above floor revision {floor_revision} -> {floor_revision_number}"
    );

    let walk = Arc::new(AncestorWalk::new(
        floor_revision,
        floor_revision_number,
        [source_revision, target_revision],
    ));

    lore_spawn!(tasks, {
        let repository = repository.clone();
        let walk = walk.clone();
        let is_target = false;
        async move {
            lore_debug!(
                "Walking backwards on source branch {source_branch} from {source_revision}"
            );

            find_ancestor_walker(repository, source_revision, walk, is_target).await;
        }
    });

    lore_spawn!(tasks, {
        let repository = repository.clone();
        let walk = walk.clone();
        let is_target = true;
        async move {
            lore_debug!(
                "Walking backwards on target branch {target_branch} from {target_revision}"
            );

            find_ancestor_walker(repository, target_revision, walk, is_target).await;
        }
    });

    walk.join(&mut tasks).await;
    check_cancelled()?;

    let found = *walk.common.read().await;
    let failure = walk.failure.write().await.take();
    // A revision both walks reach below the floor becomes the base, and the walks left the
    // revisions between it and the floor unread, so only one at the floor's number proves
    // anything.
    let none_above_floor = failure.is_none()
        && floor.is_some_and(|floor| found.is_none_or(|(number, _)| number == floor));
    let floor_unrefuted = found.is_none() && {
        let reached = walk
            .visited
            .get(&floor_revision)
            .map_or([false; 2], |visit| [visit.source, visit.target]);
        walk.started_on_staged
            .iter()
            .zip(reached)
            .all(|(started, reached)| reached || started.load(std::sync::atomic::Ordering::Relaxed))
    };

    let found = match (found, failure) {
        (Some((revision_number, revision)), failure) => {
            if let Some(err) = failure {
                lore_warn!(
                    "Revision {revision} -> {revision_number} found as common ancestor, but part of the history could not be read, so a newer common ancestor may exist: {err}"
                );
            } else {
                lore_debug!("Revision {revision} -> {revision_number} found as common ancestor");
            }

            Some(revision)
        }
        (None, Some(err)) => {
            return Err(err).forward::<BranchError>(
                "Failed to read revision history while searching for a common ancestor",
            );
        }
        (None, None) => {
            lore_debug!(
                "Walks found no common ancestor down to revision {floor_revision} -> {floor_revision_number}"
            );

            None
        }
    };
    Ok(MergeSearch {
        found,
        none_above_floor,
        floor_unrefuted,
    })
}

/// Send the events of a branch diff: the resolved branches and revisions being compared, then
/// each change and each conflict, each followed by what `follow` sends for it.
pub(crate) async fn dispatch_diff_events(
    diff: &DiffResult,
    source_branch: BranchId,
    source_branch_name: &str,
    target_branch: BranchId,
    target_branch_name: &str,
    follow: &impl diff::FollowDiffItem,
) -> Result<(), BranchError> {
    event::LoreEvent::BranchDiffBegin(LoreBranchDiffBeginEventData {
        source_branch,
        source_branch_name: source_branch_name.into(),
        source_revision: diff.source,
        target_branch,
        target_branch_name: target_branch_name.into(),
        target_revision: diff.target,
        base_revision: diff.base,
    })
    .send();

    event::LoreEvent::BranchDiffChangeBegin(LoreBranchDiffChangeBeginEventData {
        changes_count: diff.changes.len(),
    })
    .send();

    for change in diff.changes.iter() {
        event::LoreEvent::BranchDiffChange(LoreBranchDiffChangeEventData {
            change: LoreBranchDiffNodeData::new(change),
        })
        .send();
        follow.follow_change(change).await?;
    }

    event::LoreEvent::BranchDiffChangeEnd(LoreBranchDiffChangeEndEventData::default()).send();

    event::LoreEvent::BranchDiffConflictBegin(LoreBranchDiffConflictBeginEventData {
        conflicts_count: diff.conflicts.len(),
    })
    .send();

    for conflict in diff.conflicts.iter() {
        event::LoreEvent::BranchDiffConflict(LoreBranchDiffConflictEventData {
            source_change: LoreBranchDiffNodeData::new(&conflict.0),
            target_change: LoreBranchDiffNodeData::new(&conflict.1),
        })
        .send();
        follow.follow_conflict(conflict).await?;
    }

    event::LoreEvent::BranchDiffConflictEnd(LoreBranchDiffConflictEndEventData::default()).send();

    event::LoreEvent::BranchDiffEnd(LoreBranchDiffEndEventData::default()).send();
    Ok(())
}
