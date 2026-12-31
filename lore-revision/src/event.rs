// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(non_camel_case_types)]
#![allow(unused_parens)]

pub mod metadata;
pub mod revision_graph;
pub mod revision_tree;

pub use lore_base::error::LoreErrorCode;
use lore_macro::PositionBitcode;
use lore_macro::VariantTypeSize;
use serde::Serialize;

use crate::auth::LoreAuthPendingEventData;
use crate::auth::LoreAuthUrlEventData;
use crate::auth::userinfo::LoreAuthIdentityEventData;
use crate::auth::userinfo::LoreAuthUserInfoEventData;
use crate::auth::userinfo::LoreAuthUserTokenEventData;
use crate::branch::LoreBranchArchiveEventData;
use crate::branch::LoreBranchCreateEventData;
use crate::branch::LoreBranchDiffBeginEventData;
use crate::branch::LoreBranchDiffChangeBeginEventData;
use crate::branch::LoreBranchDiffChangeEndEventData;
use crate::branch::LoreBranchDiffChangeEventData;
use crate::branch::LoreBranchDiffConflictBeginEventData;
use crate::branch::LoreBranchDiffConflictEndEventData;
use crate::branch::LoreBranchDiffConflictEventData;
use crate::branch::LoreBranchDiffEndEventData;
use crate::branch::LoreBranchListBeginEventData;
use crate::branch::LoreBranchListEndEventData;
use crate::branch::LoreBranchListEntryEventData;
use crate::branch::LoreBranchProtectEventData;
use crate::branch::LoreBranchUnprotectEventData;
use crate::branch::info::LoreBranchInfoEventData;
use crate::branch::latest::LoreBranchLatestListEntryEventData;
use crate::branch::merge::LoreBranchMergeAbortBeginEventData;
use crate::branch::merge::LoreBranchMergeAbortEndEventData;
use crate::branch::merge::LoreBranchMergeConflictFileEventData;
use crate::branch::merge::LoreBranchMergeIntoFileBeginEventData;
use crate::branch::merge::LoreBranchMergeIntoFileEndEventData;
use crate::branch::merge::LoreBranchMergeIntoFileEventData;
use crate::branch::merge::LoreBranchMergeIntoFragmentBeginEventData;
use crate::branch::merge::LoreBranchMergeIntoFragmentEndEventData;
use crate::branch::merge::LoreBranchMergeIntoFragmentProgressEventData;
use crate::branch::merge::LoreBranchMergeIntoRevisionEventData;
use crate::branch::merge::LoreBranchMergeIntoSyncBeginEventData;
use crate::branch::merge::LoreBranchMergeIntoSyncEndEventData;
use crate::branch::merge::LoreBranchMergeResolveFileEventData;
use crate::branch::merge::LoreBranchMergeResolveRevisionEventData;
use crate::branch::merge::LoreBranchMergeStartBeginEventData;
use crate::branch::merge::LoreBranchMergeStartEndEventData;
use crate::branch::merge::LoreBranchMergeUnresolveFileEventData;
use crate::branch::merge::LoreBranchMergeUnresolveRevisionEventData;
use crate::branch::push::LoreBranchPushBranchCreateBeginEventData;
use crate::branch::push::LoreBranchPushBranchCreateEndEventData;
use crate::branch::push::LoreBranchPushEventData;
use crate::branch::push::LoreBranchPushFragmentBeginEventData;
use crate::branch::push::LoreBranchPushFragmentEndEventData;
use crate::branch::push::LoreBranchPushFragmentProgressEventData;
use crate::branch::push::LoreBranchPushRevisionPushBeginEventData;
use crate::branch::push::LoreBranchPushRevisionPushEndEventData;
use crate::branch::push::LoreBranchPushRevisionPushUpdateEventData;
use crate::branch::push::LoreBranchPushRevisionUpdateBeginEventData;
use crate::branch::push::LoreBranchPushRevisionUpdateEndEventData;
use crate::branch::push::LoreBranchPushStatsEventData;
use crate::branch::reset::LoreBranchResetEventData;
use crate::branch::scope_report::LoreBranchScopeEventData;
use crate::commit::LoreRevisionCommitBeginEventData;
use crate::commit::LoreRevisionCommitEndEventData;
use crate::commit::LoreRevisionCommitProgressEventData;
use crate::commit::LoreRevisionCommitRevisionEventData;
use crate::commit::LoreRevisionCommitStatsEventData;
use crate::dependency::LoreDependencyResolveBeginEventData;
use crate::dependency::LoreDependencyResolveEndEventData;
use crate::dependency::LoreDependencyResolveItemEventData;
use crate::dependency::LoreFileDependencyAddBeginEventData;
use crate::dependency::LoreFileDependencyAddEndEventData;
use crate::dependency::LoreFileDependencyAddEntryEventData;
use crate::dependency::LoreFileDependencyListBeginEventData;
use crate::dependency::LoreFileDependencyListEndEventData;
use crate::dependency::LoreFileDependencyListEntryEventData;
use crate::dependency::LoreFileDependencyListFileEndEventData;
use crate::dependency::LoreFileDependencyListFileEventData;
use crate::dependency::LoreFileDependencyRemoveBeginEventData;
use crate::dependency::LoreFileDependencyRemoveEndEventData;
use crate::dependency::LoreFileDependencyRemoveEntryEventData;
use crate::event::revision_graph::LoreRevisionGraphBranchEventData;
use crate::event::revision_graph::LoreRevisionGraphBranchMetadataEventData;
use crate::event::revision_graph::LoreRevisionGraphBranchPushedEventData;
use crate::event::revision_graph::LoreRevisionGraphBranchSyncedEventData;
use crate::event::revision_graph::LoreRevisionGraphInstanceEventData;
use crate::event::revision_graph::LoreRevisionGraphLocationCompleteEventData;
use crate::event::revision_graph::LoreRevisionGraphRevisionEventData;
use crate::event::revision_tree::LoreRevisionTreeAddCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeChildEventData;
use crate::event::revision_tree::LoreRevisionTreeCloseCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeCommitCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeDeleteCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeInfoEventData;
use crate::event::revision_tree::LoreRevisionTreeLinkEventData;
use crate::event::revision_tree::LoreRevisionTreeListChildrenBeginEventData;
use crate::event::revision_tree::LoreRevisionTreeLoadedEventData;
use crate::event::revision_tree::LoreRevisionTreeMetadataClearCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeMetadataGetCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeMetadataSetCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeModifyCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeMoveCompleteEventData;
use crate::event::revision_tree::LoreRevisionTreeNodeInfoEventData;
use crate::event::revision_tree::LoreRevisionTreeNodePathEventData;
use crate::event::revision_tree::LoreRevisionTreeResolvePathCompleteEventData;
use crate::file::audit::LoreFileAuditEventData;
use crate::file::diff::LoreFileDiffEventData;
use crate::file::dump::LoreFileDumpEventData;
use crate::file::hash::LoreFileHashEventData;
use crate::file::history::LoreFileHistoryEventData;
use crate::file::info::LoreFileInfoEventData;
use crate::file::obliterate::LoreFileObliterateEventData;
use crate::file::reset::LoreFileResetBeginEventData;
use crate::file::reset::LoreFileResetEndEventData;
use crate::file::reset::LoreFileResetFileEventData;
use crate::file::reset::LoreFileResetProgressEventData;
use crate::file::unmergeable::LoreFileUnmergeableEventData;
use crate::file::unstage::LoreFileUnstageBeginEventData;
use crate::file::unstage::LoreFileUnstageEndEventData;
use crate::file::unstage::LoreFileUnstageFileEventData;
use crate::file::unstage::LoreFileUnstageProgressEventData;
use crate::file::unstage::LoreFileUnstageRevisionEventData;
use crate::file::write::LoreFileWriteEventData;
use crate::filter::LoreFilterExcludeEventData;
use crate::find::LoreRevisionFindEventData;
use crate::immutable::LoreFragmentWriteEventData;
use crate::instance::LoreBranchMultipleInstanceEventData;
use crate::instance::LoreRepositoryInstanceCloneBeginEventData;
use crate::instance::LoreRepositoryInstanceCloneCompleteEventData;
use crate::instance::LoreRepositoryInstanceCloneProgressEventData;
use crate::instance::LoreRepositoryInstanceDeleteBeginEventData;
use crate::instance::LoreRepositoryInstanceDeleteCompleteEventData;
use crate::instance::LoreRepositoryInstanceDeleteProgressEventData;
use crate::instance::LoreRepositoryInstanceEventData;
use crate::instance::LoreRepositoryInstanceMoveBeginEventData;
use crate::instance::LoreRepositoryInstanceMoveCompleteEventData;
use crate::interface::LoreArray;
use crate::interface::LoreBinary;
use crate::interface::LoreEventCallback;
use crate::interface::LoreEventCallbackConfig;
use crate::interface::LoreMetadata;
use crate::interface::LoreString;
use crate::layer::LoreLayerAddEventData;
use crate::layer::LoreLayerEntryEventData;
use crate::layer::LoreLayerRemoveEventData;
use crate::layer::LoreLayerStagedEntryEventData;
use crate::link::LoreLinkBranchCreateEventData;
use crate::link::LoreLinkChangeEventData;
use crate::link::list::LoreLinkStagedEntryEventData;
use crate::lock::file::acquire::LoreLockFileAcquireBeginEventData;
use crate::lock::file::acquire::LoreLockFileAcquireEventData;
use crate::lock::file::query::LoreLockFileQueryBeginEventData;
use crate::lock::file::query::LoreLockFileQueryEventData;
use crate::lock::file::release::LoreLockFileReleaseBeginEventData;
use crate::lock::file::release::LoreLockFileReleaseEventData;
use crate::lock::file::renew::LoreLockFileNotRenewedEventData;
use crate::lock::file::renew::LoreLockFileRenewBeginEventData;
use crate::lock::file::renew::LoreLockFileRenewEventData;
use crate::lock::file::status::LoreLockFileStatusBeginEventData;
use crate::lock::file::status::LoreLockFileStatusEventData;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::metadata::Metadata;
use crate::metadata::MetadataError;
use crate::metadata::MetadataType;
use crate::metadata::clear::LoreMetadataClearFileEventData;
use crate::metadata::clear::LoreMetadataClearRevisionEventData;
use crate::notification::LoreNotificationBranchCreatedEventData;
use crate::notification::LoreNotificationBranchDeletedEventData;
use crate::notification::LoreNotificationBranchPushedEventData;
use crate::notification::LoreNotificationRepositoryRenamedEventData;
use crate::notification::LoreNotificationResourceLockedEventData;
use crate::notification::LoreNotificationResourceUnlockedEventData;
use crate::notification::LoreNotificationSubscribedEventData;
use crate::notification::LoreNotificationUnsubscribedEventData;
use crate::path::LorePathIgnoreEventData;
use crate::repository::LoreBranchSwitchBeginEventData;
use crate::repository::LoreBranchSwitchEndEventData;
use crate::repository::LoreRepositoryConfigGetEventData;
use crate::repository::LoreRepositoryDumpBeginEventData;
use crate::repository::LoreRepositoryDumpEndEventData;
use crate::repository::clone::LoreRepositoryCloneBeginEventData;
use crate::repository::clone::LoreRepositoryCloneEndEventData;
use crate::repository::clone::LoreRepositoryCloneProgressEventData;
use crate::repository::create::LoreRepositoryCreateEventData;
use crate::repository::info::LoreRepositoryDataEventData;
use crate::repository::list::LoreRepositoryListEntryEventData;
use crate::repository::prefetch::command::LoreRepositoryPrefetchBeginEventData;
use crate::repository::prefetch::command::LoreRepositoryPrefetchEndEventData;
use crate::repository::prefetch::command::LoreRepositoryPrefetchItemFailedEventData;
use crate::repository::prefetch::command::LoreRepositoryPrefetchManyFailedEventData;
use crate::repository::prefetch::command::LoreRepositoryPrefetchProgressEventData;
use crate::repository::status::LoreRepositoryStatusCountEventData;
use crate::repository::status::LoreRepositoryStatusFileEventData;
use crate::repository::status::LoreRepositoryStatusRevisionEventData;
use crate::repository::status::LoreRepositoryStatusSummaryEventData;
use crate::repository::store::LoreRepositoryStoreImmutableQueryEventData;
use crate::repository::verify::LoreRepositoryVerifyFragmentEventData;
use crate::repository::verify::LoreRepositoryVerifyFragmentMatchEventData;
use crate::repository::verify::LoreRepositoryVerifyFragmentRemoteEventData;
use crate::repository::verify::LoreRepositoryVerifyStateBeginEventData;
use crate::repository::verify::LoreRepositoryVerifyStateEndEventData;
use crate::revision::LoreRevisionResolveEventData;
use crate::revision::bisect::LoreRevisionBisectEventData;
use crate::revision::cherry_pick::LoreCherryPickAbortBeginEventData;
use crate::revision::cherry_pick::LoreCherryPickAbortEndEventData;
use crate::revision::cherry_pick::LoreCherryPickConflictFileEventData;
use crate::revision::cherry_pick::LoreCherryPickResolveFileEventData;
use crate::revision::cherry_pick::LoreCherryPickResolveRevisionEventData;
use crate::revision::cherry_pick::LoreCherryPickStartBeginEventData;
use crate::revision::cherry_pick::LoreCherryPickStartEndEventData;
use crate::revision::cherry_pick::LoreCherryPickUnresolveFileEventData;
use crate::revision::cherry_pick::LoreCherryPickUnresolveRevisionEventData;
use crate::revision::diff::LoreRevisionDiffFileEventData;
use crate::revision::history::LoreRevisionHistoryEntryEventData;
use crate::revision::history::LoreRevisionHistoryEventData;
use crate::revision::info::LoreRevisionInfoDeltaEventData;
use crate::revision::info::LoreRevisionInfoEventData;
use crate::revision::restore::LoreRevisionRestoreFileBeginEventData;
use crate::revision::restore::LoreRevisionRestoreFileEndEventData;
use crate::revision::restore::LoreRevisionRestoreFileEventData;
use crate::revision::restore::LoreRevisionRestoreFragmentBeginEventData;
use crate::revision::restore::LoreRevisionRestoreFragmentEndEventData;
use crate::revision::restore::LoreRevisionRestoreFragmentProgressEventData;
use crate::revision::restore::LoreRevisionRestoreRevisionEventData;
use crate::revision::restore::LoreRevisionRestoreSyncBeginEventData;
use crate::revision::restore::LoreRevisionRestoreSyncEndEventData;
use crate::revision::revert::LoreRevertAbortBeginEventData;
use crate::revision::revert::LoreRevertAbortEndEventData;
use crate::revision::revert::LoreRevertConflictFileEventData;
use crate::revision::revert::LoreRevertResolveFileEventData;
use crate::revision::revert::LoreRevertResolveRevisionEventData;
use crate::revision::revert::LoreRevertStartBeginEventData;
use crate::revision::revert::LoreRevertStartEndEventData;
use crate::revision::revert::LoreRevertUnresolveFileEventData;
use crate::revision::revert::LoreRevertUnresolveRevisionEventData;
use crate::revision::sync::LoreRevisionSyncFileEventData;
use crate::revision::sync::LoreRevisionSyncProgressEventData;
use crate::revision::sync::LoreRevisionSyncRevisionEventData;
use crate::revision::sync::LoreRevisionSyncTargetEventData;
use crate::scope::remote::LoreScopeEventData;
use crate::scope::remote::LoreScopeLiveLatestEventData;
use crate::shared_store::LoreSharedStoreCreateEventData;
use crate::shared_store::LoreSharedStoreInfoEventData;
use crate::shared_store::LoreSharedStoreListEventData;
use crate::stage::LoreFileStageBeginEventData;
use crate::stage::LoreFileStageEndEventData;
use crate::stage::LoreFileStageFileEventData;
use crate::stage::LoreFileStageProgressEventData;
use crate::stage::LoreFileStageRevisionEventData;
use crate::state::LoreRepositoryStateDumpEventData;
use crate::state::LoreRepositoryStateDumpNodeEventData;
use crate::store::event::LoreStorageCopyItemCompleteEventData;
use crate::store::event::LoreStorageGetDataEventData;
use crate::store::event::LoreStorageGetFragmentEventData;
use crate::store::event::LoreStorageGetHeaderEventData;
use crate::store::event::LoreStorageGetItemCompleteEventData;
use crate::store::event::LoreStorageGetMetadataItemCompleteEventData;
use crate::store::event::LoreStorageMutableCompareAndSwapItemCompleteEventData;
use crate::store::event::LoreStorageMutableListEntryEventData;
use crate::store::event::LoreStorageMutableListItemCompleteEventData;
use crate::store::event::LoreStorageMutableLoadItemCompleteEventData;
use crate::store::event::LoreStorageMutableStoreItemCompleteEventData;
use crate::store::event::LoreStorageObliterateItemCompleteEventData;
use crate::store::event::LoreStorageOpenedEventData;
use crate::store::event::LoreStoragePutItemCompleteEventData;
use crate::store::event::LoreStoragePutStatsEventData;
use crate::store::event::LoreStorageUploadItemCompleteEventData;

pub fn convert_event_callback(callback: LoreEventCallbackConfig) -> LoreEventCallback {
    if let Some(func) = callback.func {
        Some(Box::new(move |event: &LoreEvent| unsafe {
            func(event, callback.user_context);
        }))
    } else {
        None
    }
}

/// Data for a generic progress event.
// TODO(vri): Implement with a union to enable command-specific progress events
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreProgressEventData {
    /// Placeholder field; carries no meaningful value.
    pub _unused: u32,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// Staged change to a link itself, as opposed to content inside it.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Debug,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreLinkStagedState {
    /// The link carries no staged change.
    None = 0,
    /// The link was added and is not committed yet.
    Added = 1,
    /// The link was removed and the removal is not committed yet.
    Removed = 2,
    /// The link's pin was changed and is not committed yet.
    Modified = 3,
}

/// Data for an event describing a single link in a repository and the branch it
/// reads.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkEntryEventData {
    /// Identifier of the repository the link points to.
    pub link: RepositoryId,
    /// Identifier of the link node in the parent repository.
    pub link_node: u32,
    /// Path of the link within the parent repository.
    pub link_path: LoreString,
    /// Identifier of the source node in the linked repository.
    pub source_node: u32,
    /// Path of the source within the linked repository.
    pub source_path: LoreString,
    /// Identifier of the branch the link is pinned to.
    pub branch: BranchId,
    /// Set when the link follows its parent's branch instead of being pinned to
    /// an explicit one, in which case `branch` is the branch it resolved to.
    #[serde(with = "crate::util::serde::u8_as_bool")]
    pub tracking: u8,
    /// Hash of the revision the link is pinned to.
    pub revision: Hash,
    /// Link flags.
    pub flags: u32,
    /// Name of `branch` in the linked repository, empty where it cannot be read.
    pub branch_name: LoreString,
}

/// Data for an event describing a single link in detail: everything `LinkEntry`
/// reports, plus the state only `link info` gathers.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkInfoEventData {
    /// The link as `LinkEntry` reports it.
    pub entry: LoreLinkEntryEventData,
    /// Hash of the remote latest revision of the branch the link reads, zero when
    /// the remote was not consulted. Where the linked repository lacks the branch a
    /// link follows, that is the nearest branch it came from that the repository holds.
    pub remote_revision: Hash,
    /// Staged change to the link itself.
    pub staged_state: LoreLinkStagedState,
    /// Number of staged files inside the linked repository.
    pub staged_file_count: u64,
}

/// Borrowed byte slice handed to callbacks.
///
/// The pointer is valid only for the duration of the callback that receives
/// it; callers must copy the bytes if they need them beyond that scope.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct LoreBytes {
    /// Pointer to the start of the byte slice.
    pub ptr: *const core::ffi::c_void,
    /// Number of bytes in the slice.
    pub len: usize,
}

// SAFETY: `LoreBytes` is a borrowed view; the referenced bytes live in a
// buffer owned by the emitter whose lifetime contract is "valid for the
// duration of the callback". Passing a view between threads within that
// lifetime is sound — matches the equivalent contract on `LoreString`.
unsafe impl Send for LoreBytes {}
unsafe impl Sync for LoreBytes {}

impl LoreBytes {
    /// View the referenced bytes as a Rust slice.
    ///
    /// # Safety
    ///
    /// Caller must ensure the emitter's lifetime contract is still upheld
    /// at the call — i.e., the view was just received in a callback and
    /// has not outlived it. A zero-length or null view is always safe.
    pub unsafe fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            // SAFETY: upheld by the caller's invocation precondition.
            unsafe { core::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
        }
    }
}

impl PartialEq for LoreBytes {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: `PartialEq` is only meaningfully called by the emitter
        // within the view's lifetime (e.g., event comparisons inside the
        // dispatcher). Zero-length / null is handled by `as_slice`.
        unsafe { self.as_slice() == other.as_slice() }
    }
}

impl serde::Serialize for LoreBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // SAFETY: `Serialize` is driven by the callback path while the
        // view is still live.
        serializer.serialize_bytes(unsafe { self.as_slice() })
    }
}

/// Borrowed writable byte slice the caller hands to the library. The counterpart of
/// `lore_bytes_t`: the caller owns the memory and the library fills it.
///
/// A null pointer or zero length means no buffer is supplied, which is what a zero-initialized
/// value says, as does a length no allocation can have.
///
/// The memory must stay valid, and reach nobody else, until the call it is passed to delivers
/// `COMPLETE`, for a cancelled call as for any other. The buffers supplied by the
/// items of one call must not overlap: the items run alongside each other, so two covering the same
/// byte would write it at once.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct LoreBytesMut {
    /// Pointer to the start of the writable slice.
    pub ptr: *mut core::ffi::c_void,
    /// Number of bytes available behind `ptr`.
    pub len: usize,
}

// SAFETY: as `LoreBytes`, with the caller owning the memory; the call it is handed to bounds the
// lifetime.
unsafe impl Send for LoreBytesMut {}
unsafe impl Sync for LoreBytesMut {}

impl Default for LoreBytesMut {
    fn default() -> Self {
        LoreBytesMut {
            ptr: core::ptr::null_mut(),
            len: 0,
        }
    }
}

impl LoreBytesMut {
    /// Whether a buffer is supplied.
    ///
    /// A length above `isize::MAX` describes no allocation Rust can address, and reading it as one
    /// is undefined rather than merely wrong, so such a value is taken as no buffer at all and the
    /// item is answered the way it is answered without one.
    pub fn is_supplied(&self) -> bool {
        !self.ptr.is_null() && self.len > 0 && isize::try_from(self.len).is_ok()
    }
}

impl PartialEq for LoreBytesMut {
    fn eq(&self, other: &Self) -> bool {
        // Compared as a destination rather than as contents: nothing has written the bytes yet.
        self.ptr == other.ptr && self.len == other.len
    }
}

impl core::fmt::Debug for LoreBytesMut {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoreBytesMut")
            .field("supplied", &self.is_supplied())
            .field("len", &self.len)
            .finish()
    }
}

/// Data for a completion event, marking the end of an operation.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCompleteEventData {
    /// `0` on success, or the failure's `lore_error_code_t` value.
    pub status: i32,
    /// The error detail for the operation. The empty default detail on
    /// success; the populated detail on failure.
    pub error: LoreErrorDetail,
}

/// Data for a metadata event, carrying a single key and value.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreMetadataEventData {
    /// The metadata key.
    pub key: LoreString,
    /// The metadata value.
    pub value: LoreMetadata,
}

impl LoreMetadataEventData {
    pub fn new(key: &str, value: &[u8], value_type: MetadataType) -> Result<Self, MetadataError> {
        let key = LoreString::from(key);
        let value = match value_type {
            MetadataType::Address => LoreMetadata::Address(Metadata::to_address(value)?),
            MetadataType::Boolean => LoreMetadata::Boolean(Metadata::to_bool(value)? as u8),
            MetadataType::Context => LoreMetadata::Context(Metadata::to_context(value)?),
            MetadataType::Hash => LoreMetadata::Hash(Metadata::to_hash(value)?),
            MetadataType::Numeric => LoreMetadata::Numeric(Metadata::to_u64(value)?),
            MetadataType::String => {
                LoreMetadata::String(LoreString::from(Metadata::to_string(value)?))
            }
            MetadataType::Binary => LoreMetadata::Binary(LoreBinary::from_bytes(value)),
        };

        Ok(LoreMetadataEventData { key, value })
    }

    /// The entry stored with `key` and `value` under `value_type`, as an event carries it. `None`
    /// where `key` isn't UTF-8 or `value` doesn't decode as `value_type`.
    pub fn from_stored(key: &[u8], value: &[u8], value_type: MetadataType) -> Option<Self> {
        Self::new(std::str::from_utf8(key).ok()?, value, value_type).ok()
    }
}

/// Data for a log event.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLogEventData {
    /// The severity level of the log message.
    pub level: lore_base::log::LoreLogLevel,
    /// The category of the log message.
    pub category: u32,
    /// The time the message was produced.
    pub timestamp: u64,
    /// The source location that produced the message.
    pub location: LoreString,
    /// The log message text.
    pub message: LoreString,
}

/// Data for an end event, marking the final event of a callback stream.
#[repr(C)]
#[derive(
    Clone,
    Default,
    PartialEq,
    Debug,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreEndEventData {
    /// Placeholder field; carries no meaningful value.
    pub unused: u32,
}

/// Data for a maintenance event, carrying an informational message.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreMaintenanceEventData {
    /// The maintenance message text.
    pub message: LoreString,
}

/// One captured trace entry, carried across the FFI boundary as structured
/// data.
///
/// It records the source location where an error was created or forwarded:
/// the file path, line, column, and an optional per-location context string.
/// The struct owns its `file` and `context` strings. `Clone` deep-clones them
/// and `Drop` frees them.
///
/// Memory: the library owns this data. The pointers a consumer reads from this
/// struct are valid only for the single callback invocation that delivers the
/// event. A consumer that keeps any of this data must copy it out before the
/// callback returns.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreTraceLocation {
    /// The source file path.
    pub file: LoreString,
    /// The line number in the source file.
    pub line: u32,
    /// The column number in the source file.
    pub column: u32,
    /// The context describing the operation at this location, or an empty
    /// string when the location has none.
    pub context: LoreString,
}

impl LoreTraceLocation {
    /// Builds a trace location from a `lore-error-set` [`Location`], copying
    /// its file and context into owned [`LoreString`]s. A location with no
    /// context yields an empty `context` string.
    ///
    /// [`Location`]: lore_error_set::Location
    pub fn from_location(location: &lore_error_set::Location) -> Self {
        Self {
            file: LoreString::from(location.file),
            line: location.line,
            column: location.column,
            context: LoreString::from(location.context()),
        }
    }
}

impl std::fmt::Display for LoreTraceLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.context.is_empty() {
            write!(f, "{}:{}:{}", self.file, self.line, self.column)
        } else {
            write!(f, "{}:{} - {}", self.file, self.line, self.context)
        }
    }
}

/// The shared error payload carried on a failed operation.
///
/// Every consumer reads this on a failure. It holds the error's error code, the
/// error message, and the captured trace as structured data. `Default` yields
/// the empty detail used on success: code `0`, an empty message, and an empty
/// trace array.
///
/// The number of trace locations is bounded by the trace capacity in
/// `lore-error-set` ([`MAX_TRACE_DEPTH`]). The trace array is empty when the
/// `track-locations` feature is off or when the error carries no trace.
///
/// Memory: the library owns this data. The pointers a consumer reads from this
/// struct (the `message` string and the `trace_locations` array, and the
/// strings inside each location) are valid only for the single callback
/// invocation that delivers the event. A consumer that keeps any of this data
/// must copy it out before the callback returns.
///
/// [`MAX_TRACE_DEPTH`]: lore_error_set::MAX_TRACE_DEPTH
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreErrorDetail {
    /// The error's code, a `lore_error_code_t` value: `0` on success, `-1` for an internal
    /// error.
    pub error_code: i32,
    /// The error message, taken from the error's `Display` output. Empty on
    /// success.
    pub message: LoreString,
    /// The captured trace, one location per trace entry. Empty when
    /// `track-locations` is off or the error carries no trace.
    pub trace_locations: LoreArray<LoreTraceLocation>,
}

impl LoreErrorDetail {
    /// Renders the message followed by the captured trace, one indented line
    /// per location, for human-readable logging. With no trace it is just the
    /// message.
    pub fn message_with_trace(&self) -> String {
        use std::fmt::Write as _;
        let mut text = self.message.as_str().to_string();
        for location in self.trace_locations.as_slice() {
            let _ = write!(text, "\n  at {location}");
        }
        text
    }

    /// Builds an error detail from a concrete `#[error_set]` error, reading its
    /// own captured trace.
    ///
    /// The error supplies its error code through [`FfiError::ffi_code`], its
    /// message through [`Display`], and its trace through [`HasTrace`]. The
    /// trace supplies one [`LoreTraceLocation`] per recorded location. When
    /// `track-locations` is off the trace reports no locations, so the array is
    /// empty.
    ///
    /// [`FfiError::ffi_code`]: lore_error_set::FfiError::ffi_code
    /// [`HasTrace`]: lore_error_set::HasTrace
    pub fn from_error<E>(error: &E) -> Self
    where
        E: lore_error_set::FfiError + std::fmt::Display + lore_error_set::HasTrace,
    {
        Self::from_error_with_trace(error, error.trace())
    }

    /// Builds an error detail from an error and an explicitly supplied trace.
    #[lore_macro::test_pub]
    fn from_error_with_trace<E>(error: &E, trace: &lore_error_set::Trace) -> Self
    where
        E: lore_error_set::FfiError + std::fmt::Display,
    {
        let trace_locations = trace
            .locations()
            .iter()
            .map(LoreTraceLocation::from_location)
            .collect::<Vec<_>>();

        Self {
            error_code: error.ffi_code(),
            message: LoreString::from(error.to_string()),
            trace_locations: LoreArray::from_vec(trace_locations),
        }
    }

    /// Builds the detail for `result`: the empty success detail on `Ok`, the
    /// populated detail (read from the error's own trace) on `Err`. The success
    /// detail allocates nothing.
    pub fn from_result<T, E>(result: &Result<T, E>) -> Self
    where
        E: lore_error_set::FfiError + std::fmt::Display + lore_error_set::HasTrace,
    {
        match result {
            Ok(_) => Self::default(),
            Err(err) => Self::from_error(err),
        }
    }
}

/// Data for the start of a store eviction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreEvictionBeginEventData {
    /// Fragment capacity the pass is reducing the store toward.
    pub target_fragments: u64,
}

/// Data for one bucket evicted during a store eviction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreEvictionProgressEventData {
    /// Fragments evicted from this bucket.
    pub evicted: u64,
}

/// Data for the end of a store eviction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreEvictionEndEventData {
    /// Total fragments evicted across the pass.
    pub total_evicted: u64,
}

/// Data for the start of a store compaction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCompactionBeginEventData {
    /// Store size in bytes the pass is reducing the store toward.
    pub target_bytes: u64,
}

/// Data for one group compacted during a store compaction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCompactionProgressEventData {
    /// Bytes reclaimed from this group.
    pub compacted_bytes: u64,
}

/// Data for the end of a store compaction pass.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreCompactionEndEventData {
    /// Total bytes reclaimed across the pass.
    pub total_compacted_bytes: u64,
}

/// Data for the service status event, reporting whether the service is running
/// and its current metadata.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreServiceStatusEventData {
    /// Whether the service is running: 1 for running, 0 for not running.
    pub running: u8,
    /// Path to the service binary.
    pub binary_path: LoreString,
    /// Milliseconds since the service started.
    pub uptime_ms: u64,
    /// Number of active client connections.
    pub connection_count: u32,
    /// Number of SWFS mounts currently active.
    pub swfs_mount_count: u32,
    /// The path of the caller's external root, empty where its setting can't be read or there is
    /// no global data directory. Reported whether or not the service is running.
    pub external_root: LoreString,
    /// Whether the external root can be used. Reported whether or not the service is running.
    pub external_root_state: LoreExternalRootState,
    /// The number of old external directory roots listed to be removed, 0 where the list can't be
    /// read. Reported whether or not the service is running.
    pub external_leftovers: u32,
    /// Whether the service runs inside a program that doesn't serve from its own executable, as the
    /// Lore CLI does: 1 if so, else 0.
    pub embedded: u8,
    /// The canonical path of each global data directory the service mounts virtual instances
    /// for.
    pub mounted_global_data_directories: LoreArray<LoreString>,
    /// The path of each virtual instance the service mounts.
    pub mounted_paths: LoreArray<LoreString>,
    /// The service's process ID.
    pub process_id: u32,
}

/// Whether the external root of a global data directory can be used.
/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreExternalRootState {
    /// The root can be used.
    #[default]
    Available = 0,
    /// The root can't be used.
    Unavailable = 1,
    /// A move of the root is under way, or was interrupted.
    Interrupted = 2,
}

impl From<&crate::global::external_dir::resolve::Availability> for LoreExternalRootState {
    fn from(availability: &crate::global::external_dir::resolve::Availability) -> Self {
        use crate::global::external_dir::resolve::Availability;
        match availability {
            Availability::Available(_) => LoreExternalRootState::Available,
            Availability::Unavailable(_) => LoreExternalRootState::Unavailable,
            Availability::Interrupted => LoreExternalRootState::Interrupted,
        }
    }
}

/// Data for a service log message captured outside command execution.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreServiceMessageEventData {
    /// The severity level of the log message.
    pub level: lore_base::log::LoreLogLevel,
    /// The log message text.
    pub message: LoreString,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
/// An event delivered to a callback. Each variant names a kind of event and
/// carries the data for that event.
///
/// A new variant goes last, so that every other variant keeps its value, and
/// its encoding in the messages of the Lore service, which name an event by
/// its position in this list.
#[repr(C, u32)]
#[derive(Clone, PartialEq, Serialize, VariantTypeSize, PositionBitcode)]
#[serde(tag = "tagName", content = "data", rename_all = "camelCase")]
pub enum LoreEvent {
    // Standard events
    /// A progress update.
    Progress(LoreProgressEventData),
    // Tag 1 is unused. Every tag keeps its value, so a caller compiled against an earlier
    // header reads the events that follow.
    /// An operation completed.
    Complete(LoreCompleteEventData) = 2,
    /// A metadata key and value.
    Metadata(LoreMetadataEventData),
    /// A log message.
    Log(LoreLogEventData),
    /// The final event of a callback stream.
    End(LoreEndEventData),
    /// A maintenance message.
    Maintenance(LoreMaintenanceEventData),
    // ... Specialized events
    /// An authentication URL for the user to visit.
    AuthUrl(LoreAuthUrlEventData),
    /// Information about the authenticated user.
    AuthUserInfo(LoreAuthUserInfoEventData),
    /// An authentication token for the user.
    AuthUserToken(LoreAuthUserTokenEventData),
    /// The resolved identity of the user.
    AuthIdentity(LoreAuthIdentityEventData),
    /// A branch was created.
    BranchCreate(LoreBranchCreateEventData),
    /// More than one instance of a branch was found.
    BranchMultipleInstance(LoreBranchMultipleInstanceEventData),
    /// A branch was archived.
    BranchArchive(LoreBranchArchiveEventData),
    /// The start of a branch listing.
    BranchListBegin(LoreBranchListBeginEventData),
    /// One entry in a branch listing.
    BranchListEntry(LoreBranchListEntryEventData),
    /// The end of a branch listing.
    BranchListEnd(LoreBranchListEndEventData),
    /// The start of a merge abort.
    BranchMergeAbortBegin(LoreBranchMergeAbortBeginEventData),
    /// The end of a merge abort.
    BranchMergeAbortEnd(LoreBranchMergeAbortEndEventData),
    /// Information about a branch.
    BranchInfo(LoreBranchInfoEventData),
    /// The start of a branch diff.
    BranchDiffBegin(LoreBranchDiffBeginEventData),
    /// The start of the changes in a branch diff.
    BranchDiffChangeBegin(LoreBranchDiffChangeBeginEventData),
    /// One change in a branch diff.
    BranchDiffChange(LoreBranchDiffChangeEventData),
    /// The end of the changes in a branch diff.
    BranchDiffChangeEnd(LoreBranchDiffChangeEndEventData),
    /// The start of the conflicts in a branch diff.
    BranchDiffConflictBegin(LoreBranchDiffConflictBeginEventData),
    /// One conflict in a branch diff.
    BranchDiffConflict(LoreBranchDiffConflictEventData),
    /// The end of the conflicts in a branch diff.
    BranchDiffConflictEnd(LoreBranchDiffConflictEndEventData),
    /// The end of a branch diff.
    BranchDiffEnd(LoreBranchDiffEndEventData),
    /// One entry in a listing of latest branch revisions.
    BranchLatestListEntry(LoreBranchLatestListEntryEventData),
    /// A file in conflict during a merge.
    BranchMergeConflictFile(LoreBranchMergeConflictFileEventData),
    /// A link was skipped during a merge.
    BranchMergeLinkSkipped(crate::branch::merge::LoreBranchMergeLinkSkippedEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was marked unresolved
    /// during a merge.
    BranchMergeUnresolveFile(LoreBranchMergeUnresolveFileEventData),
    /// A revision was marked unresolved during a merge.
    BranchMergeUnresolveRevision(LoreBranchMergeUnresolveRevisionEventData),
    /// The start of merging changes into a file.
    BranchMergeIntoFileBegin(LoreBranchMergeIntoFileBeginEventData),
    /// Merging changes into a file.
    BranchMergeIntoFile(LoreBranchMergeIntoFileEventData),
    /// The end of merging changes into a file.
    BranchMergeIntoFileEnd(LoreBranchMergeIntoFileEndEventData),
    /// The start of merging a fragment.
    BranchMergeIntoFragmentBegin(LoreBranchMergeIntoFragmentBeginEventData),
    /// Progress while merging a fragment.
    BranchMergeIntoFragmentProgress(LoreBranchMergeIntoFragmentProgressEventData),
    /// The end of merging a fragment.
    BranchMergeIntoFragmentEnd(LoreBranchMergeIntoFragmentEndEventData),
    /// A revision merged into the target.
    BranchMergeIntoRevision(LoreBranchMergeIntoRevisionEventData),
    /// The start of synchronizing data for a merge.
    BranchMergeIntoSyncBegin(LoreBranchMergeIntoSyncBeginEventData),
    /// The end of synchronizing data for a merge.
    BranchMergeIntoSyncEnd(LoreBranchMergeIntoSyncEndEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was resolved during a
    /// merge.
    BranchMergeResolveFile(LoreBranchMergeResolveFileEventData),
    /// A revision was resolved during a merge.
    BranchMergeResolveRevision(LoreBranchMergeResolveRevisionEventData),
    /// The start of a merge.
    BranchMergeStartBegin(LoreBranchMergeStartBeginEventData),
    /// The end of starting a merge.
    BranchMergeStartEnd(LoreBranchMergeStartEndEventData),
    /// The start of a cherry-pick.
    CherryPickStartBegin(LoreCherryPickStartBeginEventData),
    /// The end of starting a cherry-pick.
    CherryPickStartEnd(LoreCherryPickStartEndEventData),
    /// The start of a cherry-pick abort.
    CherryPickAbortBegin(LoreCherryPickAbortBeginEventData),
    /// The end of a cherry-pick abort.
    CherryPickAbortEnd(LoreCherryPickAbortEndEventData),
    /// A file in conflict during a cherry-pick.
    CherryPickConflictFile(LoreCherryPickConflictFileEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was marked unresolved
    /// during a cherry-pick.
    CherryPickUnresolveFile(LoreCherryPickUnresolveFileEventData),
    /// A revision was marked unresolved during a cherry-pick.
    CherryPickUnresolveRevision(LoreCherryPickUnresolveRevisionEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was resolved during a
    /// cherry-pick.
    CherryPickResolveFile(LoreCherryPickResolveFileEventData),
    /// A revision was resolved during a cherry-pick.
    CherryPickResolveRevision(LoreCherryPickResolveRevisionEventData),
    /// The start of a revert.
    RevertStartBegin(LoreRevertStartBeginEventData),
    /// The end of starting a revert.
    RevertStartEnd(LoreRevertStartEndEventData),
    /// The start of a revert abort.
    RevertAbortBegin(LoreRevertAbortBeginEventData),
    /// The end of a revert abort.
    RevertAbortEnd(LoreRevertAbortEndEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was resolved during a
    /// revert.
    RevertResolveFile(LoreRevertResolveFileEventData),
    /// A revision was resolved during a revert.
    RevertResolveRevision(LoreRevertResolveRevisionEventData),
    /// A file in conflict during a revert.
    RevertConflictFile(LoreRevertConflictFileEventData),
    /// A conflict at a file, or at a directory with a conflict of its own, was marked unresolved
    /// during a revert.
    RevertUnresolveFile(LoreRevertUnresolveFileEventData),
    /// A revision was marked unresolved during a revert.
    RevertUnresolveRevision(LoreRevertUnresolveRevisionEventData),
    /// A branch was protected.
    BranchProtect(LoreBranchProtectEventData),
    /// A branch was pushed.
    BranchPush(LoreBranchPushEventData),
    /// The start of updating a revision during a push.
    BranchPushRevisionUpdateBegin(LoreBranchPushRevisionUpdateBeginEventData),
    /// The end of updating a revision during a push.
    BranchPushRevisionUpdateEnd(LoreBranchPushRevisionUpdateEndEventData),
    /// The start of pushing a fragment.
    BranchPushFragmentBegin(LoreBranchPushFragmentBeginEventData),
    /// Progress while pushing a fragment.
    BranchPushFragmentProgress(LoreBranchPushFragmentProgressEventData),
    /// The end of pushing a fragment.
    BranchPushFragmentEnd(LoreBranchPushFragmentEndEventData),
    /// The start of creating a branch during a push.
    BranchPushBranchCreateBegin(LoreBranchPushBranchCreateBeginEventData),
    /// The end of creating a branch during a push.
    BranchPushBranchCreateEnd(LoreBranchPushBranchCreateEndEventData),
    /// The start of pushing a revision.
    BranchPushRevisionPushBegin(LoreBranchPushRevisionPushBeginEventData),
    /// An update while pushing a revision.
    BranchPushRevisionPushUpdate(LoreBranchPushRevisionPushUpdateEventData),
    /// The end of pushing a revision.
    BranchPushRevisionPushEnd(LoreBranchPushRevisionPushEndEventData),
    /// A branch was reset.
    BranchReset(LoreBranchResetEventData),
    /// The start of switching the active branch.
    BranchSwitchBegin(LoreBranchSwitchBeginEventData),
    /// The end of switching the active branch.
    BranchSwitchEnd(LoreBranchSwitchEndEventData),
    /// A branch was unprotected.
    BranchUnprotect(LoreBranchUnprotectEventData),
    /// Information about a file.
    FileInfo(LoreFileInfoEventData),
    /// A diff for a file.
    FileDiff(LoreFileDiffEventData),
    /// The hash of a file.
    FileHash(LoreFileHashEventData),
    /// The history of a file.
    FileHistory(LoreFileHistoryEventData),
    /// A file was written.
    FileWrite(LoreFileWriteEventData),
    /// A file was obliterated.
    FileObliterate(LoreFileObliterateEventData),
    /// A dump of a file.
    FileDump(LoreFileDumpEventData),
    /// The start of adding file dependencies.
    FileDependencyAddBegin(LoreFileDependencyAddBeginEventData),
    /// One entry while adding file dependencies.
    FileDependencyAddEntry(LoreFileDependencyAddEntryEventData),
    /// The end of adding file dependencies.
    FileDependencyAddEnd(LoreFileDependencyAddEndEventData),
    /// The start of removing file dependencies.
    FileDependencyRemoveBegin(LoreFileDependencyRemoveBeginEventData),
    /// One entry while removing file dependencies.
    FileDependencyRemoveEntry(LoreFileDependencyRemoveEntryEventData),
    /// The end of removing file dependencies.
    FileDependencyRemoveEnd(LoreFileDependencyRemoveEndEventData),
    /// The start of listing file dependencies.
    FileDependencyListBegin(LoreFileDependencyListBeginEventData),
    /// A file in a dependency listing.
    FileDependencyListFile(LoreFileDependencyListFileEventData),
    /// One entry in a file dependency listing.
    FileDependencyListEntry(LoreFileDependencyListEntryEventData),
    /// The end of the entries for one file in a dependency listing.
    FileDependencyListFileEnd(LoreFileDependencyListFileEndEventData),
    /// The end of listing file dependencies.
    FileDependencyListEnd(LoreFileDependencyListEndEventData),
    /// The start of a file reset.
    FileResetBegin(LoreFileResetBeginEventData),
    /// Progress during a file reset.
    FileResetProgress(LoreFileResetProgressEventData),
    /// The end of a file reset.
    FileResetEnd(LoreFileResetEndEventData),
    /// One file reset.
    FileResetFile(LoreFileResetFileEventData),
    /// A path was excluded by a filter.
    FilterExclude(LoreFilterExcludeEventData),
    /// The start of staging files.
    FileStageBegin(LoreFileStageBeginEventData),
    /// Progress while staging files.
    FileStageProgress(LoreFileStageProgressEventData),
    /// The end of staging files.
    FileStageEnd(LoreFileStageEndEventData),
    /// The revision involved in staging files.
    FileStageRevision(LoreFileStageRevisionEventData),
    /// One file staged.
    FileStageFile(LoreFileStageFileEventData),
    /// The start of unstaging files.
    FileUnstageBegin(LoreFileUnstageBeginEventData),
    /// Progress while unstaging files.
    FileUnstageProgress(LoreFileUnstageProgressEventData),
    /// The end of unstaging files.
    FileUnstageEnd(LoreFileUnstageEndEventData),
    /// The revision involved in unstaging files.
    FileUnstageRevision(LoreFileUnstageRevisionEventData),
    /// One file unstaged.
    FileUnstageFile(LoreFileUnstageFileEventData),
    /// A fragment was written.
    FragmentWrite(LoreFragmentWriteEventData),
    /// A layer was added.
    LayerAdd(LoreLayerAddEventData),
    /// One entry in a layer listing.
    LayerEntry(LoreLayerEntryEventData),
    /// A layer was removed.
    LayerRemove(LoreLayerRemoveEventData),
    /// One staged entry in a layer listing.
    LayerStagedEntry(LoreLayerStagedEntryEventData),
    /// A link's branch in the linked repository was created or reused.
    LinkBranchCreate(LoreLinkBranchCreateEventData),
    /// A link was changed.
    LinkChange(LoreLinkChangeEventData),
    /// One entry in a link listing.
    LinkEntry(LoreLinkEntryEventData),
    /// Detailed information about a single link.
    LinkInfo(LoreLinkInfoEventData),
    /// The start of a file lock acquire report.
    LockFileAcquireBegin(LoreLockFileAcquireBeginEventData),
    /// A file concerning the lock acquire report.
    LockFileAcquire(LoreLockFileAcquireEventData),
    /// The start of a file lock status report.
    LockFileStatusBegin(LoreLockFileStatusBeginEventData),
    /// One file lock status entry.
    LockFileStatus(LoreLockFileStatusEventData),
    /// The start of a file lock query.
    LockFileQueryBegin(LoreLockFileQueryBeginEventData),
    /// One file lock query result.
    LockFileQuery(LoreLockFileQueryEventData),
    /// The start of a file lock release report.
    LockFileReleaseBegin(LoreLockFileReleaseBeginEventData),
    /// A file concerning the lock release report.
    LockFileRelease(LoreLockFileReleaseEventData),
    /// Metadata was cleared on a file.
    MetadataClearFile(LoreMetadataClearFileEventData),
    /// Metadata was cleared on a revision.
    MetadataClearRevision(LoreMetadataClearRevisionEventData),
    /// A path was ignored.
    PathIgnore(LorePathIgnoreEventData),
    /// A repository was created.
    RepositoryCreate(LoreRepositoryCreateEventData),
    /// The start of a repository clone.
    RepositoryCloneBegin(LoreRepositoryCloneBeginEventData),
    /// Progress during a repository clone.
    RepositoryCloneProgress(LoreRepositoryCloneProgressEventData),
    /// The end of a repository clone that succeeded. A clone that fails sends none, and reports its
    /// outcome on the complete event as every clone does.
    RepositoryCloneEnd(LoreRepositoryCloneEndEventData),
    /// The start of resolving dependencies.
    DependencyResolveBegin(LoreDependencyResolveBeginEventData),
    /// One item while resolving dependencies.
    DependencyResolveItem(LoreDependencyResolveItemEventData),
    /// The end of resolving dependencies.
    DependencyResolveEnd(LoreDependencyResolveEndEventData),
    /// Data about a repository.
    RepositoryData(LoreRepositoryDataEventData),
    /// A repository configuration value.
    RepositoryConfigGet(LoreRepositoryConfigGetEventData),
    /// The start of a repository dump.
    RepositoryDumpBegin(LoreRepositoryDumpBeginEventData),
    /// The end of a repository dump.
    RepositoryDumpEnd(LoreRepositoryDumpEndEventData),
    /// One entry in a repository listing.
    RepositoryListEntry(LoreRepositoryListEntryEventData),
    /// An instance of a repository.
    RepositoryInstance(LoreRepositoryInstanceEventData),
    /// The start of verifying repository state.
    RepositoryVerifyStateBegin(LoreRepositoryVerifyStateBeginEventData),
    /// The end of verifying repository state.
    RepositoryVerifyStateEnd(LoreRepositoryVerifyStateEndEventData),
    /// A fragment verified in a repository.
    RepositoryVerifyFragment(LoreRepositoryVerifyFragmentEventData),
    /// A fragment match found while verifying a repository.
    RepositoryVerifyFragmentMatch(LoreRepositoryVerifyFragmentMatchEventData),
    /// A remote fragment checked while verifying a repository.
    RepositoryVerifyFragmentRemote(LoreRepositoryVerifyFragmentRemoteEventData),
    /// A dump of repository state.
    RepositoryStateDump(LoreRepositoryStateDumpEventData),
    /// One node in a repository state dump.
    RepositoryStateDumpNode(LoreRepositoryStateDumpNodeEventData),
    /// The revision involved in a repository status report.
    RepositoryStatusRevision(LoreRepositoryStatusRevisionEventData),
    /// One file in a repository status report.
    RepositoryStatusFile(LoreRepositoryStatusFileEventData),
    /// File counts in a repository status report.
    RepositoryStatusCount(LoreRepositoryStatusCountEventData),
    /// A summary of a repository status report.
    RepositoryStatusSummary(LoreRepositoryStatusSummaryEventData),
    /// A result from querying the immutable store.
    RepositoryStoreImmutableQuery(LoreRepositoryStoreImmutableQueryEventData),
    /// The start of committing a revision.
    RevisionCommitBegin(LoreRevisionCommitBeginEventData),
    /// Progress while committing a revision.
    RevisionCommitProgress(LoreRevisionCommitProgressEventData),
    /// The end of committing a revision.
    RevisionCommitEnd(LoreRevisionCommitEndEventData),
    /// The committed revision.
    RevisionCommitRevision(LoreRevisionCommitRevisionEventData),
    /// Information about a revision.
    RevisionInfo(LoreRevisionInfoEventData),
    /// A change in a revision's delta.
    RevisionInfoDelta(LoreRevisionInfoDeltaEventData),
    /// One file in a revision diff.
    RevisionDiffFile(LoreRevisionDiffFileEventData),
    /// A revision found by a search.
    RevisionFind(LoreRevisionFindEventData),
    /// The history of a revision.
    RevisionHistory(LoreRevisionHistoryEventData),
    /// One entry in a revision history.
    RevisionHistoryEntry(LoreRevisionHistoryEntryEventData),
    /// The start of restoring a file from a revision.
    RevisionRestoreFileBegin(LoreRevisionRestoreFileBeginEventData),
    /// A file restored from a revision.
    RevisionRestoreFile(LoreRevisionRestoreFileEventData),
    /// The end of restoring a file from a revision.
    RevisionRestoreFileEnd(LoreRevisionRestoreFileEndEventData),
    /// The start of restoring a fragment.
    RevisionRestoreFragmentBegin(LoreRevisionRestoreFragmentBeginEventData),
    /// Progress while restoring a fragment.
    RevisionRestoreFragmentProgress(LoreRevisionRestoreFragmentProgressEventData),
    /// The end of restoring a fragment.
    RevisionRestoreFragmentEnd(LoreRevisionRestoreFragmentEndEventData),
    /// The revision being restored.
    RevisionRestoreRevision(LoreRevisionRestoreRevisionEventData),
    /// The start of synchronizing data for a restore.
    RevisionRestoreSyncBegin(LoreRevisionRestoreSyncBeginEventData),
    /// The end of synchronizing data for a restore.
    RevisionRestoreSyncEnd(LoreRevisionRestoreSyncEndEventData),
    /// A revision was resolved.
    RevisionResolve(LoreRevisionResolveEventData),
    /// The target revision of a sync.
    RevisionSyncTarget(LoreRevisionSyncTargetEventData),
    /// One file synced.
    RevisionSyncFile(LoreRevisionSyncFileEventData),
    /// Progress during a revision sync.
    RevisionSyncProgress(LoreRevisionSyncProgressEventData),
    /// The revision involved in a sync.
    RevisionSyncRevision(LoreRevisionSyncRevisionEventData),
    /// A bisect result.
    RevisionBisect(LoreRevisionBisectEventData),
    /// A notification that a branch was created.
    NotificationBranchCreated(LoreNotificationBranchCreatedEventData),
    /// A notification that a branch was deleted.
    NotificationBranchDeleted(LoreNotificationBranchDeletedEventData),
    /// A notification that a branch was pushed.
    NotificationBranchPushed(LoreNotificationBranchPushedEventData),
    /// A notification that a resource was locked.
    NotificationResourceLocked(LoreNotificationResourceLockedEventData),
    /// A notification that a resource was unlocked.
    NotificationResourceUnlocked(LoreNotificationResourceUnlockedEventData),
    /// A notification that a subscription was created.
    NotificationSubscribed(LoreNotificationSubscribedEventData),
    /// A notification that a subscription was removed.
    NotificationUnsubscribed(LoreNotificationUnsubscribedEventData),
    /// A shared store was created.
    SharedStoreCreate(LoreSharedStoreCreateEventData),
    /// Information about a shared store.
    SharedStoreInfo(LoreSharedStoreInfoEventData),
    /// List of all shared stores.
    SharedStoreList(LoreSharedStoreListEventData),
    /// One staged entry in a link listing.
    LinkStagedEntry(LoreLinkStagedEntryEventData),
    // Content-addressed storage API
    /// A store was opened.
    StorageOpened(LoreStorageOpenedEventData),
    /// A put item completed.
    StoragePutItemComplete(LoreStoragePutItemCompleteEventData),
    /// The header for a get item.
    StorageGetHeader(LoreStorageGetHeaderEventData),
    /// A data payload for a get item.
    StorageGetData(LoreStorageGetDataEventData),
    /// A get item completed.
    StorageGetItemComplete(LoreStorageGetItemCompleteEventData),
    /// A get-metadata item completed.
    StorageGetMetadataItemComplete(LoreStorageGetMetadataItemCompleteEventData),
    /// A copy item completed.
    StorageCopyItemComplete(LoreStorageCopyItemCompleteEventData),
    /// An obliterate item completed.
    StorageObliterateItemComplete(LoreStorageObliterateItemCompleteEventData),
    /// An upload item completed.
    StorageUploadItemComplete(LoreStorageUploadItemCompleteEventData),
    // Low-level memory-based revision control API
    /// A revision tree was loaded.
    RevisionTreeLoaded(LoreRevisionTreeLoadedEventData),
    /// A resolve-path call completed.
    RevisionTreeResolvePathComplete(LoreRevisionTreeResolvePathCompleteEventData),
    /// One child node in a revision tree.
    RevisionTreeChild(LoreRevisionTreeChildEventData),
    /// Information about a revision tree node.
    RevisionTreeNodeInfo(LoreRevisionTreeNodeInfoEventData),
    /// The path of a revision tree node.
    RevisionTreeNodePath(LoreRevisionTreeNodePathEventData),
    /// An add call completed.
    RevisionTreeAddComplete(LoreRevisionTreeAddCompleteEventData),
    /// A delete call completed.
    RevisionTreeDeleteComplete(LoreRevisionTreeDeleteCompleteEventData),
    /// A modify call completed.
    RevisionTreeModifyComplete(LoreRevisionTreeModifyCompleteEventData),
    /// A move call completed.
    RevisionTreeMoveComplete(LoreRevisionTreeMoveCompleteEventData),
    /// A metadata-set call completed.
    RevisionTreeMetadataSetComplete(LoreRevisionTreeMetadataSetCompleteEventData),
    /// A metadata-get call completed.
    RevisionTreeMetadataGetComplete(LoreRevisionTreeMetadataGetCompleteEventData),
    /// A commit call completed.
    RevisionTreeCommitComplete(LoreRevisionTreeCommitCompleteEventData),
    /// A close call completed.
    RevisionTreeCloseComplete(LoreRevisionTreeCloseCompleteEventData),
    /// A list-children call began; carries the target repository and revision.
    RevisionTreeListChildrenBegin(LoreRevisionTreeListChildrenBeginEventData),
    /// Revision-record metadata for a loaded revision tree.
    RevisionTreeInfo(LoreRevisionTreeInfoEventData),
    // Mutable-store API events are appended here rather than grouped with the other storage
    // events above so that adding them does not renumber the `#[repr(C, u32)]` discriminants of
    // the existing variants — new variants go at the end of this enum.
    /// A mutable-load item completed.
    StorageMutableLoadItemComplete(LoreStorageMutableLoadItemCompleteEventData),
    /// A mutable-store item completed.
    StorageMutableStoreItemComplete(LoreStorageMutableStoreItemCompleteEventData),
    /// A mutable-compare-and-swap item completed.
    StorageMutableCompareAndSwapItemComplete(LoreStorageMutableCompareAndSwapItemCompleteEventData),
    /// One key-value entry in a mutable listing.
    StorageMutableListEntry(LoreStorageMutableListEntryEventData),
    /// A mutable-list item completed.
    StorageMutableListItemComplete(LoreStorageMutableListItemCompleteEventData),
    /// A store eviction pass began.
    EvictionBegin(LoreEvictionBeginEventData),
    /// One bucket was evicted during a store eviction pass.
    EvictionProgress(LoreEvictionProgressEventData),
    /// A store eviction pass ended.
    EvictionEnd(LoreEvictionEndEventData),
    /// A store compaction pass began.
    CompactionBegin(LoreCompactionBeginEventData),
    /// One group was compacted during a store compaction pass.
    CompactionProgress(LoreCompactionProgressEventData),
    /// A store compaction pass ended.
    CompactionEnd(LoreCompactionEndEventData),
    /// A batch write call on a revision tree completed as a whole.
    RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData),
    /// A metadata-clear entry completed.
    RevisionTreeMetadataClearComplete(LoreRevisionTreeMetadataClearCompleteEventData),
    /// What a commit has cost so far, or in total once it has drained its writes.
    RevisionCommitStats(LoreRevisionCommitStatsEventData),
    /// What a push has cost so far, or in total once it has finished.
    BranchPushStats(LoreBranchPushStatsEventData),
    /// The status of the background service.
    ServiceStatus(LoreServiceStatusEventData),
    /// A log message captured by the service outside command execution.
    ServiceMessage(LoreServiceMessageEventData),
    /// An interactive login is still waiting for the user's approval.
    AuthPending(LoreAuthPendingEventData),
    /// One leaf fragment and its payload for a get-resolved item.
    StorageGetFragment(LoreStorageGetFragmentEventData),
    /// One range of a file's lines, attributed to the revision that last changed them.
    FileAudit(LoreFileAuditEventData),
    /// The start of an instance delete operation.
    RepositoryInstanceDeleteBegin(LoreRepositoryInstanceDeleteBeginEventData),
    /// Progress during an instance delete operation.
    RepositoryInstanceDeleteProgress(LoreRepositoryInstanceDeleteProgressEventData),
    /// The completion of an instance delete operation.
    RepositoryInstanceDeleteComplete(LoreRepositoryInstanceDeleteCompleteEventData),
    /// The start of an instance move operation.
    RepositoryInstanceMoveBegin(LoreRepositoryInstanceMoveBeginEventData),
    /// The completion of an instance move operation.
    RepositoryInstanceMoveComplete(LoreRepositoryInstanceMoveCompleteEventData),
    /// The start of an instance clone operation.
    RepositoryInstanceCloneBegin(LoreRepositoryInstanceCloneBeginEventData),
    /// Progress during an instance clone operation.
    RepositoryInstanceCloneProgress(LoreRepositoryInstanceCloneProgressEventData),
    /// The completion of an instance clone operation.
    RepositoryInstanceCloneComplete(LoreRepositoryInstanceCloneCompleteEventData),
    /// One branch, as one location holds it.
    RevisionGraphBranch(LoreRevisionGraphBranchEventData),
    /// One repository instance on a branch, as the local store records it.
    RevisionGraphInstance(LoreRevisionGraphInstanceEventData),
    /// One revision, as one location resolves it.
    RevisionGraphRevision(LoreRevisionGraphRevisionEventData),
    /// A revision graph call's outcome at one location.
    RevisionGraphLocationComplete(LoreRevisionGraphLocationCompleteEventData),
    /// One metadata entry of a branch, as one location holds it.
    RevisionGraphBranchMetadata(LoreRevisionGraphBranchMetadataEventData),
    /// A branch sync's outcome.
    RevisionGraphBranchSynced(LoreRevisionGraphBranchSyncedEventData),
    /// A link row both branches changed, which the merge holds open.
    BranchMergeLinkPinConflict(crate::branch::merge::LoreBranchMergeLinkPinConflictEventData),
    /// A divergent link row was settled to one side.
    BranchMergeLinkPinResolved(crate::branch::merge::LoreBranchMergeLinkPinResolvedEventData),
    /// What one storage put or upload call cost.
    StoragePutStats(LoreStoragePutStatsEventData),
    /// A branch push's outcome.
    RevisionGraphBranchPushed(LoreRevisionGraphBranchPushedEventData),
    /// A scope was created, or an archived one restored.
    ScopeCreate(LoreScopeEventData),
    /// Information about a scope.
    ScopeInfo(LoreScopeEventData),
    /// A scope was renamed.
    ScopeRename(LoreScopeEventData),
    /// A scope was archived.
    ScopeArchive(LoreScopeEventData),
    /// The scope of a branch, which a branch create and a branch info report.
    BranchScope(LoreBranchScopeEventData),
    /// A notification that a repository was renamed.
    NotificationRepositoryRenamed(LoreNotificationRepositoryRenamedEventData),
    /// One file's unmergeability, and what decided it: one a show reports, or one a set gave a
    /// decision, with the state the set leaves.
    FileUnmergeable(LoreFileUnmergeableEventData),
    /// A scope was purged.
    ScopePurge(LoreScopeEventData),
    /// The live latest count of a scope, which a scope info reports after the scope.
    ScopeLiveLatest(LoreScopeLiveLatestEventData),
    /// A prefetch resolved its revision and starts fetching.
    RepositoryPrefetchBegin(LoreRepositoryPrefetchBeginEventData),
    /// The progress of a running prefetch.
    RepositoryPrefetchProgress(LoreRepositoryPrefetchProgressEventData),
    /// A prefetch failed to fetch one item.
    RepositoryPrefetchItemFailed(LoreRepositoryPrefetchItemFailedEventData),
    /// A prefetch ended, whether or not every item was fetched.
    RepositoryPrefetchEnd(LoreRepositoryPrefetchEndEventData),
    /// A prefetch has failed to fetch more items than it reports one by one, and counts the
    /// rest.
    RepositoryPrefetchManyFailed(LoreRepositoryPrefetchManyFailedEventData),
    /// One link of a revision tree.
    RevisionTreeLink(LoreRevisionTreeLinkEventData),
    /// A file whose lock an acquisition didn't take, or couldn't read after a confirm that failed,
    /// or a lock it took that its release didn't release.
    LockFileNotAcquired(crate::lock::file::acquire::LoreLockFileNotAcquiredEventData),
    /// The report starts of the locks a renewal renewed or, in a dry run, of those the call would
    /// ask to renew.
    LockFileRenewBegin(LoreLockFileRenewBeginEventData),
    /// A file whose lock was renewed or, in a dry run, whose lock the call would ask to renew.
    LockFileRenew(LoreLockFileRenewEventData),
    /// A file whose lock a renewal didn't renew, as the branch doesn't hold it for the caller.
    LockFileNotRenewed(LoreLockFileNotRenewedEventData),
}

/// Encodes as the event it refers to, so that a sender can encode an event it only borrows.
impl bitcode::Encode for &LoreEvent {
    type Encoder = <Box<LoreEvent> as bitcode::Encode>::Encoder;
}

impl LoreEvent {
    pub fn send(self) {
        execution_context().dispatcher.send(self);
    }

    pub fn discriminant(&self) -> u32 {
        // SAFETY: Because `Self` is marked `repr(u32)`, its layout is a `repr(C)` `union`
        // between `repr(C)` structs, each of which has the `u32` discriminant as its first
        // field, so we can read the discriminant without offsetting the pointer.
        unsafe {
            let ptr = <*const Self>::from(self).cast::<u32>();
            if ptr.is_aligned() {
                *ptr
            } else {
                ptr.read_unaligned()
            }
        }
    }
}
