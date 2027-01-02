// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::StreamExt;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use lore_transport::Connection;
use serde::Deserialize;
use serde::Serialize;
use tokio::join;
use tokio::task::JoinSet;

use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::branch;
use crate::branch::push::PushProgress;
use crate::branch::push::push_fragments;
use crate::branch::push::push_query;
use crate::branch::push::refusal_as_internal;
use crate::change;
use crate::change::FileAction;
use crate::change::Flags;
use crate::change::NodeChange;
use crate::change::NodeChangeState;
use crate::commit;
use crate::commit::CommitOptions;
use crate::dependency::merge::CopiedFile;
use crate::dependency::merge::CopiedFiles;
use crate::dependency::merge::MergeTrees;
use crate::dependency::merge::hold_metadata;
use crate::dependency::merge::load_records;
use crate::dependency::merge::merge_copied;
use crate::errors::*;
use crate::event;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::find;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::with_read_operation;
use crate::fs::filesystem_provider::with_write_operation;
use crate::fs::realize;
use crate::immutable;
use crate::infer::ConflictMarkers;
use crate::interface::LoreArray;
use crate::interface::LoreEvent;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::link;
use crate::link::Mount;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::TypedBytes;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_info;
use crate::lore_trace;
use crate::lore_warn;
use crate::merge::TextConflict;
use crate::merge::TextRules;
use crate::metadata;
use crate::metadata::Metadata;
use crate::metadata::MetadataEntries;
use crate::metadata::MetadataInherit;
use crate::node;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeDelta;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::NodeLink;
use crate::node::ROOT_NODE;
use crate::path::emit_path_ignore;
use crate::repository::RemoteStatus;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::repository::prefetch;
use crate::revision::CarriedFolder;
use crate::revision::DiffResult;
use crate::revision::LinkSettlement;
use crate::revision::cherry_pick::LoreCherryPickAbortBeginEventData;
use crate::revision::cherry_pick::LoreCherryPickAbortEndEventData;
use crate::revision::cherry_pick::LoreCherryPickResolveFileEventData;
use crate::revision::cherry_pick::LoreCherryPickResolveRevisionEventData;
use crate::revision::cherry_pick::LoreCherryPickUnresolveFileEventData;
use crate::revision::cherry_pick::LoreCherryPickUnresolveRevisionEventData;
use crate::revision::revert::LoreRevertAbortBeginEventData;
use crate::revision::revert::LoreRevertAbortEndEventData;
use crate::revision::revert::LoreRevertConflictFileEventData;
use crate::revision::revert::LoreRevertResolveFileEventData;
use crate::revision::revert::LoreRevertResolveRevisionEventData;
use crate::revision::revert::LoreRevertUnresolveFileEventData;
use crate::revision::revert::LoreRevertUnresolveRevisionEventData;
use crate::revision::sync;
use crate::revision::sync::LoreRevisionSyncProgressEventData;
use crate::runtime::CancellationCheck;
use crate::runtime::NoCancel;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::stage;
use crate::stage::StageError;
use crate::state;
use crate::state::FoundNode;
use crate::state::LinkMergeEntry;
use crate::state::LinkMergeResolution;
use crate::state::LinkPin;
use crate::state::LinkReference;
use crate::state::Mark;
use crate::state::NodeMapping;
use crate::state::State;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;
use crate::util::request_tracker::StoreRequestTracker;
use crate::util::serde::u8_as_bool;

mod carry;
#[cfg(feature = "test-util")]
pub use carry::test_util as carry_test_util;

/// Data for the event sent when a branch merge starts.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeStartBeginEventData {
    /// The source branch being merged.
    pub branch: BranchId,
    /// The source revision being merged.
    pub revision: Hash,
    /// The sequential number of the source revision.
    pub revision_number: u64,
}

/// Data for the event sent when a branch merge finishes.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeStartEndEventData {
    /// Progress totals collected while applying the merge.
    pub stats: LoreRevisionSyncProgressEventData,
    /// The revision produced by the merge.
    pub signature: Hash,
    /// Set when the merge produced file conflicts.
    pub has_conflicts: u8,
}

/// Data for the event sent when a branch merge abort starts.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeAbortBeginEventData {
    /// The staged revision being discarded.
    pub state_staged_revision: Hash,
    /// The current revision the working state returns to.
    pub state_current_revision: Hash,
}

/// Data for the event sent when a branch merge abort finishes.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeAbortEndEventData {
    /// Placeholder field. The event carries no payload.
    pub _unused: u32,
}

/// Data for the event sent before files are merged into the working tree.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFileBeginEventData {
    /// The number of files to merge.
    pub count: usize,
}

/// Data for the event sent for each file merged into the working tree.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFileEventData {
    /// The path of the file.
    pub path: LoreString,
    /// The action applied to the file.
    pub action: LoreFileAction,
    /// The size of the file in bytes.
    pub size: u64,
    /// Set when the entry is a regular file.
    #[serde(with = "u8_as_bool")]
    pub is_file: u8,
    /// Set when the entry is a directory.
    #[serde(with = "u8_as_bool")]
    pub is_directory: u8,
    /// Set when the entry is a link.
    #[serde(with = "u8_as_bool")]
    pub is_link: u8,
}

/// Data for the event sent after files are merged into the working tree.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFileEndEventData {
    /// The number of files merged.
    pub count: usize,
}

/// Data for the event sent before the merge synchronizes revisions.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoSyncBeginEventData {
    /// The number of revisions to synchronize.
    pub count: usize,
}

/// Data for the event sent after the merge synchronizes revisions.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoSyncEndEventData {
    /// The number of revisions synchronized.
    pub count: usize,
}

/// Data for the event sent before the merge transfers fragments.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFragmentBeginEventData {
    /// The number of fragments to transfer.
    pub fragments: u64,
}

/// Data for the event sent as the merge transfers fragments.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFragmentProgressEventData {
    /// The number of fragments transferred so far.
    pub complete: u64,
    /// The total number of fragments to transfer.
    pub count: u64,
}

/// Data for the event sent after the merge transfers fragments.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoFragmentEndEventData {
    /// The number of fragments transferred.
    pub fragments: u64,
}

/// Data for the event sent for each revision merged into the working tree.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeIntoRevisionEventData {
    /// The revision merged.
    pub revision: Hash,
    /// The sequential number of the revision.
    pub revision_number: u64,
}

/// Data for the event sent for each file the merge left in conflict.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeConflictFileEventData {
    /// The path of the conflicted file.
    pub path: LoreString,
}

/// Reason a link was skipped during a multi-repo merge.
///
/// Numeric values are kept stable so that FFI consumers can switch on them.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum LinkMergeSkipReason {
    /// The link's tracked branch has `DisableAutoFollow` set.
    AutoFollowDisabled = 0,
    /// The link is not currently accessible (offline / not cloned).
    Inaccessible = 1,
    /// The link's pin already matches the source branch tip — nothing to merge.
    AlreadyAtSource = 2,
    /// Source and current revisions agree on every file — no synthetic merge needed.
    NoContentDivergence = 3,
    /// A branch chose the link's pin rather than moving it by work, so its row merges instead.
    PinChosen = 4,
}

/// Data for the event sent when a link is skipped during a merge.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeLinkSkippedEventData {
    /// The mount path of the skipped link.
    pub link_path: LoreString,
    /// The repository of the skipped link.
    pub repository: RepositoryId,
    /// The reason the link was skipped.
    pub reason: u8,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// Which side a divergent link row was settled to.
#[derive(
    Copy,
    Clone,
    PartialEq,
    Debug,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreLinkPinResolution {
    /// The row this branch held.
    Mine = 0,
    /// The row the merged branch held.
    Theirs = 1,
}

impl From<LoreLinkPinResolution> for LinkMergeResolution {
    fn from(resolution: LoreLinkPinResolution) -> Self {
        match resolution {
            LoreLinkPinResolution::Mine => Self::Mine,
            LoreLinkPinResolution::Theirs => Self::Theirs,
        }
    }
}

/// One side of a link row the two branches disagree on.
#[repr(C)]
#[derive(
    Clone, PartialEq, Default, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkPinSideData {
    /// The branch the row resolves to.
    pub branch: BranchId,
    /// The revision the row pins.
    pub revision: Hash,
    /// The row's flags: `1` where the link does not follow the parent's branches.
    pub flags: u32,
    /// The path in the linked repository the row mounts, empty when it cannot be read.
    pub source_path: LoreString,
    /// Message of the revision the row pins, empty when it cannot be read.
    pub message: LoreString,
}

/// Data for the event sent when a link row diverges across a merge.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeLinkPinConflictEventData {
    /// The mount path of the divergent link.
    pub link_path: LoreString,
    /// The repository both sides point at.
    pub repository: RepositoryId,
    /// The row this branch holds.
    pub mine: LoreLinkPinSideData,
    /// The row the merged branch holds.
    pub theirs: LoreLinkPinSideData,
}

/// Data for the event sent when a divergent link row is settled.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeLinkPinResolvedEventData {
    /// The mount path of the settled link.
    pub link_path: LoreString,
    /// The side the row was settled to.
    pub resolution: LoreLinkPinResolution,
}

/// Data for the event sent when a file in a merge, or a directory with a conflict of its own, is
/// marked unresolved.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeUnresolveFileEventData {
    /// The path of the file or directory marked unresolved.
    pub path: LoreString,
}

/// Data for the event sent when a revision in a merge is marked unresolved.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeUnresolveRevisionEventData {
    /// The repository of the revision marked unresolved.
    pub repository: RepositoryId,
    /// The revision marked unresolved.
    pub revision: Hash,
}

/// Data for the event sent when a file in a merge, or a directory with a conflict of its own, is
/// marked resolved.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeResolveFileEventData {
    /// The path of the file or directory marked resolved.
    pub path: LoreString,
}

/// Data for the event sent when a revision in a merge is marked resolved.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreBranchMergeResolveRevisionEventData {
    /// The repository of the revision marked resolved.
    pub repository: RepositoryId,
    /// The revision marked resolved.
    pub revision: Hash,
}

#[error_set]
pub enum MergeError {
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
    NothingStaged,
    BranchAdvanced,
    Conflict,
    InvalidArguments,
    AlreadyLinked,
    LayerNotFound,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    LinkPathNotFound,
    NotALink,
    NotALayer,
    BranchAlreadyExists,
    NotConnected,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    LocalModifications,
    MaxHistorySearchDepth,
    IdenticalMetadata,
    LockNotFound,
    LockNotOwned,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

/// Controls which repositories participate in a merge operation.
#[derive(Clone, Debug)]
pub enum MergeScope {
    /// Merge only the main repository (no linked repos).
    MainOnly,
    /// Merge a single linked repository at the given mount path.
    Link(String),
    /// Merge all linked repositories together with the main repo.
    All,
}

#[derive(Clone, Debug)]
pub struct MergeStartOptions {
    /// Message to use for an auto commit if no conflicts arise
    pub message: String,
    /// Per-link auto commit messages, keyed by mount path.
    pub link_messages: std::collections::HashMap<String, String>,
    /// Disable auto commits, even if no conflicts arise.
    pub no_commit: bool,
    /// Which repositories to include in the merge.
    pub scope: MergeScope,
    /// Metadata keys carried from the source revision onto the merge revision.
    pub inherit_metadata: MetadataInherit,
    /// Metadata set on the merge revision, over the keys the merge carries and `merged-by`. The
    /// commit of the merge writes its own keys, such as `message` and `committed-by`, over it.
    pub metadata: MetadataEntries,
}

impl MergeStartOptions {
    /// The commit a merge start makes of the merge it stages unless the merge stops on conflicts,
    /// `None` with `no_commit` or in a dry run.
    fn commit(&self) -> Option<MergeCommit<'_>> {
        (!self.no_commit && !execution_context().globals().dry_run()).then(|| MergeCommit {
            message: &self.message,
            entries: None,
            longest_link_message: self
                .link_messages
                .values()
                .max_by_key(|message| message.len()),
        })
    }
}

/// Result of merging a single repository (main or linked).
pub struct MergeRepositoryResult {
    pub signature: Hash,
    pub has_conflicts: bool,
    pub state_staged: Arc<State>,
    /// Conflict-realization context: the conflict pairs from the diff. Surfaced
    /// so `merge_start_all` can spell them from the link's mount and call
    /// `realize_conflicts` without re-running diff3. `None` when no conflicts
    /// (`!has_conflicts`).
    pub conflict_context: Option<ConflictRealizeContext>,
}

/// A merge's conflicts, kept to write on disk once the merge ends. Produced by
/// [`apply_prepared_merge`], consumed by [`realize_link_conflicts`] after `stage_link_pin` has
/// placed the link's pre-merge content on disk.
#[derive(Clone)]
pub struct ConflictRealizeContext {
    /// The conflict pairs of the merge's diff, the merged branch's change first, from which the
    /// conflict markers and the merge copies are written. Paths are relative to the merged
    /// repository's root, which for a merge of a linked repository is not the working tree:
    /// [`mount_conflicts`] names each by its node to spell it from the mount.
    pub conflicts: Arc<Vec<(NodeChange, NodeChange)>>,
}

/// A merge of one repository worked out from its branches, with nothing written yet.
struct PreparedMerge {
    source: MergeSource,
    /// The revision the merge starts from, at the path the working tree holds it. `None` where
    /// the working tree does not hold it.
    current: Option<NodeMapping>,
    /// The staged state of the merge this one resumes, whose link pins name what the mounts of the
    /// links merged on an earlier pass show.
    resumed: Option<Arc<State>>,
    diff: PreparedDiff,
}

impl PreparedMerge {
    /// Whether this is the merge `link` takes: from the revision it pins, on the branch it reads.
    fn diffs_for(&self, link: &EligibleLink) -> bool {
        (self.source.current_branch, self.source.current_signature)
            == (link.read_branch, link.link_reference.signature)
    }
}

/// The revisions a merge of one repository runs between.
#[lore_macro::test_pub]
#[derive(Clone, Copy, PartialEq)]
struct MergeSource {
    source_branch: BranchId,
    current_branch: BranchId,
    /// The source revision the merge takes in.
    revision: Hash,
    revision_number: u64,
    current_signature: Hash,
}

/// The merge of the latest of `source_branch` into `current_signature` on `current_branch`,
/// checked, with the commit `commit` the call makes of it, against the metadata size limit, with
/// the states of the merge's base and source, for [`apply_prepared_merge`] to check against the
/// working tree and stage. Writes nothing. `current` is the revision the merge starts from, at the
/// path the working tree holds it.
async fn checked_merge(
    repository: Arc<RepositoryContext>,
    source_branch: BranchId,
    current_branch: BranchId,
    current_signature: Hash,
    current: NodeMapping,
    (inherit, metadata): (&MetadataInherit, &MetadataEntries),
    commit: Option<MergeCommit<'_>>,
) -> Result<(PreparedMerge, Arc<State>, Arc<State>), MergeError> {
    let source = resolve_merge_source(
        &repository,
        source_branch,
        current_branch,
        current_signature,
    )
    .await?;
    let state_current = current.state.clone();
    let merge = prepare_merge(
        repository.clone(),
        source,
        Some(current),
        LinkSettlement::Rows,
    )
    .await?;
    let (state_base, state_source) = tokio::try_join!(
        state::State::deserialize(repository.clone(), merge.diff.base),
        state::State::deserialize(repository.clone(), merge.diff.source),
    )
    .forward::<MergeError>("deserializing the merge's states")?;
    let left_out = links_the_diff_replaces(&repository, &state_current, &merge.diff).await?;
    check_link_pins(
        &repository,
        &state_current,
        merge.source.current_branch,
        (&state_base, &state_source),
        (&left_out, &[]),
        None,
    )
    .await?;
    check_merge_metadata(
        std::iter::once((
            &repository,
            merge.source.revision,
            merge.source.current_branch,
            commit,
        )),
        inherit,
        metadata,
    )
    .await?;
    Ok((merge, state_base, state_source))
}

/// The revision of `source_branch` a merge into `current_signature` on `current_branch` takes in.
///
/// Where neither the local nor the remote latest of `source_branch` holds the other on its history,
/// a merge into `source_branch` itself takes the remote latest, as the merge joins the two; a merge
/// from another branch fails with [`MergeError::Divergent`]: neither latest is the one to take in.
/// Where the walk of the remote latest's history fails to read a revision, the remote latest may
/// hold the local latest, and a merge from another branch fails with that read's error. A cancel
/// of the call that stops the read of the local latest fails it with `Cancelled`.
#[lore_macro::test_pub]
async fn resolve_merge_source(
    repository: &Arc<RepositoryContext>,
    source_branch: BranchId,
    current_branch: BranchId,
    current_signature: Hash,
) -> Result<MergeSource, MergeError> {
    let latest_merge = merged_branch_latest(repository.clone(), source_branch).await?;
    lore_debug!("Local latest {latest_merge:?}");
    let latest_remote = if !execution_context().globals().offline() {
        let remote = repository
            .remote()
            .await
            .forward::<MergeError>("acquiring remote")?;
        branch::remote_latest_if_present(remote, repository.id, source_branch)
            .await
            .forward::<MergeError>("loading remote branch latest")?
    } else {
        None
    };
    lore_debug!("Remote latest {latest_remote:?}");
    if latest_merge.is_none() && latest_remote.is_none() {
        if !branch::exist_local(repository.clone(), source_branch).await {
            return Err(MergeError::internal("Branch not found"));
        }
        return Err(MergeError::internal("Unable to load latest revision"));
    }

    let mut revision = latest_merge.unwrap_or_default();
    if let Some(latest_remote) = latest_remote
        && revision != latest_remote
    {
        let state_merge = state::State::deserialize(repository.clone(), revision)
            .await
            .forward::<MergeError>("deserializing local latest state")?;
        let state_remote = state::State::deserialize(repository.clone(), latest_remote)
            .await
            .forward::<MergeError>("deserializing remote latest state")?;

        let held_by_remote = find::try_is_on_history(
            repository.clone(),
            state_remote.revision(),
            state_merge.revision(),
            state_merge.revision_number(),
            None,
        )
        .await;
        if matches!(held_by_remote, Ok(true)) {
            revision = latest_remote;
        } else if !find::try_is_on_history(
            repository.clone(),
            state_merge.revision(),
            state_remote.revision(),
            state_remote.revision_number(),
            None,
        )
        .await
        .forward::<MergeError>("locating divergent source revision")?
        {
            if current_branch != source_branch {
                held_by_remote.forward::<MergeError>(
                    "checking whether the remote latest holds the local latest",
                )?;
                return Err(MergeError::from(Divergent)).forward_with::<MergeError, _>(|| {
                    format!(
                        "resolving the revision of branch {source_branch} to merge, where neither the local latest {revision} nor the remote latest {latest_remote} holds the other"
                    )
                });
            }
            revision = latest_remote;
        }
    }

    merge_source_at(
        repository,
        source_branch,
        revision,
        current_branch,
        current_signature,
    )
    .await
}

/// The local latest of `branch`, the branch a merge takes in, as [`branch::load_latest`] reads it,
/// `None` where the read fails. A cancel of the call that stops the read fails it with
/// `Cancelled`.
fn merged_branch_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = Result<Option<Hash>, MergeError>> {
    branch::load_latest(repository, branch).map(|latest| {
        absent_unless(
            latest,
            branch::BranchError::is_cancelled,
            "loading the local latest of the merged branch",
        )
    })
}

/// The merge of `revision` on `source_branch` into `current_signature` on `current_branch`.
async fn merge_source_at(
    repository: &Arc<RepositoryContext>,
    source_branch: BranchId,
    revision: Hash,
    current_branch: BranchId,
    current_signature: Hash,
) -> Result<MergeSource, MergeError> {
    if current_branch == source_branch && current_signature == revision {
        return Err(MergeError::internal("Cannot merge a branch with itself"));
    }

    let revision_number = state::State::deserialize(repository.clone(), revision)
        .await
        .forward::<MergeError>("deserializing merge revision state")?
        .revision_number();

    Ok(MergeSource {
        source_branch,
        current_branch,
        revision,
        revision_number,
        current_signature,
    })
}

/// Diff `source`'s revisions for a merge that starts from `current`, leaving two links both sides
/// put at one path to `link_settlement`: [`LinkSettlement::Rows`] where the merge settles each
/// link's row.
async fn prepare_merge(
    repository: Arc<RepositoryContext>,
    source: MergeSource,
    current: Option<NodeMapping>,
    link_settlement: LinkSettlement,
) -> Result<PreparedMerge, MergeError> {
    // Diff over the full tree. A view-scoped diff drops the other branch's
    // out-of-view changes and leaves this branch divergent from it.
    let diff = branch::diff3_collect_with_graft(
        repository.to_full_tree_context(),
        source.source_branch,
        source.revision,
        source.current_branch,
        source.current_signature,
        None,  /* No path */
        true,  /* Include identical changes for merge tracking */
        false, /* Do not autoresolve, this is done later */
        // The view decides which subtrees are out of view. The walk stays
        // full-tree.
        Some(repository.filter.clone()),
        link_settlement,
    );
    let (diff, fetched) = tokio::join!(diff, Box::pin(fetch_for_weave(&repository, &source)));
    let diff = diff.forward::<MergeError>("running diff3 for merge")?;
    fetched?;

    let mut diff = prepare_diff(&repository, diff);
    diff.changes_links |=
        leave_unread_repins_to_rows(&repository, &mut diff.changes, &mut diff.conflicts)?;
    refuse_unread_mount_conflicts(&repository, &diff.conflicts).await?;
    Ok(PreparedMerge {
        source,
        diff,
        current,
        resumed: None,
    })
}

/// Fetches the blocks the commit of the merge `source` describes compares with those of its first
/// parent to record that parent's history ([`prefetch::fetch_differing_blocks`]). Only a merge of a
/// branch into itself, which reconciles divergent history, compares any. None are fetched in a dry
/// run or where the repository can't fetch, and what can't be fetched is left to the commit. A
/// cancel of the call fails it with `Cancelled`.
async fn fetch_for_weave(
    repository: &Arc<RepositoryContext>,
    source: &MergeSource,
) -> Result<(), MergeError> {
    if source.source_branch != source.current_branch
        || execution_context().globals().dry_run()
        || !immutable::may_cache(repository)
    {
        return Ok(());
    }
    let fetched = async {
        let (tree, first_parent) = tokio::try_join!(
            State::deserialize(repository.clone(), source.current_signature),
            State::deserialize(repository.clone(), source.revision),
        )?;
        prefetch::fetch_differing_blocks(repository, &tree, &first_parent).await
    };
    match fetched.await {
        Err(error) if error.is_cancelled() => {
            Err(error).forward::<MergeError>("fetching the blocks two trees differ in")
        }
        Err(error) => {
            lore_debug!("Fetching the blocks two trees differ in failed: {error}");
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

/// The merge of `pin`, a revision of `repository`, into `current_signature` on `current_branch`,
/// from the branch `pin` was made on, whose history holds the merge base, with the state of `pin`.
async fn merge_source_of_pin(
    repository: &Arc<RepositoryContext>,
    pin: Hash,
    current_branch: BranchId,
    current_signature: Hash,
) -> Result<(MergeSource, Arc<State>), MergeError> {
    let (state, source_branch) = pin_with_branch(repository, pin).await?;
    let source = MergeSource {
        source_branch,
        current_branch,
        revision: pin,
        revision_number: state.revision_number(),
        current_signature,
    };
    Ok((source, state))
}

/// Work out the merge `source` describes and check it against the working tree, refusing it where
/// a local modification would be overwritten. `current` is the revision the merge starts from, at
/// the path the working tree holds it, `None` where it holds none of it. `resumed` is the staged
/// state of the merge it resumes.
async fn check_merge(
    repository: &Arc<RepositoryContext>,
    source: MergeSource,
    current: Option<NodeMapping>,
    resumed: Option<Arc<State>>,
    settlement: LinkSettlement,
) -> Result<PreparedMerge, MergeError> {
    let mut merge = prepare_merge(repository.clone(), source, None, settlement).await?;
    merge.resumed = resumed;
    let Some(current) = current else {
        return Ok(merge);
    };
    let PreparedDiff {
        changes, conflicts, ..
    } = &mut merge.diff;
    verify_working_tree(
        repository,
        &current,
        merge.resumed.as_ref(),
        changes,
        conflicts,
    )
    .await?;
    merge.current = Some(current);
    Ok(merge)
}

/// The nodes of the links of `state_current` that `diff` replaces, which land with the tree rather
/// than as a carried pin.
async fn links_the_diff_replaces(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    diff: &PreparedDiff,
) -> Result<Vec<NodeID>, MergeError> {
    let replaced: HashSet<&str> = diff
        .changes
        .iter()
        .chain(diff.conflicts.iter().map(|(_, change_to)| change_to))
        .filter(|change| change.from.is_link() || change.to.is_link())
        .map(|change| change.path().as_lowercase_str())
        .collect();
    let mut nodes = Vec::new();
    if replaced.is_empty() {
        return Ok(nodes);
    }
    let link_list = state_current
        .link_list(repository.clone())
        .await
        .forward::<MergeError>("listing links")?;
    for link_reference in &link_list {
        let link_path = state_current
            .node_path(repository.clone(), link_reference.local_node)
            .await
            .forward::<MergeError>("resolving link node path")?;
        if replaced.contains(link_path.to_lowercase().as_str()) {
            nodes.push(link_reference.local_node);
        }
    }
    Ok(nodes)
}

/// Check the pins a repository's merge carries onto links not merged in their own right against
/// the working tree, which materializes the repository at the mount `held` names, refusing where a
/// local modification would be overwritten. `held` also names the write token of the instance's
/// repository, and the pins are not checked against the working tree where it is `None`.
/// `left_out` names the links the merge carries no pin to.
/// Returns the rows both sides moved, which the merge carries no pin to either, and whether it
/// carries a pin.
///
/// The pins are carried after the repository's merge is written. Its diff carries no pin, so
/// `state_current` stands in for the merged state to work them out before.
async fn check_link_pins(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    current_branch: BranchId,
    (state_base, state_source): (&Arc<State>, &Arc<State>),
    (left_out, chosen): (&[NodeID], &[NodeID]),
    held: Option<(&Mount, &RepositoryWriteToken)>,
) -> Result<(Vec<link::LinkPinConflict>, bool), MergeError> {
    let link::LinkPinClassification {
        mut planned,
        conflicts,
    } = link::classify_link_pins_before_merge(
        repository.clone(),
        state_current,
        current_branch,
        state_source,
        link::LinkPinResolution::ThreeWay(state_base.clone()),
        left_out,
        chosen,
    )
    .await
    .forward::<MergeError>("comparing link pins with the merged branch")?;
    let carries = !planned.is_empty();
    let Some((mount, token)) = held else {
        return Ok((conflicts, carries));
    };
    planned.retain_mut(|planned| {
        mount
            .spell_str(&planned.link_path)
            .map(|path| planned.link_path = path.to_string())
            .is_some()
    });
    if !planned.is_empty() {
        with_write_operation(repository, token, async |operation| {
            link::verify_link_pins(&operation, repository, &planned)
                .await
                .forward::<MergeError>("checking link pins against the working tree")
        })
        .await?;
    }
    Ok((conflicts, carries))
}

/// Apply `merge` over the working tree and store its staged state.
async fn apply_prepared_merge(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    merge: PreparedMerge,
    inherit: &MetadataInherit,
    metadata: &MetadataEntries,
) -> Result<MergeRepositoryResult, MergeError> {
    let PreparedMerge {
        source:
            MergeSource {
                source_branch,
                current_branch,
                revision,
                revision_number,
                ..
            },
        current,
        resumed,
        diff,
    } = merge;

    lore_info!("Starting merge of branch {source_branch} revision {revision}");
    event::LoreEvent::BranchMergeStartBegin(LoreBranchMergeStartBeginEventData {
        branch: source_branch,
        revision,
        revision_number,
    })
    .send();

    let ApplyDiffResults {
        signature,
        conflicts,
        state_staged,
        stats,
    } = apply_prepared_diff(
        repository.clone(),
        token,
        diff,
        current,
        resumed,
        MergeType::BranchMerge,
        // If this merge is reconciling a remote LATEST with local LATEST of a branch
        // reverse the parent order in order to keep the remote history as the main
        // history line shows in CLI output and other places
        current_branch == source_branch,
        current_branch,
        inherit,
        metadata,
    )
    .await?;

    let has_conflicts = state_staged.is_conflict();

    event::LoreEvent::BranchMergeStartEnd(LoreBranchMergeStartEndEventData {
        stats: LoreRevisionSyncProgressEventData::new(&stats),
        signature,
        has_conflicts: has_conflicts as u8,
    })
    .send();

    if has_conflicts {
        emit_conflict_events(
            repository.clone(),
            &state_staged,
            &conflicts,
            MergeType::BranchMerge,
        )
        .await;
    }

    let conflict_context = has_conflicts.then_some(ConflictRealizeContext { conflicts });

    Ok(MergeRepositoryResult {
        signature,
        has_conflicts,
        state_staged,
        conflict_context,
    })
}

/// Merges `branch` into the instance's branch in the scope `options` names.
///
/// A cancel of the call stops it in the reads, history walks and diffs before the apply and at one
/// check just before it. Where the staged state holds dirty marks alone, the call first stores the
/// carry of those marks, with a check just before, and a stop after that leaves the carry, which
/// only a commit with the same two parents uses. From the apply to the end of the call it takes no
/// cancel ([`no_cancel`]); the changes merged, the links merged and the files the merge commits
/// bound it.
#[allow(clippy::large_futures)]
pub async fn merge_start(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeStartOptions,
) -> Result<Hash, MergeError> {
    let _kept = execution_context().keep_remote_branches();
    let (state_current, state_staged_opt, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;

    validate_link_messages(&repository, &state_current, &options).await?;

    match &options.scope {
        MergeScope::Link(link_path) => {
            // Link-scoped merges work on the staged state if one exists,
            // since the parent repo may have independently staged changes.
            let link_path = link_path.clone();
            let has_staged = state_staged_opt.is_some();
            let state = state_staged_opt.unwrap_or_else(|| state_current.clone());
            validate_merge_in_progress(repository.clone()).await?;
            if !has_staged {
                // No pre-existing staged state: the new one stages on the current revision,
                // whose second parent and metadata stay with it.
                state.reparent_onto(state_current.revision());
            }
            merge_start_link(
                NodeMapping::root(repository, state),
                token,
                branch,
                options,
                state_current,
                current_branch,
                link_path,
            )
            .await
        }
        MergeScope::MainOnly => {
            let source_latest = merged_branch_latest(repository.clone(), branch)
                .await?
                .unwrap_or_default();
            check_and_capture_dirty_for_merge(
                repository.clone(),
                state_staged_opt.as_ref(),
                source_latest,
                state_current.revision(),
            )
            .await?;
            validate_merge_in_progress(repository.clone()).await?;
            let (merge, state_base, state_source) = checked_merge(
                repository.clone(),
                branch,
                current_branch,
                state_current.revision(),
                NodeMapping::root(repository.clone(), state_current.clone()),
                (&options.inherit_metadata, &options.metadata),
                options.commit(),
            )
            .await?;
            check_cancelled()?;
            let _applying = no_cancel();
            let MergeRepositoryResult {
                mut signature,
                has_conflicts,
                state_staged,
                ..
            } = apply_prepared_merge(
                repository.clone(),
                token,
                merge,
                &options.inherit_metadata,
                &options.metadata,
            )
            .await?;

            let dry_run = execution_context().globals().dry_run();

            // The parent's link list is parent state, so `--ignore-links` skips
            // merging the linked repositories, not the comparison. Carrying a
            // row would realize linked content, which the flag does suppress.
            warn_of_unmerged_links(&repository, &state_current, &state_base, &state_source).await?;
            let classification = link::classify_link_pins(
                repository.clone(),
                &state_staged,
                current_branch,
                &state_source,
                link::LinkPinResolution::ThreeWay(state_base),
                (&[], &[]),
            )
            .await
            .forward::<MergeError>("comparing link pins")?;
            let unresolved_pins = !classification.conflicts.is_empty();
            send_link_pin_conflicts(&repository, current_branch, &classification.conflicts).await;

            if unresolved_pins && !dry_run {
                record_link_merge_state(
                    repository.clone(),
                    &state_staged,
                    &[],
                    &classification.conflicts,
                )
                .await?;
                signature = state_staged
                    .serialize(repository.clone(), token)
                    .await
                    .forward::<MergeError>("serializing staged state")?;
                crate::instance::store_staged_anchor(&repository, signature)
                    .await
                    .forward::<MergeError>("storing staged anchor")?;
            }

            if !has_conflicts && !unresolved_pins && !dry_run && !options.no_commit {
                signature = auto_commit_merge(repository, token, options).await?;
            } else {
                read_ahead_of_commit(&repository, &state_staged, state_current.revision()).await;
            }

            Ok(signature)
        }
        MergeScope::All => {
            // Resume requires both `is_merge_*()` AND non-empty entries: a
            // stray staged state from another operation (cherry-pick, manual
            // link update) with link merge bytes left over must NOT be
            // treated as resumable. A dirty-only staged state (no merge
            // flags, no actually-staged nodes) is allowed and gets carried
            // through via `merge_carry`.
            let is_resume = if let Some(ref state_staged) = state_staged_opt {
                if state_staged.is_merge_or_cherry_pick_or_revert() {
                    let entries = state_staged
                        .deserialize_link_merge_state(repository.clone())
                        .await
                        .forward::<MergeError>("deserializing link merge state")?;
                    if entries.is_empty() {
                        return Err(MergeError::internal("Cannot merge with staged state"));
                    }
                    // A divergent row is outstanding work, not a link a prior
                    // pass merged, so it does not make this state resumable.
                    entries.iter().any(|entry| !entry.is_conflict())
                } else {
                    false
                }
            } else {
                false
            };
            // Dirty-only carry: capture before the merge writes a new
            // staged anchor. Resume passes skip this (the staged state is
            // already the in-progress merge — the carry was stored on the
            // original `merge start`).
            if !is_resume {
                let source_latest = merged_branch_latest(repository.clone(), branch)
                    .await?
                    .unwrap_or_default();
                check_and_capture_dirty_for_merge(
                    repository.clone(),
                    state_staged_opt.as_ref(),
                    source_latest,
                    state_current.revision(),
                )
                .await?;
            }
            if !is_resume {
                validate_merge_in_progress(repository.clone()).await?;
            }
            merge_start_all(
                repository,
                token,
                branch,
                options,
                state_current,
                current_branch,
                if is_resume { state_staged_opt } else { None },
            )
            .await
        }
    }
}

/// [`merge_start`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_start_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeStartOptions,
) -> impl Future<Output = Result<Hash, MergeError>> + Send + '_ {
    merge_start(repository, token, branch, options)
}

/// Merge a specific linked repository, with the links nested in it (`MergeScope::Link`).
///
/// The merge's pin is staged in the state of the repository holding the link, and each repository
/// on the way to it pins the staged state of the next. Each of these records a rollback row for
/// the link it repins, so abort and commit reach the merge level by level. `root` is the staged
/// state of the instance's own repository the merge starts from. That repository's staged state
/// takes the caller's entries only where the call commits the merge, so a merge stopped by
/// conflicts or run with `no_commit` leaves nothing of them there. Its metadata with the entries
/// and the keys that commit adds, where the call is set to commit, and the metadata of each merge
/// revision the merge stages are built before the merge writes anything, so metadata over the size
/// limit refuses the merge with nothing changed.
async fn merge_start_link(
    root: NodeMapping,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeStartOptions,
    state_current: Arc<State>,
    current_branch: BranchId,
    link_path: String,
) -> Result<Hash, MergeError> {
    let not_found = || format!("link not found: {link_path}");
    let link_path_rel = RelativePath::from_str(&link_path).internal_with(not_found)?;
    let NodeMapping {
        repository, state, ..
    } = root.clone();

    let chain = link::resolve_link_chain(
        root,
        state_current,
        link_path_rel.clone(),
        current_branch,
        &[],
    )
    .await
    .forward_with::<MergeError, _>(|| format!("resolving the links holding {link_path}"))?;
    refuse_chain_through_shared_mounts(&chain, &link_path_rel).await?;
    let HeldLink {
        link_path: holder_path,
        mount,
        link_node,
        link_context,
        link_reference,
    } = held_link(&chain, link_path_rel)
        .await
        .forward_with::<MergeError, _>(not_found)?;
    let NodeMapping {
        repository: holder,
        state: holder_state,
        ..
    } = &chain.innermost;

    let owner_branch = chain.owner_branch(current_branch);
    let eligible_link =
        |link_path: String, mount, link_node, row: state::LinkReference, read| EligibleLink {
            link_path,
            mount,
            link_node,
            link_context: link_context.clone(),
            link_reference: row,
            resolved_branch: row.resolve_branch(owner_branch),
            read_branch: branch::row_read_branch(&row, owner_branch, read),
        };
    match link::check_link_merge_eligible(&link_context, &link_reference, branch).await {
        link::LinkMergeEligibility::Eligible => {}
        link::LinkMergeEligibility::Skip => {
            check_cancelled()?;
            let skipped = eligible_link(
                holder_path.to_string(),
                Some(mount),
                link_node,
                link_reference,
                &HashMap::new(),
            );
            skip_link(&skipped, LinkMergeSkipReason::Inaccessible);
            return Ok(state.revision());
        }
        link::LinkMergeEligibility::AutoFollowDisabled => {
            return Err(MergeError::internal(format!(
                "Link {link_path} has auto-follow disabled"
            )));
        }
    }
    if link_reference.foreign_branch(owner_branch).is_some() {
        return Err(NotSupported {
            operation: format!(
                "merging the link at {link_path} alone, which is pinned to a revision of another \
                 branch rather than following this one. Merge the branch whole to settle its pin"
            ),
        }
        .into());
    }
    let holder_ids: Vec<RepositoryId> = chain
        .holders()
        .map(|(repository, _)| repository.id)
        .collect();
    let link_path_held = holder_path.to_string();
    let siblings = sibling_rows(holder, holder_state, &link_reference, &link_path_held).await?;
    let holder_mount = Mount::of_link(
        holder,
        holder_state,
        chain.innermost.node,
        chain.innermost.path.clone(),
    )
    .await
    .forward::<MergeError>("resolving the path the repository holding the link exposes")?;
    let sibling_mounts: Vec<Option<RelativePath>> = siblings
        .iter()
        .map(|(_, path, _)| holder_mount.spell(path))
        .collect();
    if let Some(((_, path, _), _)) = siblings
        .iter()
        .zip(&sibling_mounts)
        .find(|(_, mount)| mount.is_none())
    {
        return Err(unheld_sibling(
            ("merging", "Merge"),
            &link_path,
            path.as_ref(),
        ));
    }
    let tracking =
        link_reference.is_tracking() || siblings.iter().any(|(row, _, _)| row.is_tracking());
    let following = if tracking {
        branch::following_read_branches(holder, owner_branch, [&link_context])
            .await
            .forward_with::<MergeError, _>(|| {
                format!("reading the branch of the link at {link_path}")
            })?
    } else {
        HashMap::new()
    };
    let mut eligible = vec![eligible_link(
        link_path_held,
        Some(mount),
        link_node,
        link_reference,
        &following,
    )];
    for ((row, path, node), mount) in siblings.iter().zip(sibling_mounts) {
        eligible.push(eligible_link(
            path.to_string(),
            mount,
            *node,
            *row,
            &following,
        ));
    }
    let mut reached = FirstReaches::new();
    let dry_run = execution_context().globals().dry_run();
    let scope = carry::CarryScope::new(
        repository.clone(),
        (state.clone(), None),
        (branch, Some(link_context.id)),
        dry_run,
    );
    let planned = plan_link_merges(
        eligible,
        &HashMap::new(),
        branch,
        &holder_ids,
        &mut reached,
        LinkCheck::WorkingTree(&scope, token),
    )
    .await?;
    check_merge_metadata(
        planned_merge_revisions(&planned, &[])
            .map(|(repository, source)| (repository, source.revision, source.current_branch, None)),
        &options.inherit_metadata,
        &options.metadata,
    )
    .await?;
    let Some(planned) = planned.into_iter().next() else {
        return Ok(state.revision());
    };
    let parent_metadata = if options.metadata.is_empty() || options.commit().is_none() {
        None
    } else {
        let metadata = metadata_with_entries(
            &repository,
            state.metadata_hash(),
            |_| Ok(()),
            &options.metadata,
        )
        .await?;
        if let Some(commit) = options.commit() {
            check_commit_metadata(&repository, metadata.clone(), current_branch, commit).await?;
        }
        Some(metadata)
    };

    check_cancelled()?;
    let _applying = no_cancel();
    let Some(WrittenLink {
        signature: link_signature,
        outcome,
        ..
    }) = write_link_merge(
        MergeWrite {
            token,
            inherit: &options.inherit_metadata,
            metadata: &options.metadata,
            dry_run,
        },
        planned,
        &mut reached,
    )
    .await?
    else {
        return Ok(state.revision());
    };
    if dry_run {
        return Ok(state.revision());
    }

    // Each row is read before the repins below move it off its pre-merge pin.
    let mut rollback_rows = futures::future::try_join_all(chain.levels.iter().map(|level| {
        level.state.link_find(
            level.repository.clone(),
            level.child_repository_id,
            level.link_node_id,
        )
    }))
    .await
    .forward::<MergeError>("reading the links holding the link")?;
    rollback_rows.push(link_reference);
    for ((repository, state), row) in chain.holders().zip(rollback_rows) {
        add_rollback_row(repository, state, row).await?;
    }
    for (sibling, _, _) in &siblings {
        add_rollback_row(holder, holder_state, *sibling).await?;
    }

    // The staged link state has revision_number=0; the eventual `lore
    // commit` calls `weave_history` on the link, bumps the number to
    // `max(parent_self, parent_other) + 1`, and updates the parent's pin
    // via `update_link_pin_by_node` in the same commit.
    //
    // Pass the raw branch value (not `link_branch`) to preserve the
    // implicit-branch convention where zero means "follow parent".
    link::stage_link_pin(
        holder.clone(),
        holder_state,
        &link_context,
        holder_path,
        link_node,
        link_reference.signature,
        link_signature,
        link_reference.branch,
        link::LinkMountSource::SamePath,
        chain.innermost_realize().with_token(token),
    )
    .await
    .forward_with::<MergeError, _>(|| format!("staging link pin for {link_path}"))?;
    for (sibling, sibling_path, sibling_node) in siblings {
        link::stage_link_pin(
            holder.clone(),
            holder_state,
            &link_context,
            sibling_path.clone(),
            sibling_node,
            sibling.signature,
            link_signature,
            sibling.branch,
            link::LinkMountSource::SamePath,
            chain.innermost_realize().with_token(token),
        )
        .await
        .forward_with::<MergeError, _>(|| format!("staging link pin for {sibling_path}"))?;
    }
    link::propagate_link_chain(&chain, token, link::LinkPinRealize::WorkingTree)
        .await
        .forward_with::<MergeError, _>(|| format!("staging the links holding {link_path}"))?;
    // The markers are written over what the pin changes realized at each mount.
    LandedConflicts(
        conflicts_at_every_mount(
            (&repository, &state),
            outcome.pending_conflicts,
            &reached,
            &holder_ids,
        )
        .await?,
    )
    .realize(token)
    .await?;

    // Don't set merge parents/flags here — the parent repo is not being
    // merged, only the link pin is updated. Keeping the staged state as a
    // normal staged change lets the user commit or abort cleanly.
    // (`parent_self` was set when the staged state was created.)
    //
    // For a conflicted link merge we DO need the merge flags so
    // `merge resolve` / `merge abort` recognise an in-progress merge via
    // `is_merge_or_cherry_pick_or_revert()`.
    let has_conflicts = outcome.has_conflicts || outcome.unresolved_pins;
    if has_conflicts {
        state.set_merge_conflict();
    }
    if !has_conflicts && let Some(metadata) = parent_metadata {
        state.set_metadata_hash(
            metadata
                .serialize(repository.clone())
                .await
                .forward::<MergeError>("serializing metadata")?,
        );
    }

    let signature = state
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing staged state")?;

    crate::instance::store_staged_anchor(&repository, signature)
        .await
        .forward::<MergeError>("storing staged anchor")?;
    create_nested_branches(&outcome.missing_branches, branch).await?;

    // Auto-commit if no conflicts
    if !has_conflicts && !options.no_commit {
        return auto_commit_merge(repository, token, options).await;
    }

    read_ahead_of_links(&outcome.reconciling).await;
    Ok(signature)
}

/// The metadata of `hash` in `repository`, empty for a zero hash, with `stamp` applied and the
/// caller's `entries` written over it. Refuses metadata over the size limit with `Oversized`.
async fn metadata_with_entries(
    repository: &Arc<RepositoryContext>,
    hash: Hash,
    stamp: impl FnOnce(&mut Metadata) -> Result<(), MergeError>,
    entries: &MetadataEntries,
) -> Result<Metadata, MergeError> {
    let mut metadata = if hash.is_zero() {
        Metadata::new()
    } else {
        Metadata::deserialize(repository.clone(), hash)
            .await
            .forward::<MergeError>("deserializing metadata")?
    };
    stamp(&mut metadata)?;
    entries
        .write(&mut metadata)
        .forward::<MergeError>("setting the caller's merge metadata")?;
    metadata
        .check_size()
        .forward::<MergeError>("checking the size of the merge metadata")?;
    Ok(metadata)
}

/// The metadata a merge of the revision whose metadata is `source_metadata` stages in
/// `repository` on `branch`: the keys of the source metadata `inherit` carries, the branch,
/// `merger` as `merged-by` and the caller's `entries`, as [`metadata_with_entries`] builds it.
async fn branch_merge_metadata(
    repository: &Arc<RepositoryContext>,
    (source_metadata, branch): (Hash, BranchId),
    merger: &str,
    inherit: &MetadataInherit,
    entries: &MetadataEntries,
) -> Result<Metadata, MergeError> {
    let inherited = if inherit.is_empty() {
        Hash::default()
    } else {
        source_metadata
    };
    metadata_with_entries(
        repository,
        inherited,
        |metadata| {
            metadata.retain_inherited(inherit);
            metadata
                .set_branch(branch)
                .forward::<MergeError>("setting metadata branch")?;
            stamp_merged_by(metadata, merger)
        },
        entries,
    )
    .await
}

/// The revision a cherry-pick or a revert takes, of its diff from `base` to `source`, and the key its
/// metadata names it under: a revert's diff takes the reverted revision as its base.
fn taken_revision(merge_type: MergeType, (source, base): (Hash, Hash)) -> (&'static str, Hash) {
    if merge_type == MergeType::Revert {
        (metadata::REVERTED_FROM, base)
    } else {
        (metadata::CHERRY_PICKED_FROM, source)
    }
}

/// The metadata a cherry-pick or a revert stages in `repository`: the keys `inherit` carries of
/// `source_metadata`, that of the revision whose changes it takes, and the revision `taken` under its
/// key.
async fn taken_metadata(
    repository: &Arc<RepositoryContext>,
    source_metadata: Hash,
    inherit: &MetadataInherit,
    (key, taken): (&str, Hash),
) -> Result<Metadata, MergeError> {
    let mut metadata = if inherit.is_empty() || source_metadata.is_zero() {
        Metadata::new()
    } else {
        let mut metadata = Metadata::deserialize(repository.clone(), source_metadata)
            .await
            .forward::<MergeError>("deserializing source revision metadata")?;
        metadata.retain_inherited(inherit);
        metadata
    };
    metadata
        .set_hash(key, taken)
        .forward::<MergeError>("setting the revision a cherry-pick or a revert takes")?;
    Ok(metadata)
}

/// The commit a merge start or merge into makes of a revision it merges, in the same call.
#[derive(Clone, Copy)]
struct MergeCommit<'a> {
    message: &'a str,
    /// The entries the commit writes over its own keys, `None` for none.
    entries: Option<&'a MetadataEntries>,
    /// The longest per-link message the commit gives a linked revision in place of `message`,
    /// `None` for none.
    longest_link_message: Option<&'a String>,
}

/// A revision a merge stages or commits, before the merge writes it: the repository it is made in,
/// the revision the merge takes in, whose metadata the inherit list carries keys of, the branch it
/// is made on, and the commit the call makes of it, `None` where a later command commits it.
type MergeRevision<'a> = (
    &'a Arc<RepositoryContext>,
    Hash,
    BranchId,
    Option<MergeCommit<'a>>,
);

/// The merge revisions the link merges `planned` and the repositories `incoming` brings in stage,
/// with the merges nested in them, as each repository's [`MergeSource`]. Walks the plan only as
/// far as the revisions taken, and allocates only to enter a nested level.
fn planned_merge_revisions<'a>(
    planned: &'a [PlannedLinkMerge],
    incoming: &'a [IncomingLinks],
) -> impl Iterator<Item = (&'a Arc<RepositoryContext>, &'a MergeSource)> {
    let mut top = (planned.iter(), incoming.iter());
    let mut nested_levels = Vec::new();
    std::iter::from_fn(move || {
        loop {
            let (planned, incoming) = nested_levels.last_mut().unwrap_or(&mut top);
            let (repository, source, nested) = if let Some(link) = planned.next() {
                let Some(own) = &link.own else {
                    continue;
                };
                (
                    &link.eligible.link_context,
                    &own.source,
                    own.nested.as_ref(),
                )
            } else if let Some(links) = incoming.next() {
                let IncomingMerge::Merge(source, nested) = &links.merge else {
                    continue;
                };
                (&links.link_context, source, nested.as_deref())
            } else {
                let _done = nested_levels.pop()?;
                continue;
            };
            if let Some(nested) = nested {
                nested_levels.push((nested.planned.iter(), nested.incoming.iter()));
            }
            return Some((repository, source));
        }
    })
}

/// Refuses with `Oversized`, before a merge writes a revision or the working tree, metadata over
/// the size limit that the merge would otherwise refuse part way: on each of `revisions`, as
/// [`branch_merge_metadata`] builds it, and on what the commit the call makes of a revision
/// records ([`check_commit_metadata`]). The revisions are built as [`link::try_join_links`] runs
/// per-link work, and each is dropped once checked and built again when the merge writes it.
///
/// Without an inherit list every revision records the keys of the first, which alone is checked,
/// so `revisions` lists first the one the call commits. A merge that carries no key and sets no
/// entry is not checked.
async fn check_merge_metadata<'a>(
    revisions: impl Iterator<Item = MergeRevision<'a>>,
    inherit: &MetadataInherit,
    entries: &MetadataEntries,
) -> Result<(), MergeError> {
    if inherit.is_empty() && entries.is_empty() {
        return Ok(());
    }
    let checked = if inherit.is_empty() { 1 } else { usize::MAX };
    let merger = execution_context().user_id().await;
    link::try_join_links(
        revisions
            .take(checked)
            .map(|revision| check_revision_metadata(revision, &merger, inherit, entries))
            .collect(),
    )
    .await?;
    Ok(())
}

/// Refuses with `Oversized` the metadata `revision` records, merged by `merger`, as
/// [`check_merge_metadata`] checks it.
async fn check_revision_metadata(
    (repository, source, branch, commit): MergeRevision<'_>,
    merger: &str,
    inherit: &MetadataInherit,
    entries: &MetadataEntries,
) -> Result<(), MergeError> {
    let source_metadata = if inherit.is_empty() {
        Hash::default()
    } else {
        State::deserialize(repository.clone(), source)
            .await
            .forward::<MergeError>("deserializing the merge's source state")?
            .metadata_hash()
    };
    let metadata = branch_merge_metadata(
        repository,
        (source_metadata, branch),
        merger,
        inherit,
        entries,
    )
    .await?;
    match commit {
        Some(commit) => check_commit_metadata(repository, metadata, branch, commit).await,
        None => Ok(()),
    }
}

/// Refuses with `Oversized` the metadata `commit` records over `metadata`, that of a revision
/// staged on `branch`: on the revision, as [`commit::prepare_commit_metadata`] builds it, and on
/// the linked revision that takes it with a longer per-link message, as
/// [`commit::link_commit_metadata`] builds it.
async fn check_commit_metadata(
    repository: &Arc<RepositoryContext>,
    metadata: Metadata,
    branch: BranchId,
    commit: MergeCommit<'_>,
) -> Result<(), MergeError> {
    const CONTEXT: &str = "checking the size of the merge's commit metadata";
    let committed = commit::prepare_commit_metadata(
        repository.clone(),
        metadata,
        branch,
        commit.message.to_owned(),
        commit.entries.unwrap_or(&MetadataEntries::default()),
    )
    .await
    .forward::<MergeError>(CONTEXT)?;
    committed.check_size().forward::<MergeError>(CONTEXT)?;
    if let Some(message) = commit.longest_link_message
        && message.len() > commit.message.len()
    {
        commit::link_commit_metadata(&committed, branch, Some(message))
            .forward::<MergeError>(CONTEXT)?
            .check_size()
            .forward::<MergeError>(CONTEXT)?;
    }
    Ok(())
}

/// Refuses `chain`, the links holding the link at `link_path`, where a repository on the way is
/// mounted several times in the repository holding it: repinning the chain's mount alone would
/// leave its other mounts at the revision it pinned before.
async fn refuse_chain_through_shared_mounts(
    chain: &link::ResolvedLinkChain,
    link_path: &RelativePath,
) -> Result<(), MergeError> {
    for level in &chain.levels {
        let rows = level
            .state
            .link_list(level.repository.clone())
            .await
            .forward::<MergeError>("listing the links of a repository holding the link")?;
        if rows
            .iter()
            .filter(|row| row.repository == level.child_repository_id)
            .nth(1)
            .is_some()
        {
            return Err(NotSupported {
                operation: format!(
                    "acting on the merge of the link at {link_path} alone through {}, whose \
                     repository is mounted several times. Merge or abort every link instead",
                    level.mount
                ),
            }
            .into());
        }
    }
    Ok(())
}

/// The other links of `holder_state` to `link`'s repository, at `link_path`, with their paths in
/// `holder` and their nodes, which one merge of the repository pins alike. Refuses one pinning
/// another revision, as merging every link does.
async fn sibling_rows(
    holder: &Arc<RepositoryContext>,
    holder_state: &Arc<State>,
    link: &state::LinkReference,
    link_path: &str,
) -> Result<Vec<(state::LinkReference, RelativePath, Node)>, MergeError> {
    let rows = holder_state
        .link_list(holder.clone())
        .await
        .forward::<MergeError>("listing the links of the repository holding the link")?;
    let mut siblings = Vec::new();
    for row in rows
        .into_iter()
        .filter(|row| row.repository == link.repository && row.local_node != link.local_node)
    {
        let (path, node) = tokio::try_join!(
            holder_state.node_path(holder.clone(), row.local_node),
            holder_state.node(holder.clone(), row.local_node),
        )
        .forward::<MergeError>("reading a link to the same repository")?;
        if row.signature != link.signature {
            return Err(pinned_differently(link.repository, link_path, &path));
        }
        let Ok(path) = RelativePath::from_str(&path);
        siblings.push((row, path, node));
    }
    Ok(siblings)
}

/// A link a merge will operate on after eligibility checks pass.
#[derive(Clone)]
struct EligibleLink {
    /// The link's path in the repository holding it.
    link_path: String,
    /// Where the working tree materializes the link, `None` where it materializes nothing of it.
    mount: Option<RelativePath>,
    link_node: Node,
    link_context: Arc<RepositoryContext>,
    link_reference: state::LinkReference,
    resolved_branch: BranchId,
    /// The branch its repository is merged on ([`branch::row_read_branch`]).
    read_branch: BranchId,
}

impl EligibleLink {
    /// The path the merge reports the link at.
    fn shown_path(&self) -> &str {
        self.mount
            .as_ref()
            .map_or(self.link_path.as_str(), |mount| mount.as_str())
    }
}

/// A link merge checked against the working tree, waiting to be written.
struct PlannedLinkMerge {
    eligible: EligibleLink,
    /// `None` where a link planned before reaches the same repository, whose merge this link is
    /// pinned at.
    own: Option<OwnLinkMerge>,
}

/// The merge a link's repository takes in its own right.
struct OwnLinkMerge {
    source: MergeSource,
    /// The revision the merge starts from, at the path the working tree holds it. `None` where
    /// the working tree holds none of it.
    current: Option<NodeMapping>,
    /// `None` where neither side of the merge holds a link, or the link is `MAX_LINK_DEPTH` deep.
    nested: Option<NestedLinkMerges>,
}

/// Each linked repository a merge reaches, as the first link reaching it pins it, so that a
/// repository several links reach is merged once.
type FirstReaches = HashMap<RepositoryId, FirstReach>;

/// A linked repository as the first link reaching it pins it.
struct FirstReach {
    /// The path the link is reported at.
    link_path: String,
    /// The repository holding the link, `None` for one the merged branch brings in.
    holder: Option<RepositoryId>,
    signature: Hash,
    branch: BranchId,
    /// Why the link takes no merge, where it takes none.
    skipped: Option<LinkMergeSkipReason>,
    /// For a link whose pin a branch chose, the pin a link the merged branch adds to its repository
    /// lands at, where it can land.
    lands: Option<Hash>,
    /// Whether its merge can conflict: in it, in a merge nested in it, in a pin both sides moved
    /// there, or in the merge of a link it brings in.
    conflicts: bool,
    /// Whether a later link reaches it too.
    shared: bool,
    /// Whether it is a repository a link the merged branch adds reaches, merged as that brings it
    /// in, which a link planned later doesn't share.
    brought_in: bool,
    /// The staged revision of its merge, once written.
    merged: Option<Hash>,
    /// The conflicts of its merge, once written, to mark at each mount pinning it.
    conflict: Option<ConflictRealizeContext>,
}

impl FirstReach {
    fn of(link: &EligibleLink, holder: RepositoryId, skipped: Option<LinkMergeSkipReason>) -> Self {
        Self {
            link_path: link.shown_path().to_owned(),
            holder: Some(holder),
            signature: link.link_reference.signature,
            branch: link.resolved_branch,
            skipped,
            lands: None,
            conflicts: false,
            shared: false,
            brought_in: false,
            merged: None,
            conflict: None,
        }
    }

    /// A repository the merged branch brings in at `link_path`, merged in its own right.
    fn brought_in(link_path: String) -> Self {
        Self {
            link_path,
            holder: None,
            signature: Hash::default(),
            branch: BranchId::default(),
            skipped: None,
            lands: None,
            conflicts: true,
            shared: false,
            brought_in: true,
            merged: None,
            conflict: None,
        }
    }

    /// `merged`, a link of `holder` merged on an earlier pass of a merge on `current_branch`.
    fn resumed(merged: &MergedLink, holder: RepositoryId, current_branch: BranchId) -> Self {
        Self {
            link_path: merged.link_path.clone(),
            holder: Some(holder),
            signature: merged.link_reference.signature,
            branch: merged.link_reference.resolve_branch(current_branch),
            skipped: None,
            lands: None,
            conflicts: false,
            shared: false,
            brought_in: false,
            merged: Some(merged.new_signature),
            conflict: None,
        }
    }

    /// Whether its merge can conflict and a repository other than `holder` holds its link, so the
    /// two links' conflicts could not be settled at one mount.
    fn conflicts_beyond(&self, holder: RepositoryId) -> bool {
        self.conflicts && self.holder != Some(holder)
    }
}

/// What a link's merge does to the links its repository holds, checked before anything is written.
struct NestedLinkMerges {
    planned: Vec<PlannedLinkMerge>,
    /// Whether a merge nested in the link can conflict, as [`FirstReach::conflicts`] says.
    conflicts: bool,
    incoming: Vec<IncomingLinks>,
    /// Whether the merge carries a pin onto a link not merged in its own right.
    carries: bool,
    /// The changes of the folders the repository's merge finds replaced with links, as
    /// [`carry::carried_folders`] carries them, `None` where it carries none.
    carried: Option<carry::CarriedFolders>,
    /// Where the working tree materializes the link's repository.
    mount: Option<Mount>,
    /// Every mount of the repository in the working tree, which reports its conflicts.
    mounts: Vec<Mount>,
    /// For a repository a merge brings in, the subtree each link bringing it in mounts.
    sources: Vec<RelativePath>,
    /// The paths of the rows both sides moved that `mount` leaves out.
    unheld: Vec<String>,
    /// The links whose pin a branch chose, whose rows merge three ways.
    chosen: Vec<NodeID>,
    /// The base and source of the link's merge, between which the pins of the links not merged
    /// in their own right are carried.
    state_base: Arc<State>,
    state_source: Arc<State>,
    /// The path the merge reports the link's repository at.
    shown_path: String,
    /// The revision the repository's merge starts from.
    link_state: Arc<State>,
}

impl NestedLinkMerges {
    /// Refuses the merge where a folder the repository's merge leaves in conflict is shown at no
    /// mount ([`Self::refuse_unshown_kept`]), or where the working tree, at a mount of
    /// `link_context`, the repository whose merge this is, other than the one its merge was
    /// checked at first, holds a local change the carries would write over. The folders left in
    /// conflict are checked at each mount but those in `kept_checked`, whose link's check covered
    /// them ([`carry::CarriedFolders::verify_at`]).
    async fn verify_carries_at_other_mounts(
        &mut self,
        link_context: &Arc<RepositoryContext>,
        kept_checked: &[RelativePath],
    ) -> Result<(), MergeError> {
        self.refuse_unshown_kept()?;
        let mounts = self.shown_mounts();
        let Some(carried) = &mut self.carried else {
            return Ok(());
        };
        for mount in mounts.iter().skip(usize::from(self.mount.is_some())) {
            let Some(node) = subtree_node(link_context, &self.link_state, &mount.source)
                .await
                .forward::<MergeError>("finding the subtree a mount shows")?
            else {
                continue;
            };
            let current = NodeMapping {
                repository: link_context.clone(),
                state: self.link_state.clone(),
                path: mount.path.clone(),
                node,
            };
            let holder = carry::Holder {
                repository: link_context,
                current: Some(&current),
                mounts: std::slice::from_ref(mount),
                shown_path: &self.shown_path,
            };
            carried
                .verify_at(holder, kept_checked.contains(&mount.path))
                .await?;
        }
        Ok(())
    }

    /// Where the working tree shows the repository: the mount its merge was checked at first,
    /// then its other mounts.
    fn shown_mounts(&self) -> Vec<Mount> {
        let mut shown: Vec<Mount> = self.mount.iter().cloned().collect();
        for mount in &self.mounts {
            if shown.iter().all(|other| other.path != mount.path) {
                shown.push(mount.clone());
            }
        }
        shown
    }

    /// The refusal of a folder the repository's merge leaves in conflict that no mount of the
    /// repository shows, which no resolve could name.
    fn refuse_unshown_kept(&self) -> Result<(), MergeError> {
        let Some(carried) = &self.carried else {
            return Ok(());
        };
        let mounts = self.shown_mounts();
        match carried
            .kept_mounts
            .iter()
            .find(|kept| mounts.iter().all(|mount| mount.spell(kept).is_none()))
        {
            Some(kept) => Err(uncarried_folder_out_of_reach(
                &mounts,
                &self.shown_path,
                kept,
            )),
            None => Ok(()),
        }
    }

    /// Whether carrying the changes of the folders the repository's merge finds replaced with
    /// links can leave a conflict.
    fn carry_conflicts(&self) -> bool {
        self.carried
            .as_ref()
            .is_some_and(carry::CarriedFolders::can_conflict)
    }
}

/// A link whose merge produced a (possibly conflicted) staged state. Its pin
/// will be applied to the parent's staged state in a subsequent step.
struct MergedLink {
    link_path: String,
    /// `link_path` as a `RelativePath`, which `finalize_link_conflict_state` stages the pin at.
    /// `finalize_main_merge` stages it at the path `link::merged_link_path` resolves instead.
    link_path_rel: RelativePath,
    link_node: Node,
    link_context: Arc<RepositoryContext>,
    link_reference: state::LinkReference,
    new_signature: Hash,
    /// Whether staging the pin realizes it in the working tree. A link merged on an earlier pass
    /// of the merge is already realized there, with the resolutions made since on top.
    realize: link::LinkPinRealize,
    /// The branches the links its merge brings in need, created where the main repository's merge
    /// keeps the link, or where a link's merge stops on a conflict before that merge.
    missing_branches: Vec<NestedMissingBranches>,
}

/// Inputs captured for a link merge that produced conflicts so the caller can
/// realize markers + sidecars on disk *after* `stage_link_pin` runs (the pin
/// step expects the link's pre-merge content on disk; markers are written on
/// top once the pin is in place).
struct PendingConflictRealize {
    link_context: Arc<RepositoryContext>,
    link_path: String,
    link_node: Node,
    context: PendingConflicts,
}

/// The conflicts a [`PendingConflictRealize`] writes: those of a linked repository's merge, or
/// those a carry staged in it.
#[derive(Clone)]
enum PendingConflicts {
    Merge(ConflictRealizeContext),
    Carried(Arc<carry::CarriedConflicts>),
}

impl PendingConflictRealize {
    /// `self` with its link path spelled where `mount` materializes it, or `None` outside it.
    fn spelled(&self, mount: &Mount) -> Option<Self> {
        Some(Self {
            link_context: self.link_context.clone(),
            link_path: mount.spell_str(&self.link_path)?.to_string(),
            link_node: self.link_node,
            context: self.context.clone(),
        })
    }
}

/// Where `mapping`'s node is materialized under `mount_path`, or `None` where the link exposes no
/// subtree holding it.
///
/// `source_path` is resolved against `mapping`'s own revision: each revision of the linked
/// repository numbers its nodes as it pleases, so the subtree the link exposes is a different
/// node in each.
async fn mounted_node_path(
    mapping: &NodeMapping,
    mount_path: &RelativePath,
    source_path: &RelativePath,
) -> Option<RelativePath> {
    let subtree = subtree_node(&mapping.repository, &mapping.state, source_path)
        .await
        .ok()??;
    let below = mapping
        .state
        .node_path_below(mapping.repository.clone(), mapping.node, subtree)
        .await
        .ok()??;
    Some(mount_path.join(below.as_str()))
}

/// The root of the subtree at `source` of `state`, a state of `repository`, `None` where `state`
/// holds no node there or reaches it through a link.
async fn subtree_node(
    repository: &Arc<RepositoryContext>,
    state: &State,
    source: &RelativePath,
) -> Result<Option<NodeID>, state::StateError> {
    if source.is_empty() {
        return Ok(Some(ROOT_NODE));
    }
    match state.locate_node(repository.clone(), source.as_str()).await {
        Ok(found) => Ok(found.own_node()),
        Err(err) if err.is_node_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// Where a change is materialized under `mount_path`: the merged side where it holds a node, and
/// the pre-merge side otherwise, which is what a delete leaves.
async fn conflict_mount_path(
    change: &NodeChange,
    mount_path: &RelativePath,
    source_path: &RelativePath,
) -> Option<RelativePath> {
    let side = if change.to.mapping.node.is_valid_or_root_node_id() {
        &change.to
    } else {
        &change.from
    };
    mounted_node_path(&side.mapping, mount_path, source_path).await
}

/// `change` with both its sides spelled from `mount_path`, or `None` where the link exposes
/// nothing holding it.
///
/// A move stands at two paths, so its source is re-derived from the node the pre-merge side
/// holds; one the link does not expose leaves that side empty, as a source that cannot be
/// spelled. Every other change stands at one path, which both sides take.
async fn mount_conflict_change(
    change: &NodeChange,
    mount_path: &RelativePath,
    source_path: &RelativePath,
) -> Option<NodeChange> {
    let mounted = conflict_mount_path(change, mount_path, source_path).await?;
    let mut change = change.clone();
    if change.action == FileAction::Move {
        change.from.mapping.path = mounted_node_path(&change.from.mapping, mount_path, source_path)
            .await
            .unwrap_or_default();
    } else {
        change.from.mapping.path = mounted.clone();
    }
    change.to.mapping.path = mounted;
    Some(change)
}

/// The conflicts of `context`, the merge of the repository `link_node` links to, spelled from
/// `mount_path`, the mount of the link they are materialized at.
///
/// A merge covers the whole of the linked repository while the working tree materializes only the
/// subtree the link exposes, so each conflict is named by its node below that subtree's root. One
/// the link does not expose is dropped: nothing on disk holds it, so there is nothing to mark.
///
/// The two sides are spelled apart: a move conflicting with a change at the path it moved from
/// pairs two changes at different paths.
async fn mount_conflicts(
    link_context: &Arc<RepositoryContext>,
    link_node: &Node,
    context: &ConflictRealizeContext,
    mount_path: &RelativePath,
) -> Result<Vec<(NodeChange, NodeChange)>, MergeError> {
    let source_path = link::pinned_source_path(link_context.clone(), link_node)
        .await
        .forward::<MergeError>("resolving the path a conflicted link exposes")?;

    let mut mounted = Vec::with_capacity(context.conflicts.len());
    for (from, to) in context.conflicts.iter() {
        let (Some(from_mounted), Some(to_mounted)) = (
            mount_conflict_change(from, mount_path, &source_path).await,
            mount_conflict_change(to, mount_path, &source_path).await,
        ) else {
            lore_debug!(
                "Conflict at {} is outside what the link at {mount_path} exposes, not realized",
                to.path()
            );
            continue;
        };

        mounted.push((from_mounted, to_mounted));
    }
    Ok(mounted)
}

/// Run upfront eligibility checks for every link in `state_current`, returning
/// the eligible set and emitting `BranchMergeLinkSkipped` events for the rest.
/// `mount` is where the working tree materializes `repository`.
async fn enumerate_eligible_links(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    branch: BranchId,
    current_branch: BranchId,
    mount: Option<&Mount>,
) -> Result<Vec<EligibleLink>, MergeError> {
    let link_list = state_current
        .link_list(repository.clone())
        .await
        .forward::<MergeError>("listing links")?;

    let checked = link::try_join_links(
        link_list
            .into_iter()
            .map(async |link_reference| {
                let (link_path, link_node) = tokio::try_join!(
                    state_current.node_path(repository.clone(), link_reference.local_node),
                    state_current.node(repository.clone(), link_reference.local_node),
                )
                .forward::<MergeError>("reading a link")?;
                let link_context = repository
                    .to_link_context(link_node.address.context.into())
                    .await;
                let eligibility =
                    link::check_link_merge_eligible(&link_context, &link_reference, branch).await;
                Ok::<_, MergeError>((
                    link_path,
                    link_node,
                    link_context,
                    link_reference,
                    eligibility,
                ))
            })
            .collect(),
    )
    .await?;

    let following = branch::following_read_branches(
        repository,
        current_branch,
        checked
            .iter()
            .filter(|(_, _, _, row, eligibility)| {
                row.is_tracking() && matches!(eligibility, link::LinkMergeEligibility::Eligible)
            })
            .map(|(_, _, linked, _, _)| linked),
    )
    .await
    .forward::<MergeError>("reading the branches of the links")?;
    check_cancelled()?;
    let mut eligible_links = Vec::with_capacity(checked.len());
    for (link_path, link_node, link_context, link_reference, eligibility) in checked {
        let Ok(path) = RelativePath::from_str(&link_path);
        let eligible = EligibleLink {
            mount: mount.and_then(|mount| mount.spell(&path)),
            link_path,
            link_node,
            link_context,
            link_reference,
            resolved_branch: link_reference.resolve_branch(current_branch),
            read_branch: branch::row_read_branch(&link_reference, current_branch, &following),
        };
        let reason = match eligibility {
            link::LinkMergeEligibility::Eligible => {
                eligible_links.push(eligible);
                continue;
            }
            link::LinkMergeEligibility::Skip => LinkMergeSkipReason::Inaccessible,
            link::LinkMergeEligibility::AutoFollowDisabled => {
                LinkMergeSkipReason::AutoFollowDisabled
            }
        };
        lore_debug!("Skipping link at {}: {reason:?}", eligible.shown_path());
        skip_link(&eligible, reason);
    }
    Ok(eligible_links)
}

/// What the merge of each repository the links of `eligible`, links `holder` holds on
/// `current_branch`, reach, takes of what `state_source`, the merged branch's state of `holder`,
/// pins. Refuses a repository `state_source` pins at different revisions, which would merge it
/// twice.
///
/// A pin moved by work holds the one `state_base`, the merge's common ancestor, has, where both
/// rows follow their branch with the same flags. Where both pins moved by work, the repository is
/// merged from the merged branch's pin. Any other move is a choice, such as `link update --pin` back
/// in history or to another branch's revision, and the link's row merges three ways. So is a pin
/// this branch moved behind the latest of the linked branch it reads. Every pin holds a repository
/// the common ancestor doesn't link, so links both branches added are merged.
async fn merged_pins(
    holder: &Arc<RepositoryContext>,
    (state_base, state_source): (&Arc<State>, &Arc<State>),
    current_branch: BranchId,
    eligible: &[EligibleLink],
) -> Result<HashMap<RepositoryId, MergedPin>, MergeError> {
    let (rows, source_branch) = tokio::try_join!(
        async {
            state_source
                .link_list(holder.clone())
                .await
                .forward::<MergeError>("listing the merged branch's links")
        },
        async {
            link::parent_branch(state_source, holder)
                .await
                .forward::<MergeError>("reading the merged branch")
        },
    )?;
    let followed = followed_pins(&rows, source_branch);
    let mut pins = HashMap::new();
    let mut moved = Vec::new();
    let mut chosen = Vec::new();
    for link in eligible {
        let repository = link.link_context.id;
        let mine = &link.link_reference;
        let mut theirs = rows.iter().filter(|row| row.repository == repository);
        match followed.get(&repository) {
            None if theirs.next().is_none() => {}
            Some(None) => return Err(merged_pinned_differently(repository, link.shown_path())),
            Some(&Some(pin))
                if mine.foreign_branch(current_branch).is_none()
                    && theirs.all(|row| {
                        row.foreign_branch(source_branch).is_none() && row.flags == mine.flags
                    }) =>
            {
                if pins.contains_key(&repository) {
                    continue;
                }
                pins.insert(repository, MergedPin::Merge(pin));
                if mine.signature != pin {
                    moved.push((link, pin));
                }
            }
            _ => chosen.push(link),
        }
    }
    if moved.is_empty() && chosen.is_empty() {
        return Ok(pins);
    }
    let base_rows = state_base
        .link_list(holder.clone())
        .await
        .forward::<MergeError>("listing the merge base's links")?;
    let base_row =
        |repository: RepositoryId| base_rows.iter().find(|row| row.repository == repository);
    let worked = link::try_join_links(
        moved
            .iter()
            .map(async |(link, pin)| {
                let base =
                    base_row(link.link_context.id).map_or_else(Hash::default, |row| row.signature);
                let mine = link.link_reference.signature;
                Ok::<_, MergeError>(
                    holds(&link.link_context, *pin, base).await?
                        && holds(&link.link_context, mine, base).await?
                        && (mine == base || holds_read_latest(link).await?),
                )
            })
            .collect(),
    )
    .await?;
    chosen.extend(
        moved
            .iter()
            .zip(worked)
            .filter(|(_, worked)| !worked)
            .map(|((link, _), _)| *link),
    );
    for link in chosen {
        let repository = link.link_context.id;
        let lands = chosen_landing(link, &rows, base_row(repository));
        let lands = match pins.get(&repository) {
            Some(MergedPin::Chosen { lands: before }) => lands.filter(|pin| *before == Some(*pin)),
            _ => lands,
        };
        pins.insert(repository, MergedPin::Chosen { lands });
    }
    Ok(pins)
}

/// The pin a link the merged branch adds to the repository of `link`, whose pin a branch chose,
/// lands at: the pin of `link`, where the merged branch's rows `theirs` pin the repository as it
/// does, or as `base`, the merge base's row, did, leaving the choice to this branch. `None`
/// otherwise, as the merge stages the added link before the rows merge.
fn chosen_landing(
    link: &EligibleLink,
    theirs: &[state::LinkReference],
    base: Option<&state::LinkReference>,
) -> Option<Hash> {
    let mine = &link.link_reference;
    let row = |row: &state::LinkReference| (row.signature, row.branch, row.flags);
    let theirs = theirs
        .iter()
        .filter(|row| row.repository == link.link_context.id);
    theirs.clone().next()?;
    let all_pin = |pinned| theirs.clone().all(|other| row(other) == row(pinned));
    let left = base.is_some_and(|base| base.flags == mine.flags && all_pin(base));
    (left || all_pin(mine)).then_some(mine.signature)
}

/// Whether the pin of `link` holds the local latest of the linked branch it reads, which a pin
/// moved back in history doesn't. The local latest, as an instance behind the remote pins no
/// revision its local latest lacks. A branch the instance doesn't hold has nothing to hold.
async fn holds_read_latest(link: &EligibleLink) -> Result<bool, MergeError> {
    let latest = branch::load_latest_local(link.link_context.clone(), link.read_branch)
        .await
        .unwrap_or_default();
    if latest.is_zero() {
        return Ok(true);
    }
    holds(&link.link_context, link.link_reference.signature, latest).await
}

/// What a link's merge takes of the revision of its repository the merged branch pins.
#[derive(Clone, Copy)]
enum MergedPin {
    /// The merge takes in this revision.
    Merge(Hash),
    /// A branch chose its pin: the repository takes no merge, and the link's row merges three
    /// ways. `lands` is the pin a link the merged branch adds to the repository lands at, where it
    /// can land ([`chosen_landing`]).
    Chosen { lands: Option<Hash> },
}

/// Whether `revision` of `link_context` holds `ancestor`: `ancestor` is on its first-parent
/// history ([`branch::is_on_history_unless_cancelled`]), or is the common ancestor of the two that a
/// merge of them resolves, which follows merges between their branches. A cancel of the call that
/// stops the first-parent walk fails it with `Cancelled`.
#[lore_macro::test_pub]
async fn holds(
    link_context: &Arc<RepositoryContext>,
    revision: Hash,
    ancestor: Hash,
) -> Result<bool, MergeError> {
    if branch::is_on_history_unless_cancelled(link_context, ancestor, revision)
        .await
        .forward::<MergeError>("walking the history of a pin")?
    {
        return Ok(true);
    }
    Box::pin(holds_through_merges(link_context, revision, ancestor)).await
}

/// [`holds`] by the common ancestor of `revision` and `ancestor`, where histories that share no
/// ancestor, or branches that share no branch, hold neither. Boxed: a cold path, taken where the
/// first-parent walk finds no `ancestor`, whose search would otherwise make every caller's future
/// as large as its own.
async fn holds_through_merges(
    link_context: &Arc<RepositoryContext>,
    revision: Hash,
    ancestor: Hash,
) -> Result<bool, MergeError> {
    let ((_, branch), (_, ancestor_branch)) = tokio::try_join!(
        pin_with_branch(link_context, revision),
        pin_with_branch(link_context, ancestor),
    )?;
    match branch::resolve_diff3_base(
        link_context.clone(),
        ancestor_branch,
        ancestor,
        branch,
        revision,
    )
    .await
    {
        Ok(base) => Ok(base == ancestor),
        Err(branch::BranchError::Divergent(_) | branch::BranchError::InvalidArguments(_)) => {
            Ok(false)
        }
        Err(err) => Err(err).forward::<MergeError>("resolving the common ancestor of two pins"),
    }
}

/// The state of `pin`, a revision of `repository`, and the branch it was committed on.
async fn pin_with_branch(
    repository: &Arc<RepositoryContext>,
    pin: Hash,
) -> Result<(Arc<State>, BranchId), MergeError> {
    let state = state::State::deserialize(repository.clone(), pin)
        .await
        .forward::<MergeError>("deserializing a pin's state")?;
    let branch = link::parent_branch(&state, repository)
        .await
        .forward::<MergeError>("reading the branch a pin is on")?;
    Ok((state, branch))
}

/// The nodes of the links of `eligible` whose pin a branch chose, as `pins` says.
fn chosen_nodes(eligible: &[EligibleLink], pins: &HashMap<RepositoryId, MergedPin>) -> Vec<NodeID> {
    eligible
        .iter()
        .filter(|link| {
            matches!(
                pins.get(&link.link_context.id),
                Some(MergedPin::Chosen { .. })
            )
        })
        .map(|link| link.link_reference.local_node)
        .collect()
}

/// The pin of each repository `rows`, link rows under a parent on `parent_branch`, follow their
/// branch to, or `None` for one they pin at different revisions.
#[lore_macro::test_pub]
fn followed_pins(
    rows: &[state::LinkReference],
    parent_branch: BranchId,
) -> HashMap<RepositoryId, Option<Hash>> {
    let mut pins: HashMap<RepositoryId, Option<Hash>> = HashMap::new();
    for row in rows {
        if let Some(pin) = row.followed_pin(parent_branch) {
            pins.entry(row.repository)
                .and_modify(|alike| *alike = alike.filter(|alike| *alike == pin))
                .or_insert(Some(pin));
        }
    }
    pins
}

/// Reports `path`, in the working tree, as a file a branch merge left in conflict.
fn report_conflict_file(path: &str) {
    event::LoreEvent::BranchMergeConflictFile(LoreBranchMergeConflictFileEventData {
        path: LoreString::from(path),
    })
    .send();
}

/// Stores `entries`, the rows of the link merges written so far, on the revision `base` of the
/// staged state, staged on `current`, and anchors it, so that a failure before the merge stores its
/// staged state leaves `branch merge abort` the rows to roll the links back through. The state is
/// read afresh, so the merge's own staged state takes none of this; the merge's next store
/// overwrites it.
async fn store_checkpoint(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    base: Hash,
    current: Hash,
    entries: &[LinkMergeEntry],
) -> Result<(), MergeError> {
    let checkpoint = state::State::deserialize(repository.clone(), base)
        .await
        .forward::<MergeError>("deserializing checkpoint state")?;
    checkpoint.reparent_onto(current);
    checkpoint
        .serialize_link_merge_state(repository.clone(), entries)
        .await
        .forward::<MergeError>("serializing checkpoint link merge state")?;
    checkpoint.set_merge_conflict();
    let signature = checkpoint
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing checkpoint state")?;
    crate::instance::store_staged_anchor(repository, signature)
        .await
        .forward::<MergeError>("storing checkpoint anchor")
}

/// Pre-populate `MergedLink`s for entries already in the staged
/// `LinkMergeState` (from an earlier pass) so the conflict / main-merge
/// tail re-applies their pins instead of regressing them to `state_current`'s
/// pre-merge values.
///
/// Drops from `link_merge_entries` each entry whose link the staged state still pins at its
/// pre-merge revision. A pass that failed after checkpointing a link and before staging its pin
/// leaves such an entry, and the caller merges that link again.
async fn seed_resumed_merged_links(
    repository: &Arc<RepositoryContext>,
    state_staged_opt: &Option<Arc<State>>,
    link_merge_entries: &mut Vec<LinkMergeEntry>,
) -> Result<Vec<MergedLink>, MergeError> {
    let mut merged_links: Vec<MergedLink> = Vec::new();
    let Some(state_staged) = state_staged_opt else {
        return Ok(merged_links);
    };
    if link_merge_entries.is_empty() {
        return Ok(merged_links);
    }
    let staged_link_list = state_staged
        .link_list(repository.clone())
        .await
        .forward::<MergeError>("listing staged links")?;
    let staged_row = |entry: &LinkMergeEntry| {
        staged_link_list
            .iter()
            .find(|l| l.local_node == entry.local_node)
            .copied()
    };
    link_merge_entries.retain(|entry| {
        staged_row(entry).is_none_or(|staged_ref| staged_ref.signature != entry.base.signature)
    });
    for entry in link_merge_entries.iter() {
        let Some(staged_ref) = staged_row(entry) else {
            continue;
        };
        let link_path = state_staged
            .node_path(repository.clone(), staged_ref.local_node)
            .await
            .forward::<MergeError>("resolving staged link node path")?;
        let link_path_rel = RelativePath::from_str(&link_path)
            .internal_with(|| format!("link not found: {link_path}"))?;
        let link_node = state_staged
            .node(repository.clone(), staged_ref.local_node)
            .await
            .forward::<MergeError>("loading staged link node")?;
        let link_context = repository
            .to_link_context(link_node.address.context.into())
            .await;
        merged_links.push(MergedLink {
            link_path,
            link_path_rel,
            link_node,
            link_context,
            // `stage_link_pin` reads the mounted path at the old signature,
            // so it is told the entry's recorded base.
            link_reference: entry.base,
            new_signature: staged_ref.signature,
            realize: link::LinkPinRealize::StateOnly,
            missing_branches: Vec::new(),
        });
    }
    Ok(merged_links)
}

/// Reports each conflict left unresolved inside `merged_links`, the links merged on an earlier pass
/// of a merge on `current_branch`, files and link rows alike, and returns whether there is one.
///
/// Refuses a link whose staged pin is no merge of its repository: a merge of a link nested in it
/// alone repinned it, which left the rest of its repository unmerged.
async fn report_unresolved_link_conflicts(
    merged_links: &[MergedLink],
    current_branch: BranchId,
) -> Result<bool, MergeError> {
    let levels = link::try_join_links(
        merged_links
            .iter()
            .map(async |merged| {
                let link_state =
                    state::State::deserialize(merged.link_context.clone(), merged.new_signature)
                        .await
                        .forward::<MergeError>("deserializing resumed link state")?;
                if !link_state.is_merge() {
                    return Err(NotSupported {
                        operation: format!(
                            "merging every link while the merge of a link nested in {} alone is \
                             in progress. Commit it, or abort it with `lore branch merge abort`",
                            merged.link_path
                        ),
                    }
                    .into());
                }
                merged_levels(
                    merged.link_context.clone(),
                    link_state,
                    merged.link_node.child,
                    merged.link_path_rel.clone(),
                    merged.link_reference.resolve_branch(current_branch),
                    &[None],
                )
                .await
            })
            .collect(),
    )
    .await?;
    let mut any = false;
    for level in levels.into_iter().flatten() {
        let files = level
            .conflicted_files(UNRESOLVED_CONFLICTS, |_, _| ())
            .await?
            .files;
        any |= !files.is_empty() || !level.unresolved.is_empty();
        send_merged_level_conflicts(&level, &files).await;
    }
    Ok(any)
}

/// Send an event for each of `files`, conflicts in `level`, and for each row of `level` still
/// unresolved.
async fn send_merged_level_conflicts(level: &MergedLevel, files: &[RelativePath]) {
    for path in files {
        report_conflict_file(path.as_str());
    }
    send_link_pin_conflicts(&level.link_context, level.branch, &level.unresolved).await;
}

/// A repository a merge merged, at its mount, with the rows of its merge still unresolved.
pub(crate) struct MergedLevel {
    pub(crate) link_context: Arc<RepositoryContext>,
    pub(crate) merged: Arc<State>,
    node: NodeID,
    mount: RelativePath,
    /// The branch the repository's merge is on.
    branch: BranchId,
    pub(crate) unresolved: Vec<link::LinkPinConflict>,
}

impl MergedLevel {
    /// The files below the mount `walk` selects, keeping `keep` of each one's node.
    async fn conflicted_files<T: Send + 'static>(
        &self,
        walk: stage::MergeWalk,
        keep: fn(NodeID, &Node) -> T,
    ) -> Result<stage::StagedMergePaths<T>, MergeError> {
        stage::collect_merge_paths_keeping(
            self.link_context.clone(),
            self.merged.clone(),
            self.node,
            self.mount.clone(),
            walk,
            None,
            keep,
        )
        .await
        .forward::<MergeError>("collecting the merged link's conflicted paths")
    }
}

/// The link nodes a diff of a merge's staged state reported, which [`merged_link_conflicts`] walks
/// below. The diff also enters a link it reports for a rename, a mode change or a conflict on the
/// link node, none of which holds a conflict below it: a merge keeps a link holding one as it is.
#[derive(Default)]
pub(crate) struct ReportedLinks(Vec<RelativePath>);

impl ReportedLinks {
    pub(crate) fn note<'a>(&mut self, changes: impl IntoIterator<Item = &'a change::NodeChange>) {
        self.0.extend(
            changes
                .into_iter()
                .filter(|change| change.to.is_link())
                .map(|change| change.path().clone()),
        );
    }
}

/// Each repository the merge staged in `state_staged` merged, at every depth, with the rows `paths`
/// cover, a `None` covering everything.
pub(crate) async fn merged_link_levels(
    repository: &Arc<RepositoryContext>,
    state_staged: Arc<State>,
    branch: BranchId,
    paths: &[Option<RelativePath>],
) -> Result<Vec<MergedLevel>, MergeError> {
    let mut levels = merged_levels(
        repository.clone(),
        state_staged,
        ROOT_NODE,
        RelativePath::new(),
        branch,
        paths,
    )
    .await?;
    for level in &mut levels {
        level.unresolved.retain(|row| {
            let Ok(mount) = RelativePath::from_str(&row.link_path);
            paths.iter().any(|path| {
                path.as_ref()
                    .is_none_or(|path| path.covers_ignore_case(&mount))
            })
        });
    }
    Ok(levels)
}

/// `levels` with the files `walk` selects in each a diff did not enter, by the links it `reported`,
/// keeping `keep` of each one's node.
pub(crate) async fn merged_link_conflicts<T: Send + 'static>(
    levels: Vec<MergedLevel>,
    reported: &ReportedLinks,
    walk: stage::MergeWalk,
    keep: fn(NodeID, &Node) -> T,
) -> Result<Vec<(MergedLevel, stage::StagedMergePaths<T>)>, MergeError> {
    link::try_join_links(
        levels
            .into_iter()
            .map(async |level| {
                let unentered = !level.mount.is_empty()
                    && reported
                        .0
                        .iter()
                        .any(|link| link.covers_ignore_case(&level.mount));
                if !unentered {
                    return Ok((level, stage::StagedMergePaths::default()));
                }
                let files = level.conflicted_files(walk, keep).await?;
                Ok((level, files))
            })
            .collect(),
    )
    .await
}

/// `merged`, the merge of `link_context` on `branch` mounting its `node` at `mount`, and each link
/// nested in it that the merge merged too, at every depth, that `paths` reach, a `None` reaching
/// everything.
async fn merged_levels(
    link_context: Arc<RepositoryContext>,
    merged: Arc<State>,
    node: NodeID,
    mount: RelativePath,
    branch: BranchId,
    paths: &[Option<RelativePath>],
) -> Result<Vec<MergedLevel>, MergeError> {
    let mut levels = Vec::new();
    let mut depth = vec![MergedLevel {
        link_context,
        merged,
        node,
        mount,
        branch,
        unresolved: Vec::new(),
    }];
    while !depth.is_empty() {
        let read = link::try_join_links(
            depth
                .into_iter()
                .map(|level| read_merged_level(level, paths))
                .collect(),
        )
        .await?;
        depth = Vec::new();
        for (level, nested) in read {
            levels.push(level);
            depth.extend(nested);
        }
    }
    Ok(levels)
}

/// `level` with its rows still unresolved, and the links nested in it that the merge merged too
/// that `paths` reach, each with none read yet. A link whose repository refuses the caller is left
/// out, as a diff leaves it.
async fn read_merged_level(
    mut level: MergedLevel,
    paths: &[Option<RelativePath>],
) -> Result<(MergedLevel, Vec<MergedLevel>), MergeError> {
    let rows =
        merged_link_rows(&level.link_context, &level.merged, level.node, &level.mount).await?;
    level.unresolved = rows.unresolved;
    let branch = level.branch;
    let nested = link::try_join_links(
        rows.nested
            .into_iter()
            .filter(|nested| {
                paths.iter().any(|path| {
                    path.as_ref()
                        .is_none_or(|path| path.overlaps_ignore_case(&nested.mount))
                })
            })
            .map(async |nested| {
                let read =
                    link::skip_denied((nested.base.repository, &nested.mount), nested.merged())
                        .await
                        .forward::<MergeError>("deserializing the nested link's merge")?;
                Ok::<_, MergeError>(read.map(|merged| MergedLevel {
                    link_context: nested.link_context,
                    merged,
                    node: nested.node,
                    mount: nested.mount,
                    branch: nested.base.resolve_branch(branch),
                    unresolved: Vec::new(),
                }))
            })
            .collect(),
    )
    .await?;
    Ok((level, nested.into_iter().flatten().collect()))
}

/// A link nested in a merged link that the merge merged too.
struct MergedNestedLink {
    link_context: Arc<RepositoryContext>,
    mount: RelativePath,
    /// The signature of the merge's staged state, with its node the mount materializes.
    signature: Hash,
    node: NodeID,
    /// The link's node in the repository holding it.
    local_node: NodeID,
    /// The link's row before the merge.
    base: state::LinkReference,
}

impl MergedNestedLink {
    fn merged(&self) -> impl Future<Output = Result<Arc<State>, state::StateError>> + use<> {
        State::deserialize(self.link_context.clone(), self.signature)
    }
}

/// The link rows of `merged`, a repository's merge mounting its `node` at `mount`.
#[derive(Default)]
struct MergedLinkRows {
    /// The links nested in it that the merge merged too.
    nested: Vec<MergedNestedLink>,
    /// The rows both sides moved that are still unresolved, named at their mounts.
    unresolved: Vec<link::LinkPinConflict>,
}

/// The link rows of `merged`, a repository's merge mounting its `node` at `mount`, as its link
/// merge state records them. A link the mount leaves out of the working tree is left out.
async fn merged_link_rows(
    link_context: &Arc<RepositoryContext>,
    merged: &Arc<State>,
    node: NodeID,
    mount: &RelativePath,
) -> Result<MergedLinkRows, MergeError> {
    let entries = merged
        .deserialize_link_merge_state(link_context.clone())
        .await
        .forward::<MergeError>("deserializing the merged link's link merge state")?;
    let mut rows = MergedLinkRows::default();
    if entries.is_empty() {
        return Ok(rows);
    }
    let mount = Mount::of_link(link_context, merged, node, mount.clone())
        .await
        .forward::<MergeError>("resolving the path the link exposes")?;
    for entry in entries {
        let (path, link_node) = tokio::try_join!(
            merged.node_path(link_context.clone(), entry.local_node),
            merged.node(link_context.clone(), entry.local_node),
        )
        .forward::<MergeError>("reading a nested link")?;
        let Ok(spelled) = RelativePath::from_str(&path);
        let Some(nested_mount) = mount.spell(&spelled) else {
            continue;
        };
        if entry.is_conflict() {
            if entry.is_unresolved() {
                rows.unresolved.push(link::LinkPinConflict {
                    link_path: nested_mount.to_string(),
                    source: entry.source,
                    source_mount: entry.source_mount,
                    target: entry.target,
                    target_mount: entry.target_mount,
                });
            }
            continue;
        }
        rows.nested.push(MergedNestedLink {
            link_context: link_context.to_link_context(entry.base.repository).await,
            mount: nested_mount,
            signature: link_node.address.hash,
            node: link_node.child,
            local_node: entry.local_node,
            base: entry.base,
        });
    }
    Ok(rows)
}

/// Merge all eligible linked repositories, then the main repository
/// (`MergeScope::All`).
///
/// Reads top-down: enumerate eligible links, load existing
/// `LinkMergeState` for resume detection, seed `merged_links` for any
/// already-merged entries and merge again those whose pin was never staged,
/// check the main repository's merge against the working tree, skip the links
/// its diff removes, plan the merge of the following links it brings in, check
/// the merge of each remaining eligible link, check the metadata of every merge
/// revision the merge stages, and of the commit it makes, against the size limit,
/// write each link's merge in turn,
/// and finalize either as a merge-in-conflict (if any link conflicted) or by
/// writing the main repository's merge. A resumed merge whose main repository is merged
/// already is refused.
async fn merge_start_all(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeStartOptions,
    state_current: Arc<State>,
    current_branch: BranchId,
    state_staged_opt: Option<Arc<State>>,
) -> Result<Hash, MergeError> {
    let dry_run = execution_context().globals().dry_run();

    let mut eligible_links = enumerate_eligible_links(
        &repository,
        &state_current,
        branch,
        current_branch,
        Some(&Mount::root()),
    )
    .await?;

    // A resumed merge compares the rows again, so it keeps only the links it merged.
    let mut link_merge_entries = if let Some(ref state_staged) = state_staged_opt {
        let mut entries = state_staged
            .deserialize_link_merge_state(repository.clone())
            .await
            .forward::<MergeError>("deserializing link merge state")?;
        entries.retain(|entry| !entry.is_conflict());
        entries
    } else {
        Vec::new()
    };

    let mut merged_links =
        seed_resumed_merged_links(&repository, &state_staged_opt, &mut link_merge_entries).await?;
    if let Some(state_staged) = &state_staged_opt {
        if report_unresolved_link_conflicts(&merged_links, current_branch).await? {
            return Ok(state_staged.revision());
        }
        // Only the main repository's merge gives the staged state a second parent, as the states
        // the links' merges stage drop the one of a merge revision they are staged on, and the
        // working tree holds what it wrote, which merging again would refuse as local
        // modifications.
        if !state_staged.parent_other().is_zero() {
            return Err(NotSupported {
                operation: "starting a merge whose main repository is merged already. Resolve \
                            its conflicts with `lore branch merge resolve` and commit it"
                    .into(),
            }
            .into());
        }
    }

    // The main repository's merge starts from `state_current` whatever the links' merges
    // write, so it is checked here, before any of theirs is written, and its diff decides which
    // links the merge removes and which it brings in.
    let mut main_merge = check_merge(
        &repository,
        resolve_merge_source(
            &repository,
            branch,
            current_branch,
            state_current.revision(),
        )
        .await?,
        Some(NodeMapping::root(repository.clone(), state_current.clone())),
        state_staged_opt.clone(),
        LinkSettlement::CarryingFolders,
    )
    .await?;
    let removed_links = links_the_merge_removes(&main_merge, &eligible_links);
    refuse_resumed_links_deleting_their_mount(&merged_links, &removed_links).await?;
    let (state_base, state_source) = tokio::try_join!(
        state::State::deserialize(repository.clone(), main_merge.diff.base),
        state::State::deserialize(repository.clone(), main_merge.diff.source),
    )
    .forward::<MergeError>("deserializing diff endpoint states")?;
    eligible_links.retain(|eligible| {
        // Resume: already merged on a prior pass.
        if link_merge_entries
            .iter()
            .any(|e| e.local_node == eligible.link_reference.local_node)
        {
            lore_debug!(
                "Resuming: skipping already-merged link at {}",
                eligible.link_path
            );
            return false;
        }
        kept_by_the_merge(eligible, &removed_links)
    });
    let pins = merged_pins(
        &repository,
        (&state_base, &state_source),
        current_branch,
        &eligible_links,
    )
    .await?;
    let chosen = chosen_nodes(&eligible_links, &pins);
    let mut reached: FirstReaches = merged_links
        .iter()
        .map(|merged| {
            (
                merged.link_context.id,
                FirstReach::resumed(merged, repository.id, current_branch),
            )
        })
        .collect();
    let scope = carry::CarryScope::new(
        repository.clone(),
        (state_current.clone(), Some(state_source.clone())),
        (branch, None),
        dry_run,
    );
    let planned_links = plan_link_merges(
        eligible_links,
        &pins,
        branch,
        &[repository.id],
        &mut reached,
        LinkCheck::WorkingTree(&scope, token),
    )
    .await?;
    // Planned after the links merged in their own right, so that a link an added repository holds
    // to a repository one of those reaches is pinned at that merge.
    let incoming_links = plan_incoming_links(
        &repository,
        (&state_current, &state_base, &state_source),
        (branch, current_branch),
        &[repository.id],
        Some(&Mount::root()),
        &mut reached,
        LinkCheck::WorkingTree(&scope, token),
    )
    .await?;
    let root = NodeMapping::root(repository.clone(), state_current.clone());
    let carried = carry::carried_folders(
        carry::Holder::root(&repository, Some(&root)),
        &mut main_merge.diff,
        (&state_current, &state_source),
        (&incoming_links, &reached),
        &scope,
    )
    .await?;
    // Not held across the writes below, which would grow this function's future.
    drop(scope);

    let mut left_out =
        links_the_diff_replaces(&repository, &state_current, &main_merge.diff).await?;
    left_out.extend(
        merged_links
            .iter()
            .map(|merged| merged.link_reference.local_node)
            .chain(
                planned_links
                    .iter()
                    .map(|planned| planned.eligible.link_reference.local_node),
            ),
    );
    check_link_pins(
        &repository,
        &state_current,
        current_branch,
        (&state_base, &state_source),
        (&left_out, &chosen),
        Some((&Mount::root(), token)),
    )
    .await?;
    check_merge_metadata(
        std::iter::once((
            &repository,
            main_merge.source.revision,
            main_merge.source.current_branch,
            options.commit(),
        ))
        .chain(
            planned_merge_revisions(&planned_links, &incoming_links).map(|(repository, source)| {
                (repository, source.revision, source.current_branch, None)
            }),
        ),
        &options.inherit_metadata,
        &options.metadata,
    )
    .await?;

    check_cancelled()?;
    let _applying = no_cancel();
    let write = MergeWrite {
        token,
        inherit: &options.inherit_metadata,
        metadata: &options.metadata,
        dry_run,
    };
    let mut nested = LinkMergeOutcome::default();
    for planned in planned_links {
        let Some(WrittenLink {
            eligible,
            signature,
            mut outcome,
        }) = write_link_merge(write, planned, &mut reached).await?
        else {
            continue;
        };
        let missing_branches = std::mem::take(&mut outcome.missing_branches);
        nested.absorb(outcome);

        if !dry_run {
            // We pin the parent at the rev-0 link signature. The eventual
            // `lore commit` runs `weave_history` on the link via
            // `commit_link_node`, bumps the revision number, and updates the
            // parent's pin to the post-bump signature in the same commit.

            let link_merge_entry = LinkMergeEntry::rollback(eligible.link_reference);
            link_merge_entries.push(link_merge_entry);

            let Ok(link_path_rel) = RelativePath::from_str(&eligible.link_path);
            merged_links.push(MergedLink {
                link_path: eligible.link_path,
                link_path_rel,
                link_node: eligible.link_node,
                link_context: eligible.link_context,
                link_reference: eligible.link_reference,
                new_signature: signature,
                realize: link::LinkPinRealize::WorkingTree,
                missing_branches,
            });

            // A resumed merge builds on its staged state, which keeps the pins an earlier pass
            // realized.
            store_checkpoint(
                &repository,
                token,
                state_staged_opt
                    .as_ref()
                    .map_or(state_current.revision(), |staged| staged.revision()),
                state_current.revision(),
                &link_merge_entries,
            )
            .await?;
        }
    }
    // If any link merge produced file conflicts, finalise the parent state as
    // a merge in conflict and stop. Main's merge cannot run safely against an
    // unresolved link state, which is why a resumed merge stops above while a
    // link merged on an earlier pass still holds conflicts.
    if nested.has_conflicts && !dry_run {
        let signature = finalize_link_conflict_state(
            &repository,
            token,
            &state_current,
            &merged_links,
            std::mem::take(&mut nested.pending_conflicts),
            &reached,
            &link_merge_entries,
            &options.metadata,
        )
        .await?;
        let missing: Vec<NestedMissingBranches> = merged_links
            .into_iter()
            .flat_map(|merged| merged.missing_branches)
            .collect();
        create_nested_branches(&missing, branch).await?;
        read_ahead_of_links(&nested.reconciling).await;
        return Ok(signature);
    }

    Box::pin(finalize_main_merge(
        repository,
        token,
        branch,
        options,
        current_branch,
        main_merge,
        merged_links,
        &link_merge_entries,
        incoming_links,
        carried,
        nested,
        &mut reached,
        (&state_base, &state_source, &chosen),
        dry_run,
    ))
    .await
}

/// Reports `link` left out of the merge for `reason`.
fn skip_link(link: &EligibleLink, reason: LinkMergeSkipReason) {
    event::LoreEvent::BranchMergeLinkSkipped(LoreBranchMergeLinkSkippedEventData {
        link_path: LoreString::from(link.shown_path()),
        repository: link.link_context.id,
        reason: reason as u8,
    })
    .send();
}

/// Whether `eligible` stays, given `removed`, the links the merge of the repository holding it
/// removes. A removed link is reported.
fn kept_by_the_merge(eligible: &EligibleLink, removed: &HashSet<NodeID>) -> bool {
    let kept = !removed.contains(&eligible.link_reference.local_node);
    if !kept {
        lore_info!(
            "Skipping link at {}, which the merged branch removes",
            eligible.shown_path()
        );
    }
    kept
}

/// What a merge's link merges are checked against, with the scope a branch merge carries the
/// folders links replaced in.
#[derive(Clone, Copy)]
enum LinkCheck<'a> {
    /// The working tree, which holds the links, with the write token for the instance's repository.
    WorkingTree(&'a carry::CarryScope, &'a RepositoryWriteToken),
    /// Nothing: the working tree holds the links only once the merge lands the repository holding
    /// them.
    Landing(&'a carry::CarryScope),
    /// Nothing, for `merge into`, which commits each merge.
    Commit,
}

impl<'a> LinkCheck<'a> {
    /// What the links a merge brings in are checked against.
    fn landing(self) -> Self {
        match self {
            Self::WorkingTree(scope, _) => Self::Landing(scope),
            check => check,
        }
    }

    /// The scope a branch merge carries the folders links replaced in, `None` for `merge into`.
    fn scope(self) -> Option<&'a carry::CarryScope> {
        match self {
            Self::WorkingTree(scope, _) | Self::Landing(scope) => Some(scope),
            Self::Commit => None,
        }
    }

    fn is_commit(self) -> bool {
        matches!(self, Self::Commit)
    }

    /// `merge into` has no resolve to settle a link's row in, so two links that differ conflict in
    /// the tree, which it refuses. A branch merge carries a folder a link replaced into the link,
    /// at every level ([`carry::carried_folders`]).
    fn settlement(self) -> LinkSettlement {
        match self {
            Self::Commit => LinkSettlement::Tree,
            Self::WorkingTree(..) | Self::Landing(_) => LinkSettlement::CarryingFolders,
        }
    }
}

/// Checks the merge of `branch` into each of `eligible` against what `check` says, with the merges
/// of the links nested in each, leaving out each link whose merge would change nothing. A link to a
/// repository in `pins` takes in the revision it maps to, or is left out where a branch chose its
/// pin, and any other takes in the latest of `branch`.
/// `holders` are the repositories holding `eligible`, the main repository first.
///
/// A link to a repository in `reached`, which a link planned before reaches, is checked at its
/// own mount and pinned at that merge, skipped where that link is, and refused where the two pin
/// it differently, or where the merge can conflict and another repository holds that link. A
/// merge conflicting where none of the links of one holder to its repository are in the working
/// tree is refused.
///
/// Every merge is checked before any is written, so a refused one leaves no merge started. The
/// first link to each repository is worked out ahead, [`link::MAX_CONCURRENT_LINK_TASKS`] at a
/// time, and the diff of a repository with links still to come is kept for them, each checking it
/// at its own mount. The diffs are dropped once planned and worked out again from the same
/// revisions to be written.
async fn plan_link_merges(
    eligible: Vec<EligibleLink>,
    pins: &HashMap<RepositoryId, MergedPin>,
    branch: BranchId,
    holders: &[RepositoryId],
    reached: &mut FirstReaches,
    check: LinkCheck<'_>,
) -> Result<Vec<PlannedLinkMerge>, MergeError> {
    let sources = link::try_join_links(
        eligible
            .iter()
            .map(async |eligible| match pins.get(&eligible.link_context.id) {
                Some(&MergedPin::Merge(pin)) => merge_source_of_pin(
                    &eligible.link_context,
                    pin,
                    eligible.read_branch,
                    eligible.link_reference.signature,
                )
                .await
                .map(|(source, _)| Some(LinkSource::Pin(source))),
                Some(MergedPin::Chosen { .. }) => Ok(None),
                // `merge into --link` may have pushed to the remote without touching the local
                // latest.
                None => branch::load_latest_preferring_remote(&eligible.link_context, branch)
                    .await
                    .forward_any::<MergeError>("loading the merged branch's latest")
                    .map(|latest| Some(LinkSource::Latest(latest))),
            })
            .collect(),
    )
    .await?;
    let mut last_link = HashMap::new();
    let mut firsts = Vec::new();
    for (index, (link, source)) in eligible.iter().zip(&sources).enumerate() {
        let repository = link.link_context.id;
        if last_link.insert(repository, index).is_none()
            && let Some(source) = source
            && reached
                .get(&repository)
                .is_none_or(|first| first.brought_in)
        {
            firsts.push((index, link.clone(), *source));
        }
    }
    let first_links: HashSet<usize> = firsts.iter().map(|(index, ..)| *index).collect();
    // Not spawned: the work only reads, so an early return can drop what is in flight.
    let mut firsts = futures::stream::iter(firsts)
        .map(|(_, link, source)| FirstLinkMerge::of(link, branch, source, check))
        .buffered(link::MAX_CONCURRENT_LINK_TASKS);
    let holder = holders.last().copied().unwrap_or_default();
    let mut planned_links = Vec::with_capacity(eligible.len());
    let mut unmounted_conflicts: Vec<(RepositoryId, String)> = Vec::new();
    let mut mounts: HashMap<RepositoryId, Vec<Mount>> = HashMap::new();
    let mut kept_checked: Vec<RelativePath> = Vec::new();
    let mut kept: HashMap<RepositoryId, PreparedMerge> = HashMap::new();
    for (index, (eligible, source)) in eligible.into_iter().zip(sources).enumerate() {
        let repository = eligible.link_context.id;
        let links_follow = last_link.get(&repository).is_some_and(|last| *last > index);
        let first = if first_links.contains(&index) {
            firsts.next().await
        } else {
            None
        };
        let Some(source) = source else {
            let lands = match pins.get(&repository) {
                Some(&MergedPin::Chosen { lands }) => lands,
                _ => None,
            };
            skip_chosen(&eligible, holder, lands, reached)?;
            continue;
        };
        if let Some(first_reach) = reached.get_mut(&repository)
            && !first_reach.brought_in
        {
            refuse_reaching_again(first_reach, &eligible, holder)?;
            refuse_choosing_apart(first_reach, &eligible, false)?;
            if let Some(reason) = first_reach.skipped {
                skip_link(&eligible, reason);
                continue;
            }
            first_reach.shared = true;
            if eligible.mount.is_some() {
                unmounted_conflicts.retain(|(unmounted, _)| *unmounted != repository);
            }
            let reusable = match first.transpose()? {
                Some(FirstLinkMerge::Prepared { merge, .. }) => Some(merge),
                _ => kept
                    .remove(&repository)
                    .filter(|merge| merge.diffs_for(&eligible)),
            };
            let merge = match reusable {
                Some(merge) => merge,
                None => Box::pin(prepare_link_merge(&eligible, branch, source, check)).await?,
            };
            let checked = check_link_merge(&eligible, check, &merge).await?;
            // A merge whose carried folders nested planning settled holds the conflicts of those
            // it leaves, which the check covered.
            if merge.diff.carried_folders.is_empty()
                && let Some(current) = &checked.current
            {
                kept_checked.push(current.path.clone());
            }
            keep_mount(&eligible, check, &checked.source, &mut mounts);
            if links_follow {
                kept.insert(repository, merge);
            }
            planned_links.push(PlannedLinkMerge {
                eligible,
                own: None,
            });
            continue;
        }
        let first = if let Some(first) = first {
            first?
        } else {
            Box::pin(FirstLinkMerge::of(eligible.clone(), branch, source, check)).await?
        };
        let (fast_forward, mut merge) = match first {
            FirstLinkMerge::Skipped(reason) => {
                reached
                    .entry(repository)
                    .or_insert_with(|| FirstReach::of(&eligible, holder, Some(reason)));
                lore_debug!("Skipping link at {}: {reason:?}", eligible.shown_path());
                skip_link(&eligible, reason);
                continue;
            }
            FirstLinkMerge::Prepared {
                fast_forward,
                merge,
            } => (fast_forward, merge),
        };
        let CheckedLinkMerge {
            link_state,
            source,
            current,
        } = check_link_merge(&eligible, check, &merge).await?;
        // A repository brought in takes each of its links as a first link.
        let keep = links_follow
            && reached
                .get(&repository)
                .is_none_or(|first| !first.brought_in);
        if let Some(latest) = fast_forward {
            keep_mount(&eligible, check, &source, &mut mounts);
            reached.entry(repository).or_insert_with(|| FirstReach {
                merged: Some(latest),
                ..FirstReach::of(&eligible, holder, None)
            });
            if keep {
                kept.insert(repository, merge);
            }
            planned_links.push(PlannedLinkMerge {
                eligible,
                own: None,
            });
            continue;
        }
        reached
            .entry(repository)
            .or_insert_with(|| FirstReach::of(&eligible, holder, None));
        keep_mount(&eligible, check, &source, &mut mounts);
        let merge_source = merge.source;
        let state_source =
            state::State::deserialize(eligible.link_context.clone(), merge.diff.source)
                .await
                .forward::<MergeError>("deserializing the link's diff source state")?;
        let nested =
            if either_holds_links(&eligible.link_context, &link_state, &state_source).await? {
                Some(
                    Box::pin(plan_nested_link_merges(
                        NestedRepository {
                            link_context: &eligible.link_context,
                            link_state: &link_state,
                            state_source,
                            link_branch: eligible.resolved_branch,
                            current: current.as_ref(),
                            mount: eligible.mount.clone().map(|path| Mount { path, source }),
                            shown_path: eligible.shown_path(),
                        },
                        &mut merge,
                        branch,
                        holders,
                        reached,
                        check,
                    ))
                    .await?,
                )
            } else {
                None
            };
        // Read after planning the nested merges, which adds the conflicts of the folders whose
        // changes go into no link.
        let conflicts = !merge.diff.conflicts.is_empty();
        if !check.is_commit()
            && eligible.mount.is_none()
            && (conflicts
                || nested
                    .as_ref()
                    .is_some_and(NestedLinkMerges::carry_conflicts))
        {
            unmounted_conflicts.push((repository, eligible.shown_path().to_owned()));
        }
        if keep {
            kept.insert(repository, merge);
        }
        if let Some(first) = reached.get_mut(&repository) {
            first.conflicts = conflicts || nested.as_ref().is_some_and(|nested| nested.conflicts);
        }
        planned_links.push(PlannedLinkMerge {
            eligible,
            own: Some(OwnLinkMerge {
                source: merge_source,
                current,
                nested,
            }),
        });
    }
    if let Some((_, link_path)) = unmounted_conflicts.first() {
        return Err(conflicts_out_of_the_working_tree(link_path));
    }
    for planned in &mut planned_links {
        let Some(nested) = planned.own.as_mut().and_then(|own| own.nested.as_mut()) else {
            continue;
        };
        nested.mounts = mounts
            .remove(&planned.eligible.link_context.id)
            .unwrap_or_default();
        if let Some(link_path) = nested.unheld.iter().find(|link_path| {
            nested
                .mounts
                .iter()
                .all(|mount| mount.spell_str(link_path).is_none())
        }) {
            return Err(unheld_link_conflict(
                planned.eligible.shown_path(),
                link_path,
            ));
        }
        if matches!(check, LinkCheck::WorkingTree(..)) {
            // The carries were checked at the first mount; they write at every one.
            Box::pin(
                nested
                    .verify_carries_at_other_mounts(&planned.eligible.link_context, &kept_checked),
            )
            .await?;
        }
    }
    Ok(planned_links)
}

/// Leaves out `eligible`, whose pin a branch chose and whose row lands at `lands` where this branch
/// left it, as a first link to its repository from `holder` that takes no merge, or as a further
/// link that pins what the first does. Refuses a repository a link the merged branch adds brought
/// in, whose merge the row can't land at.
fn skip_chosen(
    eligible: &EligibleLink,
    holder: RepositoryId,
    lands: Option<Hash>,
    reached: &mut FirstReaches,
) -> Result<(), MergeError> {
    let reason = LinkMergeSkipReason::PinChosen;
    match reached.get_mut(&eligible.link_context.id) {
        Some(first_reach) if first_reach.brought_in => {
            return Err(adding_to_a_chosen_pin(
                eligible.link_context.id,
                &first_reach.link_path,
                eligible.shown_path(),
            ));
        }
        Some(first_reach) => {
            refuse_reaching_again(first_reach, eligible, holder)?;
            refuse_choosing_apart(first_reach, eligible, true)?;
        }
        None => {
            reached.insert(
                eligible.link_context.id,
                FirstReach {
                    lands,
                    ..FirstReach::of(eligible, holder, Some(reason))
                },
            );
        }
    }
    lore_debug!("Skipping link at {}: {reason:?}", eligible.shown_path());
    skip_link(eligible, reason);
    Ok(())
}

/// Keeps the mount of `eligible`, which materializes `source` of its repository, in `mounts`,
/// where `check` is [`LinkCheck::WorkingTree`].
fn keep_mount(
    eligible: &EligibleLink,
    check: LinkCheck<'_>,
    source: &RelativePath,
    mounts: &mut HashMap<RepositoryId, Vec<Mount>>,
) {
    if let Some(path) = eligible
        .mount
        .clone()
        .filter(|_| matches!(check, LinkCheck::WorkingTree(..)))
    {
        mounts
            .entry(eligible.link_context.id)
            .or_default()
            .push(Mount {
                path,
                source: source.clone(),
            });
    }
}

/// What `eligible`, the first link to its repository, takes of `source`, the revision of `branch`
/// it merges: nothing, or the merge, unchecked against the working tree, with the revision it moves
/// to with no merge.
#[allow(clippy::large_enum_variant)]
enum FirstLinkMerge {
    Skipped(LinkMergeSkipReason),
    Prepared {
        fast_forward: Option<Hash>,
        merge: PreparedMerge,
    },
}

impl FirstLinkMerge {
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn of(
        eligible: EligibleLink,
        branch: BranchId,
        source: LinkSource,
        check: LinkCheck<'_>,
    ) -> impl Future<Output = Result<Self, MergeError>> {
        async move {
            let revision = source.revision();
            let fast_forward = fast_forward(&eligible, branch, source).await;
            if fast_forward.is_none()
                && let Some(reason) =
                    link_merge_skip(&eligible, source.branch(branch), revision).await
            {
                return Ok(Self::Skipped(reason));
            }
            let merge = prepare_link_merge(&eligible, branch, source, check).await?;
            Ok(Self::Prepared {
                fast_forward,
                merge,
            })
        }
    }
}

/// `source`, the revision of `branch` `eligible` takes in, where it was made on the branch the
/// link reads and the link's pin is on its history: the link moves to it with no merge revision. A
/// link whose repository lacks the branch it follows reads `branch`, and makes that branch only by
/// a commit.
async fn fast_forward(
    eligible: &EligibleLink,
    branch: BranchId,
    source: LinkSource,
) -> Option<Hash> {
    let pin = eligible.link_reference.signature;
    let revision = source.revision();
    (source.branch(branch) == eligible.read_branch
        && !revision.is_zero()
        && pin != revision
        && matches!(
            find::try_is_on_recent_history(&eligible.link_context, revision, pin).await,
            Ok(true)
        ))
    .then_some(revision)
}

/// The revision of a link's repository its merge takes in.
#[derive(Clone, Copy)]
enum LinkSource {
    /// The revision the merged branch pins, merged from the branch it was made on.
    Pin(MergeSource),
    /// The latest of the merged branch, for a merge of the link alone and a repository the merged
    /// branch doesn't pin.
    Latest(Hash),
}

impl LinkSource {
    fn revision(self) -> Hash {
        match self {
            Self::Pin(source) => source.revision,
            Self::Latest(latest) => latest,
        }
    }

    /// The branch the revision is on, where the merged branch is `merged`.
    fn branch(self, merged: BranchId) -> BranchId {
        match self {
            Self::Pin(source) => source.source_branch,
            Self::Latest(_) => merged,
        }
    }
}

/// Why `eligible` takes no merge of `source`, a revision of `branch`, where it takes none.
async fn link_merge_skip(
    eligible: &EligibleLink,
    branch: BranchId,
    source: Hash,
) -> Option<LinkMergeSkipReason> {
    if !source.is_zero() && eligible.link_reference.signature == source {
        return Some(LinkMergeSkipReason::AlreadyAtSource);
    }
    // Avoid creating an unnecessary merge commit when one side is simply
    // ahead of the other.
    (!link::link_has_content_divergence(
        &eligible.link_context,
        branch,
        source,
        eligible.read_branch,
        eligible.link_reference.signature,
    )
    .await)
        .then_some(LinkMergeSkipReason::NoContentDivergence)
}

/// Where a link's merge is checked against the working tree.
struct CheckedLinkMerge {
    link_state: Arc<State>,
    /// The subtree the link mounts.
    source: RelativePath,
    current: Option<NodeMapping>,
}

/// Works out the merge of `source`, a revision of `branch`, into `eligible`'s repository,
/// unchecked against the working tree.
async fn prepare_link_merge(
    eligible: &EligibleLink,
    branch: BranchId,
    source: LinkSource,
    check: LinkCheck<'_>,
) -> Result<PreparedMerge, MergeError> {
    let repository = &eligible.link_context;
    let merge = async {
        let source = match source {
            LinkSource::Pin(source) => source,
            LinkSource::Latest(_) => {
                resolve_merge_source(
                    repository,
                    branch,
                    eligible.read_branch,
                    eligible.link_reference.signature,
                )
                .await?
            }
        };
        prepare_merge(repository.clone(), source, None, check.settlement()).await
    };
    merge
        .await
        .forward_with::<MergeError, _>(|| format!("merging link {}", eligible.shown_path()))
}

/// Checks `merge`, the merge of `eligible`'s repository, against the working tree at its mount,
/// where `check` is [`LinkCheck::WorkingTree`], refusing one that deletes the subtree it mounts.
async fn check_link_merge(
    eligible: &EligibleLink,
    check: LinkCheck<'_>,
    merge: &PreparedMerge,
) -> Result<CheckedLinkMerge, MergeError> {
    let link_state = state::State::deserialize(
        eligible.link_context.clone(),
        eligible.link_reference.signature,
    )
    .await
    .forward::<MergeError>("deserializing eligible link state")?;
    let source = link::link_source_path(
        eligible.link_context.clone(),
        &link_state,
        eligible.link_node.child,
    )
    .await
    .forward::<MergeError>("resolving the path the link exposes")?;
    let current = eligible
        .mount
        .clone()
        .filter(|_| matches!(check, LinkCheck::WorkingTree(..)))
        .map(|path| NodeMapping {
            repository: eligible.link_context.clone(),
            state: link_state.clone(),
            path,
            node: eligible.link_node.child,
        });
    if let Some(current) = &current {
        verify_link_working_tree(&eligible.link_context, current, &merge.diff)
            .await
            .forward_with::<MergeError, _>(|| format!("merging link {}", eligible.shown_path()))?;
    }
    refuse_deleting_the_mount(eligible, &source, merge)?;
    Ok(CheckedLinkMerge {
        link_state,
        source,
        current,
    })
}

/// Refuses `again`, a later link of `holder` to the repository `first` reaches, where the two pin
/// it at different revisions or on different branches, which would merge it twice, or where its
/// merge can conflict and `first` is held by another repository.
fn refuse_reaching_again(
    first: &FirstReach,
    again: &EligibleLink,
    holder: RepositoryId,
) -> Result<(), MergeError> {
    let repository = again.link_context.id;
    if (first.signature, first.branch) != (again.link_reference.signature, again.resolved_branch) {
        return Err(pinned_differently(
            repository,
            &first.link_path,
            again.shown_path(),
        ));
    }
    if first.conflicts_beyond(holder) {
        return Err(conflicting_in_two_holders(
            repository,
            &first.link_path,
            again.shown_path(),
        ));
    }
    Ok(())
}

/// The refusal of a merge that adds the link at `added` to `repository`, whose pin at `chosen` a
/// branch chose, where the merge can't tell where the added link lands.
fn adding_to_a_chosen_pin(repository: RepositoryId, added: &str, chosen: &str) -> MergeError {
    InvalidArguments {
        reason: format!(
            "the merged branch adds the link at {} to repository {repository}, whose pin at {} a \
             branch chose rather than moved by work, so the merge can't tell where the added link \
             lands. Pin the links to the repository alike on one branch and merge again",
            link::display_path(added),
            link::display_path(chosen)
        ),
    }
    .into()
}

/// Refuses `again`, a later link to the repository `first` reaches, where a branch chose the pin of
/// one of the two, as `chosen` says of `again`, and not of the other: one would take a merge of the
/// repository and the other its row's pin.
fn refuse_choosing_apart(
    first: &FirstReach,
    again: &EligibleLink,
    chosen: bool,
) -> Result<(), MergeError> {
    if (first.skipped == Some(LinkMergeSkipReason::PinChosen)) == chosen {
        return Ok(());
    }
    Err(InvalidArguments {
        reason: format!(
            "the links at {} and {} reach repository {}, and a branch chose the pin of only one of \
             them rather than moving it by work. Pin the repository alike under both links on each \
             branch and merge again",
            link::display_path(&first.link_path),
            link::display_path(again.shown_path()),
            again.link_context.id
        ),
    }
    .into())
}

/// The refusal of a merge of `repository` into the link at `path`, which the merged branch pins at
/// different revisions.
fn merged_pinned_differently(repository: RepositoryId, path: &str) -> MergeError {
    InvalidArguments {
        reason: format!(
            "the merged branch pins repository {repository}, linked at {}, at different \
             revisions. Pin them alike there with `lore link update <path> --pin <revision>`, \
             commit, and merge again",
            link::display_path(path)
        ),
    }
    .into()
}

/// The refusal of a merge of `repository`, which the links at `first_path` and `path` pin at
/// different revisions or branches.
fn pinned_differently(repository: RepositoryId, first_path: &str, path: &str) -> MergeError {
    InvalidArguments {
        reason: format!(
            "the links at {} and {} pin repository {repository} at different revisions or \
             branches. Pin them alike with `lore link update <path> --pin <revision>`, commit, \
             and merge again",
            link::display_path(first_path),
            link::display_path(path)
        ),
    }
    .into()
}

/// The refusal of a merge of `repository`, which the links at `first_path` and `path`, held by
/// two repositories, reach, where its merge can conflict: a resolve settles the links of one
/// holder alone.
fn conflicting_in_two_holders(
    repository: RepositoryId,
    first_path: &str,
    path: &str,
) -> MergeError {
    NotSupported {
        operation: format!(
            "merging repository {repository}, which the links at {} and {} reach, where its merge \
             can conflict",
            link::display_path(first_path),
            link::display_path(path)
        ),
    }
    .into()
}

/// The refusal of a merge in which the links at `first_path` and `path`, which the merged branch
/// adds, reach `repository`: the two would take different merges of it.
fn reaching_brought_in(repository: RepositoryId, first_path: &str, path: &str) -> MergeError {
    NotSupported {
        operation: format!(
            "merging repository {repository}, which the links at {} and {} the merged branch adds \
             reach",
            link::display_path(first_path),
            link::display_path(path)
        ),
    }
    .into()
}

/// A linked repository whose merge [`plan_nested_link_merges`] checks the nested merges of.
struct NestedRepository<'a> {
    link_context: &'a Arc<RepositoryContext>,
    /// The revision its merge starts from.
    link_state: &'a Arc<State>,
    /// The merged side of its merge.
    state_source: Arc<State>,
    link_branch: BranchId,
    /// The revision its merge starts from, at the path the working tree holds it, `None` where
    /// the merge is checked against no working tree.
    current: Option<&'a NodeMapping>,
    /// Where the working tree materializes it.
    mount: Option<Mount>,
    /// The path the merge reports it at.
    shown_path: &'a str,
}

/// Checks what `checked`, the merge of `repository`, does to the links it holds: the links its
/// diff deletes are removed, the others are merged in their own right, the links the merged branch
/// adds are brought in, and the pins of the rest are carried. A link to a repository among
/// `holders`, the repositories holding this one, and a link past `MAX_LINK_DEPTH` keep only their
/// carried pins. The merges are checked against what `check` says. A row both branches moved is
/// refused where `check` is [`LinkCheck::Commit`], and is returned as unheld where `mount` leaves
/// it out, for the caller to check against the other mounts.
///
/// The changes of a folder the repository's merge finds replaced with a link are carried into
/// the link as the scope of `check` reads ([`carry::carried_folders`]), and the folders carried
/// into none are left in conflict in `checked`, where a resolve reaches them, and refuse the merge
/// otherwise. Past `MAX_LINK_DEPTH` such a folder refuses the merge. `merge into` carries none:
/// its diff leaves such a folder in conflict in the tree.
async fn plan_nested_link_merges(
    repository: NestedRepository<'_>,
    checked: &mut PreparedMerge,
    branch: BranchId,
    holders: &[RepositoryId],
    reached: &mut FirstReaches,
    check: LinkCheck<'_>,
) -> Result<NestedLinkMerges, MergeError> {
    let NestedRepository {
        link_context,
        link_state,
        state_source,
        link_branch,
        current,
        mount,
        shown_path,
    } = repository;
    let at_limit = holders.len() >= state::MAX_LINK_DEPTH;
    let chain = [holders, &[link_context.id]].concat();
    let mut eligible = if at_limit {
        Vec::new()
    } else {
        enumerate_eligible_links(
            link_context,
            link_state,
            branch,
            link_branch,
            mount.as_ref(),
        )
        .await?
    };
    let removed = links_the_merge_removes(checked, &eligible);
    eligible.retain(|nested| {
        if chain.contains(&nested.link_context.id) {
            lore_debug!(
                "Skipping link at {}, back to a repository the merge is inside",
                nested.shown_path()
            );
            return false;
        }
        kept_by_the_merge(nested, &removed)
    });
    let base = checked.diff.base;

    let state_base = state::State::deserialize(link_context.clone(), base)
        .await
        .forward::<MergeError>("deserializing the link's diff base state")?;
    let pins = merged_pins(
        link_context,
        (&state_base, &state_source),
        link_branch,
        &eligible,
    )
    .await?;
    let chosen = chosen_nodes(&eligible, &pins);
    let planned = plan_link_merges(eligible, &pins, branch, &chain, reached, check).await?;
    let incoming = if at_limit {
        Vec::new()
    } else {
        plan_incoming_links(
            link_context,
            (link_state, &state_base, &state_source),
            (branch, link_branch),
            &chain,
            mount.as_ref(),
            reached,
            check,
        )
        .await?
    };
    let carried = if let Some(scope) = check.scope().filter(|_| !at_limit) {
        let holder = carry::Holder {
            repository: link_context,
            current,
            mounts: mount.as_slice(),
            shown_path,
        };
        Some(
            Box::pin(carry::carried_folders(
                holder,
                &mut checked.diff,
                (link_state, &state_source),
                (&incoming, reached),
                scope,
            ))
            .await?,
        )
    } else {
        if let Some(folder) = checked.diff.carried_folders.first() {
            return Err(uncarried_folder_out_of_reach(
                &mount,
                shown_path,
                &folder.mount,
            ));
        }
        None
    };
    // A resolve settles a folder left in conflict inside a repository the main repository links,
    // and no deeper: `holders` holds the main repository and each linked repository above this.
    if holders.len() > 1
        && let Some(folder) = carried
            .as_ref()
            .and_then(|carried| carried.kept_mounts.first())
    {
        return Err(uncarried_folder_out_of_reach(&mount, shown_path, folder));
    }
    let mut left_out = links_the_diff_replaces(link_context, link_state, &checked.diff).await?;
    left_out.extend(
        planned
            .iter()
            .map(|planned| planned.eligible.link_reference.local_node),
    );
    let held = match check {
        LinkCheck::WorkingTree(_, token) => mount.as_ref().map(|mount| (mount, token)),
        LinkCheck::Landing(_) | LinkCheck::Commit => None,
    };
    let (conflicts, carries) = check_link_pins(
        link_context,
        link_state,
        link_branch,
        (&state_base, &state_source),
        (&left_out, &chosen),
        held,
    )
    .await?;
    // A divergent row is settled at its mount, which the working tree has to hold through this
    // mount or another mount of the repository the caller checks.
    let unheld: Vec<String> = conflicts
        .iter()
        .filter(|conflict| {
            held.is_none_or(|(mount, _)| mount.spell_str(&conflict.link_path).is_none())
        })
        .map(|conflict| conflict.link_path.clone())
        .collect();
    if check.is_commit() && !unheld.is_empty() {
        return Err(conflicting_link_into(shown_path));
    }
    let conflicts = !conflicts.is_empty()
        || carried
            .as_ref()
            .is_some_and(carry::CarriedFolders::can_conflict)
        || incoming
            .iter()
            .any(|incoming| matches!(incoming.merge, IncomingMerge::Merge(..)))
        || planned.iter().any(|planned| {
            reached
                .get(&planned.eligible.link_context.id)
                .is_some_and(|reached| reached.conflicts)
        });
    Ok(NestedLinkMerges {
        planned,
        conflicts,
        incoming,
        carries,
        carried,
        mount,
        mounts: Vec::new(),
        sources: Vec::new(),
        unheld,
        chosen,
        state_base,
        state_source,
        shown_path: shown_path.to_owned(),
        link_state: link_state.clone(),
    })
}

/// The refusal of a merge leaving in conflict `folder`, a path of the repository `mounts` show,
/// which one branch replaced with a link and the other changed, inside the link at `shown_path`,
/// where no resolve can settle it. The folder is named as [`shown_in`] spells it.
fn uncarried_folder_out_of_reach<'a>(
    mounts: impl IntoIterator<Item = &'a Mount>,
    shown_path: &str,
    folder: &RelativePath,
) -> MergeError {
    let folder = shown_in(mounts, shown_path, folder);
    NotSupported {
        operation: format!(
            "merging the folder {folder}, which one branch replaced with a link and the other \
             changed, where it would stay in conflict and couldn't be resolved. Merge the \
             branches of the linked repository at {shown_path} in an instance of it first"
        ),
    }
    .into()
}

/// The refusal of a merge of the link at `shown_path`, inside which both branches moved the pin of
/// the link at `link_path`, which no mount in the working tree holds to settle it at.
fn unheld_link_conflict(shown_path: &str, link_path: &str) -> MergeError {
    NotSupported {
        operation: format!(
            "merging the link at {shown_path}, inside which both branches moved the pin of the \
             link at {link_path}, where the working tree holds none of it"
        ),
    }
    .into()
}

/// The refusal of a merge of the link at `link_path` that conflicts where the working tree holds
/// none of the link, so no marker can be written.
fn conflicts_out_of_the_working_tree(link_path: &str) -> MergeError {
    NotSupported {
        operation: format!(
            "merging the link at {link_path}, which conflicts where the working tree holds none of \
             it"
        ),
    }
    .into()
}

/// What writing a merge's link merges takes.
#[derive(Clone, Copy)]
struct MergeWrite<'a> {
    token: &'a RepositoryWriteToken,
    inherit: &'a MetadataInherit,
    metadata: &'a MetadataEntries,
    dry_run: bool,
}

/// What a link's merge, with the merges nested in it, leaves for the main repository's merge.
#[derive(Default)]
struct LinkMergeOutcome {
    has_conflicts: bool,
    /// Whether a row inside the link awaits the user's choice.
    unresolved_pins: bool,
    /// The conflicts to mark at their mounts once the main repository stages the pins.
    pending_conflicts: Vec<PendingConflictRealize>,
    /// Created once the merge can no longer fail.
    missing_branches: Vec<NestedMissingBranches>,
    /// The merges of linked repositories that reconcile divergent history, each with its staged
    /// revision, to [read ahead](read_ahead_of_links) where the merge is left staged.
    reconciling: Vec<(Arc<RepositoryContext>, Hash)>,
}

impl LinkMergeOutcome {
    fn absorb(&mut self, other: LinkMergeOutcome) {
        self.has_conflicts |= other.has_conflicts;
        self.unresolved_pins |= other.unresolved_pins;
        self.pending_conflicts.extend(other.pending_conflicts);
        self.missing_branches.extend(other.missing_branches);
        self.reconciling.extend(other.reconciling);
    }
}

/// A link whose merge [`write_link_merge`] wrote.
struct WrittenLink {
    eligible: EligibleLink,
    /// The staged revision of the merge, which the link is pinned at.
    signature: Hash,
    outcome: LinkMergeOutcome,
}

/// Writes `planned`'s merge, and in it the merges of the links its repository holds, recording
/// each in `reached`. A link pinned at the merge of a repository another link reaches takes that
/// merge, or `None` where that link's merge wrote nothing.
///
/// Boxes the future because only a merge that reaches links writes a link merge. Returning a
/// `dyn Future` stops the compiler's proof that a caller's future is `Send` at the box. With a
/// concrete future type, boxed or not, the proof walks on through the merge's working tree writes
/// and can exceed the compiler's default recursion limit.
fn write_link_merge<'a>(
    write: MergeWrite<'a>,
    planned: PlannedLinkMerge,
    reached: &'a mut FirstReaches,
) -> crate::BoxFuture<'a, Result<Option<WrittenLink>, MergeError>> {
    Box::pin(async move {
        let PlannedLinkMerge { eligible, own } = planned;
        let Some(OwnLinkMerge {
            source,
            current,
            nested,
        }) = own
        else {
            return Ok(reached
                .get(&eligible.link_context.id)
                .and_then(|reached| reached.merged)
                .map(|signature| WrittenLink {
                    eligible,
                    signature,
                    outcome: LinkMergeOutcome::default(),
                }));
        };
        let link_context = &eligible.link_context;
        let merge = prepare_written(
            link_context,
            source,
            current,
            nested.as_ref(),
            write.dry_run,
        )
        .await
        .forward_with::<MergeError, _>(|| format!("merging link {}", eligible.shown_path()))?;
        let (signature, conflict_context, nested_outcome) = write_repository_merge(
            write,
            link_context,
            merge,
            nested,
            eligible.shown_path(),
            reached,
        )
        .await?;

        // The markers are realized once `stage_link_pin` puts the link's pre-merge content on disk,
        // whose file-system verify would otherwise reject the on-disk size as locally modified
        // ([`conflicts_at_every_mount`]).
        reached
            .entry(eligible.link_context.id)
            .and_modify(|reached| {
                reached.merged = Some(signature);
                reached.conflict = conflict_context.filter(|_| !write.dry_run);
            });
        Ok(Some(WrittenLink {
            eligible,
            signature,
            outcome: nested_outcome,
        }))
    })
}

/// The merge of `link_context` from `source`, worked out again to be written, with its folders
/// replaced with links settled as `nested`, its check, carries them ([`carry::settle_written`]).
async fn prepare_written(
    link_context: &Arc<RepositoryContext>,
    source: MergeSource,
    current: Option<NodeMapping>,
    nested: Option<&NestedLinkMerges>,
    dry_run: bool,
) -> Result<PreparedMerge, MergeError> {
    let mut merge = prepare_merge(
        link_context.clone(),
        source,
        current,
        LinkSettlement::CarryingFolders,
    )
    .await?;
    let carried = nested.and_then(|nested| nested.carried.as_ref());
    carry::settle_written(link_context, &mut merge.diff, carried, dry_run).await?;
    Ok(merge)
}

/// Writes `merge`, of `link_context`, and in it what `nested` plans for the links the repository
/// holds. Returns the revision to pin the repository at, the conflicts of its own merge to
/// realize, and what the merge leaves, its own conflicts among it. `shown_path` names the
/// repository in errors.
async fn write_repository_merge(
    write: MergeWrite<'_>,
    link_context: &Arc<RepositoryContext>,
    merge: PreparedMerge,
    nested: Option<NestedLinkMerges>,
    shown_path: &str,
    reached: &mut FirstReaches,
) -> Result<(Hash, Option<ConflictRealizeContext>, LinkMergeOutcome), MergeError> {
    let link_branch = merge.source.current_branch;
    let built_on = merge.source.current_signature;
    let result = apply_prepared_merge(
        link_context.clone(),
        write.token,
        merge,
        write.inherit,
        write.metadata,
    )
    .await
    .forward_with::<MergeError, _>(|| format!("merging link {shown_path}"))?;
    let (signature, mut outcome) = match nested {
        Some(nested) => {
            Box::pin(stage_nested(
                write,
                link_context,
                link_branch,
                &result,
                nested,
                reached,
            ))
            .await?
        }
        None => (result.signature, LinkMergeOutcome::default()),
    };
    outcome.has_conflicts |= result.has_conflicts;
    if result.state_staged.reconciles_divergent_history(built_on) {
        outcome.reconciling.push((link_context.clone(), signature));
    }
    Ok((signature, result.conflict_context, outcome))
}

/// Stages in `merged`, the merge of `link_context` on `link_branch`, what `nested` plans for the
/// links that repository holds, with the changes of the folders its merge found replaced with
/// links carried into them, returning the merge's revision and what the nested merges leave.
///
/// The pins are staged in the state alone: staging the repository's pin realizes them in the
/// working tree with the rest of its merge, and the conflicts the carries leave are written then.
async fn stage_nested(
    write: MergeWrite<'_>,
    link_context: &Arc<RepositoryContext>,
    link_branch: BranchId,
    merged: &MergeRepositoryResult,
    mut nested: NestedLinkMerges,
    reached: &mut FirstReaches,
) -> Result<(Hash, LinkMergeOutcome), MergeError> {
    let state_staged = &merged.state_staged;
    let rows = link::LinkRows::read(state_staged, link_context.clone())
        .await
        .forward::<MergeError>("listing the merged link's links")?;
    let mut outcome = LinkMergeOutcome::default();
    let mut merged_nodes = Vec::with_capacity(nested.planned.len());
    let mut entries = Vec::with_capacity(nested.planned.len());
    let mut missing = Vec::new();
    for planned in std::mem::take(&mut nested.planned) {
        let Some(link_path) =
            merged_nested_link_path(link_context, &rows, &planned.eligible, link_branch).await?
        else {
            // A later link reaching the same repository is pinned at this merge.
            let shared = planned.own.is_some()
                && reached
                    .get(&planned.eligible.link_context.id)
                    .is_some_and(|reached| reached.shared);
            if shared && let Some(written) = write_link_merge(write, planned, reached).await? {
                outcome.absorb(written.outcome);
            }
            continue;
        };
        let Some(WrittenLink {
            eligible,
            signature,
            outcome: link_outcome,
        }) = write_link_merge(write, planned, reached).await?
        else {
            continue;
        };
        outcome.absorb(link_outcome);
        merged_nodes.push(eligible.link_reference.local_node);
        entries.push(LinkMergeEntry::rollback(eligible.link_reference));
        if !write.dry_run {
            stage_nested_link_pin(link_context, state_staged, &eligible, link_path, signature)
                .await?;
        }
    }

    for incoming in std::mem::take(&mut nested.incoming) {
        let landed = land_incoming_links(
            link_context,
            write,
            state_staged,
            incoming,
            link::LinkPinRealize::StateOnly,
            nested.mount.as_ref(),
            reached,
        )
        .await?;
        merged_nodes.extend(landed.nodes);
        entries.extend(landed.entries);
        missing.extend(landed.missing_branch);
        outcome.absorb(landed.outcome);
    }
    if !missing.is_empty() {
        outcome.missing_branches.push(NestedMissingBranches {
            holder: link_context.clone(),
            holder_branch: link_branch,
            missing,
        });
    }
    if let Some(carried) = nested.carried.take() {
        let mounts = nested.shown_mounts();
        let holder = carry::Holder {
            repository: link_context,
            current: None,
            mounts: &mounts,
            shown_path: &nested.shown_path,
        };
        let (conflicted, pending) = carried
            .carry_into(
                holder,
                write.token,
                state_staged,
                (&mut entries, &mut merged_nodes),
                write.dry_run,
            )
            .await?;
        outcome.has_conflicts |= conflicted;
        outcome.pending_conflicts.extend(pending);
    }

    let (conflicts, carried) = carry_link_pins(
        link_context,
        state_staged,
        link_branch,
        &nested.state_source,
        nested.state_base.clone(),
        (&merged_nodes, &nested.chosen),
        write.dry_run,
    )
    .await?;
    let mounts = if conflicts.is_empty() {
        Vec::new()
    } else {
        nested.shown_mounts()
    };
    let spelled: Vec<link::LinkPinConflict> = conflicts
        .iter()
        .filter_map(|conflict| {
            let path = mounts
                .iter()
                .find_map(|mount| mount.spell_str(&conflict.link_path))?;
            Some(link::LinkPinConflict {
                link_path: path.to_string(),
                ..*conflict
            })
        })
        .collect();
    send_link_pin_conflicts(link_context, link_branch, &spelled).await;
    outcome.unresolved_pins |= !conflicts.is_empty();
    if write.dry_run || (merged_nodes.is_empty() && !carried && conflicts.is_empty()) {
        return Ok((merged.signature, outcome));
    }
    record_link_merge_state(link_context.clone(), state_staged, &entries, &conflicts).await?;
    let signature = state_staged
        .serialize(link_context.clone(), write.token)
        .await
        .forward::<MergeError>("serializing the merged link's staged state")?;
    Ok((signature, outcome))
}

/// Carries onto `state`, the merge of `link_context` on `link_branch` from `state_base`, the pins
/// of the links only `state_source`, the merged side, moved, but for those of `merged_nodes`,
/// merged in their own right, and for all of them on a `dry_run`. The rows of `chosen`, whose pin
/// a branch chose, merge three ways, pin included. Returns the rows both branches
/// moved, and whether a pin was carried.
#[allow(clippy::too_many_arguments)]
async fn carry_link_pins(
    link_context: &Arc<RepositoryContext>,
    state: &Arc<State>,
    link_branch: BranchId,
    state_source: &Arc<State>,
    state_base: Arc<State>,
    (merged_nodes, chosen): (&[NodeID], &[NodeID]),
    dry_run: bool,
) -> Result<(Vec<link::LinkPinConflict>, bool), MergeError> {
    let link::LinkPinClassification { planned, conflicts } = link::classify_link_pins(
        link_context.clone(),
        state,
        link_branch,
        state_source,
        link::LinkPinResolution::ThreeWay(state_base),
        (merged_nodes, chosen),
    )
    .await
    .forward::<MergeError>("comparing link pins with the merged branch")?;
    let carried = !planned.is_empty();
    if carried && !dry_run {
        link::apply_link_pins(
            link_context.clone(),
            state,
            planned,
            link::LinkPinWrite::StateOnly,
        )
        .await
        .forward::<MergeError>("carrying link pins from the merged branch")?;
    }
    Ok((conflicts, carried))
}

/// Where `rows`, of the merge of `link_context` on `link_branch`, hold `link`, a link merged in its
/// own right, or `None` where the merge removes or replaces it.
async fn merged_nested_link_path(
    link_context: &Arc<RepositoryContext>,
    rows: &link::LinkRows,
    link: &EligibleLink,
    link_branch: BranchId,
) -> Result<Option<RelativePath>, MergeError> {
    let link_path = link::merged_link_path(
        link_context,
        rows,
        link.link_reference.local_node,
        link.link_context.id,
        link.resolved_branch,
        link_branch,
    )
    .await
    .forward_with::<MergeError, _>(|| format!("locating the merged link {}", link.shown_path()))?;
    if link_path.is_none() {
        lore_info!(
            "The merge removes or replaces link {}, which leaves out its pin",
            link.shown_path()
        );
    }
    Ok(link_path)
}

/// Stages `link` at `link_path` of `state`, the merge of `link_context`, pinned at `signature`, the
/// revision its own merge produced, in the state alone.
async fn stage_nested_link_pin(
    link_context: &Arc<RepositoryContext>,
    state: &Arc<State>,
    link: &EligibleLink,
    link_path: RelativePath,
    signature: Hash,
) -> Result<(), MergeError> {
    link::stage_link_pin(
        link_context.clone(),
        state,
        &link.link_context,
        link_path,
        link.link_node,
        link.link_reference.signature,
        signature,
        link.link_reference.branch,
        link::LinkMountSource::SamePath,
        link::LinkPinWrite::StateOnly,
    )
    .await
    .forward_with::<MergeError, _>(|| {
        format!("staging merged link pin for {}", link.shown_path())
    })?;
    Ok(())
}

/// The branches a nested merge needs for the links it brings in.
struct NestedMissingBranches {
    /// The repository holding the links, on `holder_branch`.
    holder: Arc<RepositoryContext>,
    holder_branch: BranchId,
    missing: Vec<MissingBranch>,
}

impl NestedMissingBranches {
    fn merged_links(&self) -> link::MergedLinks<'_> {
        link::MergedLinks {
            holder: &self.holder,
            incoming: &self.missing,
            branch: self.holder_branch,
        }
    }
}

/// Creates the branches `merged`, needed by the links that merges of `merged_branch` bring in,
/// all or none.
async fn create_merged_links_branches(
    merged: &[link::MergedLinks<'_>],
    merged_branch: BranchId,
) -> Result<(), MergeError> {
    link::create_branches_for_merged_links(merged, merged_branch)
        .await
        .forward::<MergeError>("creating branches for merged links")
}

/// Creates the branches `missing`, needed by the links that nested merges of `merged_branch` bring
/// in, all or none.
async fn create_nested_branches(
    missing: &[NestedMissingBranches],
    merged_branch: BranchId,
) -> Result<(), MergeError> {
    let merged: Vec<_> = missing
        .iter()
        .map(NestedMissingBranches::merged_links)
        .collect();
    create_merged_links_branches(&merged, merged_branch).await
}

/// Refuses a merge resumed with a link among `merged_links`, merged on an earlier pass, whose merge
/// deletes the subtree it mounts or a directory above it, unless the merge removes the link
/// itself, as `removed_links` says.
async fn refuse_resumed_links_deleting_their_mount(
    merged_links: &[MergedLink],
    removed_links: &HashSet<NodeID>,
) -> Result<(), MergeError> {
    for merged in merged_links {
        if merged.link_node.child == ROOT_NODE
            || removed_links.contains(&merged.link_reference.local_node)
        {
            continue;
        }
        let link_state =
            state::State::deserialize(merged.link_context.clone(), merged.new_signature)
                .await
                .forward::<MergeError>("deserializing resumed link state")?;
        if commit::staged_for_deletion(&merged.link_context, &link_state, merged.link_node.child)
            .await
            .forward::<MergeError>("reading the resumed link's mount")?
        {
            let mounted = link::link_source_path(
                merged.link_context.clone(),
                &link_state,
                merged.link_node.child,
            )
            .await
            .forward::<MergeError>("resolving the path the link exposes")?;
            return Err(deleted_mount(&merged.link_path, &mounted));
        }
    }
    Ok(())
}

/// Refuses `merge` of `link`, which mounts `mounted`, where it deletes that subtree or a directory
/// above it.
fn refuse_deleting_the_mount(
    link: &EligibleLink,
    mounted: &RelativePath,
    merge: &PreparedMerge,
) -> Result<(), MergeError> {
    if link.link_node.child != ROOT_NODE
        && merge.diff.changes.iter().any(|change| {
            change.action == FileAction::Delete && mounted.below(change.path()).is_some()
        })
    {
        return Err(deleted_mount(link.shown_path(), mounted));
    }
    Ok(())
}

/// The refusal of a merge of the link at `link_path` that deletes `mounted`, the subtree it
/// mounts, or a directory above it: the link would mount nothing.
fn deleted_mount(link_path: &str, mounted: &RelativePath) -> MergeError {
    NotSupported {
        operation: format!(
            "merging the link at {link_path}, which mounts {mounted}, a path the merged branch \
             deletes"
        ),
    }
    .into()
}

/// The nodes of the links among `eligible` whose node `merge`'s diff deletes, as
/// [`link::merge_deletes_link`] decides it.
fn links_the_merge_removes(merge: &PreparedMerge, eligible: &[EligibleLink]) -> HashSet<NodeID> {
    eligible
        .iter()
        .filter(|link| {
            link::merge_deletes_link(&merge.diff.changes, &link.link_path, link.link_context.id)
        })
        .map(|link| link.link_reference.local_node)
        .collect()
}

/// Warns of each following link a merge of `state_source` into `state_target` brings in without
/// merging its repository, which a merge would.
async fn warn_of_unmerged_links(
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    state_base: &Arc<State>,
    state_source: &Arc<State>,
) -> Result<(), MergeError> {
    let (incoming, kept) = tokio::try_join!(
        link::incoming_following_links(repository, state_target, state_base, state_source),
        link::repositories_the_merge_keeps(repository, state_target, state_base, state_source),
    )
    .forward::<MergeError>("finding the links the merge brings in")?;
    for mount in incoming
        .iter()
        .filter(|(link_id, _)| !kept.contains_key(link_id))
        .flat_map(|(_, mounts)| mounts)
    {
        lore_warn!(
            "The merge brings in link {} without merging its repository, so a push of a commit \
             inside it fails. Merge without `--ignore-links` to merge it",
            mount.link_path
        );
    }
    Ok(())
}

/// The following links a merge brings in from one linked repository, with the merge of the
/// repository into the branch they land on.
struct IncomingLinks {
    link_context: Arc<RepositoryContext>,
    mounts: Vec<link::IncomingLink>,
    merge: IncomingMerge,
}

enum IncomingMerge {
    /// The links land at this revision of the branch, its latest unless the target keeps linking
    /// the repository elsewhere.
    Latest(Hash),
    /// The repository's merge, with what it does to the links the repository holds.
    Merge(MergeSource, Option<Box<NestedLinkMerges>>),
    /// The repository holds no branch for the links to land on, which the merge creates at this
    /// revision the links land at.
    MissingBranch(Hash),
    /// A link planned before reaches the repository, so the links land where that link lands.
    Joins,
}

/// The links `mounts` to `link_context`, a repository that refused the caller, landing unread,
/// with no merge, at `pin`. Refused where a mount pins another revision, which landing it would
/// read the repository to locate its mount in.
fn landing_unread(
    link_context: Arc<RepositoryContext>,
    mounts: Vec<link::IncomingLink>,
    pin: Hash,
) -> Result<IncomingPlan, MergeError> {
    if mounts
        .iter()
        .any(|link| link.link_reference.signature != pin)
    {
        return link::refuse_unread_merge()
            .forward::<MergeError>("landing the links the merged branch adds");
    }
    Ok(IncomingPlan::Settled(IncomingLinks {
        link_context,
        mounts,
        merge: IncomingMerge::Latest(pin),
    }))
}

/// The pin the links of a repository this branch holds at `kept` land at, where the caller cannot
/// read it: the merged branch's pin, carried to every link of the repository, where this branch
/// left `kept` at `state_base`, and `kept` otherwise.
async fn unread_landing_pin(
    repository: &Arc<RepositoryContext>,
    state_base: &Arc<State>,
    link_id: RepositoryId,
    mounts: &[link::IncomingLink],
    kept: Hash,
) -> Result<Hash, MergeError> {
    let carried = state_base
        .link_list(repository.clone())
        .await
        .forward::<MergeError>("listing the links the merge started from")?
        .iter()
        .any(|row| row.repository == link_id && row.signature == kept);
    Ok(if carried {
        mounts[0].link_reference.signature
    } else {
        kept
    })
}

/// The following links a merge of `state_source` into `state_target` brings in, with the merge of
/// each repository into `target_branch` they take: of the latest of `merged_branch`, or of the
/// links' pin where the repository holds no such branch. The links to a repository the target
/// keeps linking take no merge and land at the target's pin, as one repository's links share it.
/// The links to a repository a link planned before reaches join that link, and are refused where
/// they follow another branch. A link to a repository among `holders`, the repositories holding
/// the links, is left out.
/// `mount` is where the working tree materializes `repository`.
///
/// Each repository's merge is checked with the merges of the links it holds, one at a time, as
/// [`plan_link_merges`] checks them, against what [`LinkCheck::landing`] says of `check`. A
/// repository another link the merged branch adds merges is refused, as the two would take
/// different merges, and one a link planned before merges is marked shared.
async fn plan_incoming_links(
    repository: &Arc<RepositoryContext>,
    (state_target, state_base, state_source): (&Arc<State>, &Arc<State>, &Arc<State>),
    (merged_branch, target_branch): (BranchId, BranchId),
    holders: &[RepositoryId],
    mount: Option<&Mount>,
    reached: &mut FirstReaches,
    check: LinkCheck<'_>,
) -> Result<Vec<IncomingLinks>, MergeError> {
    let (mut incoming, kept) = tokio::try_join!(
        link::incoming_following_links(repository, state_target, state_base, state_source),
        link::repositories_the_merge_keeps(repository, state_target, state_base, state_source),
    )
    .forward::<MergeError>("finding the links the merge brings in")?;
    incoming.retain(|(link_id, _)| !holders.contains(link_id));
    let holder = holders.last().copied().unwrap_or_default();
    for (link_id, mounts) in &incoming {
        let Some(first) = reached
            .get_mut(link_id)
            .filter(|first| !first.brought_in && !check.is_commit())
        else {
            continue;
        };
        if first.skipped == Some(LinkMergeSkipReason::PinChosen) && first.lands.is_none() {
            return Err(adding_to_a_chosen_pin(
                *link_id,
                &shown_link_path(mount, &mounts[0].link_path),
                &first.link_path,
            ));
        }
        // The links land at that link's merge, which is written even where its own link goes.
        first.shared |= first.skipped.is_none();
        if first.conflicts_beyond(holder) {
            return Err(conflicting_in_two_holders(
                *link_id,
                &first.link_path,
                &shown_link_path(mount, &mounts[0].link_path),
            ));
        }
        if let Some(other) = mounts
            .iter()
            .find(|link| link.link_reference.resolve_branch(target_branch) != first.branch)
        {
            return Err(InvalidArguments {
                reason: format!(
                    "the merged branch adds the link at {}, which follows another branch of \
                     repository {link_id} than the link at {} does. Pin them alike and merge again",
                    link::display_path(&shown_link_path(mount, &other.link_path)),
                    link::display_path(&first.link_path)
                ),
            }
            .into());
        }
    }
    let joined: HashSet<RepositoryId> = reached
        .iter()
        .filter(|(_, first)| !first.brought_in && !check.is_commit())
        .map(|(&link_id, _)| link_id)
        .collect();
    let planned = link::try_join_links(
        incoming
            .into_iter()
            .map(async |(link_id, mounts)| {
                let link_context = repository.to_link_context(link_id).await;
                if joined.contains(&link_id) {
                    return Ok(IncomingPlan::Settled(IncomingLinks {
                        link_context,
                        mounts,
                        merge: IncomingMerge::Joins,
                    }));
                }
                if let Some(&pin) = kept.get(&link_id) {
                    let Some(target_latest) = link::skip_denied(
                        (link_id, mounts[0].link_path.as_str()),
                        branch::load_latest_preferring_remote(&link_context, target_branch),
                    )
                    .await
                    .forward_any::<MergeError>("loading the linked branch's latest")?
                    else {
                        let pin = unread_landing_pin(repository, state_base, link_id, &mounts, pin)
                            .await?;
                        return landing_unread(link_context, mounts, pin);
                    };
                    let merge = if target_latest.is_zero() {
                        IncomingMerge::MissingBranch(pin)
                    } else {
                        IncomingMerge::Latest(pin)
                    };
                    return Ok(IncomingPlan::Settled(IncomingLinks {
                        link_context,
                        mounts,
                        merge,
                    }));
                }
                let row = mounts[0].link_reference;
                let pin = row.followed_pin(merged_branch);
                let Some((target_latest, source_latest)) =
                    link::skip_denied((link_id, mounts[0].link_path.as_str()), async {
                        tokio::try_join!(
                            branch::load_latest_preferring_remote(&link_context, target_branch),
                            async {
                                match pin {
                                    Some(_) => Ok(Hash::default()),
                                    None => {
                                        branch::load_latest_preferring_remote(
                                            &link_context,
                                            merged_branch,
                                        )
                                        .await
                                    }
                                }
                            },
                        )
                    })
                    .await
                    .forward_any::<MergeError>("loading the linked branches' latest")?
                else {
                    return landing_unread(link_context, mounts, row.signature);
                };
                let from_pin = pin.is_some() || source_latest.is_zero();
                let revision = if from_pin {
                    row.signature
                } else {
                    source_latest
                };
                let settled = if target_latest.is_zero() {
                    Some(IncomingMerge::MissingBranch(row.signature))
                } else {
                    (revision == target_latest).then_some(IncomingMerge::Latest(target_latest))
                };
                if let Some(merge) = settled {
                    return Ok(IncomingPlan::Settled(IncomingLinks {
                        link_context,
                        mounts,
                        merge,
                    }));
                }
                let merged = async {
                    if from_pin {
                        return merge_source_of_pin(
                            &link_context,
                            revision,
                            target_branch,
                            target_latest,
                        )
                        .await;
                    }
                    let source = merge_source_at(
                        &link_context,
                        merged_branch,
                        revision,
                        target_branch,
                        target_latest,
                    )
                    .await?;
                    let state = state::State::deserialize(link_context.clone(), revision)
                        .await
                        .forward::<MergeError>("deserializing the linked merge's source state")?;
                    Ok((source, state))
                };
                let current = async {
                    state::State::deserialize(link_context.clone(), target_latest)
                        .await
                        .forward::<MergeError>("deserializing the linked merge's current state")
                };
                let ((source, state_merged), link_state) = tokio::try_join!(merged, current)?;
                let holds_links =
                    either_holds_links(&link_context, &link_state, &state_merged).await?;
                Ok::<_, MergeError>(IncomingPlan::Merge(IncomingCandidate {
                    link_context,
                    mounts,
                    source,
                    link_state,
                    state_merged,
                    holds_links,
                }))
            })
            .collect(),
    )
    .await?;
    let mut incoming = Vec::with_capacity(planned.len());
    for plan in planned {
        let candidate = match plan {
            IncomingPlan::Settled(links) => {
                incoming.push(links);
                continue;
            }
            IncomingPlan::Merge(candidate) => candidate,
        };
        let link_id = candidate.link_context.id;
        let shown_path = shown_link_path(mount, &candidate.mounts[0].link_path);
        if let Some(first) = reached.get_mut(&link_id) {
            if first.brought_in {
                return Err(reaching_brought_in(link_id, &first.link_path, &shown_path));
            }
            first.shared |= first.skipped.is_none();
        }
        let links = Box::pin(plan_incoming_merge(
            repository,
            state_source,
            candidate,
            holders,
            mount,
            reached,
            check.landing(),
        ))
        .await?;
        if matches!(links.merge, IncomingMerge::Merge(..)) {
            reached
                .entry(link_id)
                .or_insert_with(|| FirstReach::brought_in(shown_path));
        }
        incoming.push(links);
    }
    Ok(incoming)
}

/// A repository a merge brings in, before the merge it takes is checked.
enum IncomingPlan {
    /// It takes no merge.
    Settled(IncomingLinks),
    Merge(IncomingCandidate),
}

/// The links a merge brings in from a repository that takes a merge, with the merge.
struct IncomingCandidate {
    link_context: Arc<RepositoryContext>,
    mounts: Vec<link::IncomingLink>,
    source: MergeSource,
    /// The revision the merge starts from.
    link_state: Arc<State>,
    /// The merged side of the merge.
    state_merged: Arc<State>,
    /// Whether either side holds a link.
    holds_links: bool,
}

/// The path the merge reports `path`, a path of a repository, at: where the first of `mounts`, the
/// mounts of the repository, showing it shows it, or below `shown_path`, the path the merge reports
/// the repository at.
fn shown_in<'a>(
    mounts: impl IntoIterator<Item = &'a Mount>,
    shown_path: &str,
    path: &RelativePath,
) -> RelativePath {
    mounts
        .into_iter()
        .find_map(|mount| mount.spell(path))
        .unwrap_or_else(|| {
            let Ok(shown) = RelativePath::from_str(shown_path);
            shown.join(path)
        })
}

/// Where the working tree holds `link_path`, a path of the repository `holder_mount` materializes,
/// or `link_path` itself where it holds none of it.
fn shown_link_path(holder_mount: Option<&Mount>, link_path: &str) -> String {
    holder_mount
        .and_then(|mount| mount.spell_str(link_path))
        .map_or_else(|| link_path.to_owned(), |path| path.to_string())
}

/// Whether `state` or `other`, states of `link_context`, holds a link.
async fn either_holds_links(
    link_context: &Arc<RepositoryContext>,
    state: &Arc<State>,
    other: &Arc<State>,
) -> Result<bool, MergeError> {
    let (links, other_links) = tokio::try_join!(
        state.link_list(link_context.clone()),
        other.link_list(link_context.clone()),
    )
    .forward::<MergeError>("listing the link's links")?;
    Ok(!links.is_empty() || !other_links.is_empty())
}

/// Checks the merge of `candidate`'s repository, with the merges of the links that repository
/// holds, where either side holds one. A merge that changes nothing lands at the branch's latest.
/// `state_source` is the merged side of the merge bringing the links in from `repository`, which
/// the working tree materializes at `holder_mount`.
///
/// The working tree holds none of the repository before the merge lands its links, so the nested
/// merges are checked against nothing, and spelled at the first link as [`landing_mount`] says. A
/// conflict no landed link would mark is refused, but by `merge into`, which marks none.
async fn plan_incoming_merge(
    repository: &Arc<RepositoryContext>,
    state_source: &Arc<State>,
    candidate: IncomingCandidate,
    holders: &[RepositoryId],
    holder_mount: Option<&Mount>,
    reached: &mut FirstReaches,
    check: LinkCheck<'_>,
) -> Result<IncomingLinks, MergeError> {
    let IncomingCandidate {
        link_context,
        mounts,
        source,
        link_state,
        state_merged,
        holds_links,
    } = candidate;
    let shown = holder_mount.is_some_and(|holder_mount| {
        mounts
            .iter()
            .all(|mount| holder_mount.spell_str(&mount.link_path).is_some())
    });
    let shown_path = shown_link_path(holder_mount, &mounts[0].link_path);
    let merge = if shown && !holds_links {
        IncomingMerge::Merge(source, None)
    } else {
        let mut checked = prepare_merge(link_context.clone(), source, None, check.settlement())
            .await
            .forward_with::<MergeError, _>(|| format!("merging link {shown_path}"))?;
        let unchanged = checked.diff.is_empty();
        if unchanged && !holds_links {
            IncomingMerge::Latest(source.current_signature)
        } else if !check.is_commit() && !shown && !checked.diff.conflicts.is_empty() {
            return Err(conflicts_out_of_the_working_tree(&shown_path));
        } else if !holds_links {
            IncomingMerge::Merge(source, None)
        } else {
            let (mount, sources) = if shown {
                landing_mount(
                    repository,
                    state_source,
                    &link_context,
                    &mounts,
                    holder_mount,
                )
                .await?
            } else {
                (None, Vec::new())
            };
            // Boxed: a linked repository holding links is the cold path, and its plan nests this
            // future in itself.
            let mut nested = Box::pin(plan_nested_link_merges(
                NestedRepository {
                    link_context: &link_context,
                    link_state: &link_state,
                    state_source: state_merged,
                    link_branch: source.current_branch,
                    current: None,
                    mount,
                    shown_path: &shown_path,
                },
                &mut checked,
                source.source_branch,
                holders,
                reached,
                check,
            ))
            .await?;
            if !shown && nested.carry_conflicts() {
                return Err(conflicts_out_of_the_working_tree(&shown_path));
            }
            nested.refuse_unshown_kept()?;
            if let Some(link_path) = nested.unheld.first() {
                return Err(unheld_link_conflict(&shown_path, link_path));
            }
            nested.sources = sources;
            // A diff that drops the links both sides hold alike can be empty while the links
            // still take merges.
            if unchanged
                && nested.planned.is_empty()
                && nested.incoming.is_empty()
                && !nested.carries
            {
                IncomingMerge::Latest(source.current_signature)
            } else {
                IncomingMerge::Merge(source, Some(Box::new(nested)))
            }
        }
    };
    Ok(IncomingLinks {
        link_context,
        mounts,
        merge,
    })
}

/// Where the working tree materializes the repository `link_context` once a merge lands `mounts`,
/// its links in `repository`, which the working tree materializes at `holder_mount`: the subtree
/// every link mounts, spelled where the first mounts it, and so every landed link marks a conflict
/// in, or `None` where the links mount no subtree in common. Returns it with the subtree each link
/// mounts. `state_source` is the merged side holding the links.
async fn landing_mount(
    repository: &Arc<RepositoryContext>,
    state_source: &Arc<State>,
    link_context: &Arc<RepositoryContext>,
    mounts: &[link::IncomingLink],
    holder_mount: Option<&Mount>,
) -> Result<(Option<Mount>, Vec<RelativePath>), MergeError> {
    let sources = link::try_join_links(
        mounts
            .iter()
            .map(async |mount| {
                let node = state_source
                    .node(repository.clone(), mount.link_reference.local_node)
                    .await
                    .forward::<MergeError>("reading a link the merge brings in")?;
                link::pinned_source_path(link_context.clone(), &node)
                    .await
                    .forward::<MergeError>("resolving the path a merged link exposes")
            })
            .collect(),
    )
    .await?;
    let common = sources
        .iter()
        .max_by_key(|source| source.as_str().len())
        .filter(|common| sources.iter().all(|source| common.below(source).is_some()));
    let mount = common.and_then(|common| {
        let first = Mount {
            path: holder_mount?.spell_str(&mounts[0].link_path)?,
            source: sources[0].clone(),
        };
        Some(Mount {
            path: first.spell(common)?,
            source: common.clone(),
        })
    });
    Ok((mount, sources))
}

/// A link a merge brings in that the merge of the repository holding it holds.
struct LandedMount<'a> {
    /// Its position among the links the merge brings in from its repository.
    index: usize,
    mount: &'a link::IncomingLink,
    node_id: NodeID,
    node: Node,
}

/// The links among `mounts`, to `link_id`, that `state_staged`, the merge of the repository
/// holding them, holds.
async fn landed_mounts<'a>(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_id: RepositoryId,
    mounts: &'a [link::IncomingLink],
) -> Result<Vec<LandedMount<'a>>, MergeError> {
    let mut landed = Vec::with_capacity(mounts.len());
    for (index, mount) in mounts.iter().enumerate() {
        match link::link_node_to(state_staged, repository, &mount.link_path, link_id)
            .await
            .forward::<MergeError>("locating a link the merge brings in")?
        {
            Some((node_id, node)) => landed.push(LandedMount {
                index,
                mount,
                node_id,
                node,
            }),
            None => lore_info!(
                "The merge replaces link {}, which leaves out the merge of its repository",
                mount.link_path
            ),
        }
    }
    Ok(landed)
}

/// A linked repository with no branch for the links a merge brings in to land on, with the
/// links.
pub(crate) type MissingBranch = (RepositoryId, Vec<link::IncomingLink>);

/// The branch `landed`, links a merge brings in to `link_id`, need, which the merge creates at
/// `pin`, the revision they land at.
fn missing_branch(link_id: RepositoryId, landed: &[LandedMount<'_>], pin: Hash) -> MissingBranch {
    (
        link_id,
        landed
            .iter()
            .map(|LandedMount { mount, .. }| link::IncomingLink {
                link_path: mount.link_path.clone(),
                link_reference: state::LinkReference {
                    signature: pin,
                    ..mount.link_reference
                },
                source: mount.source,
            })
            .collect(),
    )
}

/// The conflicts merging links leaves, to write once the working tree realizes their pins.
#[derive(Default)]
pub(crate) struct LandedConflicts(Vec<PendingConflictRealize>);

impl LandedConflicts {
    /// Adds the conflicts `other` holds, to write with these.
    pub(crate) fn absorb(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Uses `token`, the write token for the instance's repository, to write each conflict where
    /// the working tree shows it.
    pub(crate) async fn realize(self, token: &RepositoryWriteToken) -> Result<(), MergeError> {
        for pending in &self.0 {
            realize_link_conflicts(pending, token).await?;
        }
        Ok(())
    }
}

/// Lands `mounts`, following links of `state_staged` to one repository that a resolve took from the
/// merged branch `merged_branch`, as a merge bringing them in does ([`land_incoming_links`]): the
/// repository merged once into the linked branch they follow on `target_branch`, at the first
/// one's pin, in a repository `shown` shows. A linked repository's landing is staged in its state
/// alone. Answers the branch to create where the repository holds none, once the staged state is
/// stored, and the conflicts to write.
pub(crate) async fn land_resolved(
    (repository, state_staged): (&Arc<RepositoryContext>, &Arc<State>),
    token: &RepositoryWriteToken,
    mounts: Vec<link::IncomingLink>,
    (merged_branch, target_branch): (BranchId, BranchId),
    shown: &Mount,
) -> Result<(Option<MissingBranch>, LandedConflicts), MergeError> {
    let realize = if repository.is_link() {
        link::LinkPinRealize::StateOnly
    } else {
        link::LinkPinRealize::WorkingTree
    };
    let row = mounts[0].link_reference;
    let link_context = repository.to_link_context(row.repository).await;
    let target_latest = branch::load_latest_preferring_remote(&link_context, target_branch)
        .await
        .forward_any::<MergeError>("loading the linked branch's latest")?;
    let merge = if target_latest.is_zero() {
        IncomingMerge::MissingBranch(row.signature)
    } else if target_latest == row.signature {
        IncomingMerge::Latest(target_latest)
    } else {
        IncomingMerge::Merge(
            merge_source_at(
                &link_context,
                row.resolve_branch(merged_branch),
                row.signature,
                target_branch,
                target_latest,
            )
            .await?,
            None,
        )
    };
    let (inherit, metadata) = (MetadataInherit::default(), MetadataEntries::default());
    let landed = land_incoming_links(
        repository,
        MergeWrite {
            token,
            inherit: &inherit,
            metadata: &metadata,
            dry_run: false,
        },
        state_staged,
        IncomingLinks {
            link_context,
            mounts,
            merge,
        },
        realize,
        Some(shown),
        &mut FirstReaches::new(),
    )
    .await?;
    if !landed.entries.is_empty() {
        let mut entries = if state_staged.link_merge_hash().is_zero() {
            Vec::new()
        } else {
            state_staged
                .deserialize_link_merge_state(repository.clone())
                .await
                .forward::<MergeError>("deserializing link merge state")?
        };
        entries.extend(landed.entries);
        state_staged
            .serialize_link_merge_state(repository.clone(), &entries)
            .await
            .forward::<MergeError>("serializing link merge state")?;
    }
    if landed.outcome.has_conflicts {
        state_staged.set_merge_conflict();
    }
    Ok((
        landed.missing_branch,
        LandedConflicts(landed.outcome.pending_conflicts),
    ))
}

/// Stages each of `landed`, links a merge brings in, at `pin`, the revision its repository's
/// merge lands at.
async fn pin_landed_mounts(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_context: &Arc<RepositoryContext>,
    landed: &[LandedMount<'_>],
    pin: Hash,
    realize: link::LinkPinWrite<'_>,
) -> Result<(), MergeError> {
    for LandedMount { mount, node, .. } in landed {
        if mount.link_reference.signature == pin {
            continue;
        }
        let link_path = RelativePath::from_str(&mount.link_path)
            .internal_with(|| format!("link not found: {}", mount.link_path))?;
        link::stage_link_pin(
            repository.clone(),
            state_staged,
            link_context,
            link_path,
            *node,
            mount.link_reference.signature,
            pin,
            BranchId::default(),
            link::LinkMountSource::SamePath,
            realize,
        )
        .await
        .forward_with::<MergeError, _>(|| format!("pinning merged link {}", mount.link_path))?;
    }
    Ok(())
}

/// The revision the links a merge brings in at `link_path` and more to `link_id`, which a link
/// planned before reaches, land at: the merge `reached` records, or that link's pin where it takes
/// none, with that link's pin. Refuses where the merge is written only after the links land.
fn joined_pin(
    reached: &FirstReaches,
    link_id: RepositoryId,
    link_path: &str,
) -> Result<(Hash, Hash), MergeError> {
    let first = reached
        .get(&link_id)
        .ok_or_else(|| MergeError::internal(format!("link not found: {link_path}")))?;
    match (first.merged, first.skipped) {
        (Some(merged), _) => Ok((merged, first.signature)),
        (None, Some(_)) => Ok((first.lands.unwrap_or(first.signature), first.signature)),
        (None, None) => Err(NotSupported {
            operation: format!(
                "merging repository {link_id}, which the link at {} the merged branch adds reaches \
                 before the link at {} is merged",
                link::display_path(link_path),
                link::display_path(&first.link_path)
            ),
        }
        .into()),
    }
}

/// What landing the links a merge brings in from one repository leaves to the rest of the merge.
#[derive(Default)]
struct LandedIncomingLinks {
    nodes: Vec<NodeID>,
    entries: Vec<LinkMergeEntry>,
    /// The branch the links need, which the repository holds none of for them to land on.
    missing_branch: Option<MissingBranch>,
    /// What the repository's merge leaves, its conflicts named by the links' paths in
    /// `state_staged`.
    outcome: LinkMergeOutcome,
}

/// Merges the repository of `incoming`, with the links it holds, into the branch its links land
/// on, and stages each link `state_staged`, the merge of the repository holding them, holds at
/// the result, realized as `realize` says. `holder_mount` is where the working tree materializes
/// the repository holding them, which the conflicts are spelled through.
///
/// The merge holding the links realized each at its incoming pin, so the merge is staged from
/// there. Each link's merge entry records the latest the merge is staged on.
async fn land_incoming_links(
    repository: &Arc<RepositoryContext>,
    write: MergeWrite<'_>,
    state_staged: &Arc<State>,
    incoming: IncomingLinks,
    realize: link::LinkPinRealize,
    holder_mount: Option<&Mount>,
    reached: &mut FirstReaches,
) -> Result<LandedIncomingLinks, MergeError> {
    let landed = landed_mounts(
        repository,
        state_staged,
        incoming.link_context.id,
        &incoming.mounts,
    )
    .await?;
    let mut landed_links = LandedIncomingLinks {
        nodes: landed.iter().map(|landed| landed.node_id).collect(),
        ..LandedIncomingLinks::default()
    };
    if landed.is_empty() {
        return Ok(landed_links);
    }
    let link_context = &incoming.link_context;
    let mut planned = None;
    let (pin, merged) = match incoming.merge {
        IncomingMerge::Latest(pin) => (pin, None),
        IncomingMerge::MissingBranch(pin) => {
            landed_links.missing_branch = Some(missing_branch(link_context.id, &landed, pin));
            (pin, None)
        }
        IncomingMerge::Joins => {
            let (pin, base) = joined_pin(reached, link_context.id, &incoming.mounts[0].link_path)?;
            // An abort rolls the links back with the link they join.
            landed_links.entries.extend(landed.iter().map(
                |LandedMount { mount, node_id, .. }| {
                    LinkMergeEntry::rollback(state::LinkReference {
                        local_node: *node_id,
                        signature: base,
                        ..mount.link_reference
                    })
                },
            ));
            (pin, None)
        }
        IncomingMerge::Merge(source, mut nested) => {
            let shown_path = &incoming.mounts[0].link_path;
            planned = nested.as_mut().and_then(|nested| {
                Some((nested.mount.clone()?, std::mem::take(&mut nested.sources)))
            });
            let merge =
                prepare_written(link_context, source, None, nested.as_deref(), write.dry_run)
                    .await
                    .forward_with::<MergeError, _>(|| format!("merging link {shown_path}"))?;
            if nested.is_none() && merge.diff.is_empty() {
                (source.current_signature, None)
            } else {
                let (signature, context, outcome) = Box::pin(write_repository_merge(
                    write,
                    link_context,
                    merge,
                    nested.map(|nested| *nested),
                    shown_path,
                    reached,
                ))
                .await?;
                landed_links.outcome = outcome;
                reached
                    .entry(link_context.id)
                    .and_modify(|reached| reached.merged = Some(signature));
                (signature, Some((source.current_signature, context)))
            }
        }
    };
    if write.dry_run {
        return Ok(landed_links);
    }
    pin_landed_mounts(
        repository,
        state_staged,
        link_context,
        &landed,
        pin,
        realize.with_token(write.token),
    )
    .await?;
    let Some((staged_on, context)) = merged else {
        return Ok(landed_links);
    };
    let nested_conflicts = std::mem::take(&mut landed_links.outcome.pending_conflicts);
    for LandedMount {
        index,
        mount,
        node_id,
        node,
    } in landed
    {
        landed_links
            .entries
            .push(LinkMergeEntry::rollback(state::LinkReference {
                local_node: node_id,
                signature: staged_on,
                ..mount.link_reference
            }));
        let Some(path) = holder_mount.and_then(|holder| holder.spell_str(&mount.link_path)) else {
            continue;
        };
        if let Some(context) = &context {
            landed_links
                .outcome
                .pending_conflicts
                .push(PendingConflictRealize {
                    link_context: link_context.clone(),
                    link_path: path.to_string(),
                    link_node: node,
                    context: PendingConflicts::Merge(context.clone()),
                });
        }
        let Some((planned_mount, sources)) =
            planned.as_ref().filter(|_| !nested_conflicts.is_empty())
        else {
            continue;
        };
        let landed_mount = Mount {
            path,
            source: sources[index].clone(),
        };
        // The nested conflicts are spelled where the first link mounts the subtree every link
        // mounts, so each is spelled again where this link mounts that subtree.
        let Some(path) = landed_mount.spell(&planned_mount.source) else {
            continue;
        };
        let respelled = Mount {
            path,
            source: planned_mount.path.clone(),
        };
        landed_links.outcome.pending_conflicts.extend(
            nested_conflicts
                .iter()
                .filter_map(|pending| pending.spelled(&respelled)),
        );
    }
    Ok(landed_links)
}

/// Finalize the parent staged state when at least one linked merge produced
/// file conflicts. Stages all merged link pins onto the parent, realizes
/// conflict markers + sidecars on disk, persists the merge metadata, sets the
/// caller's `entries` as the parent's metadata for the commit that finishes the
/// merge, and returns the staged signature. The entries fit the size limit, as
/// the main repository's merge revision holding them does ([`check_merge_metadata`]).
#[allow(clippy::too_many_arguments)]
async fn finalize_link_conflict_state(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_current: &Arc<State>,
    merged_links: &[MergedLink],
    pending_conflict_realizes: Vec<PendingConflictRealize>,
    reached: &FirstReaches,
    link_merge_entries: &[LinkMergeEntry],
    entries: &MetadataEntries,
) -> Result<Hash, MergeError> {
    // `state_current.clone()` clones the `Arc`, not the `State` interior;
    // `conflict_state` and `state_current` alias the same mutable cell.
    // The caller does not read `state_current` again on the conflict path.
    // If a future caller adds such a read, deserialize a fresh `State` here.
    let conflict_state = state_current.clone();
    conflict_state.reparent_onto(state_current.revision());

    for merged in merged_links {
        link::stage_link_pin(
            repository.clone(),
            &conflict_state,
            &merged.link_context,
            merged.link_path_rel.clone(),
            merged.link_node,
            merged.link_reference.signature,
            merged.new_signature,
            merged.link_reference.branch,
            link::LinkMountSource::SamePath,
            merged.realize.with_token(token),
        )
        .await
        .forward_with::<MergeError, _>(|| {
            format!("staging conflict link pin for {}", merged.link_path)
        })?;
    }

    // The markers are written over what `stage_link_pin` realized at each mount.
    LandedConflicts(
        conflicts_at_every_mount(
            (repository, &conflict_state),
            pending_conflict_realizes,
            reached,
            &[],
        )
        .await?,
    )
    .realize(token)
    .await?;

    conflict_state
        .serialize_link_merge_state(repository.clone(), link_merge_entries)
        .await
        .forward::<MergeError>("serializing link merge state")?;
    // Set both Merge and Conflict flags so `merge abort` / `merge resolve`
    // recognise this as an in-progress merge via
    // `is_merge_or_cherry_pick_or_revert()`.
    conflict_state.set_merge_conflict();
    if !entries.is_empty() {
        let metadata =
            metadata_with_entries(repository, Hash::default(), |_| Ok(()), entries).await?;
        conflict_state.set_metadata_hash(
            metadata
                .serialize(repository.clone())
                .await
                .forward::<MergeError>("serializing metadata")?,
        );
    }
    let signature = conflict_state
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing conflict state")?;
    crate::instance::store_staged_anchor(repository, signature)
        .await
        .forward::<MergeError>("storing conflict anchor")?;
    Ok(signature)
}

/// The path `side` mounts, a node of the revision it pins, and that revision's message, each empty
/// when the linked repository cannot be read — a conflict stays reportable against a repository
/// the user is offline from.
async fn link_pin_side(
    repository: &Arc<RepositoryContext>,
    parent_branch: BranchId,
    side: &LinkReference,
    mount: NodeID,
) -> LoreLinkPinSideData {
    let link_context = repository.to_link_context(side.repository()).await;
    let (source_path, message) =
        match State::deserialize(link_context.clone(), side.signature()).await {
            Ok(state) => {
                let (source_path, metadata) = join!(
                    link::link_source_path(link_context.clone(), &state, mount),
                    state.revision_metadata(link_context.clone()),
                );
                (
                    source_path
                        .map_or_default(|path| LoreString::from(link::display_path(path.as_str()))),
                    metadata.map_or_default(|metadata| LoreString::from(metadata.message.as_str())),
                )
            }
            Err(_) => (LoreString::default(), LoreString::default()),
        };

    LoreLinkPinSideData {
        branch: side.resolve_branch(parent_branch),
        revision: side.signature(),
        flags: side.flags(),
        source_path,
        message,
    }
}

/// Send an event for each of `conflicts`, whose rows are as a parent on `parent_branch` stores
/// them. Each side reads its linked repository, possibly from the remote, so the reads overlap.
async fn send_link_pin_conflicts(
    repository: &Arc<RepositoryContext>,
    parent_branch: BranchId,
    conflicts: &[link::LinkPinConflict],
) {
    let rows: Vec<_> = conflicts
        .iter()
        .map(|conflict| {
            (
                repository.clone(),
                LoreString::from(conflict.link_path.as_str()),
                (conflict.source, conflict.source_mount),
                (conflict.target, conflict.target_mount),
            )
        })
        .collect();
    let mut events = futures::stream::iter(rows)
        .map(|(repository, link_path, source, target)| async move {
            let (mine, theirs) = join!(
                link_pin_side(&repository, parent_branch, &target.0, target.1),
                link_pin_side(&repository, parent_branch, &source.0, source.1)
            );
            LoreBranchMergeLinkPinConflictEventData {
                link_path,
                repository: target.0.repository(),
                mine,
                theirs,
            }
        })
        .buffered(link::MAX_CONCURRENT_LINK_TASKS);

    while let Some(event) = events.next().await {
        event::LoreEvent::BranchMergeLinkPinConflict(event).send();
    }
}

/// Persist the merge's link rows: the pre-merge snapshots abort rolls back, and
/// the divergent rows `merge resolve` settles.
async fn record_link_merge_state(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    rollback_entries: &[LinkMergeEntry],
    conflicts: &[link::LinkPinConflict],
) -> Result<(), MergeError> {
    if !conflicts.is_empty() {
        state_staged.set_conflict();
    }

    let entries: Vec<LinkMergeEntry> = rollback_entries
        .iter()
        .copied()
        .chain(conflicts.iter().map(|conflict| {
            LinkMergeEntry::conflict(
                conflict.source,
                conflict.source_mount,
                conflict.target,
                conflict.target_mount,
            )
        }))
        .collect();
    state_staged
        .serialize_link_merge_state(repository, &entries)
        .await
        .forward::<MergeError>("serializing link merge state")
        .map(drop)
}

/// Writes the conflict markers and sidecars of `pending` at the mount of its link, once its pin
/// is staged, and reports each conflicted file.
///
/// The link's `RepositoryContext` shares its `path` with the parent, so absolute paths resolve
/// below the mount while state block lookups stay in the link.
async fn realize_link_conflicts(
    pending: &PendingConflictRealize,
    token: &RepositoryWriteToken,
) -> Result<(), MergeError> {
    let mount_path = RelativePath::from_str(&pending.link_path)
        .internal_with(|| format!("link not found: {}", pending.link_path))?;
    let context = match &pending.context {
        PendingConflicts::Merge(context) => context,
        PendingConflicts::Carried(conflicts) => {
            return carry::realize_carried_at(
                &pending.link_context,
                token,
                (&mount_path, &pending.link_node),
                conflicts,
            )
            .await;
        }
    };
    let conflicts = Arc::new(
        mount_conflicts(
            &pending.link_context,
            &pending.link_node,
            context,
            &mount_path,
        )
        .await?,
    );
    sync::realize_conflicts(
        pending.link_context.clone(),
        token,
        None, // staging already happened inside apply_diff for the link state
        conflicts.clone(),
        false,
        Arc::new(sync::SyncRealizeStats::default()),
        MergeType::BranchMerge,
    )
    .await
    .forward::<MergeError>("realizing link conflicts")?;

    for (from, _to) in conflicts.iter() {
        report_conflict_file(from.path().as_str());
    }
    Ok(())
}

/// The conflicts of the merges `reached` records, at every mount pinning each merge as the working
/// tree materializes it from `state`, the staged state of `repository`, followed by `pending`. The
/// walk enters the links pinning a merge `reached` records and the links to `holders`, as no other
/// link holds a merge, and reads each revision it enters once.
///
/// A repository several mounts pin is merged once, so each conflict of its merge is marked at each
/// mount exposing it.
async fn conflicts_at_every_mount(
    (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    pending: Vec<PendingConflictRealize>,
    reached: &FirstReaches,
    holders: &[RepositoryId],
) -> Result<Vec<PendingConflictRealize>, MergeError> {
    if reached.values().all(|reach| reach.conflict.is_none()) {
        return Ok(pending);
    }
    let mut at_mounts = Vec::with_capacity(pending.len());
    let mut states: HashMap<(RepositoryId, Hash), Arc<State>> = HashMap::new();
    let mut walk = vec![(repository.clone(), state.clone(), Mount::root(), 0)];
    while let Some((holder, holder_state, holder_mount, depth)) = walk.pop() {
        let rows = holder_state
            .link_list(holder.clone())
            .await
            .forward::<MergeError>("listing the links of a merged repository")?;
        for row in rows {
            let reach = reached.get(&row.repository);
            let merged = reach.and_then(|reach| reach.merged);
            if merged.is_none() && !holders.contains(&row.repository) {
                continue;
            }
            let (path, link_node) = tokio::try_join!(
                holder_state.node_path(holder.clone(), row.local_node),
                holder_state.node(holder.clone(), row.local_node),
            )
            .forward::<MergeError>("reading a link of a merged repository")?;
            let merged = merged == Some(link_node.address.hash);
            if !merged && !holders.contains(&row.repository) {
                continue;
            }
            let Some(mount_path) = holder_mount.spell_str(&path) else {
                continue;
            };
            let link_context = holder.to_link_context(row.repository).await;
            if merged && let Some(context) = reach.and_then(|reach| reach.conflict.as_ref()) {
                at_mounts.push(PendingConflictRealize {
                    link_context: link_context.clone(),
                    link_path: mount_path.to_string(),
                    link_node,
                    context: PendingConflicts::Merge(context.clone()),
                });
            }
            if depth + 1 >= state::MAX_LINK_DEPTH {
                continue;
            }
            let linked = match states.entry((row.repository, link_node.address.hash)) {
                std::collections::hash_map::Entry::Occupied(e) => e.get().clone(),
                std::collections::hash_map::Entry::Vacant(e) => e
                    .insert(
                        State::deserialize(link_context.clone(), link_node.address.hash)
                            .await
                            .forward::<MergeError>("deserializing a merged link")?,
                    )
                    .clone(),
            };
            let mount = Mount::of_link(&link_context, &linked, link_node.child, mount_path)
                .await
                .forward::<MergeError>("resolving the path a merged link exposes")?;
            walk.push((link_context, linked, mount, depth + 1));
        }
    }
    at_mounts.extend(pending);
    Ok(at_mounts)
}

/// Finalize the parent merge: apply `main_merge`, apply collected link pin
/// updates to its staged state, persist, and auto-commit if no conflicts.
///
/// A link merged in its own right takes the pin its merge produced where the merged state holds
/// its node, at the path a move of the node, as a rename in case, or of a directory above it
/// carries it to; the pin of one the merge removes or replaces is dropped. Among those is a link
/// removed inside an out-of-view subtree the merge adopts whole, which the diff sets apart: its
/// repository is merged first, and that merge is left out here. A per-link message for a link the
/// merge removes is left out of the commit the merge makes.
///
/// The repository of each following link the merge brings in is merged into the branch the link
/// lands on, with the links it holds, and the link staged at the result, with its conflicts
/// realized in the mount. The changes of the folders of each carry of `carried` are carried into
/// the links to one repository that replaced them ([`carry::CarriedFolders::carry_into`]), and the
/// folders it leaves in conflict are reported once the merge stages them. `nested` is
/// what the merges of the links merged above leave.
#[allow(clippy::too_many_arguments)]
async fn finalize_main_merge(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    mut options: MergeStartOptions,
    current_branch: BranchId,
    main_merge: PreparedMerge,
    merged_links: Vec<MergedLink>,
    link_merge_entries: &[LinkMergeEntry],
    incoming_links: Vec<IncomingLinks>,
    carried: carry::CarriedFolders,
    mut nested: LinkMergeOutcome,
    reached: &mut FirstReaches,
    (state_base, state_source, chosen): (&Arc<State>, &Arc<State>, &[NodeID]),
    dry_run: bool,
) -> Result<Hash, MergeError> {
    let staged_on = main_merge.source.current_signature;
    let MergeRepositoryResult {
        signature: _,
        mut has_conflicts,
        state_staged,
        ..
    } = apply_prepared_merge(
        repository.clone(),
        token,
        main_merge,
        &options.inherit_metadata,
        &options.metadata,
    )
    .await?;
    let staged_links = link::LinkRows::read(&state_staged, repository.clone())
        .await
        .forward::<MergeError>("listing the merged links")?;
    let mut merged_nodes: Vec<NodeID> = Vec::with_capacity(merged_links.len());
    let mut left_out: HashSet<NodeID> = HashSet::new();
    for merged in merged_links {
        let link_path = link::merged_link_path(
            &repository,
            &staged_links,
            merged.link_reference.local_node,
            merged.link_context.id,
            merged.link_reference.resolve_branch(current_branch),
            current_branch,
        )
        .await
        .forward_with::<MergeError, _>(|| {
            format!("locating the merged link {}", merged.link_path)
        })?;
        let Some(link_path) = link_path else {
            lore_info!(
                "The merge removes or replaces link {}, which leaves out the merge of its \
                 repository",
                merged.link_path
            );
            left_out.insert(merged.link_reference.local_node);
            continue;
        };
        merged_nodes.push(merged.link_reference.local_node);
        if !dry_run {
            link::stage_link_pin(
                repository.clone(),
                &state_staged,
                &merged.link_context,
                link_path,
                merged.link_node,
                merged.link_reference.signature,
                merged.new_signature,
                merged.link_reference.branch,
                link::LinkMountSource::SamePath,
                merged.realize.with_token(token),
            )
            .await
            .forward_with::<MergeError, _>(|| {
                format!("staging merged link pin for {}", merged.link_path)
            })?;
        }
        nested.missing_branches.extend(merged.missing_branches);
    }
    // A link the merge removes or replaces keeps no row for the link merge state to restore it
    // through, and the parent's abort restores it.
    let mut link_merge_entries: Vec<LinkMergeEntry> = link_merge_entries
        .iter()
        .filter(|entry| !left_out.contains(&entry.local_node))
        .copied()
        .collect();

    let mut missing_branches = Vec::new();
    let mut pending_conflicts = Vec::new();
    for incoming in incoming_links {
        let mut landed = land_incoming_links(
            &repository,
            MergeWrite {
                token,
                inherit: &options.inherit_metadata,
                metadata: &options.metadata,
                dry_run,
            },
            &state_staged,
            incoming,
            link::LinkPinRealize::WorkingTree,
            Some(&Mount::root()),
            reached,
        )
        .await?;
        pending_conflicts.append(&mut landed.outcome.pending_conflicts);
        merged_nodes.extend(landed.nodes);
        link_merge_entries.extend(landed.entries);
        missing_branches.extend(landed.missing_branch);
        has_conflicts |= landed.outcome.has_conflicts;
        nested.absorb(landed.outcome);
    }
    // The main repository's carries write their conflicts themselves, and return none.
    let (carry_conflicts, _) = carried
        .carry_into(
            carry::Holder::root(&repository, None),
            token,
            &state_staged,
            (&mut link_merge_entries, &mut merged_nodes),
            dry_run,
        )
        .await?;
    has_conflicts |= carry_conflicts;
    if has_conflicts && !dry_run {
        LandedConflicts(
            conflicts_at_every_mount(
                (&repository, &state_staged),
                pending_conflicts,
                reached,
                &[],
            )
            .await?,
        )
        .realize(token)
        .await?;
        state_staged.set_merge_conflict();
    }

    // Links merged above already carry the pin their own merge produced. The
    // comparison runs on a dry run too, so `--dry-run` reports a row the real
    // merge would stop on.
    let classification = link::classify_link_pins(
        repository.clone(),
        &state_staged,
        current_branch,
        state_source,
        link::LinkPinResolution::ThreeWay(state_base.clone()),
        (&merged_nodes, chosen),
    )
    .await
    .forward::<MergeError>("comparing link pins with the merged branch")?;
    let link::LinkPinClassification { planned, conflicts } = classification;
    let conflicts: Vec<link::LinkPinConflict> = conflicts
        .into_iter()
        .filter(|conflict| !left_out.contains(&conflict.target.local_node))
        .collect();
    let unresolved_pins = !conflicts.is_empty() || nested.unresolved_pins;
    send_link_pin_conflicts(&repository, current_branch, &conflicts).await;

    if !dry_run {
        link::apply_link_pins(
            repository.clone(),
            &state_staged,
            planned,
            link::LinkPinWrite::WorkingTree(token),
        )
        .await
        .forward::<MergeError>("carrying link pins from the merged branch")?;

        if nested.unresolved_pins {
            state_staged.set_conflict();
        }
        record_link_merge_state(
            repository.clone(),
            &state_staged,
            &link_merge_entries,
            &conflicts,
        )
        .await?;

        let signature = state_staged
            .serialize(repository.clone(), token)
            .await
            .forward::<MergeError>("serializing staged state")?;
        crate::instance::store_staged_anchor(&repository, signature)
            .await
            .forward::<MergeError>("storing staged anchor")?;

        // Linked repositories are changed only once the merge cannot fail above, so a refused
        // merge leaves no branch behind.
        let merged: Vec<_> = std::iter::once(link::MergedLinks {
            holder: &repository,
            incoming: &missing_branches,
            branch: current_branch,
        })
        .chain(
            nested
                .missing_branches
                .iter()
                .map(NestedMissingBranches::merged_links),
        )
        .collect();
        create_merged_links_branches(&merged, branch).await?;
    }

    if !has_conflicts && !unresolved_pins && !dry_run && !options.no_commit {
        if !options.link_messages.is_empty() {
            Box::pin(leave_out_messages_of_links_gone(
                &repository,
                &state_staged,
                &mut options.link_messages,
            ))
            .await?;
        }
        return auto_commit_merge(repository, token, options).await;
    }

    read_ahead_of_commit(&repository, &state_staged, staged_on).await;
    read_ahead_of_links(&nested.reconciling).await;
    Ok(state_staged.revision())
}

/// [Reads ahead](read_ahead) of the commit of `state`, a merge staged on `built_on` and left staged,
/// where it [reconciles divergent history](State::reconciles_divergent_history).
async fn read_ahead_of_commit(repository: &Arc<RepositoryContext>, state: &State, built_on: Hash) {
    if state.reconciles_divergent_history(built_on) {
        read_ahead(repository, state.revision()).await;
    }
}

/// [Reads ahead](read_ahead) of the commits of `merges`, the linked repositories' merges that
/// [reconcile divergent history](LinkMergeOutcome::reconciling), where the merge is left staged: one
/// that commits at once commits them too. Reads [`link::MAX_CONCURRENT_LINK_TASKS`] repositories at
/// once, whose fetches share the connection's cap on gets in flight.
async fn read_ahead_of_links(merges: &[(Arc<RepositoryContext>, Hash)]) {
    futures::stream::iter(merges)
        .for_each_concurrent(link::MAX_CONCURRENT_LINK_TASKS, |(repository, merge)| {
            read_ahead(repository, *merge)
        })
        .await;
}

/// Reads what the commit of `merge`, a merge that reconciles divergent history, reads of its trees
/// to record the first parent's history as it is staged ([`commit::read_ahead_of_weave`]), so that
/// the local store holds it for a commit without the remote. Reads nothing in a dry run or where the
/// repository can't fetch. What a failed read leaves out is left to the commit.
async fn read_ahead(repository: &Arc<RepositoryContext>, merge: Hash) {
    if execution_context().globals().dry_run() || !immutable::may_cache(repository) {
        return;
    }
    if let Err(error) = Box::pin(commit::read_ahead_of_weave(repository, merge)).await {
        lore_debug!("Reading ahead of the commit of a staged merge failed: {error}");
    }
}

/// Leaves out of `link_messages` each message whose path `state_staged`, the merge's result,
/// holds no link at, as for a link the merge removes, which the commit the merge makes would
/// refuse. A cold path its caller boxes, taken only where per-link messages were given.
async fn leave_out_messages_of_links_gone(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_messages: &mut std::collections::HashMap<String, String>,
) -> Result<(), MergeError> {
    for (path, message) in std::mem::take(link_messages) {
        if link::holds_link_at(state_staged, repository, &path)
            .await
            .forward::<MergeError>("resolving a link message path")?
        {
            link_messages.insert(path, message);
        } else {
            lore_info!("Leaving out the message for link {path}, which the merge removes");
        }
    }
    Ok(())
}

async fn validate_link_messages(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    options: &MergeStartOptions,
) -> Result<(), MergeError> {
    if options.link_messages.is_empty() {
        return Ok(());
    }
    if matches!(options.scope, MergeScope::MainOnly) {
        return Err(InvalidArguments {
            reason: "Per-link messages need a merge that includes linked repositories".into(),
        }
        .into());
    }
    link::validate_link_message_paths(state, repository, options.link_messages.keys())
        .await
        .forward::<MergeError>("validating link message paths")?;
    Ok(())
}

/// Auto-commit a merge with no conflicts.
async fn auto_commit_merge(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    options: MergeStartOptions,
) -> Result<Hash, MergeError> {
    let commit_options = CommitOptions {
        message: options.message,
        link_messages: options.link_messages,
        link: None,
        layer_messages: std::collections::HashMap::new(),
        layer: None,
    };
    commit::commit_boxed(repository, token, commit_options)
        .await
        .forward::<MergeError>("auto-committing merge")
}

pub struct ApplyDiffResults {
    pub signature: Hash,
    pub conflicts: Arc<Vec<(NodeChange, NodeChange)>>,
    pub state_staged: Arc<State>,
    pub stats: Arc<sync::SyncRealizeStats>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MergeType {
    None, // Not a merge in progress
    BranchMerge,
    CherryPick,
    Revert,
}

impl MergeType {
    /// The command that aborts this merge, cherry-pick or revert.
    pub(crate) fn abort_command(self) -> &'static str {
        match self {
            MergeType::CherryPick => "lore revision cherry-pick abort",
            MergeType::Revert => "lore revision revert abort",
            MergeType::None | MergeType::BranchMerge => "lore branch merge abort",
        }
    }

    /// Sends the event of `path` marked resolved in the merge, cherry-pick or revert this names;
    /// none where no merge is in progress.
    pub(crate) fn send_resolved(self, path: RelativePath) {
        match self {
            MergeType::CherryPick => {
                event::LoreEvent::CherryPickResolveFile(LoreCherryPickResolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::BranchMerge => {
                event::LoreEvent::BranchMergeResolveFile(LoreBranchMergeResolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::Revert => {
                event::LoreEvent::RevertResolveFile(LoreRevertResolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::None => {}
        }
    }

    /// Sends the event of `path` marked unresolved again in the merge, cherry-pick or revert this
    /// names; none where no merge is in progress.
    pub(crate) fn send_unresolved(self, path: RelativePath) {
        match self {
            MergeType::CherryPick => {
                event::LoreEvent::CherryPickUnresolveFile(LoreCherryPickUnresolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::BranchMerge => {
                event::LoreEvent::BranchMergeUnresolveFile(LoreBranchMergeUnresolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::Revert => {
                event::LoreEvent::RevertUnresolveFile(LoreRevertUnresolveFileEventData {
                    path: path.into(),
                })
                .send();
            }
            MergeType::None => {}
        }
    }

    /// [`Self::send_resolved`] at each path one of `mounts` shows `path` at, a path of the
    /// repository they mount.
    pub(crate) fn send_resolved_at<'a>(
        self,
        mounts: impl IntoIterator<Item = &'a Mount>,
        path: &RelativePath,
    ) {
        for mount in mounts {
            if let Some(shown) = mount.spell(path) {
                self.send_resolved(shown);
            }
        }
    }
}

/// Node counts from reconciling one grafted subtree.
#[derive(Default, Clone, Copy)]
struct GraftCounts {
    overwritten: usize,
    added: usize,
    moved: usize,
    deleted: usize,
}

impl GraftCounts {
    fn touched(&self) -> usize {
        self.overwritten + self.added + self.moved + self.deleted
    }
}

/// Copies the file metadata of the node `adopted` takes from source onto the staged node
/// `staged_id`, and answers the copy, for [`merge_file_metadata`] to merge its dependencies.
///
/// `merge_metadata` covers per-file changes. A graft emits one change for the
/// whole subtree, so the nodes below it are copied here instead. Without this
/// the staged state differs from a full-tree merge of the same content.
async fn graft_copy_file_metadata(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    adopted: &NodeChange,
    staged_id: NodeID,
) -> Result<CopiedFile, MergeError> {
    let source = &adopted.to.mapping;
    let held = source
        .state
        .file_metadata_hash(source.repository.clone(), source.node)
        .await
        .forward::<MergeError>("deserializing grafted source metadata block")?;
    let own = state_staged
        .replace_file_metadata_hash(repository, staged_id, held)
        .await
        .forward::<MergeError>("deserializing grafted staged metadata block")?;
    Ok(CopiedFile {
        staged: staged_id,
        source: source.node,
        held,
        own,
        in_place: stays_in_place(adopted),
    })
}

/// Point an existing staged node at source's content, in place.
///
/// An overwrite keeps the node's ID, slot and sibling position, and does not
/// take the single-permit slot allocator that `node_add` holds. A link overwritten by a link takes
/// the source's whole pin, its node in the linked State included, so no pin is written without its
/// `child`.
#[lore_macro::test_pub]
pub(crate) async fn graft_overwrite_node(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    staged_id: NodeID,
    source_node: &Node,
) -> Result<(), MergeError> {
    let block_index = NodeBlock::index(staged_id);
    let node_index = Node::index(staged_id);
    let block = state_staged
        .block(repository.clone(), block_index)
        .await
        .forward::<MergeError>("loading graft overwrite block")?;
    let (place, link, resized) = {
        let staged = block.node(node_index);
        (
            (staged.parent, staged.name_hash),
            staged.is_link() && source_node.is_link(),
            (staged.size, staged.mode) != (source_node.size, source_node.mode),
        )
    };
    if link {
        state_staged
            .node_set_link_target_in(
                &block,
                staged_id,
                LinkPin::Whole {
                    address: source_node.address,
                    child: source_node.child,
                },
            )
            .forward::<MergeError>("repinning grafted link")?;
        if resized {
            state_staged.node_change_in_place(&block, staged_id, place, |held| {
                held.set_size(source_node.size);
                held.set_mode(source_node.mode);
                true
            });
        }
    } else {
        state_staged.node_change_in_place(&block, staged_id, place, |held| {
            held.overwrite_content(source_node.address, source_node.size, source_node.mode);
            true
        });
    }

    // `StagedMerge` holds the `Staged` bit and no action bit. That is what a
    // per-file merge leaves on a node whose content came from source, and the
    // staged state must match it. `node_mark` also marks the parent
    // directories, so the commit recomputes them.
    state_staged
        .node_mark(
            &repository,
            staged_id,
            Mark::staged(NodeFlags::StagedMerge, true),
        )
        .await
        .forward::<MergeError>("staging grafted node")?;
    Ok(())
}

/// Stage `directory` and the directories above it `StagedMerge`, up to the first
/// that already carries it, as a per-file merge stages the ancestors of an add or
/// a move. The root takes `Staged` only, as there.
async fn graft_stage_ancestors(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    mut directory: NodeID,
) -> Result<(), MergeError> {
    while directory != ROOT_NODE {
        let node = state_staged
            .node(repository.clone(), directory)
            .await
            .forward::<MergeError>("resolving adopted node ancestor")?;
        if node.is_staged_merge() {
            return Ok(());
        }
        state_staged
            .node_mark(
                &repository,
                directory,
                Mark::staged(NodeFlags::StagedMerge, false),
            )
            .await
            .forward::<MergeError>("staging adopted node ancestor")?;
        directory = node.parent;
    }
    state_staged
        .node_mark(
            &repository,
            ROOT_NODE,
            Mark::staged(NodeFlags::Staged, false),
        )
        .await
        .forward::<MergeError>("staging adopted node ancestor")
}

/// Create a node at `path` in the staged tree, under an existing parent, staged
/// as a per-file merge stages an add: `StagedAdd` and `StagedMerge` for a file, a
/// link or a directory, and the ancestors staged by [`graft_stage_ancestors`].
///
/// Adds arrive in path order, so the parent is already there.
async fn graft_add_node(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    path: &RelativePath,
    source_node: &Node,
) -> Result<NodeID, MergeError> {
    let mut parent_path = path.clone();
    let parent_path = parent_path.pop();
    let parent = state_staged
        .locate_node(repository.clone(), parent_path.as_str())
        .await
        .and_then(FoundNode::into_own_node)
        .forward::<MergeError>("resolving adopted node parent")?;
    if !parent.is_valid_or_root_node_id() {
        return Err(MergeError::internal("Invalid adopted node parent"));
    }

    let mut node = Node {
        name_hash: source_node.name_hash,
        mode: source_node.mode,
        size: source_node.size,
        address: source_node.address,
        flags: source_node.flags,
        ..Default::default()
    };
    node.take_mount_source(source_node);
    // Source's nodes are committed, so they bring no staged or dirty state.
    node.clear_all_change_flags();
    node.flags |= (NodeFlags::StagedAdd | NodeFlags::StagedMerge).bits();

    let node_id = state_staged
        .node_add(repository.clone(), parent, node, path.name())
        .await
        .forward::<MergeError>("adding adopted node")?;
    graft_stage_ancestors(repository, state_staged, parent).await?;
    Ok(node_id)
}

/// Move the staged node `change` moves to the path it adopts and point it at
/// source's content, staged as a per-file merge stages a move: relinked with
/// `StagedMove` and `StagedMerge`, and the new ancestors staged by
/// [`graft_stage_ancestors`]. The overwrite before the relink marks the old
/// ancestors staged, so the commit recomputes them too.
async fn graft_move_node(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    change: &NodeChange,
    source_node: &Node,
) -> Result<NodeID, MergeError> {
    let from = change.from.mapping.node;
    graft_overwrite_node(repository.clone(), state_staged.clone(), from, source_node).await?;
    let parent = crate::fs::realize::relink_moved_node(
        &state_staged,
        &repository,
        &change.from.mapping.path,
        from,
        change.path(),
        true,
    )
    .await
    .forward::<MergeError>("relinking adopted move")?;
    graft_stage_ancestors(repository, state_staged, parent).await?;
    Ok(from)
}

/// Drop each link the reconcile deletes from the staged link registry, as a
/// per-file merge does. This runs before the adds, so a link the subtree moves
/// to a new path and a new pin can be recorded at the new path.
async fn graft_unregister_deleted_links(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    changes: &[NodeChange],
) -> Result<(), MergeError> {
    for deleted in changes
        .iter()
        .filter(|change| change.action == FileAction::Delete && change.from.is_link())
    {
        let link = deleted.from.address.context.into();
        let node = deleted.from.mapping.node;
        state_staged
            .link_remove_if_present(repository.clone(), |row| row.registers(link, node))
            .await
            .forward::<MergeError>("removing adopted link")?;
    }
    Ok(())
}

/// Adopt source's version of an out-of-view subtree.
///
/// Only valid for a subtree the view excludes. Realization skips those paths
/// (`fs/realize.rs`) and commit adopts their staged hash (`commit.rs`), so the
/// merge is a tree operation only and the files inside need no three-way
/// merge. Each add, move, overwrite and delete takes the staged flags a per-file
/// merge gives it, which mark its parent directories, so the commit discards the
/// deletes, recomputes every directory the reconcile changed, and records the
/// changes in the revision delta as a merge with no view does.
///
/// An add and a delete of one file pair into a move by
/// [`state::detect_and_coalesce_moves`], as the diff of a merge with no view pairs
/// them. An add creates its node: a type change is a delete and an add at one path,
/// so the add sits beside the node of the other kind, which the delete stages for
/// delete, as staging a type change does. Every other change acts on the staged node
/// the walk reports it for, since after a type change its path resolves to the added
/// node.
///
/// A link is reconciled as a node and never descended. One that pins another
/// revision of the same subtree is left to the merge's pass over the link pins, as
/// in a merge with no view.
///
/// Answers how many nodes it touched, and the files whose dependencies are to be merged.
async fn apply_graft_copy(
    repository: Arc<RepositoryContext>,
    state_staged: Arc<State>,
    change: &NodeChange,
) -> Result<(usize, CopiedFiles), MergeError> {
    let node_id = state_staged
        .locate_node(repository.clone(), change.path().as_str())
        .await
        .and_then(FoundNode::into_own_node)
        .forward::<MergeError>("resolving graft path")?;
    if !node_id.is_valid_or_root_node_id() {
        return Err(MergeError::internal("Invalid graft path"));
    }

    // Diff the staged subtree against source's to find what differs. The walk
    // pairs children by name and stops at a directory whose address already
    // matches, so the result is proportional to the difference rather than to
    // the size of the subtree. No oracle here, because this walk has to descend.
    let path = change.path().clone();
    let staged = state::node_change_state(&repository, &state_staged, node_id, path.clone()).await;
    let source = change.to.clone();
    let mut changes = state::ChangeStream::spawn(async move |changes| {
        state::diff_subtree_flagged(
            staged,
            source,
            path,
            None,
            state::DiffFlags::LeavesLinkPins,
            &changes,
            FilterMode::empty(),
        )
        .await
    })
    .collect()
    .await
    .forward::<MergeError>("diffing the adopted subtree")?;
    change::sort_by_path(&mut changes);
    state::detect_and_coalesce_moves(&mut changes);
    graft_unregister_deleted_links(&repository, &state_staged, &changes).await?;

    let mut counts = GraftCounts::default();
    let mut copied = CopiedFiles::of_graft(relocates_files(&changes));

    // Adds, moves and overwrites in path order, so a parent exists before its
    // children.
    for adopted in changes.iter() {
        if adopted.action == FileAction::Delete {
            continue;
        }
        let source_node = adopted
            .to
            .get_node()
            .await
            .forward::<MergeError>("resolving adopted node")?;

        let staged_id = if adopted.move_source().is_some() {
            counts.moved += 1;
            graft_move_node(
                repository.clone(),
                state_staged.clone(),
                adopted,
                &source_node,
            )
            .await?
        } else if adopted.action == FileAction::Add {
            counts.added += 1;
            graft_add_node(
                repository.clone(),
                state_staged.clone(),
                adopted.path(),
                &source_node,
            )
            .await?
        } else {
            graft_overwrite_node(
                repository.clone(),
                state_staged.clone(),
                adopted.from.mapping.node,
                &source_node,
            )
            .await?;
            counts.overwritten += 1;
            adopted.from.mapping.node
        };

        if source_node.is_link() {
            crate::fs::realize::stage_link_registry_entry(
                &repository,
                &state_staged,
                adopted,
                source_node,
                staged_id,
            )
            .await
            .forward::<MergeError>("registering adopted link")?;
        }

        let file =
            graft_copy_file_metadata(repository.clone(), state_staged.clone(), adopted, staged_id)
                .await?;
        copied.add(Some(file));
    }

    for adopted in changes.iter() {
        if adopted.action != FileAction::Delete {
            continue;
        }
        state_staged
            .node_mark(
                &repository,
                adopted.from.mapping.node,
                Mark::staged(NodeFlags::StagedDelete | NodeFlags::StagedMerge, true),
            )
            .await
            .forward::<MergeError>("staging adopted delete")?;
        counts.deleted += 1;
    }

    Ok((counts.touched(), copied))
}

/// Refuses a branch merge where the working tree of `repository` holds a local modification
/// `changes` or `conflicts`, of the repository `current` maps, would overwrite, as
/// [`verify_diff_against_filesystem`] checks them. Applying checks again where it writes; clearing
/// what this check found lets that check settle it afresh.
///
/// Not an `async fn`, which would hold the operation's future beside its own state.
fn verify_working_tree<'a>(
    repository: &Arc<RepositoryContext>,
    current: &'a NodeMapping,
    resumed: Option<&'a Arc<State>>,
    changes: &'a mut [NodeChange],
    conflicts: &'a mut [(NodeChange, NodeChange)],
) -> impl Future<Output = Result<(), MergeError>> + 'a {
    with_read_operation(repository.file_system(), async move |operation| {
        verify_diff_against_filesystem(
            &operation,
            &current.repository,
            current,
            resumed,
            changes,
            conflicts,
        )
        .await?;
        for change in changes
            .iter_mut()
            .chain(conflicts.iter_mut().map(|(_, change_to)| change_to))
        {
            change
                .flags
                .remove(change::Flags::LocalMode | change::Flags::HoldsContent);
        }
        Ok(())
    })
}

/// [`verify_working_tree`] for the diff of a link mounted where `current` maps it, checking copies
/// spelled from the mount: planning drops a link's diff once checked, so nothing is written back.
fn verify_link_working_tree<'a>(
    repository: &Arc<RepositoryContext>,
    current: &'a NodeMapping,
    diff: &'a PreparedDiff,
) -> impl Future<Output = Result<(), MergeError>> + 'a {
    with_read_operation(repository.file_system(), async move |operation| {
        let mount = Mount::of_link(
            &current.repository,
            &current.state,
            current.node,
            current.path.clone(),
        )
        .await
        .forward::<MergeError>("resolving the path the link exposes")?;
        let mut changes = spell_from_mount(diff.changes.iter(), &mount);
        let mut conflicts = spell_from_mount(diff.conflicts.iter().map(|(_, to)| to), &mount);
        verify_spelled_diff(
            &operation,
            &current.repository,
            current,
            None,
            changes.iter_mut().map(|(_, mounted)| mounted).collect(),
            conflicts.iter_mut().map(|(_, mounted)| mounted).collect(),
        )
        .await
    })
}

/// Check every path the diff touches against the working copy, refusing the merge where a
/// local modification would be overwritten.
///
/// A linked repository's diff is spelled from its own root, so each change is verified where
/// `current` stands, below the link's mount. A change outside the subtree the link exposes has
/// nothing on disk to verify. `resumed` is the staged state of the merge this one resumes.
async fn verify_diff_against_filesystem(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: &Arc<RepositoryContext>,
    current: &NodeMapping,
    resumed: Option<&Arc<State>>,
    changes: &mut [NodeChange],
    conflicts: &mut [(NodeChange, NodeChange)],
) -> Result<(), MergeError> {
    let conflicts = conflicts.iter_mut().map(|(_, change_to)| change_to);
    if current.path.is_empty() {
        return verify_spelled_diff(
            operation,
            repository,
            current,
            resumed,
            changes.iter_mut().collect(),
            conflicts.collect(),
        )
        .await;
    }

    let mount = Mount::of_link(
        repository,
        &current.state,
        current.node,
        current.path.clone(),
    )
    .await
    .forward::<MergeError>("resolving the path the link exposes")?;
    let mut mounted_changes = spell_from_mount(changes.iter_mut(), &mount);
    let mut mounted_conflicts = spell_from_mount(conflicts, &mount);
    verify_spelled_diff(
        operation,
        repository,
        current,
        resumed,
        mounted_changes
            .iter_mut()
            .map(|(_, mounted)| mounted)
            .collect(),
        mounted_conflicts
            .iter_mut()
            .map(|(_, mounted)| mounted)
            .collect(),
    )
    .await?;
    for (change, mounted) in mounted_changes.into_iter().chain(mounted_conflicts) {
        change.flags = mounted.flags;
    }
    Ok(())
}

/// Each of `changes` the subtree `mount` materializes holds, paired with a copy spelled from the
/// mount.
fn spell_from_mount<C: std::borrow::Borrow<NodeChange>>(
    changes: impl Iterator<Item = C>,
    mount: &Mount,
) -> Vec<(C, NodeChange)> {
    changes
        .filter(|change| change.borrow().path().below(&mount.source).is_some())
        .map(|change| {
            let spelled = change.borrow();
            let mut mounted = spelled.clone();
            mounted.from.mapping.path = match spelled.action {
                FileAction::Move => spelled.move_source().and_then(|path| mount.spell(path)),
                _ => mount.spell(&spelled.from.mapping.path),
            }
            .unwrap_or_default();
            mounted.to.mapping.path = mount.spell(&spelled.to.mapping.path).unwrap_or_default();
            (change, mounted)
        })
        .collect()
}

/// [`verify_diff_against_filesystem`] for changes spelled as the working tree holds them, and
/// the incoming side of each conflict.
///
/// The conflicts are checked after the changes, so the failure reported is the earliest one
/// the merge would have hit. The moves and link deletes among the changes answer for both, as
/// [`crate::fs::realize::verify_filesystem`] describes, and are copied only where the diff
/// deletes a directory or a link, with what it writes below a deleted link. The mount of a link
/// the merge deletes or moves to another repository is checked once both have passed
/// ([`crate::fs::realize::verify_merge_mounts`]), against the link `resumed`, the staged state of
/// the merge this one resumes, holds there where it holds one: a resolution an earlier pass
/// staged in the link is no local change.
async fn verify_spelled_diff(
    operation: &Arc<InstanceReadOperationImpl>,
    repository: &Arc<RepositoryContext>,
    current: &NodeMapping,
    resumed: Option<&Arc<State>>,
    changes: Vec<&mut NodeChange>,
    conflicts: Vec<&mut NodeChange>,
) -> Result<(), MergeError> {
    let deletes_a_directory_or_link = changes.iter().chain(&conflicts).any(|change| {
        change.action == FileAction::Delete
            && (change.from.flags.is_directory() || change.from.is_link())
    });
    let answering = if deletes_a_directory_or_link {
        // A deleted link's mount is checked against what the merge writes there.
        let link_deletes = crate::fs::realize::IncomingChanges::new(Arc::new(
            changes
                .iter()
                .chain(&conflicts)
                .filter(|change| change.action == FileAction::Delete && change.from.is_link())
                .map(|change| (**change).clone())
                .collect(),
        ));
        let writes_below_a_link_delete = |change: &&&mut NodeChange| {
            change.action != FileAction::Delete
                && link_deletes.link_delete_above(change.path()).is_some()
        };
        changes
            .iter()
            .filter(|change| {
                change.move_source().is_some()
                    || (change.action == FileAction::Delete && change.from.is_link())
                    || writes_below_a_link_delete(change)
            })
            .chain(conflicts.iter().filter(writes_below_a_link_delete))
            .map(|change| (**change).clone())
            .collect()
    } else {
        Vec::new()
    };
    let replacing: Vec<NodeChange> = changes
        .iter()
        .chain(&conflicts)
        .filter(|change| crate::fs::realize::replaces_mount(change))
        .map(|change| (**change).clone())
        .collect();
    let incoming = Arc::new(crate::fs::realize::IncomingChanges::new(Arc::new(
        answering,
    )));
    verify_changes_against_filesystem(operation, repository, current, changes, &incoming).await?;
    verify_changes_against_filesystem(operation, repository, current, conflicts, &incoming).await?;
    let resumed = resumed.map(|state| NodeMapping::root(current.repository.clone(), state.clone()));
    crate::fs::realize::verify_merge_mounts(
        operation,
        current,
        resumed.as_ref(),
        &replacing,
        &incoming,
    )
    .await
    .forward::<MergeError>("verifying the mounts of the links the merge takes away")?;
    lore_debug!("File system verification complete");
    Ok(())
}

/// Verify one set of changes, reporting the first failure once every task in flight has
/// drained: a task is reading the working copy and has to finish reading it.
///
/// What the verify settles on a change is carried back onto it, since the merge realizes every
/// change it verified rather than the ones the working copy still needs.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn verify_changes_against_filesystem<'a>(
    operation: &'a Arc<InstanceReadOperationImpl>,
    repository: &'a Arc<RepositoryContext>,
    current: &'a NodeMapping,
    mut changes: Vec<&'a mut NodeChange>,
    incoming: &'a Arc<crate::fs::realize::IncomingChanges>,
) -> impl Future<Output = Result<(), MergeError>> + 'a {
    fn collect(
        joined: Result<Result<(usize, change::Flags), MergeError>, tokio::task::JoinError>,
        changes: &mut [&mut NodeChange],
        failure: &mut Option<MergeError>,
    ) {
        let result = joined
            .map_err(|e| MergeError::internal_with_context(e, "task failure"))
            .and_then(|result| result);
        match result {
            Ok((index, flags)) => changes[index].flags = flags,
            Err(err) => *failure = failure.take().or(Some(err)),
        }
    }

    async move {
        let stats = Arc::new(sync::SyncVerifyStats::default());
        let mut tasks = JoinSet::new();
        let mut failure = None;
        for index in 0..changes.len() {
            let change = changes[index].clone();
            lore_spawn!(tasks, {
                let stats = stats.clone();
                let repository = repository.clone();
                let operation = operation.clone();
                let current = current.clone();
                let incoming = incoming.clone();
                async move {
                    let mut change = change;
                    let forward_changes = false;
                    let realizes_every_change = true;
                    let no_force_hash_check = false;
                    crate::fs::realize::verify_filesystem(
                        &mut change,
                        repository,
                        operation,
                        current,
                        forward_changes,
                        realizes_every_change,
                        no_force_hash_check,
                        stats,
                        FilterMode::Full,
                        &incoming,
                    )
                    .await
                    .forward::<MergeError>("verifying filesystem for change")?;

                    Ok((index, change.flags))
                }
            });
            while tasks.len() > MAX_CONCURRENT_TREE_TASKS
                && let Some(joined) = tasks.join_next().await
            {
                collect(joined, &mut changes, &mut failure);
            }
        }
        while let Some(joined) = tasks.join_next().await {
            collect(joined, &mut changes, &mut failure);
        }
        match failure {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// [`copy_diff_grafts`] for a merge that stages them, which it reports.
async fn apply_diff_grafts(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    grafts: &[NodeChange],
) -> Result<CopiedFiles, MergeError> {
    let (copied, touched) = copy_diff_grafts(repository, state_staged, grafts).await?;
    if !grafts.is_empty() {
        let grafts = grafts.len();
        lore_info!("Grafted {grafts} out-of-view subtrees, {touched} nodes touched");
    }
    Ok(copied)
}

/// Copy the subtrees the target branch never touched into the staged tree.
///
/// Node operations only, the filter playing no part, and the subtrees sit at disjoint paths
/// so they need no ordering between them. A graft inside a directory marked dirty as moved stages
/// the directory's whole move, as staging inside it does. Answers the files copied whose
/// dependencies are to be merged ([`merge_file_metadata`]), and how many nodes it touched.
async fn copy_diff_grafts(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    grafts: &[NodeChange],
) -> Result<(CopiedFiles, usize), MergeError> {
    if grafts.is_empty() {
        return Ok(Default::default());
    }

    let graft_repository = repository.to_full_tree_context();
    let mut graft_tasks = JoinSet::new();
    for graft in grafts.iter() {
        let graft_repository = graft_repository.clone();
        let state_staged = state_staged.clone();
        let graft = graft.clone();
        lore_spawn!(graft_tasks, async move {
            apply_graft_copy(graft_repository, state_staged, &graft).await
        });
    }

    let mut adopted_nodes = 0usize;
    let mut copied = CopiedFiles::default();
    let mut graft_failure = None;
    while let Some(joined) = graft_tasks.join_next().await {
        match joined
            .internal("Graft task failed")
            .map_err(MergeError::from)
        {
            Ok(Ok((nodes, files))) => {
                adopted_nodes += nodes;
                copied.extend(files);
            }
            Ok(Err(err)) | Err(err) => graft_failure = graft_failure.or(Some(err)),
        }
    }
    let drained = if state_staged.holds_promoted_moves() {
        Box::pin(crate::file::stage::stage_promoted_moves_of_call(
            repository,
            state_staged,
            None,
        ))
        .await
        .forward::<MergeError>("staging the moves of directories the grafts are in")
        .map(drop)
    } else {
        Ok(())
    };
    if let Some(err) = graft_failure {
        return Err(err);
    }
    drained?;

    Ok((copied, adopted_nodes))
}

/// Write each conflicting path back to the version the merge started from, which is what
/// leaves the three sides in place for the three-way merge that follows.
async fn restart_reset_conflicts(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: &Arc<RepositoryContext>,
    conflicts: &[(NodeChange, NodeChange)],
    dry_run: bool,
) -> Result<(), MergeError> {
    if conflicts.is_empty() {
        return Ok(());
    }

    let changes = conflicts.iter().map(|tuple| tuple.1.clone()).collect();
    crate::fs::realize::realize_changes(
        repository.clone(),
        operation.clone(),
        Arc::new(changes),
        &[],
        None, /* No subtrees */
        None,
        dry_run,
        None, /* Not a merge */
        Some(&crate::fs::realize::EmptiedDirectories::Excluded),
        false,
        Arc::new(sync::SyncRealizeStats::default()),
    )
    .await
    .forward::<MergeError>("realizing reset changes")
}

/// What realizing a diff writes with: the target's tree the diff applies to and the staged tree
/// it records into.
struct RealizeDiff<'a> {
    operation: &'a Arc<InstanceWriteOperationImpl>,
    repository: &'a Arc<RepositoryContext>,
    state_staged: &'a Arc<State>,
    state_to: &'a Arc<State>,
    /// The staged state of the merge this one resumes.
    resumed: Option<&'a Arc<State>>,
    changes: &'a Arc<Vec<NodeChange>>,
    conflicts: &'a Arc<Vec<(NodeChange, NodeChange)>>,
    merge_type: MergeType,
    stats: &'a Arc<sync::SyncRealizeStats>,
    /// Record the changes in the staged tree without writing the working tree, which a dry
    /// run asks for and a linked context requires.
    skip_filesystem: bool,
}

/// Write the diff over the working tree, non-conflicting changes first so a conflict's
/// siblings land beside content already in place.
///
/// The times the writes land with are dropped: a merge leaves a staged tree rather than the
/// current revision, so nothing they would vouch for holds yet.
async fn realize_diff_over_filesystem(args: RealizeDiff<'_>) -> Result<(), MergeError> {
    crate::fs::realize::realize_changes(
        args.repository.clone(),
        args.operation.clone(),
        args.changes.clone(),
        &[],
        None, /* No subtrees */
        Some(args.state_staged.clone()),
        args.skip_filesystem,
        // The merge applies to the target.
        Some(crate::fs::realize::MergeCurrent {
            state: args.state_to.clone(),
            staged: args.resumed.cloned(),
        }),
        Some(&crate::fs::realize::EmptiedDirectories::Excluded),
        false,
        args.stats.clone(),
    )
    .await
    .forward::<MergeError>("realizing non-conflict changes")?;
    lore_debug!("Realized non-conflict changes");

    crate::fs::realize::realize_conflicts(
        args.repository.clone(),
        args.operation.clone(),
        Some(args.state_staged.clone()),
        args.conflicts.clone(),
        args.skip_filesystem,
        args.stats.clone(),
        args.merge_type,
    )
    .await
    .forward::<MergeError>("realizing conflict changes")?;
    lore_debug!("Realized conflict changes");

    args.operation.take_modified_times().discard();
    Ok(())
}

/// A diff sorted and narrowed to what applying it to one repository writes.
struct PreparedDiff {
    base: Hash,
    source: Hash,
    target: Hash,
    changes: Vec<NodeChange>,
    conflicts: Vec<(NodeChange, NodeChange)>,
    /// Subtrees the target branch never touched. Nothing inside one needs a three-way merge,
    /// so it skips per-file verify and realize.
    grafts: Vec<NodeChange>,
    /// Whether the diff changes a linked repository, which is left to that repository's merge.
    changes_links: bool,
    /// The folders whose changes the merge carries into the link that replaced them.
    carried_folders: Vec<CarriedFolder>,
}

impl PreparedDiff {
    /// Whether applying the diff changes nothing: the target holds every change of the source.
    fn is_empty(&self) -> bool {
        self.changes.is_empty()
            && self.conflicts.is_empty()
            && self.grafts.is_empty()
            && self.carried_folders.is_empty()
            && !self.changes_links
    }
}

/// Whether `side` of a change is a link to a repository the caller cannot read.
fn unread_link(repository: &RepositoryContext, side: &NodeChangeState) -> bool {
    side.is_link() && !link::can_read(repository, side.address.context.into())
}

/// Whether `change` moves the pin of a link to a repository the caller cannot read, in place,
/// which the diff reports at the link node where it cannot read the linked changes.
fn repins_unread_link(repository: &RepositoryContext, change: &NodeChange) -> bool {
    change.from.is_link()
        && change.relocated_from().is_none()
        && change.from.address.context == change.to.address.context
        && unread_link(repository, &change.to)
}

/// Whether `change` removes or replaces a link to a repository the caller cannot read.
fn removes_unread_link(repository: &RepositoryContext, change: &NodeChange) -> bool {
    unread_link(repository, &change.from) && !change.to.is_link()
}

/// Leaves the pin moves of links to repositories the caller cannot read out of a diff's `changes`
/// and `conflicts`, to the merge's pass over the link rows, which settles them without reading the
/// linked changes, and returns whether it left any out. Refuses where one side removes such a link
/// the other moved.
#[lore_macro::test_pub]
fn leave_unread_repins_to_rows(
    repository: &RepositoryContext,
    changes: &mut Vec<NodeChange>,
    conflicts: &mut Vec<(NodeChange, NodeChange)>,
) -> Result<bool, MergeError> {
    let repins = |change: &NodeChange| repins_unread_link(repository, change);
    let removes = |change: &NodeChange| removes_unread_link(repository, change);
    if conflicts
        .iter()
        .any(|(from, to)| (repins(from) && removes(to)) || (removes(from) && repins(to)))
    {
        return link::refuse_unread_merge()
            .forward::<MergeError>("merging a link removed on one side and moved on the other");
    }
    let (changed, conflicted) = (changes.len(), conflicts.len());
    changes.retain(|change| !repins(change));
    conflicts.retain(|(from, to)| !(repins(from) && repins(to)));
    Ok(changes.len() != changed || conflicts.len() != conflicted)
}

/// Refuses where a conflict sets a link against a node of another kind, or against a link to
/// another repository, and the caller cannot read a repository linked there. Pin moves of one
/// repository are left to the merge's pass over the link rows.
async fn refuse_unread_mount_conflicts(
    repository: &RepositoryContext,
    conflicts: &[(NodeChange, NodeChange)],
) -> Result<(), MergeError> {
    let mut checked = HashSet::new();
    let links: Vec<_> = conflicts
        .iter()
        .filter(|(from, to)| {
            !(from.to.is_link()
                && to.to.is_link()
                && from.to.address.context == to.to.address.context)
        })
        .flat_map(|(from, to)| [&from.to, &to.to])
        .filter(|side| side.is_link() && checked.insert(side.address.context))
        .map(|side| {
            link::require_readable(
                repository,
                (side.address.context.into(), side.address.hash),
                side.mapping.path.as_str(),
            )
        })
        .collect();
    link::try_join_links(links)
        .await
        .forward::<MergeError>("merging a link against another node at its mount")?;
    Ok(())
}

/// `diff` sorted, without what applying it to `repository` leaves to another repository, and
/// with its grafts set apart.
fn prepare_diff(repository: &RepositoryContext, mut diff: DiffResult) -> PreparedDiff {
    lore_debug!(
        "Branch diff found {} changes and {} conflicts",
        diff.changes.len(),
        diff.conflicts.len()
    );

    change::sort_by_path(&mut diff.changes);
    change::sort_conflict_by_path(&mut diff.conflicts);

    // Changes inside a link whose pin differs are left to the linked repository's own merge.
    let (changes, conflicts) = (diff.changes.len(), diff.conflicts.len());
    diff.changes.retain(|c| c.belongs_to(repository.id));
    diff.conflicts
        .retain(|(from, to)| from.belongs_to(repository.id) && to.belongs_to(repository.id));
    let changes_links = diff.changes.len() != changes || diff.conflicts.len() != conflicts;

    let grafts: Vec<NodeChange> = diff
        .changes
        .extract_if(.., |change| change.action == FileAction::Graft)
        .collect();

    PreparedDiff {
        base: diff.base,
        source: diff.source,
        target: diff.target,
        changes: diff.changes,
        conflicts: diff.conflicts,
        grafts,
        changes_links,
        carried_folders: diff.carried_folders,
    }
}

/// `current` is the revision the diff applies to, at the path the working tree holds it.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn apply_diff<'a>(
    repository: Arc<RepositoryContext>,
    token: &'a RepositoryWriteToken,
    diff: DiffResult,
    current: NodeMapping,
    merge_type: MergeType,
    reverse_parents: bool,
    target_branch: BranchId,
    inherit: &'a MetadataInherit,
) -> impl Future<Output = Result<ApplyDiffResults, MergeError>> + 'a {
    let linked: Vec<RelativePath> = diff
        .changes
        .iter()
        .chain(diff.conflicts.iter().flat_map(|(from, to)| [from, to]))
        .filter(|change| !change.belongs_to(repository.id))
        .map(|change| change.path().clone())
        .collect();
    let diff = prepare_diff(&repository, diff);
    async move {
        if !linked.is_empty() {
            Box::pin(leave_linked_changes(
                &repository,
                &current.state,
                merge_type,
                &linked,
                &diff,
            ))
            .await?;
        }
        apply_prepared_diff(
            repository,
            token,
            diff,
            Some(current),
            None,
            merge_type,
            reverse_parents,
            target_branch,
            inherit,
            &MetadataEntries::default(),
        )
        .await
    }
}

/// Warns once per link of `state` that a cherry-pick or revert leaves the changes at `linked`,
/// paths below its mounts, which only the linked repository applies, and refuses one that changes
/// nothing else.
async fn leave_linked_changes(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    merge_type: MergeType,
    linked: &[RelativePath],
    diff: &PreparedDiff,
) -> Result<(), MergeError> {
    let operation = if merge_type == MergeType::Revert {
        "revert"
    } else {
        "cherry-pick"
    };
    if diff.changes.is_empty() && diff.conflicts.is_empty() && diff.grafts.is_empty() {
        return Err(NotSupported {
            operation: format!(
                "a {operation} of a revision that changes only content inside links"
            ),
        }
        .into());
    }
    let mounts =
        state::collect_link_mounts_below(state, repository, ROOT_NODE, &RelativePath::new())
            .await
            .forward::<MergeError>("reading the link mounts")?;
    for mount in mounts.iter().filter(|mount| {
        linked
            .iter()
            .any(|path| mount.mount_path.covers_ignore_case(path))
    }) {
        lore_warn!(
            "{}: the {operation} applies none of the revision's changes inside this link",
            mount.mount_path
        );
    }
    Ok(())
}

/// [`apply_diff`] for a prepared diff. `current` is `None` where the working tree does not hold
/// the revision the diff applies to, which leaves it unchecked. `resumed` is the staged state of
/// the merge it resumes.
#[allow(clippy::too_many_arguments)]
async fn apply_prepared_diff(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    diff: PreparedDiff,
    current: Option<NodeMapping>,
    resumed: Option<Arc<State>>,
    merge_type: MergeType,
    reverse_parents: bool,
    target_branch: BranchId,
    inherit: &MetadataInherit,
    entries: &MetadataEntries,
) -> Result<ApplyDiffResults, MergeError> {
    let PreparedDiff {
        base,
        source,
        target,
        mut changes,
        mut conflicts,
        grafts,
        carried_folders,
        ..
    } = diff;
    // A branch merge carries these before it applies the diff. Dropped here, they aren't held
    // across the awaits below.
    drop(carried_folders);

    let state_from = state::State::deserialize(repository.clone(), source)
        .await
        .forward::<MergeError>("deserializing diff source state")?;
    let state_to = state::State::deserialize(repository.clone(), target)
        .await
        .forward::<MergeError>("deserializing diff target state")?;

    // Prepare the merged staged state
    let state_staged = state::State::deserialize(repository.clone(), target)
        .await
        .forward::<MergeError>("deserializing target state for staging")?;

    // When applying a diff to a linked repository context, skip filesystem
    // realization. The link's repository context shares `path` with the parent,
    // and the diff paths are link-root-relative ("feature-only.txt") rather
    // than parent-relative ("linked/repo/feature-only.txt"). Realizing those
    // paths against the parent path would leak link files into the parent
    // working tree. The actual on-disk realization for the link happens in
    // `stage_link_pin` -> `realize_link_pin_change`, which remaps paths to the
    // mount point before writing.
    let skip_filesystem = repository.is_link();

    let stats = Arc::new(sync::SyncRealizeStats::default());
    let dry_run = execution_context().globals().dry_run();

    // One operation covers the whole diff: every path it verifies and realizes is in the
    // same filesystem, and one opened per change would freeze and thaw it once per file.
    let (changes, conflicts, grafted) =
        with_write_operation(&repository, token, async |operation| {
            if let Some(current) = &current {
                verify_diff_against_filesystem(
                    operation.read_operation(),
                    &repository,
                    current,
                    resumed.as_ref(),
                    &mut changes,
                    &mut conflicts,
                )
                .await?;
            }
            let changes = Arc::new(changes);
            let conflicts = Arc::new(conflicts);
            let grafted = apply_diff_grafts(&repository, &state_staged, &grafts).await?;
            let state_current = current.as_ref().map_or(&state_to, |current| &current.state);
            link::check_incoming_mount_overlaps(repository.clone(), state_current, &changes)
                .await
                .forward::<MergeError>("checking incoming link source paths")?;
            if conflicts.is_empty() {
                let trees = MergeTrees {
                    base,
                    source: &state_from,
                    target,
                    target_tree: Some(&state_to),
                    staged: &state_to,
                };
                let merged = (&changes, &*grafts, &grafted);
                check_dependencies_readable(&repository, trees, merged).await?;
            }
            realize_diff_over_filesystem(RealizeDiff {
                operation: &operation,
                repository: &repository,
                state_staged: &state_staged,
                state_to: &state_to,
                resumed: resumed.as_ref(),
                changes: &changes,
                conflicts: &conflicts,
                merge_type,
                stats: &stats,
                skip_filesystem: dry_run || skip_filesystem,
            })
            .await?;

            Ok::<_, MergeError>((changes, conflicts, grafted))
        })
        .await?;

    stats.send_progress();
    merge_file_metadata(
        &repository,
        MergedChanges {
            base,
            target: &state_to,
            changes,
            settled: &[],
            conflicts: &conflicts,
            grafted,
        },
        &state_from,
        &state_staged,
    )
    .await?;

    // Serialize as staged state with merged parents, staged states have revision 0
    state_staged.set_revision_number(0);

    {
        let (parent_self, parent_other) = if reverse_parents {
            (state_from.revision(), state_to.revision())
        } else {
            (state_to.revision(), state_from.revision())
        };
        match merge_type {
            MergeType::None => Err(MergeError::internal("Invalid merge type"))?,
            MergeType::BranchMerge => {
                state_staged.set_parent_self(parent_self);
                state_staged.set_parent_other(parent_other);

                let metadata = branch_merge_metadata(
                    &repository,
                    (state_from.metadata_hash(), target_branch),
                    &execution_context().user_id().await,
                    inherit,
                    entries,
                )
                .await?;
                state_staged.set_metadata_hash(
                    metadata
                        .serialize(repository.clone())
                        .await
                        .forward::<MergeError>("serializing metadata")?,
                );
            }
            MergeType::CherryPick | MergeType::Revert => {
                state_staged.set_parent_self(parent_self);
                state_staged.set_parent_other(Hash::default());

                let source = state_from.metadata_hash();
                let taken = taken_revision(merge_type, (parent_other, base));
                let metadata = taken_metadata(&repository, source, inherit, taken).await?;
                state_staged.set_metadata_hash(
                    metadata
                        .serialize(repository.clone())
                        .await
                        .forward::<MergeError>("serializing metadata")?,
                );
                if merge_type == MergeType::Revert {
                    state_staged.set_revert();
                } else {
                    state_staged.set_cherry_pick();
                }
            }
        }
    }

    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing staged state")?;

    if !dry_run {
        crate::instance::store_staged_anchor(&repository, signature)
            .await
            .forward::<MergeError>("storing staged anchor")?;
    }

    Ok(ApplyDiffResults {
        signature,
        conflicts,
        state_staged,
        stats,
    })
}

pub fn get_merge_type(state: &State) -> MergeType {
    if state.is_cherry_pick() {
        MergeType::CherryPick
    } else if state.is_revert() {
        MergeType::Revert
    } else if state.is_merge() || !state.link_merge_hash().is_zero() {
        MergeType::BranchMerge
    } else {
        MergeType::None
    }
}

// Validates that the current merge type matches the specified merge type.
// If `state` is `None`, the staged state will be retrieved from the repository.
pub async fn validate_merge_type(
    repository: Arc<RepositoryContext>,
    state: impl Into<Option<Arc<State>>>,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    let state = state.into();
    let state = if let Some(s) = state {
        s
    } else {
        let (current_revision, _current_branch) = crate::instance::load_current_anchor(&repository)
            .await
            .forward::<MergeError>("loading current anchor")?;

        let staged_revision = crate::instance::load_staged_revision(&repository)
            .await
            .ok()
            .flatten()
            .unwrap_or(current_revision);

        State::deserialize_staged(repository.clone(), staged_revision, current_revision)
            .await
            .forward::<MergeError>("deserializing staged state")?
    };

    let current_merge_type = get_merge_type(&state);
    if current_merge_type == merge_type {
        Ok(())
    } else if matches!(current_merge_type, MergeType::None) {
        Err(MergeError::internal("No merge is in progress"))
    } else {
        Err(MergeError::internal("Invalid merge type"))
    }
}

/// Refuse the merge if `state_staged` holds actually-staged nodes (same
/// guarantee as before dirty tracking existed). Otherwise snapshot any
/// dirty-only paths into the `merge_carry` blob so they can be re-applied
/// against the eventual merge commit. The merge proceeds with a clean
/// staged state — the carry restores tracking once `commit` finishes.
///
/// `source_revision` is the revision the merge / cherry-pick / revert
/// will record as `parent_other`. `take_matching` does an
/// order-insensitive comparison so any equivalent revision pair matches
/// at commit time.
///
/// Where it stores a carry, it checks for a cancel just before.
pub(crate) async fn check_and_capture_dirty_for_merge(
    repository: Arc<RepositoryContext>,
    state_staged_opt: Option<&Arc<State>>,
    source_revision: Hash,
    current_revision: Hash,
) -> Result<(), MergeError> {
    let Some(state_staged) = state_staged_opt else {
        return Ok(());
    };

    let has_staged = state_staged
        .node_has_staged_children(repository.clone(), crate::node::ROOT_NODE)
        .await
        .forward::<MergeError>("checking staged nodes")?;
    if has_staged {
        return Err(MergeError::internal("Cannot merge with staged state"));
    }

    let mut paths: Vec<RelativePath> = Vec::new();
    crate::state::collect_dirty_paths(
        state_staged.clone(),
        repository.clone(),
        crate::node::ROOT_NODE,
        RelativePathBuf::new(),
        &mut paths,
    )
    .await
    .forward::<MergeError>("collecting dirty paths from staged state")?;

    if paths.is_empty() {
        return Ok(());
    }

    check_cancelled()?;
    crate::merge_carry::store(repository, current_revision, source_revision, &paths)
        .await
        .forward::<MergeError>("storing merge dirty-tracking carry")?;
    Ok(())
}

/// Fails where the staged state holds a merge, cherry-pick or revert in progress.
pub async fn validate_merge_in_progress(
    repository: Arc<RepositoryContext>,
) -> Result<(), MergeError> {
    if let Ok(staged_revision) = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten()
        .ok_or("no staged revision")
        && !staged_revision.is_zero()
        && let Ok(state_staged) = State::deserialize(repository.clone(), staged_revision).await
        && state_staged.is_merge_or_cherry_pick_or_revert()
    {
        return Err(MergeError::internal("A merge is already in progress"));
    }
    Ok(())
}

/// Emits conflict file events for conflicts that were not auto-resolved.
pub async fn emit_conflict_events(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    conflicts: &[(change::NodeChange, change::NodeChange)],
    merge_type: MergeType,
) {
    for conflict in conflicts.iter() {
        if let Ok(node) = state_staged
            .find_node(repository.clone(), conflict.0.path().as_str())
            .await
            && (!node.is_staged_merge_conflict() || node.is_staged_merge_resolved())
        {
            // The file was auto resolved
            continue;
        }

        match merge_type {
            MergeType::CherryPick => {
                event::LoreEvent::CherryPickConflictFile(
                    crate::revision::cherry_pick::LoreCherryPickConflictFileEventData {
                        path: conflict.0.path().clone().into(),
                    },
                )
                .send();
            }
            MergeType::BranchMerge => report_conflict_file(conflict.0.path().as_str()),
            MergeType::Revert => {
                event::LoreEvent::RevertConflictFile(LoreRevertConflictFileEventData {
                    path: conflict.0.path().clone().into(),
                })
                .send();
            }
            MergeType::None => {}
        }
    }
}

/// The node a link to `link_repository` mounted before the merge, for an abort to return it to
/// with its pin, or `None` for a link the merge brings in.
///
/// The merge may have remounted the link onto a subtree the pin it returns to does not hold.
async fn pre_merge_mount(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    link_path: &str,
    link_repository: RepositoryId,
) -> Result<Option<NodeID>, MergeError> {
    Ok(
        link::link_node_to(state_current, repository, link_path, link_repository)
            .await
            .forward_with::<MergeError, _>(|| format!("resolving link {link_path}"))?
            .map(|(_, node)| node.child),
    )
}

/// A link a merge changes, in the repository holding it.
struct HeldLink {
    /// The link's path in the repository holding it.
    link_path: RelativePath,
    /// Where the working tree materializes the link.
    mount: RelativePath,
    link_node: Node,
    link_context: Arc<RepositoryContext>,
    link_reference: state::LinkReference,
}

/// The link at `mount`, its path in the working tree, in `chain`'s innermost repository, which
/// holds it.
async fn held_link(
    chain: &link::ResolvedLinkChain,
    mount: RelativePath,
) -> Result<HeldLink, link::LinkError> {
    let (local_node, link_node) = chain.innermost_link(&mount).await?;
    let NodeMapping {
        repository, state, ..
    } = &chain.innermost;
    let link_context = repository
        .to_link_context(link_node.address.context.into())
        .await;
    let (link_reference, link_path) = tokio::try_join!(
        state.link_find(repository.clone(), link_context.id, local_node),
        state.node_path_below(repository.clone(), local_node, ROOT_NODE),
    )
    .forward::<link::LinkError>("Failed to find link")?;
    let link_path = link_path.ok_or_else(|| link::LinkError::internal("Failed to find link"))?;
    Ok(HeldLink {
        link_path,
        mount,
        link_node,
        link_context,
        link_reference,
    })
}

/// Resolve every `LinkMergeEntry` in `state_staged` to the data both abort
/// variants need: link path, mount `RelativePath`, link node, link context,
/// and the (current/merged) link reference. Used by `branch_merge_abort` and
/// `merge_abort_ignore_links` so the per-entry resolution lives in one place.
async fn resolve_abort_entries(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    entries: &[LinkMergeEntry],
) -> Result<Vec<HeldLink>, MergeError> {
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        let link_path = state_staged
            .node_path_below(repository.clone(), entry.local_node, ROOT_NODE)
            .await
            .forward::<MergeError>("resolving link node path")?
            .ok_or_else(|| MergeError::internal("resolving link node path"))?;
        let link::ResolvedLink {
            link_node,
            link_context,
            link_reference,
            ..
        } = link::resolve_link_at_path(state_staged, repository.clone(), link_path.as_str())
            .await
            .forward_with::<MergeError, _>(|| format!("link not found: {link_path}"))?;
        resolved.push(HeldLink {
            mount: link_path.clone(),
            link_path,
            link_node,
            link_context,
            link_reference,
        });
    }
    Ok(resolved)
}

/// The revision the merge of `entry`'s link produced, which a resolve of a divergent row on that
/// link moves the row off, where the conflict row keeps it.
fn merged_pin(entries: &[LinkMergeEntry], entry: &LinkMergeEntry, current: Hash) -> Hash {
    entries
        .iter()
        .find(|other| other.is_conflict() && other.local_node == entry.local_node)
        .map_or(current, |conflict| conflict.target.signature)
}

/// Rolls the merge of `link` back to `entry`'s base, the row it held before the merge, mounting
/// `mount_source`, and restores the files it holds in conflict
/// ([`restore_rolled_back_conflicts`]).
async fn roll_back_link_merge(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_staged: &Arc<State>,
    link: &HeldLink,
    entry: &LinkMergeEntry,
    merged: Hash,
    mount_source: link::LinkMountSource,
) -> Result<(), MergeError> {
    let staged_node = link::stage_link_row(
        repository.clone(),
        state_staged,
        &link.link_context,
        link.link_path.as_str(),
        link.link_node,
        &link.link_reference,
        &entry.base,
        mount_source,
        link::LinkPinWrite::WorkingTree(token),
    )
    .await
    .forward_with::<MergeError, _>(|| format!("staging link pin for {}", link.link_path))?;
    restore_rolled_back_conflicts(
        repository,
        token,
        (repository, state_staged),
        link,
        entry,
        merged,
        staged_node,
    )
    .await
}

/// Restores in the working tree of `repository`, the instance's repository, from `entry`'s base
/// each file that `merged`, the revision `link`'s own merge produced, holds in conflict, once
/// `staged_node`, the link's node in `holder`'s state, is rolled back to that base.
///
/// The rollback's state diff leaves conflict markers, sidecars and the side a resolve kept on disk.
async fn restore_rolled_back_conflicts(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    (holder, holder_state): (&Arc<RepositoryContext>, &Arc<State>),
    link: &HeldLink,
    entry: &LinkMergeEntry,
    merged: Hash,
    staged_node: NodeID,
) -> Result<(), MergeError> {
    // A divergent row alone merged nothing inside the link.
    if entry.is_conflict() {
        return Ok(());
    }
    let (merged_link_state, base_link_state, staged_link_node) = tokio::try_join!(
        state::State::deserialize(link.link_context.clone(), merged),
        state::State::deserialize(link.link_context.clone(), entry.base.signature),
        holder_state.node(holder.clone(), staged_node),
    )
    .forward::<MergeError>("reading the rolled-back link")?;
    restore_conflicted_paths(
        repository,
        token,
        &link.link_context,
        &link.mount,
        (merged_link_state, link.link_node.child),
        (base_link_state, staged_link_node.child),
    )
    .await
    .forward_with::<MergeError, _>(|| format!("restoring link paths for {}", link.link_path))
}

/// Adds to `state`'s link merge state the rollback row of `link`, unless it holds one already, which
/// an earlier merge recorded before it changed the link.
async fn add_rollback_row(
    repository: &Arc<RepositoryContext>,
    state: &State,
    link: state::LinkReference,
) -> Result<(), MergeError> {
    let mut rows = state
        .deserialize_link_merge_state(repository.clone())
        .await
        .forward::<MergeError>("deserializing link merge state")?;
    if rows
        .iter()
        .any(|row| !row.is_conflict() && row.local_node == link.local_node)
    {
        return Ok(());
    }
    rows.push(LinkMergeEntry::rollback(link));
    state
        .serialize_link_merge_state(repository.clone(), &rows)
        .await
        .forward::<MergeError>("serializing link merge state")
        .map(drop)
}

/// Restores from `base`, the side a link's merge is rolled back to, each file a conflict marks in
/// `merged`, the side the merge staged, at `mount`, and does the same in each link nested in it
/// that the merge merged. Each side is a state of the linked repository, with its node mounted.
async fn restore_conflicted_paths(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link_context: &Arc<RepositoryContext>,
    mount: &RelativePath,
    (merged, merged_node): (Arc<State>, NodeID),
    (base, base_node): (Arc<State>, NodeID),
) -> Result<(), MergeError> {
    let conflicted = stage::collect_merge_paths(
        link_context.clone(),
        merged.clone(),
        merged_node,
        RelativePath::new(),
        CONFLICTS,
        None,
    )
    .await
    .forward::<MergeError>("collecting the link's conflicted paths")?
    .files;
    link::restore_link_paths_from_state(
        repository.clone(),
        token,
        link_context.clone(),
        mount.clone(),
        base.clone(),
        base_node,
        &conflicted,
    )
    .await
    .forward::<MergeError>("restoring the link's conflicted paths")?;

    let nested_links = merged_link_rows(link_context, &merged, merged_node, mount)
        .await?
        .nested;
    if nested_links.is_empty() {
        return Ok(());
    }
    let base_links = base
        .link_list(link_context.clone())
        .await
        .forward::<MergeError>("listing the rolled-back link's links")?;
    for nested in nested_links {
        // The rollback removes a link the merge brought in, with all it holds.
        if !base_links
            .iter()
            .any(|row| row.registers(nested.base.repository, nested.local_node))
        {
            continue;
        }
        let (nested_base, base_link_node, nested_merged) = tokio::try_join!(
            state::State::deserialize(nested.link_context.clone(), nested.base.signature),
            base.node(link_context.clone(), nested.local_node),
            nested.merged(),
        )
        .forward::<MergeError>("reading the rolled-back nested link")?;
        Box::pin(restore_conflicted_paths(
            repository,
            token,
            &nested.link_context,
            &nested.mount,
            (nested_merged, nested.node),
            (nested_base, base_link_node.child),
        ))
        .await?;
    }
    Ok(())
}

/// Aborts the merge in progress, of `link` alone, of the instance's repository alone where
/// `ignore_links` is set, or of every link and the repository.
///
/// A cancel of the call stops it in its reads and at one check just before its first write; from
/// there to the end, which the files and links the merge changed bound, it takes no cancel.
pub async fn branch_merge_abort(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link: Option<String>,
    ignore_links: bool,
) -> Result<(), MergeError> {
    // `--link` and `--ignore-links` are mutually exclusive at the CLI layer.
    // If both arrive together (e.g. via a non-CLI caller), `ignore_links`
    // wins because it's the more conservative scope (parent only) and matches
    // how `merge_start` resolves the same combo.
    if ignore_links {
        return merge_abort_ignore_links(repository, token).await;
    }

    if let Some(link_path) = link {
        let link_path = RelativePath::from_str(&link_path)
            .internal_with(|| format!("link abort: {link_path}"))?;
        return merge_abort_link(repository, token, link_path, true).await;
    }

    let staged_revision = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten();

    let _rolling_back;
    if let Some(staged_rev) = staged_revision {
        let state_staged = State::deserialize(repository.clone(), staged_rev)
            .await
            .forward::<MergeError>("deserializing staged state")?;

        let entries = state_staged
            .deserialize_link_merge_state(repository.clone())
            .await
            .forward::<MergeError>("deserializing link merge state")?;
        let resolved = resolve_abort_entries(&repository, &state_staged, &entries).await?;
        let (current_revision, _) = crate::instance::load_current_anchor(&repository)
            .await
            .forward::<MergeError>("loading current anchor")?;
        let state_current = State::deserialize(repository.clone(), current_revision)
            .await
            .forward::<MergeError>("deserializing current state")?;

        // A merge of links alone, which the repository's own merge would have made a second
        // parent of, leaves the repository's own staged changes as they were: each link's merge
        // is aborted on its own. A row of a link both sides moved, which a merge of every link
        // records, goes through the repository's abort.
        if !entries.is_empty()
            && get_merge_type(&state_staged) == MergeType::BranchMerge
            && state_staged.parent_other().is_zero()
            && entries.iter().all(|entry| !entry.is_conflict())
        {
            check_cancelled()?;
            let _aborting = no_cancel();
            event::LoreEvent::BranchMergeAbortBegin(LoreBranchMergeAbortBeginEventData {
                state_staged_revision: state_staged.revision(),
                state_current_revision: state_current.revision(),
            })
            .send();
            for link in &resolved {
                Box::pin(merge_abort_link(
                    repository.clone(),
                    token,
                    link.mount.clone(),
                    false,
                ))
                .await?;
            }
            event::LoreEvent::BranchMergeAbortEnd(LoreBranchMergeAbortEndEventData::default())
                .send();
            return Ok(());
        }

        // Walk entries in reverse to undo link merges. After each entry is
        // restored, write the shrunken `LinkMergeState` to the parent staged
        // state and re-anchor — so a mid-walk failure leaves a consistent
        // on-disk state that re-running `merge abort` can pick up from.
        // Without incremental clears, a retry would restore already-restored
        // entries again and the entries would hang around in `LinkMergeState`
        // forever.
        _rolling_back = if entries.is_empty() {
            None
        } else {
            check_cancelled()?;
            Some(no_cancel())
        };
        for (i, (entry, r)) in entries.iter().zip(resolved.iter()).rev().enumerate() {
            // The main repository's abort removes a link the merge brings in.
            let Some(pre_merge_root) = pre_merge_mount(
                &repository,
                &state_current,
                r.link_path.as_str(),
                r.link_context.id,
            )
            .await?
            else {
                continue;
            };
            // A link merged in its own right holds a rollback row too, which restores the row it
            // held before that merge rather than the pin the merge produced. That row comes
            // earlier, so its own pass stores the shrunken state.
            if entry.is_conflict()
                && entries
                    .iter()
                    .any(|other| !other.is_conflict() && other.local_node == entry.local_node)
            {
                continue;
            }
            roll_back_link_merge(
                &repository,
                token,
                &state_staged,
                r,
                entry,
                merged_pin(&entries, entry, r.link_reference.signature),
                link::LinkMountSource::Node(pre_merge_root),
            )
            .await?;

            // Shrink the persisted `LinkMergeState` to entries we have not
            // restored yet (the head of the slice; we walk reverse, so
            // restored entries are at the tail).
            state_staged
                .serialize_link_merge_state(repository.clone(), &entries[..entries.len() - 1 - i])
                .await
                .forward::<MergeError>("serializing link merge state")?;
            let signature = state_staged
                .serialize(repository.clone(), token)
                .await
                .forward::<MergeError>("serializing staged state")?;
            crate::instance::store_staged_anchor(&repository, signature)
                .await
                .forward::<MergeError>("storing staged anchor")?;
        }

        // The reverse walk above persists the shrunken LinkMergeState after
        // each entry it restores; by the time we get here the parent staged
        // state is `(LinkMergeState empty, link pins reverted)`. The
        // subsequent `merge_abort` reads that state and runs the parent diff
        // against it. If `merge_abort` fails, the parent still reports an
        // in-progress merge (Merge|Conflict flags weren't cleared), but the
        // entries are gone — re-running `merge abort` skips the walk (entries
        // empty) and retries `merge_abort` idempotently.
    }

    merge_abort(repository, token, MergeType::BranchMerge).await
}

/// [`branch_merge_abort`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn branch_merge_abort_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link: Option<String>,
    ignore_links: bool,
) -> impl Future<Output = Result<(), MergeError>> + Send + '_ {
    branch_merge_abort(repository, token, link, ignore_links)
}

/// Abort a single linked repository merge by restoring the link pin to its pre-merge state.
///
/// The merges of the links nested in it that its merge holds are aborted first, the links nested
/// in each first: rolling a link back from a staged state to a revision realizes nothing below a
/// directory both hold with the same hash, which the links nested in it are staged behind. Each is
/// rolled back by [`roll_back_link_merge_at`]. Where the link's merge is not
/// `required`, a link no merge holds is left as it is.
async fn merge_abort_link(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link_path: RelativePath,
    required: bool,
) -> Result<(), MergeError> {
    let Some(target) = resolve_link_abort(&repository, &link_path, required).await? else {
        return Ok(());
    };
    refuse_chain_through_shared_mounts(&target.chain, &link_path).await?;
    // A dry run checks there is a merge of the link to abort, and changes nothing.
    if execution_context().globals().dry_run() {
        return Ok(());
    }
    let siblings = target.sibling_mounts().await?;
    drop(target);
    check_cancelled()?;
    let _aborting = no_cancel();
    for mount in std::iter::once(&link_path).chain(&siblings) {
        // Rolling back an earlier mount may have rolled this one back.
        if let Some(target) = resolve_link_abort(&repository, mount, false).await? {
            Box::pin(roll_back_link_and_nested(&repository, token, target, mount)).await?;
        }
    }
    Ok(())
}

/// The refusal of `action` on the link at `link_path` alone, whose repository the link at `path`,
/// which the working tree holds none of, mounts too.
fn unheld_sibling((action, every): (&str, &str), link_path: &str, path: &str) -> MergeError {
    NotSupported {
        operation: format!(
            "{action} the link at {link_path} alone, whose repository the link at {path}, which \
             the working tree holds none of, mounts too. {every} every link instead"
        ),
    }
    .into()
}

/// Rolls `target`, the merge of the link at `link_path`, back with the merges of the links nested
/// in it, those nested deepest first.
async fn roll_back_link_and_nested(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    target: LinkAbortTarget,
    link_path: &RelativePath,
) -> Result<(), MergeError> {
    let nested = target.nested_merges().await?;
    if nested.is_empty() {
        return Box::pin(roll_back_link_merge_at(repository, token, target)).await;
    }
    drop(target);
    for mount in nested.iter().chain([link_path]) {
        // One of the links nested in it may have rolled the link back.
        if let Some(target) = resolve_link_abort(repository, mount, false).await? {
            Box::pin(roll_back_link_merge_at(repository, token, target)).await?;
        }
    }
    Ok(())
}

/// A link whose merge an abort rolls back, resolved through the links holding it from the
/// instance's staged state.
struct LinkAbortTarget {
    state_current: Arc<State>,
    state_staged: Arc<State>,
    chain: link::ResolvedLinkChain,
    /// The link merge rows of the repository holding the link.
    entries: Vec<LinkMergeEntry>,
    link: HeldLink,
    /// The row in `entries` the link rolls back through.
    entry: LinkMergeEntry,
}

/// The link at `link_path`, its path in the working tree, with the row of its merge, or `None`
/// where no merge holds the link and the merge is not `required`.
async fn resolve_link_abort(
    repository: &Arc<RepositoryContext>,
    link_path: &RelativePath,
    required: bool,
) -> Result<Option<LinkAbortTarget>, MergeError> {
    let absent = |message: String| {
        if required {
            Err(MergeError::internal(message))
        } else {
            Ok(None)
        }
    };
    let (state_current, state_staged_opt, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let Some(state_staged) = state_staged_opt else {
        return absent("No merge is in progress".to_string());
    };

    let chain = link::resolve_link_chain(
        NodeMapping::root(repository.clone(), state_staged.clone()),
        state_current.clone(),
        link_path.clone(),
        current_branch,
        &[],
    )
    .await
    .forward_with::<MergeError, _>(|| format!("resolving the links holding {link_path}"))?;
    let NodeMapping {
        repository: holder,
        state: holder_state,
        ..
    } = &chain.innermost;

    // Read LinkMergeState — this is what identifies a link merge in progress
    let entries = holder_state
        .deserialize_link_merge_state(holder.clone())
        .await
        .forward::<MergeError>("deserializing link merge state")?;
    if entries.is_empty() {
        return absent("No merge is in progress".to_string());
    }

    let link = held_link(&chain, link_path.clone())
        .await
        .forward_with::<MergeError, _>(|| format!("link not found: {link_path}"))?;
    let local_node = link.link_reference.local_node;

    // A link merged in its own right rolls back through its rollback row, not its conflict row.
    let rows = || entries.iter().filter(|e| e.local_node == local_node);
    let Some(&entry) = rows().find(|e| !e.is_conflict()).or_else(|| rows().next()) else {
        return absent(format!("link not found: {link_path}"));
    };
    Ok(Some(LinkAbortTarget {
        state_current,
        state_staged,
        chain,
        entries,
        link,
        entry,
    }))
}

impl LinkAbortTarget {
    /// Where the working tree materializes the other links of the repository holding the link to
    /// its repository that the merge holds a row of, merged or conflicting, as one pin holds them
    /// all. Refuses one the working tree holds none of, which an abort of the link alone cannot
    /// reach.
    async fn sibling_mounts(&self) -> Result<Vec<RelativePath>, MergeError> {
        let NodeMapping {
            repository: holder,
            state: holder_state,
            path,
            node,
        } = &self.chain.innermost;
        let mut siblings = Vec::new();
        let mut holder_mount = None;
        let mut seen = HashSet::new();
        for entry in self.entries.iter().filter(|entry| {
            entry.base.repository == self.link.link_context.id
                && entry.local_node != self.link.link_reference.local_node
                && seen.insert(entry.local_node)
        }) {
            let holder_mount = match &holder_mount {
                Some(mount) => mount,
                None => holder_mount.insert(
                    Mount::of_link(holder, holder_state, *node, path.clone())
                        .await
                        .forward::<MergeError>("resolving the path the link holder exposes")?,
                ),
            };
            let link_path = holder_state
                .node_path(holder.clone(), entry.local_node)
                .await
                .forward::<MergeError>("resolving link node path")?;
            let Some(mount) = holder_mount.spell_str(&link_path) else {
                return Err(unheld_sibling(
                    ("aborting the merge of", "Abort"),
                    self.link.mount.as_ref(),
                    &link_path,
                ));
            };
            siblings.push(mount);
        }
        Ok(siblings)
    }

    /// The mounts of the links nested in the link whose merges its merge holds, the links nested
    /// in each first.
    async fn nested_merges(&self) -> Result<Vec<RelativePath>, MergeError> {
        if self.entry.is_conflict() {
            return Ok(Vec::new());
        }
        let link = &self.link;
        let merged = State::deserialize(link.link_context.clone(), link.link_reference.signature)
            .await
            .forward::<MergeError>("deserializing the merged link")?;
        // Each link is found before those nested in it, so the reverse lists those first.
        let mut found = Vec::new();
        let mut pending = vec![(
            link.link_context.clone(),
            merged,
            link.link_node.child,
            link.mount.clone(),
        )];
        while let Some((link_context, merged, node, mount)) = pending.pop() {
            for nested in merged_link_rows(&link_context, &merged, node, &mount)
                .await?
                .nested
            {
                found.push(nested.mount.clone());
                let merged = nested
                    .merged()
                    .await
                    .forward::<MergeError>("deserializing the nested link's merge")?;
                pending.push((nested.link_context, merged, nested.node, nested.mount));
            }
        }
        found.reverse();
        Ok(found)
    }
}

/// Rolls `target`'s link back to its row from before the merge.
///
/// The row is rolled back in the state of the repository holding the link. Each repository on the
/// way to it that holds nothing more of the merge goes back to its own row from before the merge
/// ([`settle_emptied_levels`]), and those above pin the staged state of the next again. A merge
/// of links alone ends with its last link, and a link back at the row the current revision of the
/// repository holding it holds is unstaged ([`unstage_link_at_current_row`]).
async fn roll_back_link_merge_at(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    target: LinkAbortTarget,
) -> Result<(), MergeError> {
    let LinkAbortTarget {
        state_current,
        state_staged,
        chain,
        entries,
        link,
        entry,
    } = target;
    let link_path = &link.mount;
    let NodeMapping {
        repository: holder,
        state: holder_state,
        ..
    } = &chain.innermost;
    let local_node = link.link_reference.local_node;
    let merged = merged_pin(&entries, &entry, link.link_reference.signature);

    let mount_source = match pre_merge_mount(
        holder,
        &chain.innermost_current_state,
        link.link_path.as_str(),
        link.link_context.id,
    )
    .await?
    {
        Some(node) => link::LinkMountSource::Node(node),
        None => link::LinkMountSource::SamePath,
    };
    let staged_node = link::stage_link_row(
        holder.clone(),
        holder_state,
        &link.link_context,
        link.link_path.as_str(),
        link.link_node,
        &link.link_reference,
        &entry.base,
        mount_source,
        chain.innermost_realize().with_token(token),
    )
    .await
    .forward_with::<MergeError, _>(|| format!("staging link pin for {link_path}"))?;

    // The other links keep their rows, for their own abort, resolve or commit.
    let remaining: Vec<LinkMergeEntry> = entries
        .iter()
        .filter(|entry| entry.local_node != local_node)
        .copied()
        .collect();
    holder_state
        .serialize_link_merge_state(holder.clone(), &remaining)
        .await
        .forward::<MergeError>("serializing link merge state")?;
    link::propagate_link_chain(&chain, token, link::LinkPinRealize::WorkingTree)
        .await
        .forward_with::<MergeError, _>(|| format!("staging the links holding {link_path}"))?;
    restore_rolled_back_conflicts(
        repository,
        token,
        (holder, holder_state),
        &link,
        &entry,
        merged,
        staged_node,
    )
    .await?;
    // The working tree holds what each level rolled back to holds, so the levels whose own rows
    // are restored now, and those still pinning the next, change the state alone.
    let SettledLevels {
        pinned,
        rolled_back,
        rows_dropped,
    } = settle_emptied_levels(&chain).await?;
    if pinned < chain.levels.len() || rows_dropped {
        link::propagate_link_levels(&chain, pinned, token, link::LinkPinRealize::StateOnly)
            .await
            .forward_with::<MergeError, _>(|| format!("staging the links holding {link_path}"))?;
    }

    let ended = end_merge_of_links_alone(&state_staged);

    // Re-serialize the staged state and flush
    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing staged state")?;

    crate::instance::store_staged_anchor(repository, signature)
        .await
        .forward::<MergeError>("storing staged anchor")?;

    // The link pins on the way were realized before the staged states holding them were stored,
    // so mounts that serve from the stored states are described again now.
    with_write_operation(repository, token, async |operation| {
        for mount in chain
            .levels
            .iter()
            .map(|level| &level.mount)
            .chain([link_path])
        {
            operation.mount_changed(mount);
        }
        Ok::<(), MergeError>(())
    })
    .await?;

    // The link the abort left at the outermost level still staged: the link the outermost level
    // rolled back holds, or the link itself where no level was.
    if let Some(node) = rolled_back {
        let level = &chain.levels[pinned];
        let level_current = match pinned.checked_sub(1) {
            None => &state_current,
            Some(outer) => &chain.levels[outer].current_child,
        };
        unstage_link_at_current_row(
            repository,
            token,
            (&level.repository, &level.state, level_current),
            (node, level.child_repository_id),
            &level.mount,
        )
        .await?;
    } else {
        unstage_link_at_current_row(
            repository,
            token,
            (holder, holder_state, &chain.innermost_current_state),
            (staged_node, link.link_context.id),
            link_path,
        )
        .await?;
    }
    if ended {
        drop_merge_carry(repository).await;
    }
    Ok(())
}

/// What [`settle_emptied_levels`] did to a chain.
struct SettledLevels {
    /// How many levels, from the outermost, still pin a staged state, for
    /// [`link::propagate_link_levels`].
    pinned: usize,
    /// The node of the link the last level rolled back holds, in the repository holding it.
    rolled_back: Option<NodeID>,
    /// Whether a level's row went, which its state takes once serialized.
    rows_dropped: bool,
}

/// Settles each repository on `chain`'s way to a link whose merge an abort rolled back, inner ->
/// outer, where it holds no other link's merge and is no merge itself: the row the repository
/// holding it keeps for it recorded the merges of the links nested in it alone.
///
/// One that holds nothing that row's revision does not goes back to that row, in the state alone,
/// as the working tree already holds what the row does. One that holds work of its own, on the
/// revision that row holds, keeps its pin and the work, and the row goes.
async fn settle_emptied_levels(
    chain: &link::ResolvedLinkChain,
) -> Result<SettledLevels, MergeError> {
    let mut settled = SettledLevels {
        pinned: chain.levels.len(),
        rolled_back: None,
        rows_dropped: false,
    };
    for i in (0..chain.levels.len()).rev() {
        let level = &chain.levels[i];
        let (child_state, child_repository) = chain.child_at(i);
        if child_state.is_merge_or_cherry_pick_or_revert() {
            break;
        }
        let (rows, child_rows, link_node, link_reference, path) = tokio::try_join!(
            level
                .state
                .deserialize_link_merge_state(level.repository.clone()),
            child_state.deserialize_link_merge_state(child_repository.clone()),
            level
                .state
                .node(level.repository.clone(), level.link_node_id),
            level.state.link_find(
                level.repository.clone(),
                level.child_repository_id,
                level.link_node_id,
            ),
            level
                .state
                .node_path_below(level.repository.clone(), level.link_node_id, ROOT_NODE),
        )
        .forward::<MergeError>("reading the links holding the link")?;
        let Some(row) = rows
            .iter()
            .find(|row| !row.is_conflict() && row.local_node == level.link_node_id)
        else {
            break;
        };
        if !child_rows.is_empty() {
            break;
        }
        let base = State::deserialize(child_repository.clone(), row.base.signature)
            .await
            .forward::<MergeError>("deserializing the link's pre-merge state")?;
        let held = state::diff_collect(
            child_repository.clone(),
            base.clone(),
            child_repository.clone(),
            child_state.clone(),
            None,
            FilterMode::Full,
        )
        .await
        .forward::<MergeError>("comparing the link with its pre-merge state")?;
        // The repin marks the link and the directories above it staged, which changes nothing. A
        // file marked staged or dirty holds work, whose content may be on disk alone.
        let marks = Flags::Staged | Flags::Dirty;
        let holds_work = held.iter().any(|change| {
            change.action != FileAction::Keep
                || change.flags.contains(Flags::Modify)
                || (change.to.flags.contains(NodeFlags::File) && change.flags.intersects(marks))
        });
        if holds_work && child_state.committed_revision() != base.committed_revision() {
            break;
        }
        if !holds_work {
            let path = path.ok_or_else(|| MergeError::internal("resolving link node path"))?;
            let node = link::stage_link_row(
                level.repository.clone(),
                &level.state,
                &child_repository,
                path.as_str(),
                link_node,
                &link_reference,
                &row.base,
                link::LinkMountSource::SamePath,
                link::LinkPinWrite::StateOnly,
            )
            .await
            .forward_with::<MergeError, _>(|| format!("staging link pin for {path}"))?;
            settled.pinned = i;
            settled.rolled_back = Some(node);
        } else {
            settled.rows_dropped = true;
        }
        let remaining: Vec<LinkMergeEntry> = rows
            .iter()
            .filter(|row| row.local_node != level.link_node_id)
            .copied()
            .collect();
        level
            .state
            .serialize_link_merge_state(level.repository.clone(), &remaining)
            .await
            .forward::<MergeError>("serializing link merge state")?;
    }
    Ok(settled)
}

/// Unstages the link `local_node` names in `holder`'s staged state, linking `link_repository` and
/// mounted at `mount` in the working tree, where an abort restored it to the row `holder`'s current
/// state holds, which leaves nothing of it to commit. The instance's staged state is anchored.
async fn unstage_link_at_current_row(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    (holder, holder_staged, holder_current): (&Arc<RepositoryContext>, &Arc<State>, &Arc<State>),
    (local_node, link_repository): (NodeID, RepositoryId),
    mount: &RelativePath,
) -> Result<(), MergeError> {
    let Some(path) = holder_staged
        .node_path_below(holder.clone(), local_node, ROOT_NODE)
        .await
        .forward::<MergeError>("resolving link node path")?
    else {
        return Ok(());
    };
    let Some((current_node, current)) =
        link::link_node_to(holder_current, holder, path.as_str(), link_repository)
            .await
            .forward_with::<MergeError, _>(|| format!("resolving link {path}"))?
    else {
        return Ok(());
    };
    let (staged, staged_row, current_row) = tokio::try_join!(
        holder_staged.node(holder.clone(), local_node),
        holder_staged.link_find(holder.clone(), link_repository, local_node),
        holder_current.link_find(holder.clone(), link_repository, current_node),
    )
    .forward_with::<MergeError, _>(|| format!("reading link {path}"))?;
    if !staged_row.stores_same(&current_row) || staged.child != current.child {
        return Ok(());
    }
    let absolute = mount
        .to_absolute_path(repository.require_path()?)
        .forward::<MergeError>("resolving the link's path")?;
    Box::pin(crate::file::unstage::unstage(
        repository.clone(),
        token,
        LoreArray::from_vec(vec![LoreString::from(absolute.to_string_lossy().as_ref())]),
        // The link is restored whether the view shows its mount or not.
        crate::file::unstage::UnstageOptions {
            past_filter: true,
            ..Default::default()
        },
    ))
    .await
    .forward::<MergeError>("unstaging the restored link")
}

/// Ends `state`'s merge where it is a merge of links alone, which the repository's own merge
/// would have made a second parent of, whose last link's row has gone, and says whether it did.
pub(crate) fn end_merge_of_links_alone(state: &State) -> bool {
    let ended = get_merge_type(state) == MergeType::BranchMerge
        && state.parent_other().is_zero()
        && state.link_merge_hash().is_zero();
    if ended {
        state.reset_merge_conflict_flags();
    }
    ended
}

/// Restores the tracking of the dirty-only changes a merge carried, which its abort, or a link's
/// commit that ends it, leaves on disk untouched, and drops the carry. Boxed by a link's commit,
/// which takes it only where it ends a merge.
pub(crate) async fn drop_merge_carry(repository: &Arc<RepositoryContext>) {
    if let Ok(Some(carry)) = crate::merge_carry::load(repository.clone()).await
        && !carry.paths.is_empty()
    {
        let _ = crate::file::dirty::dirty_relative_paths(repository.clone(), carry.paths).await;
    }
    let _ = crate::merge_carry::delete(repository.clone()).await;
}

/// Selective main abort: reverts main repo merge but preserves link pin updates.
///
/// Saves the merged link state, performs a full abort (reverting everything),
/// then re-applies only the link pin updates as normal staged changes.
async fn merge_abort_ignore_links(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
) -> Result<(), MergeError> {
    let staged_revision = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| MergeError::internal("No merge is in progress"))?;

    let state_staged = State::deserialize(repository.clone(), staged_revision)
        .await
        .forward::<MergeError>("deserializing staged state")?;

    if !state_staged.is_merge_or_cherry_pick_or_revert() {
        return Err(MergeError::internal("No merge is in progress"));
    }

    let entries = state_staged
        .deserialize_link_merge_state(repository.clone())
        .await
        .forward::<MergeError>("deserializing link merge state")?;
    let resolved = resolve_abort_entries(&repository, &state_staged, &entries).await?;

    // Full abort first, then replay just the link pin updates as normal
    // staged changes (no merge flags).
    merge_abort(repository.clone(), token, MergeType::BranchMerge).await?;
    let _replaying = no_cancel();

    if !resolved.is_empty() {
        let (state_current, _, _) = State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;

        state_current.reparent_onto(state_current.revision());

        for r in &resolved {
            // Re-read the link reference from the post-abort state to find
            // the now-current pin (which is back to pre-merge after abort). A
            // link the merge brings in is gone with the main repository's merge.
            let Some((current_node_id, current_node)) = link::link_node_to(
                &state_current,
                &repository,
                r.link_path.as_str(),
                r.link_context.id,
            )
            .await
            .forward_with::<MergeError, _>(|| format!("resolving link {}", r.link_path))?
            else {
                continue;
            };
            let current_ref = state_current
                .link_find(repository.clone(), r.link_context.id, current_node_id)
                .await
                .forward_with::<MergeError, _>(|| format!("link not found: {}", r.link_path))?;

            link::stage_link_row(
                repository.clone(),
                &state_current,
                &r.link_context,
                r.link_path.as_str(),
                current_node,
                &current_ref,
                &r.link_reference,
                link::LinkMountSource::Node(r.link_node.child),
                link::LinkPinWrite::WorkingTree(token),
            )
            .await
            .forward_with::<MergeError, _>(|| format!("restoring link pin for {}", r.link_path))?;
        }

        let signature = state_current
            .serialize(repository.clone(), token)
            .await
            .forward::<MergeError>("serializing staged state")?;

        crate::instance::store_staged_anchor(&repository, signature)
            .await
            .forward::<MergeError>("storing staged anchor")?;
    }

    Ok(())
}

/// Aborts the merge, cherry-pick or revert in progress that `merge_type` names, reverting the
/// working tree to the current revision.
///
/// A cancel of the call stops it in its reads and the diff it reverts and at one check just before
/// its first write; from there to the end, which the files the merge changed bound, it takes no
/// cancel.
pub async fn merge_abort(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    let (current_revision, _current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<MergeError>("loading current anchor")?;

    let staged_revision = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten()
        .unwrap_or(current_revision);

    let state_staged =
        State::deserialize_staged(repository.clone(), staged_revision, current_revision)
            .await
            .forward::<MergeError>("deserializing staged state")?;

    validate_merge_type(repository.clone(), state_staged.clone(), merge_type).await?;

    let state_current = State::deserialize(repository.clone(), current_revision)
        .await
        .forward::<MergeError>("deserializing current state")?;

    match merge_type {
        MergeType::CherryPick => {
            event::LoreEvent::CherryPickAbortBegin(LoreCherryPickAbortBeginEventData {
                state_staged_revision: state_staged.revision(),
                state_current_revision: state_current.revision(),
            })
            .send();
        }
        MergeType::BranchMerge => {
            event::LoreEvent::BranchMergeAbortBegin(LoreBranchMergeAbortBeginEventData {
                state_staged_revision: state_staged.revision(),
                state_current_revision: state_current.revision(),
            })
            .send();
        }
        MergeType::Revert => {
            event::LoreEvent::RevertAbortBegin(LoreRevertAbortBeginEventData {
                state_staged_revision: state_staged.revision(),
                state_current_revision: state_current.revision(),
            })
            .send();
        }
        MergeType::None => {
            return Err(MergeError::internal("No merge is in progress"));
        }
    }

    let mut changes = state::diff_collect(
        repository.clone(),
        state_current.clone(),
        repository.clone(),
        state_staged.clone(),
        None, /* No subpath */
        FilterMode::View,
    )
    .await
    .forward::<MergeError>("running merge abort diff")?;

    // Reverse to go from staged to current
    change::reverse(&mut changes);
    let changes = Arc::new(changes);

    lore_debug!("Merge abort found {} changes to revert", changes.len());

    let dry_run = execution_context().globals().dry_run();
    check_cancelled()?;
    let _aborting = no_cancel();
    // One operation covers the abort: the merge artifacts it removes and the changes it
    // reverts are in the same working tree.
    let modified_times = with_write_operation(&repository, token, async |operation| {
        if !dry_run {
            for change in changes.iter() {
                sync::unlink_merge_artifacts(&operation, change.path()).await;
            }
        }

        crate::fs::realize::realize_changes(
            repository.clone(),
            operation.clone(),
            changes.clone(),
            &[],
            None, /* No subtrees */
            None,
            dry_run,
            None, /* Not a merge */
            Some(&crate::fs::realize::EmptiedDirectories::Excluded),
            false,
            Arc::new(sync::SyncRealizeStats::default()),
        )
        .await
        .forward::<MergeError>("realizing abort changes")?;

        Ok::<_, MergeError>(operation.take_modified_times())
    })
    .await?;

    match merge_type {
        MergeType::CherryPick => {
            event::LoreEvent::CherryPickAbortEnd(LoreCherryPickAbortEndEventData::default()).send();
        }
        MergeType::BranchMerge => {
            event::LoreEvent::BranchMergeAbortEnd(LoreBranchMergeAbortEndEventData::default())
                .send();
        }
        MergeType::Revert => {
            event::LoreEvent::RevertAbortEnd(LoreRevertAbortEndEventData::default()).send();
        }
        MergeType::None => {
            return Err(MergeError::internal("No merge is in progress"));
        }
    }

    let _ = crate::instance::delete_staged_anchor(&repository).await;

    // The times the revert wrote with speak for the current revision, which is what the abort
    // restored the working tree to and what it leaves current.
    if !dry_run {
        modified_times.store(repository.clone()).await;
    }

    // Aborting cancels the merge, not the user's unrelated dirty edits.
    drop_merge_carry(&repository).await;

    Ok(())
}

pub async fn merge_restart(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    let (_state_current, state_staged, branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let state_staged = state_staged.unwrap_or_else(|| _state_current.clone());

    validate_merge_type(
        repository.clone(),
        state_staged.clone(),
        MergeType::BranchMerge,
    )
    .await?;

    let state_merge = State::deserialize(repository.clone(), state_staged.parent_other())
        .await
        .forward::<MergeError>("deserializing merge parent state")?;

    let state_merge_metadata = state_merge
        .revision_metadata(repository.clone())
        .await
        .forward::<MergeError>("loading merge revision metadata")?;

    let diff = Box::pin(branch::diff3_collect_with_graft(
        repository.to_full_tree_context(),
        state_merge_metadata.branch,
        state_staged.parent_other(),
        branch,
        state_staged.parent_self(),
        None,
        true,  /* Include identical changes for merge tracking */
        false, /* Do not autoresolve, this is done later */
        // As in the merge it restarts, the diff takes whole each subtree the view leaves out that
        // the current branch left as it was.
        Some(repository.filter.clone()),
        // The merge settles each link's row, as the merge it restarts does.
        LinkSettlement::Rows,
    ))
    .await
    .forward::<MergeError>("running diff3 for merge restart")?;
    apply_restart_diff(
        repository,
        token,
        paths,
        diff,
        state_staged,
        MergeType::BranchMerge,
    )
    .await
}

/// [`merge_restart`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_restart_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<(), MergeError>> + Send + '_ {
    merge_restart(repository, token, paths)
}

/// Applies `diff` again to `paths`, the paths of the merge in progress `state_staged` records that
/// the caller restarts, except the subtrees `diff` grafts, which the merge staged whole.
///
/// A cancel of the call stops it at one check just before its first write, the reset of the
/// conflicting paths; from there to the end, which `paths` bound, it takes no cancel.
pub async fn apply_restart_diff(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    diff: DiffResult,
    state_staged: Arc<State>,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    // Filter diff found to passed in paths
    let mut relative_paths = HashSet::with_capacity(paths.as_slice().len());
    for path in paths.as_slice().iter() {
        let Ok(relative_path) =
            RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        else {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path: {path}");
            continue;
        };

        relative_paths.insert(relative_path);
    }

    let changes: Vec<_> = diff
        .changes
        .iter()
        .filter_map(|change| {
            if change.action != FileAction::Graft && relative_paths.contains(change.path()) {
                Some(change.clone())
            } else {
                None
            }
        })
        .collect();
    let conflicts: Vec<_> = diff
        .conflicts
        .iter()
        .filter_map(|change_tuple| {
            if relative_paths.contains(change_tuple.0.path())
                || relative_paths.contains(change_tuple.1.path())
            {
                Some(change_tuple.clone())
            } else {
                None
            }
        })
        .collect();

    lore_info!(
        "Branch diff found {} changes and {} conflicts",
        changes.len(),
        conflicts.len()
    );

    let dry_run = execution_context().globals().dry_run();

    if !changes.is_empty() || !conflicts.is_empty() {
        let state_to = state::State::deserialize(repository.clone(), diff.target)
            .await
            .forward::<MergeError>("deserializing diff target state")?;

        let stats = Arc::new(sync::SyncRealizeStats::default());
        let changes = Arc::new(changes);
        let conflicts = Arc::new(conflicts);

        check_cancelled()?;
        let _applying = no_cancel();
        // One operation covers the restart, as it covers a whole diff application.
        with_write_operation(&repository, token, async |operation| {
            restart_reset_conflicts(&operation, &repository, &conflicts, dry_run).await?;
            realize_diff_over_filesystem(RealizeDiff {
                operation: &operation,
                repository: &repository,
                state_staged: &state_staged,
                state_to: &state_to,
                resumed: None,
                changes: &changes,
                conflicts: &conflicts,
                merge_type,
                stats: &stats,
                skip_filesystem: dry_run,
            })
            .await
        })
        .await?;

        if !dry_run {
            let signature = state_staged
                .serialize(repository.clone(), token)
                .await
                .forward::<MergeError>("serializing staged state")?;
            crate::instance::store_staged_anchor(&repository, signature)
                .await
                .forward::<MergeError>("storing staged anchor")?;
        }
    }

    Ok(())
}

pub async fn branch_merge_unresolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    merge_unresolve(repository, token, paths, MergeType::BranchMerge).await
}

/// [`branch_merge_unresolve`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn branch_merge_unresolve_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<(), MergeError>> + Send + '_ {
    branch_merge_unresolve(repository, token, paths)
}

/// Marks `paths` unresolved in the merge in progress that `merge_type` names, and each directory
/// above them that carries a conflict of its own and is marked resolved
/// ([`reopen_conflicted_directories_above`]), sending the unresolve event of each.
///
/// A cancel of the call stops it before each path it marks and at one check before it stores the
/// staged state, which takes no cancel.
pub async fn merge_unresolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let state_staged = state_staged.unwrap_or(state_current);

    validate_merge_type(repository.clone(), state_staged.clone(), merge_type).await?;

    if !state_staged.is_conflict() {
        return Err(MergeError::internal("No conflict to unresolve"));
    }

    let mut walked = HashSet::new();
    let cancellation = CancellationCheck::current();
    for path in paths.as_slice().iter() {
        cancellation.check()?;
        let Ok(relative_path) =
            RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        else {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path: {path}");
            continue;
        };
        lore_debug!(
            "User path [{}] transformed to relative path [{}] in repository {}",
            path.as_str(),
            relative_path.as_str(),
            repository.path_for_display()
        );

        // Filter out paths that don't have a staged node - they can't be a merged change.
        let found = state_staged
            .locate_node(repository.clone(), relative_path.as_str())
            .await
            .unwrap_or_default();
        if !found.is_valid() {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path, does not exist in staged state: {path}");
            continue;
        }

        // TODO(vri): UCS-19234 - Links: Implement merge support for cross-link node links
        let Some(node_id) = found.own_node() else {
            return Err(MergeError::internal(
                "Conflict resolution inside linked repositories is not yet supported",
            ));
        };

        // Filter out paths that have a staged node but not the merged flag - they are not a merged change.
        let block_index = NodeBlock::index(node_id);
        let node_index = Node::index(node_id);
        let block = state_staged
            .block(repository.clone(), block_index)
            .await
            .forward::<MergeError>("deserializing block")?;
        let node = block.node(node_index);
        if !node.is_staged_merge() {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path, node is not a staged merge: {path}");
            continue;
        }
        if !node.is_staged_merge_conflict() {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path, node is not a staged merge conflict: {path}");
            continue;
        }

        let parent = node.parent;
        state_staged.node_change_in_place(&block, node_id, (parent, node.name_hash), |content| {
            content.set_merge_resolved(false)
        });

        lore_debug!(
            "Conflicted {}, node flags {:?}",
            relative_path.as_str(),
            block.node(node_index).flags
        );

        if merge_type == MergeType::None {
            return Err(MergeError::internal("No merge is in progress"));
        }
        merge_type.send_unresolved(relative_path);
        reopen_conflicted_directories_above(
            &repository,
            &state_staged,
            parent,
            merge_type,
            &mut walked,
        )
        .await?;
    }

    check_cancelled()?;
    let _storing = no_cancel();
    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing staged state")?;
    crate::instance::store_staged_anchor(&repository, signature)
        .await
        .forward::<MergeError>("storing staged anchor")?;

    match merge_type {
        MergeType::CherryPick => {
            event::LoreEvent::CherryPickUnresolveRevision(
                LoreCherryPickUnresolveRevisionEventData {
                    repository: repository.id,
                    revision: signature,
                },
            )
            .send();
        }
        MergeType::BranchMerge => {
            event::LoreEvent::BranchMergeUnresolveRevision(
                LoreBranchMergeUnresolveRevisionEventData {
                    repository: repository.id,
                    revision: signature,
                },
            )
            .send();
        }
        MergeType::Revert => {
            event::LoreEvent::RevertUnresolveRevision(LoreRevertUnresolveRevisionEventData {
                repository: repository.id,
                revision: signature,
            })
            .send();
        }
        MergeType::None => {
            return Err(MergeError::internal("No merge is in progress"));
        }
    }

    Ok(())
}

/// Marks unresolved again each directory at and above `directory` in `state` that carries a
/// conflict of its own and is marked resolved, as a conflict below it is reopened: a resolve marks
/// such a directory resolved only once nothing below it is left in conflict. Sends the unresolve
/// event of `merge_type` for each, after one path lookup. Stops at a directory in `walked`, the
/// directories the earlier walks of the call passed, whose directories above are reopened already,
/// and adds those it passes.
async fn reopen_conflicted_directories_above(
    repository: &Arc<RepositoryContext>,
    state: &State,
    directory: NodeID,
    merge_type: MergeType,
    walked: &mut HashSet<NodeID>,
) -> Result<(), MergeError> {
    let mut node_id = directory;
    while node_id.is_valid_node_id() && walked.insert(node_id) {
        let block = state
            .block(repository.clone(), NodeBlock::index(node_id))
            .await
            .forward::<MergeError>("reading a directory above an unresolved node")?;
        let (place, resolved) = {
            let node = block.node(Node::index(node_id));
            (
                (node.parent, node.name_hash),
                node.is_staged_merge_resolved(),
            )
        };
        if resolved
            && state.node_change_in_place(&block, node_id, place, |content| {
                content.set_merge_resolved(false)
            })
        {
            let path = state
                .node_path(repository.clone(), node_id)
                .await
                .forward::<MergeError>("reading the path of a directory reopened")?;
            let Ok(path) = RelativePath::from_str(&path);
            merge_type.send_unresolved(path);
        }
        node_id = place.0;
    }
    Ok(())
}

/// The conflicts a resolve or an abort still has to act on, a directory replaced by a file as one.
const UNRESOLVED_CONFLICTS: stage::MergeWalk = stage::MergeWalk {
    nodes: stage::MergeNodes::Unresolved,
    whole_directories: true,
};

/// [`UNRESOLVED_CONFLICTS`], also selecting the conflicts already resolved.
pub(crate) const CONFLICTS: stage::MergeWalk = stage::MergeWalk {
    nodes: stage::MergeNodes::Conflicts,
    whole_directories: true,
};

pub async fn branch_merge_resolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), MergeError> {
    merge_resolve(repository, token, paths, MergeType::BranchMerge).await
}

/// [`branch_merge_resolve`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn branch_merge_resolve_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<(), MergeError>> + Send + '_ {
    branch_merge_resolve(repository, token, paths)
}

/// The conflict of a file a resolve marks resolved, as read before the resolve writes anything
/// ([`read_resolved_file`]).
struct ResolvedFile {
    block: Arc<NodeBlock>,
    node: Node,
    /// Whether the working tree lacks the file.
    absent: bool,
}

/// A file a resolve marks resolved, with the State of its tree, its path and its node there, as read
/// before the resolve writes anything ([`read_resolved_file`]).
type ReadFile = (NodeMapping, RelativePath, NodeLink, ResolvedFile);

/// Reads the conflict of the file at `relative_path`, which `node_link` finds in the State of
/// `mapping`, that a resolve marks resolved. `None`, reported, where the node is no staged merge
/// conflict, or where the working tree still holds conflict markers in the file.
async fn read_resolved_file(
    operation: &Arc<InstanceWriteOperationImpl>,
    mapping: &NodeMapping,
    relative_path: &RelativePath,
    node_link: NodeLink,
) -> Result<Option<ResolvedFile>, MergeError> {
    let block = mapping
        .state
        .block(mapping.repository.clone(), NodeBlock::index(node_link.node))
        .await
        .forward::<MergeError>("deserializing block")?;
    let node = block.node(Node::index(node_link.node));
    if !node.is_staged_merge() {
        lore_warn!(
            "Ignoring invalid path, node is not a staged merge: {}",
            relative_path.as_str()
        );
        return Ok(None);
    }
    if !node.is_staged_merge_conflict() {
        lore_warn!(
            "Ignoring invalid path, node is not a staged merge conflict: {}",
            relative_path.as_str()
        );
        return Ok(None);
    }

    let markers = operation
        .infer_is_conflicted(relative_path)
        .await
        .forward_with::<MergeError, _>(|| {
            format!("checking {relative_path} for conflict markers")
        })?;
    if markers == ConflictMarkers::Present {
        lore_warn!(
            "Cannot resolve path with conflict markers still present: {}",
            relative_path.as_str()
        );
        return Ok(None);
    }
    Ok(Some(ResolvedFile {
        block,
        node,
        absent: markers == ConflictMarkers::NoFile,
    }))
}

/// Marks resolved the conflict of the file at `relative_path`, which `node_link` finds in the State
/// of `mapping` and `resolved` holds as read. A file staged for deletion, or one the working tree
/// lacks, is staged from the working tree first ([`stage_resolved_from_working_tree`]); `side` is the
/// current revision, the tree the merge was staged on, where the resolve reaches the parent's own
/// tree. Answers the parent of the node it marked resolved, `None` where it marked none.
async fn resolve_single_file(
    operation: &Arc<InstanceWriteOperationImpl>,
    mapping: &NodeMapping,
    side: Option<&State>,
    (relative_path, node_link): (RelativePath, NodeLink),
    resolved: ResolvedFile,
    merge_type: MergeType,
) -> Result<Option<NodeID>, MergeError> {
    let state_staged = &mapping.state;
    let ResolvedFile {
        block,
        node,
        absent,
    } = resolved;
    if node.is_staged_delete() || absent {
        Box::pin(stage_resolved_from_working_tree(
            operation,
            mapping,
            side.filter(|_| absent),
            &relative_path,
        ))
        .await?;
    }

    let marked = state_staged.node_change_in_place(
        &block,
        node_link.node,
        (node.parent, node.name_hash),
        |content| content.set_merge_resolved(true),
    );

    lore_debug!(
        "Resolved {}, node flags {:?}",
        relative_path.as_str(),
        block.node(Node::index(node_link.node)).flags
    );
    send_resolved_file(relative_path, merge_type)?;
    Ok(marked.then_some(node.parent))
}

/// Sends the event of the merge, cherry-pick or revert `merge_type` names that reports the file at
/// `relative_path` resolved ([`MergeType::send_resolved`]).
fn send_resolved_file(
    relative_path: RelativePath,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    if merge_type == MergeType::None {
        return Err(MergeError::internal("No merge is in progress"));
    }
    merge_type.send_resolved(relative_path);
    Ok(())
}

/// The current branch's copies at other paths of the files `resolving` holds, which a plain
/// resolve keeps at their own paths, one entry for each, with the trees that found them
/// ([`stage::plain_resolve_current_files`]). The trees are read where a file of the instance's own
/// repository that the working tree holds may have one, the merge's node of it staged as deleted
/// included where it carries a resolved conflict, as an earlier resolve that moved the current
/// branch's node there and back leaves it.
/// Refuses where removing a copy from the working tree loses local work. Reads only.
async fn current_files_of(
    operation: &Arc<InstanceWriteOperationImpl>,
    (repository, state_staged, state_current): (&Arc<RepositoryContext>, &Arc<State>, &Arc<State>),
    refusal: &stage::ResolveRefusal,
    resolving: &[ReadFile],
) -> Result<
    (
        Option<stage::PlainResolveTrees>,
        Vec<Option<stage::CurrentFile>>,
    ),
    MergeError,
> {
    let held = |mapping: &NodeMapping, read: &ResolvedFile| {
        mapping.repository.id == repository.id
            && !read.absent
            && read.node.is_file()
            && (!read.node.is_staged_delete() || read.node.is_staged_merge_resolved())
    };
    if !resolving
        .iter()
        .any(|(mapping, _, _, read)| held(mapping, read))
    {
        let currents = std::iter::repeat_with(|| None)
            .take(resolving.len())
            .collect();
        return Ok((None, currents));
    }
    let trees = refusal
        .plain_resolve_trees(state_current.clone())
        .await
        .forward::<MergeError>("reading the trees of the merge")?;
    let files: Vec<Option<(&RelativePath, NodeID, &Node)>> = resolving
        .iter()
        .map(|(mapping, file_path, node_link, read)| {
            held(mapping, read).then_some((file_path, node_link.node, &read.node))
        })
        .collect();
    let currents = stage::plain_resolve_current_files(
        (operation, repository, state_staged),
        (&trees, refusal.local_work_listings()),
        &files,
    )
    .await
    .forward::<MergeError>("finding the current branch's copies of the resolved files")?;
    Ok((Some(trees), currents))
}

/// Resolves the conflict `resolved` of the file at `relative_path`, which `node_link` finds in the
/// State of `mapping`. Where `moved` holds the current branch's copy of the file at another path,
/// with the trees that found it, the file is kept once at `relative_path`
/// ([`stage::keep_plain_resolved_once`]), which moves the current branch's node there, or, where
/// the working tree alone holds that copy, removes it. Unless the node moved, the conflict is then
/// marked resolved ([`resolve_single_file`]), with `side`, the current revision, where the file is
/// the instance's own repository's. Answers the parent of the node it left resolved at
/// `relative_path`, `None` where it left none.
async fn resolve_file(
    operation: &Arc<InstanceWriteOperationImpl>,
    (mapping, side): (&NodeMapping, Option<&State>),
    (relative_path, node_link): (RelativePath, NodeLink),
    (resolved, moved): (
        ResolvedFile,
        Option<(stage::CurrentFile, &stage::PlainResolveTrees)>,
    ),
    merge_type: MergeType,
) -> Result<Option<NodeID>, MergeError> {
    if let Some((current, trees)) = moved
        && Box::pin(stage::keep_plain_resolved_once(
            (operation, &mapping.repository, &mapping.state),
            trees,
            (
                &relative_path,
                node_link.node,
                resolved.node.address.context,
            ),
            current,
        ))
        .await
        .forward::<MergeError>("keeping the resolved file once")?
    {
        send_resolved_file(relative_path, merge_type)?;
        return Ok(Some(resolved.node.parent));
    }
    resolve_single_file(
        operation,
        mapping,
        side,
        (relative_path, node_link),
        resolved,
        merge_type,
    )
    .await
}

/// Stages the file at `relative_path`, a conflict the State of `mapping` holds, from the working
/// tree under the merge's flags: the commit takes what the working tree holds at a staged path, so
/// a file there restores the add a deletion took back, and a missing one is a deletion. Where
/// `side`, the current revision, is given for a file the working tree lacks, each directory above
/// it that only the merge kept goes with it ([`stage::stage_emptied_ancestors`]).
///
/// Cold, as a resolve reaches it only for a conflict at a deleted or missing file, so its caller
/// boxes it, and it boxes the stage.
async fn stage_resolved_from_working_tree(
    operation: &Arc<InstanceWriteOperationImpl>,
    mapping: &NodeMapping,
    side: Option<&State>,
    relative_path: &RelativePath,
) -> Result<(), MergeError> {
    let Some(below) = relative_path.below_ignore_case(&mapping.path) else {
        return Err(MergeError::internal(
            "A resolved path lies outside its tree",
        ));
    };
    let Ok(below) = RelativePath::from_str(below);
    let options = stage::StageOptions {
        case_change: stage::StageCaseChange::Keep,
        node_flags: NodeFlags::StagedMerge,
        ..Default::default()
    };
    let stats = Arc::new(stage::StageStats::default());
    Box::pin(stage::stage_filesystem_path(
        operation.clone(),
        mapping.clone(),
        below,
        stage::KnownChild::Unresolved,
        stats.clone(),
        options,
        None,
        None,
        None,
        None,
    ))
    .await
    .forward::<MergeError>("staging the resolved file from the working tree")?;
    if let Some(side) = side {
        stage::stage_emptied_ancestors(
            operation,
            &mapping.repository,
            &mapping.state,
            side,
            relative_path,
            &stats,
            options,
        )
        .await
        .forward::<MergeError>("staging the deletion of the directories a deletion empties")?;
    }
    Ok(())
}

/// The files at and below `user_relative`, which `node_link` finds in `state`, that a resolve marks
/// resolved, with their nodes, and the mount and mounted node of each link the walk meets.
async fn files_to_resolve(
    context: &Arc<RepositoryContext>,
    state: &Arc<State>,
    user_relative: RelativePath,
    node_link: NodeLink,
    refusal: stage::ResolveRefusal,
) -> Result<FilesToResolve, MergeError> {
    let block = state
        .block(context.clone(), NodeBlock::index(node_link.node))
        .await
        .forward::<MergeError>("deserializing block")?;
    if block.node(Node::index(node_link.node)).is_file() {
        return Ok(FilesToResolve {
            files: vec![(user_relative, node_link)],
            links: Vec::new(),
            mounts: Vec::new(),
        });
    }
    let expanded = stage::collect_merge_paths(
        context.clone(),
        state.clone(),
        node_link.node,
        user_relative.clone(),
        UNRESOLVED_CONFLICTS,
        Some(refusal),
    )
    .await
    .forward::<MergeError>("collecting the conflicted paths below a directory")?;
    let mut files = Vec::with_capacity(expanded.files.len());
    for file_path in expanded.files {
        let Some(below) = file_path.below(&user_relative) else {
            continue;
        };
        let found = state
            .locate_node_below(context.clone(), node_link.node, below)
            .await
            .unwrap_or_default();
        if found.is_valid() {
            files.push((file_path, found.identity()));
        }
    }
    Ok(FilesToResolve {
        files,
        links: expanded.links,
        mounts: expanded.mounts,
    })
}

/// What [`files_to_resolve`] collected.
struct FilesToResolve {
    files: Vec<(RelativePath, NodeLink)>,
    links: Vec<(RelativePath, NodeLink)>,
    mounts: Vec<RelativePath>,
}

/// A linked repository a resolve has reached, deserialized once however many of its paths and
/// mounts are named.
struct TouchedLink {
    link_context: Arc<RepositoryContext>,
    /// The state every mount of it pinning the merge shares.
    state: Arc<State>,
    /// The directories of `state` that carry an unresolved conflict of their own, found above the
    /// files resolved and the conflicts at link mounts settled in it. [`pin_touched_links`] marks
    /// each resolved where nothing below it is left in conflict, before it serializes the state.
    directories: stage::ConflictedDirectories,
    /// Each mount reached, by its link node.
    mounts: HashMap<NodeID, TouchedMount>,
    /// The refusal for the links nested in this one.
    refusal: stage::ResolveRefusal,
    link_branch: BranchId,
    /// What the resolve reached of the links nested inside this one.
    nested: ResolveCache,
    mount_resolves: stage::LinkedMountResolves,
}

/// A mount of a [`TouchedLink`].
struct TouchedMount {
    /// The link's own tree at the mount: the node of its state mounted there.
    mounted: NodeMapping,
    mount: Mount,
    /// The refusal for walks over the link's tree, where the main repository holds the link, which
    /// settles the conflicts at link mounts inside it whole.
    linked: Option<stage::ResolveRefusal>,
}

/// A link of the registry of the repository holding it, its path there and whether the merge
/// merged it.
struct LinkMount {
    link: state::LinkReference,
    path: RelativePath,
    merged: bool,
}

/// By the path of each mount of a repository, the index of each link of the repository among its
/// [`LinkMount`]s with where the mount materializes it.
type MountedLinks = HashMap<String, Vec<(usize, RelativePath)>>;

/// What resolving one path leaves for the next: each linked state deserialized once, and the links
/// of the repository holding them read once.
///
/// The pin update is deferred to the caller, so paths into one linked repository share a single
/// final write, which every mount pinning it takes.
#[derive(Default)]
struct ResolveCache {
    /// Each linked repository reached, by its repository and the revision its mounts pin, or
    /// `None` for one the merge did not merge.
    touched_links: HashMap<(RepositoryId, Hash), Option<TouchedLink>>,
    links: Option<Vec<LinkMount>>,
    /// Where each mount of the repository holding the links materializes them.
    mounted: MountedLinks,
}

impl ResolveCache {
    /// The linked repository whose state is `state`, among those this cache and the caches nested
    /// in it reached.
    fn touched_holding(&mut self, state: &Arc<State>) -> Option<&mut TouchedLink> {
        for touched in self.touched_links.values_mut().flatten() {
            if Arc::ptr_eq(&touched.state, state) {
                return Some(touched);
            }
            if let Some(nested) = touched.nested.touched_holding(state) {
                return Some(nested);
            }
        }
        None
    }
}

/// The links of `state_staged`, the merge of `repository`, read once, with where `mount`
/// materializes them, worked out once per mount. A link the mount leaves out has no path.
async fn link_mounts<'a>(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    mount: &Mount,
    (cache, mounted): (&'a mut Option<Vec<LinkMount>>, &'a mut MountedLinks),
) -> Result<(&'a [LinkMount], &'a [(usize, RelativePath)]), MergeError> {
    let links = match cache {
        Some(links) => links,
        None => cache.insert(read_link_mounts(repository, state_staged).await?),
    };
    if !mounted.contains_key(mount.path.as_str()) {
        let spelled = links
            .iter()
            .enumerate()
            .filter_map(|(index, link)| Some((index, mount.spell(&link.path)?)))
            .collect();
        mounted.insert(mount.path.as_str().to_owned(), spelled);
    }
    let spelled = mounted
        .get(mount.path.as_str())
        .map_or(&[][..], Vec::as_slice);
    Ok((links, spelled))
}

/// The links of `state_staged`, the merge of `repository`, with their paths.
async fn read_link_mounts(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
) -> Result<Vec<LinkMount>, MergeError> {
    let links = link::links_and_merged(state_staged, repository.clone())
        .await
        .forward::<MergeError>("listing the links of the merge")?;
    let mut mounts = Vec::with_capacity(links.len());
    for (link, merged) in links {
        let path = state_staged
            .node_path(repository.clone(), link.local_node)
            .await
            .forward::<MergeError>("resolving link mount path")?;
        let Ok(path) = RelativePath::from_str(&path);
        mounts.push(LinkMount { link, path, merged });
    }
    Ok(mounts)
}

/// The files at and below `relative_path`, which `node_link` finds inside a link of
/// `state_staged`, the merge of a repository the working tree materializes at `mount`, that a
/// resolve marks resolved in the link's own state, each with the link's tree at its mount. A link
/// the merge did not merge holds none, and a link nested in the link is walked the same way.
async fn files_to_resolve_in_link(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    mount: &Mount,
    relative_path: RelativePath,
    node_link: NodeLink,
    refusal: &stage::ResolveRefusal,
    cache: &mut ResolveCache,
) -> Result<Vec<(NodeMapping, RelativePath, NodeLink)>, MergeError> {
    let (links, spelled) = link_mounts(
        repository,
        state_staged,
        mount,
        (&mut cache.links, &mut cache.mounted),
    )
    .await?;
    let Some((link_mount, link_path)) = spelled
        .iter()
        .filter(|(_, link_path)| relative_path.below(link_path).is_some())
        .max_by_key(|(_, link_path)| link_path.as_str().len())
        .map(|(index, link_path)| (&links[*index], link_path))
    else {
        lore_debug!("Ignoring {relative_path}, no link holds it");
        return Ok(Vec::new());
    };
    let local_node = link_mount.link.local_node as NodeID;
    let key = (link_mount.link.repository, link_mount.link.signature);
    let touched = match cache.touched_links.entry(key) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            let touched = if link_mount.merged {
                let link_context = repository.to_link_context(link_mount.link.repository).await;
                let link_state =
                    state::State::deserialize(link_context.clone(), link_mount.link.signature)
                        .await
                        .forward::<MergeError>("deserializing link state")?;
                Some(TouchedLink {
                    refusal: refusal.linked(&link_context, &link_state),
                    link_context,
                    state: link_state,
                    directories: stage::ConflictedDirectories::default(),
                    mounts: HashMap::new(),
                    link_branch: link_mount.link.branch,
                    nested: ResolveCache::default(),
                    mount_resolves: stage::LinkedMountResolves::default(),
                })
            } else {
                None
            };
            e.insert(touched)
        }
    };
    let Some(touched) = touched else {
        if let Some(refused) = refusal
            .entering_link(local_node, link_path)
            .await
            .forward::<MergeError>("checking the link mount")?
        {
            return Err(refused.into());
        }
        lore_debug!("Ignoring {relative_path}, the link holding it is not merged");
        return Ok(Vec::new());
    };
    let TouchedLink {
        link_context,
        state: link_state,
        mounts,
        refusal: nested_refusal,
        nested,
        mount_resolves,
        ..
    } = touched;
    let TouchedMount {
        mounted,
        mount,
        linked,
    } = match mounts.entry(local_node) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            if let Some(refused) = refusal
                .entering_link(local_node, link_path)
                .await
                .forward::<MergeError>("checking the link mount")?
            {
                return Err(refused.into());
            }
            let node = state_staged
                .node(repository.clone(), local_node)
                .await
                .forward::<MergeError>("reading the link node")?
                .child;
            let mount = Mount::of_link(link_context, link_state, node, link_path.clone())
                .await
                .forward::<MergeError>("resolving the path the link exposes")?;
            let linked = (!repository.is_link()).then(|| nested_refusal.shown_at(mount.clone()));
            e.insert(TouchedMount {
                mounted: NodeMapping {
                    repository: link_context.clone(),
                    state: link_state.clone(),
                    path: link_path.clone(),
                    node,
                },
                mount,
                linked,
            })
        }
    };
    // A conflict at a link mount inside a repository the main repository links is settled whole.
    if let Some(linked) = linked.as_ref()
        && linked
            .is_mount_conflict_at(&relative_path, true)
            .await
            .forward::<MergeError>("checking for a conflict at a link mount")?
    {
        mount_resolves.name(mount, &relative_path);
        return Ok(Vec::new());
    }
    if node_link.repository != mounted.repository.id {
        return Box::pin(files_to_resolve_in_link(
            &mounted.repository,
            &mounted.state,
            mount,
            relative_path,
            node_link,
            nested_refusal,
            nested,
        ))
        .await;
    }
    let collected = files_to_resolve(
        &mounted.repository,
        &mounted.state,
        relative_path,
        node_link,
        linked
            .clone()
            .unwrap_or_else(|| nested_refusal.inside_link()),
    )
    .await?;
    for shown in &collected.mounts {
        mount_resolves.name(mount, shown);
    }
    let mut files: Vec<_> = collected
        .files
        .into_iter()
        .map(|(path, node_link)| (mounted.clone(), path, node_link))
        .collect();
    for (nested_mount, mounted_node) in collected.links {
        files.append(
            &mut Box::pin(files_to_resolve_in_link(
                &mounted.repository,
                &mounted.state,
                mount,
                nested_mount,
                mounted_node,
                nested_refusal,
                nested,
            ))
            .await?,
        );
    }
    Ok(files)
}

/// Serializes each linked state `cache` reached, after the links nested in it, and pins every
/// mount of `state`, the state of the repository holding the links, that pinned it at the result,
/// as [`stage::LinkedMountResolves::repin_and_realize`] does. Before it serializes a state, it
/// marks resolved the directories found in it ([`TouchedLink::directories`]) below which nothing
/// is left in conflict, so its caller runs it once the files are resolved and the conflicts at
/// link mounts settled ([`settle_nested_mounts`]). It reports each directory it marks with the
/// resolve event of `merge_type`, at each mount of the state the resolve reached that shows it.
async fn pin_touched_links(
    operation: &Arc<InstanceWriteOperationImpl>,
    (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    token: &RepositoryWriteToken,
    cache: ResolveCache,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    for ((link_repository, pinned), touched) in cache.touched_links {
        let Some(touched) = touched else {
            continue;
        };
        let link_context = &touched.link_context;
        Box::pin(pin_touched_links(
            operation,
            (link_context, &touched.state),
            token,
            touched.nested,
            merge_type,
        ))
        .await?;
        let mounts = &touched.mounts;
        touched
            .directories
            .settle(link_context, &touched.state, |path| {
                merge_type.send_resolved_at(mounts.values().map(|mounted| &mounted.mount), path);
            })
            .await
            .forward::<MergeError>(
                "marking the conflicted directories of a linked state resolved",
            )?;
        let signature = touched
            .state
            .serialize(link_context.clone(), token)
            .await
            .forward::<MergeError>("serializing link state")?;
        Box::pin(touched.mount_resolves.repin_and_realize(
            operation,
            token,
            (repository, state),
            (link_repository, touched.link_branch),
            (pinned, signature),
        ))
        .await
        .forward::<MergeError>("updating link pin")?;
    }
    Ok(())
}

/// Resolves each of `paths` against the state that holds it, which for a path inside a link is
/// the link's own rather than the parent's. Checks the conflicts at link mounts they name for
/// keeping this branch's side, for the caller to settle: those of the main repository, answered,
/// and those inside each repository it links, kept in `cache`. Answers as well the directories of
/// the main repository above the files resolved that carry an unresolved conflict of their own,
/// for the caller to settle with the conflicts at link mounts
/// ([`stage::MountResolve::settle_with_directories`]).
///
/// Where more than one path is named, a file the named paths reach twice, as a directory and a path
/// below it do, is resolved once ([`RelativePath::keep_first_of_each`]).
///
/// Every read and refusal comes before the first write, with one check for a cancel between them.
/// Also answers the guard taken at that check, which the caller holds until it returns, so that
/// the call takes no cancel from its first write on.
async fn resolve_paths(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    state_current: &Arc<State>,
    paths: &LoreArray<LoreString>,
    merge_type: MergeType,
    cache: &mut ResolveCache,
) -> Result<(stage::MountResolve, stage::ConflictedDirectories, NoCancel), MergeError> {
    let refusal = stage::ResolveRefusal::new(repository, state_staged);
    // Every path is checked before any is marked, so a refused resolve reports nothing resolved.
    let mut files = Vec::new();
    let mut mounts = Vec::new();
    let root = NodeMapping::root(repository.clone(), state_staged.clone());
    for path in paths.as_slice().iter() {
        check_cancelled()?;
        let Ok(relative_path) =
            RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        else {
            emit_path_ignore(path.as_str()).await;
            lore_warn!("Ignoring invalid path: {path}");
            continue;
        };
        lore_debug!(
            "User path [{}] transformed to relative path [{}] in repository {}",
            path.as_str(),
            relative_path.as_str(),
            repository.path_for_display()
        );

        if refusal
            .is_mount_conflict_at(&relative_path, true)
            .await
            .forward::<MergeError>("checking for a conflict at a link mount")?
        {
            mounts.push(relative_path);
            continue;
        }

        // Filter out paths that don't have a staged node - they can't be a merged change.
        // Use is_valid_or_root() since directory/root paths are now supported.
        let node_link = state_staged
            .locate_node(repository.clone(), relative_path.as_str())
            .await
            .unwrap_or_default()
            .identity();
        if !node_link.is_valid_or_root() {
            emit_path_ignore(path.as_str()).await;
            lore_warn!("Ignoring invalid path, does not exist in staged state: {path}");
            continue;
        }

        if node_link.repository != repository.id {
            files.append(
                &mut files_to_resolve_in_link(
                    repository,
                    state_staged,
                    &Mount::root(),
                    relative_path,
                    node_link,
                    &refusal,
                    cache,
                )
                .await?,
            );
            continue;
        }

        let collected = files_to_resolve(
            repository,
            state_staged,
            relative_path,
            node_link,
            refusal.clone(),
        )
        .await?;
        files.extend(
            collected
                .files
                .into_iter()
                .map(|(path, node_link)| (root.clone(), path, node_link)),
        );
        mounts.extend(collected.mounts);
        for (mount, mounted) in collected.links {
            files.append(
                &mut files_to_resolve_in_link(
                    repository,
                    state_staged,
                    &Mount::root(),
                    mount,
                    mounted,
                    &refusal,
                    cache,
                )
                .await?,
            );
        }
    }

    if paths.len() > 1 {
        RelativePath::keep_first_of_each(&mut files, |(_, path, _)| path);
    }
    let mounts = Box::pin(refusal.check_mounts(operation, mounts, stage::MergeParent::Mine))
        .await
        .forward::<MergeError>("checking the conflicts at link mounts")?;
    for touched in cache.touched_links.values_mut().flatten() {
        Box::pin(touched.mount_resolves.check(
            operation,
            &touched.refusal,
            stage::MergeParent::Mine,
        ))
        .await
        .forward::<MergeError>("checking the conflicts at link mounts")?;
    }
    let mut resolving = Vec::with_capacity(files.len());
    for (mapping, file_path, node_link) in files {
        check_cancelled()?;
        if let Some(read) = read_resolved_file(operation, &mapping, &file_path, node_link).await? {
            resolving.push((mapping, file_path, node_link, read));
        }
    }
    let (trees, currents) = current_files_of(
        operation,
        (repository, state_staged, state_current),
        &refusal,
        &resolving,
    )
    .await?;
    {
        let mut kept = Vec::new();
        let mut decided = Vec::with_capacity(resolving.len());
        for ((mapping, file_path, node_link, read), current) in resolving.iter().zip(&currents) {
            if mapping.repository.id != repository.id {
                continue;
            }
            decided.push(file_path.as_lowercase_str());
            if let Some(current) = current {
                decided.push(current.path().as_lowercase_str());
            }
            if !read.absent && read.node.is_file() {
                kept.push(stage::KeptFile::new(
                    file_path.clone(),
                    Some(node_link.node),
                    (node_link.node, read.node),
                ));
            }
        }
        decided.sort_unstable();
        refusal
            .refuse_keeping_twice((&kept, &[]), &decided, state_current)
            .await
            .forward::<MergeError>("checking that the resolve keeps each file once")?;
    }
    check_cancelled()?;
    let writing = no_cancel();
    let directories = resolve_files(
        operation,
        (repository, state_current),
        (resolving, currents, trees.as_ref()),
        merge_type,
        cache,
    )
    .await?;
    Ok((mounts, directories, writing))
}

/// Resolves each of `resolving`, the conflicts of files a resolve marks resolved as read, where
/// `currents` holds the current branch's copy of each at another path, which `trees` found
/// ([`resolve_file`]), and answers the directories of the main repository's merge above them that
/// carry an unresolved conflict of their own; `state_current` is the side [`resolve_single_file`]
/// takes for a file of `repository`, the main repository. Those of a linked repository's merge go
/// to its entry in `cache`, which [`pin_touched_links`] settles, looked up once for consecutive
/// files of one linked repository. A function of its own, so that what it holds across its awaits
/// is not reserved in every state of [`resolve_paths`].
async fn resolve_files(
    operation: &Arc<InstanceWriteOperationImpl>,
    (repository, state_current): (&Arc<RepositoryContext>, &Arc<State>),
    (resolving, currents, trees): (
        Vec<ReadFile>,
        Vec<Option<stage::CurrentFile>>,
        Option<&stage::PlainResolveTrees>,
    ),
    merge_type: MergeType,
    cache: &mut ResolveCache,
) -> Result<stage::ConflictedDirectories, MergeError> {
    let mut directories = stage::ConflictedDirectories::default();
    let mut last_touched: Option<&mut TouchedLink> = None;
    for ((mapping, file_path, node_link, read), current) in resolving.into_iter().zip(currents) {
        let side = (mapping.repository.id == repository.id).then_some(state_current.as_ref());
        let resolved = resolve_file(
            operation,
            (&mapping, side),
            (file_path, node_link),
            (read, current.zip(trees)),
            merge_type,
        )
        .await?;
        let Some(parent) = resolved else {
            continue;
        };
        let found_in = if side.is_some() {
            &mut directories
        } else {
            if !last_touched
                .as_ref()
                .is_some_and(|touched| Arc::ptr_eq(&touched.state, &mapping.state))
            {
                last_touched = cache.touched_holding(&mapping.state);
            }
            match last_touched.as_mut() {
                Some(touched) => &mut touched.directories,
                None => {
                    return Err(MergeError::internal(
                        "A file resolved inside a link holds a state the resolve did not reach",
                    ));
                }
            }
        };
        found_in
            .find_from(&mapping.repository, &mapping.state, parent)
            .await
            .forward::<MergeError>("finding the conflicted directories above a resolved file")?;
    }
    Ok(directories)
}

/// Settles the conflicts at link mounts checked inside each repository `cache` reached, in its
/// staged state, which [`pin_touched_links`] pins, finding the directories above them that carry
/// a conflict of their own into [`TouchedLink::directories`]. Answers the branches the links taken
/// need, by repository.
async fn settle_nested_mounts(
    operation: &Arc<InstanceWriteOperationImpl>,
    token: &RepositoryWriteToken,
    cache: &mut ResolveCache,
) -> Result<Vec<(Arc<RepositoryContext>, stage::MissingLinkBranches)>, MergeError> {
    let mut missing = Vec::new();
    for touched in cache.touched_links.values_mut().flatten() {
        if touched.mount_resolves.is_empty() {
            continue;
        }
        let mine = State::deserialize(touched.link_context.clone(), touched.state.parent_self())
            .await
            .forward::<MergeError>("reading this branch's side of the linked repository")?;
        let branch = link::parent_branch(&mine, &touched.link_context)
            .await
            .forward::<MergeError>("reading the linked repository's branch")?;
        missing.extend(
            Box::pin(touched.mount_resolves.settle(
                operation,
                token,
                branch,
                &mut touched.directories,
            ))
            .await
            .forward::<MergeError>("resolving the conflicts at link mounts")?,
        );
    }
    Ok(missing)
}

/// Marks `paths` resolved in the merge in progress that `merge_type` names, and each directory
/// above a file it marks or a conflict at a link mount it settles that carries a conflict of its
/// own, where nothing below the directory is left in conflict ([`stage::ConflictedDirectories`]).
///
/// A cancel of the call stops it in its reads and refusals ([`resolve_paths`]) and at one check
/// before its first write; from there to the end it takes no cancel, a stretch the paths, the
/// links and the staged nodes below each conflicted directory above the conflicts it settles
/// bound. The reads include one diff of the current revision against the merged side, where a
/// resolved file's copy in the current revision is found by its file ID
/// ([`stage::plain_resolve_current_files`]), and one walk of the merge's staged directories, where
/// a side holds no node of a file the resolve keeps by node ID
/// ([`stage::ResolveRefusal::refuse_keeping_twice`]).
pub async fn merge_resolve(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    merge_type: MergeType,
) -> Result<(), MergeError> {
    let (state_current, state_staged, branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let state_staged = state_staged.unwrap_or_else(|| state_current.clone());

    validate_merge_type(repository.clone(), state_staged.clone(), merge_type).await?;

    if !state_staged.is_conflict() {
        return Err(MergeError::internal("No conflict to resolve"));
    }

    let paths = if paths.is_empty() {
        LoreArray::from_vec(vec![LoreString::from(".")])
    } else {
        paths
    };

    let mut selected =
        select_link_pin_paths(&repository, &state_staged, paths.as_slice(), true).await?;
    let paths = LoreArray::from_vec(std::mem::take(&mut selected.remaining));

    let mut cache = ResolveCache::default();

    // One operation covers every path: resolving reads the working tree to tell a conflict still
    // marked up from one settled, and stages a deleted or missing file from it, removing a
    // directory only the merge's change of the file kept.
    let (missing, _resolving) = if paths.is_empty() {
        check_cancelled()?;
        (None, no_cancel())
    } else {
        let (missing, resolving) = with_write_operation(&repository, token, async |operation| {
            let (mounts, directories, resolving) = resolve_paths(
                &operation,
                &repository,
                &state_staged,
                &state_current,
                &paths,
                merge_type,
                &mut cache,
            )
            .await?;
            let (mut missing, _) = Box::pin(mounts.settle_with_directories(
                &operation,
                token,
                branch,
                directories,
                merge_type,
            ))
            .await
            .forward::<MergeError>(
                "resolving the conflicts at link mounts and the directories above them",
            )?;
            // On a dry run the checks stand for settling the conflicts at link mounts inside
            // linked repositories, which writes their staged states and merges.
            if !execution_context().globals().dry_run() {
                missing
                    .absorb(Box::pin(settle_nested_mounts(&operation, token, &mut cache)).await?);
            }
            Box::pin(pin_touched_links(
                &operation,
                (&repository, &state_staged),
                token,
                cache,
                merge_type,
            ))
            .await?;
            Ok::<_, MergeError>((missing, resolving))
        })
        .await?;
        (Some(missing), resolving)
    };

    // Settled once the files resolved, so a refused resolve leaves every row unsettled. Naming an
    // unsettled row without a side keeps the row this branch holds, which is what the working tree
    // holds at the mount.
    if !selected.is_empty() {
        Box::pin(settle_link_pins(
            &repository,
            &state_staged,
            token,
            selected,
            LoreLinkPinResolution::Mine,
            link::LinkPinRealize::WorkingTree,
        ))
        .await?;
    }

    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing staged state")?;
    crate::instance::store_staged_anchor(&repository, signature)
        .await
        .forward::<MergeError>("storing staged anchor")?;
    if let Some(missing) = missing {
        missing
            .create(&repository)
            .await
            .forward::<MergeError>("creating the branches the resolved links follow")?;
    }

    match merge_type {
        MergeType::CherryPick => {
            event::LoreEvent::CherryPickResolveRevision(LoreCherryPickResolveRevisionEventData {
                repository: repository.id,
                revision: signature,
            })
            .send();
        }
        MergeType::BranchMerge => {
            event::LoreEvent::BranchMergeResolveRevision(LoreBranchMergeResolveRevisionEventData {
                repository: repository.id,
                revision: signature,
            })
            .send();
        }
        MergeType::Revert => {
            event::LoreEvent::RevertResolveRevision(LoreRevertResolveRevisionEventData {
                repository: repository.id,
                revision: signature,
            })
            .send();
        }
        MergeType::None => {
            return Err(MergeError::internal("No merge is in progress"));
        }
    }

    Ok(())
}

/// Report every conflict the open merge still holds, files and link rows alike.
pub async fn merge_conflicts_list(repository: Arc<RepositoryContext>) -> Result<(), MergeError> {
    let (state_current, state_staged, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    let Some(state_staged) = state_staged else {
        return Ok(());
    };

    let diff_repository = repository.clone();
    let diff_current = state_current.clone();
    let diff_staged = state_staged.clone();
    let mut changes = state::ChangeStream::spawn(async move |changes| {
        state::diff(
            diff_repository.clone(),
            diff_current,
            diff_repository,
            diff_staged,
            None,
            None,
            &changes,
            FilterMode::empty(),
        )
        .await
    });
    // Joined rather than raced, so a failure on one side still leaves the diff's task finished.
    let (reported, levels) = tokio::join!(
        async {
            let mut reported = ReportedLinks::default();
            while let Some(change) = changes.next().await {
                if change.flags.is_conflict_unresolved() {
                    report_conflict_file(change.path().as_str());
                }
                reported.note([&change]);
            }
            changes
                .finish()
                .await
                .forward::<MergeError>("walking the staged state for conflicts")?;
            Ok::<_, MergeError>(reported)
        },
        merged_link_levels(&repository, state_staged, current_branch, &[None]),
    );
    let levels =
        merged_link_conflicts(levels?, &reported?, UNRESOLVED_CONFLICTS, |_, _| ()).await?;
    for (level, files) in &levels {
        send_merged_level_conflicts(level, &files.files).await;
    }
    Ok(())
}

/// [`merge_conflicts_list`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_conflicts_list_boxed_in_debug(
    repository: Arc<RepositoryContext>,
) -> impl Future<Output = Result<(), MergeError>> + Send + 'static {
    merge_conflicts_list(repository)
}

/// The divergent link rows `paths` name in `state_staged`'s link merge state, and in those of the
/// links it merged, at every depth, with the paths that name something else, for the caller to
/// resolve as files. A folder names every row mounted under it, as it does every conflicted file
/// below it, so only a path naming a mount itself is left out of the files, unless the mount's
/// node is in conflict in the tree too, as a link both sides added is. With `unresolved_only`, a
/// row already settled is left as it is.
async fn select_link_pin_paths(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    paths: &[LoreString],
    unresolved_only: bool,
) -> Result<SelectedLinkPins, MergeError> {
    let repository_path = repository.require_path()?;
    let relative: Vec<Option<RelativePath>> = paths
        .iter()
        .map(|path| RelativePath::new_from_user_path(repository_path, path.as_str()).ok())
        .collect();
    let mut claimed = vec![false; paths.len()];
    let mut selected = select_link_pins_at(
        repository,
        state_staged,
        &Mount::root(),
        &relative,
        unresolved_only,
        &mut claimed,
    )
    .await?;
    selected.remaining = paths
        .iter()
        .zip(claimed)
        .filter(|(_, claimed)| !claimed)
        .map(|(path, _)| path.clone())
        .collect();
    Ok(selected)
}

/// [`select_link_pin_paths`] in `state_staged`, the staged state of a repository the working tree
/// materializes at `mount`, setting `claimed` for each of `relative` that names a mount itself.
async fn select_link_pins_at(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    mount: &Mount,
    relative: &[Option<RelativePath>],
    unresolved_only: bool,
    claimed: &mut [bool],
) -> Result<SelectedLinkPins, MergeError> {
    if state_staged.link_merge_hash().is_zero() {
        return Ok(SelectedLinkPins::default());
    }
    let entries = state_staged
        .deserialize_link_merge_state(repository.clone())
        .await
        .forward::<MergeError>("deserializing link merge state")?;
    let mut selected = SelectedLinkPins::default();
    let mut conflicts = Vec::new();
    let mut shared_mounts: HashMap<(RepositoryId, Hash), Vec<Mount>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let link_path = state_staged
            .link_merge_entry_path(repository.clone(), entry)
            .await
            .forward::<MergeError>("resolving link node path")?;
        let Ok(link_path) = RelativePath::from_str(&link_path);
        let shown = mount.spell(&link_path);
        if entry.is_conflict() {
            let node_conflicted = state_staged
                .node(repository.clone(), entry.local_node)
                .await
                .forward::<MergeError>("reading the link node")?
                .is_staged_merge_conflict();
            conflicts.push((index, link_path, shown, node_conflicted));
            continue;
        }
        let Some(shown) = shown else {
            continue;
        };
        let link_node = state_staged
            .node(repository.clone(), entry.local_node)
            .await
            .forward::<MergeError>("reading the link node")?;
        let link_context = repository.to_link_context(entry.base.repository).await;
        let link_state = state::State::deserialize(link_context.clone(), link_node.address.hash)
            .await
            .forward::<MergeError>("deserializing the merged link's state")?;
        let link_mount = Mount::of_link(&link_context, &link_state, link_node.child, shown)
            .await
            .forward::<MergeError>("resolving the path the link exposes")?;
        let nested = Box::pin(select_link_pins_at(
            &link_context,
            &link_state,
            &link_mount,
            relative,
            unresolved_only,
            claimed,
        ))
        .await?;
        shared_mounts
            .entry((link_context.id, link_node.address.hash))
            .or_default()
            .push(link_mount);
        if nested.is_empty() {
            continue;
        }
        selected.absorb_nested(NestedLinkPins {
            link_path,
            local_node: entry.local_node,
            link_context,
            pinned: link_node.address.hash,
            branch: entry.base.branch,
            selected: nested,
        });
    }

    let settles = |entry: &LinkMergeEntry| entry.is_unresolved() || !unresolved_only;
    let mut repositories = HashSet::new();
    for (relative, claimed) in relative.iter().zip(claimed.iter_mut()) {
        let Some(relative) = relative else {
            continue;
        };
        for (index, _, shown, node_conflicted) in &conflicts {
            let Some(shown) = shown else {
                continue;
            };
            if relative.is_empty() || relative.covers_ignore_case(shown) {
                if settles(&entries[*index]) {
                    repositories.insert(entries[*index].target.repository);
                }
                *claimed |=
                    relative.as_lowercase_str() == shown.as_lowercase_str() && !node_conflicted;
            }
        }
    }
    // One pin holds every link of the holder to a repository, so a row settles with its siblings.
    for (index, link_path, shown, _) in conflicts {
        let entry = &entries[index];
        if !repositories.contains(&entry.target.repository) || !settles(entry) {
            continue;
        }
        selected.rows.insert(
            index,
            SelectedLinkRow {
                shown: shown.map(|shown| shown.as_str().to_string()),
                link_path: link_path.as_str().to_string(),
            },
        );
    }
    // A row the mount it was selected through leaves out may be held by another mount.
    for nested in &mut selected.nested {
        let mounts = shared_mounts
            .get(&(nested.link_context.id, nested.pinned))
            .map_or(&[][..], Vec::as_slice);
        for row in nested.selected.rows.values_mut() {
            if row.shown.is_none() {
                row.shown = mounts
                    .iter()
                    .find_map(|mount| mount.spell_str(&row.link_path))
                    .map(|shown| shown.as_str().to_string());
            }
        }
    }
    selected.entries = entries;
    Ok(selected)
}

/// What [`select_link_pin_paths`] found for a resolve.
#[derive(Default)]
struct SelectedLinkPins {
    entries: Vec<LinkMergeEntry>,
    /// The rows to settle, by index in `entries`.
    rows: BTreeMap<usize, SelectedLinkRow>,
    /// The links merged in their own right whose own rows, or those of links nested in them, the
    /// resolve settles.
    nested: Vec<NestedLinkPins>,
    /// The paths left for the file resolve.
    remaining: Vec<LoreString>,
}

impl SelectedLinkPins {
    fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.nested.is_empty()
    }

    /// Adds `nested`, merged with the link pinning the same revision of its repository, at every
    /// depth: the mounts pinning one revision share its state, so their rows settle in it once.
    fn absorb_nested(&mut self, nested: NestedLinkPins) {
        let Some(shared) = self.nested.iter_mut().find(|shared| {
            shared.link_context.id == nested.link_context.id && shared.pinned == nested.pinned
        }) else {
            self.nested.push(nested);
            return;
        };
        for (index, row) in nested.selected.rows {
            let kept = shared.selected.rows.entry(index).or_insert(row.clone());
            if kept.shown.is_none() {
                *kept = row;
            }
        }
        for inner in nested.selected.nested {
            shared.selected.absorb_nested(inner);
        }
    }
}

/// A divergent row a resolve settles.
#[derive(Clone)]
struct SelectedLinkRow {
    /// The link's path in the repository holding it.
    link_path: String,
    /// The link's path in the working tree, `None` where no mount holds it.
    shown: Option<String>,
}

/// A link merged in its own right holding rows a resolve settles.
struct NestedLinkPins {
    /// The link's path in the repository holding it.
    link_path: RelativePath,
    local_node: NodeID,
    link_context: Arc<RepositoryContext>,
    /// The revision the link pins, which every mount pinning it shares.
    pinned: Hash,
    /// The branch the link's row stores.
    branch: BranchId,
    selected: SelectedLinkPins,
}

/// A row settled inside a nested link, realized at its mount once every row is checked.
struct NestedPinChange {
    link_context: Arc<RepositoryContext>,
    target: link::LinkPinRealizeTarget,
}

/// Settle `selected`'s rows in `state_staged` to `resolution`, writing each chosen row with its
/// mount and realizing it as `realize` says. The rows of the links nested in it are settled in
/// their own states, as `state_staged` holds them, each such link restaged, and the rows realized
/// at their own mounts. Every row is checked against the working tree first, so a refused one
/// leaves the working tree as the staged state describes it. The caller owns the write of
/// `state_staged`. Returns the nested rows a `StateOnly` settle leaves to realize.
///
/// A link holding neither recorded side carries work staged inside it since the merge started, or
/// the result of its own merge: mine keeps it, and theirs is refused rather than discard it.
///
/// Only a resolve naming a link row settles one, so its callers box it rather than hold it.
async fn settle_link_pins(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    token: &RepositoryWriteToken,
    selected: SelectedLinkPins,
    resolution: LoreLinkPinResolution,
    realize: link::LinkPinRealize,
) -> Result<Vec<NestedPinChange>, MergeError> {
    let SelectedLinkPins {
        mut entries,
        rows,
        nested,
        ..
    } = selected;
    let settles_rows = !rows.is_empty();
    let mut chosen = Vec::with_capacity(rows.len());
    let mut changes = Vec::new();
    let mut settled = Vec::with_capacity(rows.len());
    for (index, row) in rows {
        let SelectedLinkRow { link_path, shown } = row;
        let named = shown.as_deref().unwrap_or(&link_path).to_string();
        let entry = entries
            .get_mut(index)
            .ok_or_else(|| MergeError::internal("Link merge state changed during the resolve"))?;
        let current = link::resolve_link_at_path(state_staged, repository.clone(), &link_path)
            .await
            .forward::<MergeError>("resolving the link to settle")?;
        let current_row = current
            .link_reference
            .with_signature(current.link_node.address.hash);
        let holds = |row: &LinkReference, mount: NodeID| {
            current_row.stores_same(row) && current.link_node.child == mount
        };
        let write = match resolution {
            LoreLinkPinResolution::Mine => {
                holds(&entry.source, entry.source_mount)
                    && !holds(&entry.target, entry.target_mount)
            }
            LoreLinkPinResolution::Theirs if holds(&entry.source, entry.source_mount) => false,
            LoreLinkPinResolution::Theirs if holds(&entry.target, entry.target_mount) => true,
            LoreLinkPinResolution::Theirs => {
                return Err(InvalidArguments {
                    reason: format!(
                        "{named} holds changes staged since the merge started, which taking the \
                         merged branch's row would discard; commit or unstage them first, or \
                         resolve {named} on its own"
                    ),
                }
                .into());
            }
        };
        entry.set_resolution(LinkMergeResolution::from(resolution));
        if write && let Some((row, mount)) = entry.resolved_reference() {
            if matches!(realize, link::LinkPinRealize::StateOnly)
                && let Some(shown) = &shown
            {
                let Ok(shown_path) = RelativePath::from_str(shown);
                changes.push(NestedPinChange {
                    link_context: current.link_context.clone(),
                    target: link::LinkPinRealizeTarget {
                        link_path: shown_path,
                        old_signature: current.link_node.address.hash,
                        new_signature: row.signature(),
                        current_node: current.link_node.child,
                        mount_source: link::LinkMountSource::Node(mount),
                    },
                });
            }
            chosen.push((link_path, row, mount));
        }
        settled.push(named);
    }

    let mut restaged = Vec::with_capacity(nested.len());
    for NestedLinkPins {
        link_path,
        local_node,
        link_context,
        branch,
        selected,
        ..
    } in nested
    {
        let link_node = state_staged
            .node(repository.clone(), local_node)
            .await
            .forward::<MergeError>("reading the link node")?;
        let link_state = state::State::deserialize(link_context.clone(), link_node.address.hash)
            .await
            .forward::<MergeError>("deserializing the merged link's state")?;
        changes.extend(
            Box::pin(settle_link_pins(
                &link_context,
                &link_state,
                token,
                selected,
                resolution,
                link::LinkPinRealize::StateOnly,
            ))
            .await?,
        );
        let signature = link_state
            .serialize(link_context.clone(), token)
            .await
            .forward::<MergeError>("serializing the merged link's state")?;
        restaged.push((link_path, link_node, link_context, branch, signature));
    }

    let realizes = matches!(realize, link::LinkPinRealize::WorkingTree);
    if realizes {
        with_write_operation(repository, token, async |operation| {
            for (link_path, row, mount) in &chosen {
                link::verify_resolved_link_pin(
                    &operation,
                    repository,
                    state_staged,
                    link_path,
                    row,
                    *mount,
                )
                .await
                .forward::<MergeError>("checking the resolved link pin against the working tree")?;
            }
            for change in &changes {
                link::verify_link_pin_change(
                    &operation,
                    repository,
                    &change.link_context,
                    change.target.clone(),
                )
                .await
                .forward::<MergeError>("checking the resolved link pin against the working tree")?;
            }
            Ok::<_, MergeError>(())
        })
        .await?;
    }

    for (link_path, row, mount) in chosen {
        link::apply_resolved_link_pin(
            repository.clone(),
            state_staged,
            &link_path,
            row,
            mount,
            realize.with_token(token),
        )
        .await
        .forward::<MergeError>("applying the resolved link pin")?;
    }
    for (link_path, link_node, link_context, branch, signature) in restaged {
        link::stage_link_pin(
            repository.clone(),
            state_staged,
            &link_context,
            link_path,
            link_node,
            link_node.address.hash,
            signature,
            branch,
            link::LinkMountSource::SamePath,
            link::LinkPinWrite::StateOnly,
        )
        .await
        .forward::<MergeError>("staging the merged link's settled rows")?;
        link::repin_staged_mounts(
            state_staged,
            repository,
            link_context.id,
            branch,
            signature,
            |row| row.signature == link_node.address.hash,
            None,
        )
        .await
        .forward::<MergeError>("staging the merged link's settled rows")?;
    }
    if realizes {
        with_write_operation(repository, token, async |operation| {
            for change in changes.drain(..) {
                link::realize_link_pin_change_in_operation(
                    &operation,
                    repository.clone(),
                    change.link_context,
                    change.target,
                    false,
                )
                .await
                .forward::<MergeError>("realizing the resolved link pin")?;
            }
            Ok::<_, MergeError>(())
        })
        .await?;
    }
    for link_path in settled {
        event::LoreEvent::BranchMergeLinkPinResolved(LoreBranchMergeLinkPinResolvedEventData {
            link_path: LoreString::from(link_path.as_str()),
            resolution,
        })
        .send();
    }

    if settles_rows {
        state_staged
            .serialize_link_merge_state(repository.clone(), &entries)
            .await
            .forward::<MergeError>("serializing link merge state")?;
    }
    Ok(changes)
}

async fn merge_resolve_side(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
    parent: stage::MergeParent,
    resolution: LoreLinkPinResolution,
) -> Result<(), StageError> {
    validate_merge_type(repository.clone(), None, MergeType::BranchMerge)
        .await
        .forward::<StageError>("Failed to deserialize revision state")?;

    let state_staged = staged_state(&repository)
        .await
        .forward::<StageError>("Failed to deserialize staged state")?;
    // No path names every conflict, files and link rows alike.
    let paths = if paths.is_empty() {
        vec![LoreString::from(".")]
    } else {
        paths.as_slice().to_vec()
    };
    let mut selected = select_link_pin_paths(&repository, &state_staged, &paths, false)
        .await
        .forward::<StageError>("Failed to select link pin conflicts")?;

    // The files go first, so a refused resolve leaves every row it named unsettled.
    if selected.is_empty() || !selected.remaining.is_empty() {
        Box::pin(stage::stage_from_parent_revision(
            repository.clone(),
            token,
            LoreArray::from_vec(std::mem::take(&mut selected.remaining)),
            parent,
        ))
        .await?;
    } else {
        check_cancelled()?;
    }
    let _settling = no_cancel();
    if selected.is_empty() {
        return Ok(());
    }

    let state_staged = staged_state(&repository)
        .await
        .forward::<StageError>("Failed to deserialize staged state")?;
    Box::pin(settle_link_pins(
        &repository,
        &state_staged,
        token,
        selected,
        resolution,
        link::LinkPinRealize::WorkingTree,
    ))
    .await
    .forward::<StageError>("Failed to resolve link pin conflict")?;
    let signature = state_staged
        .serialize(repository.clone(), token)
        .await
        .forward::<StageError>("Failed to serialize staged state")?;
    crate::instance::store_staged_anchor(&repository, signature)
        .await
        .forward::<StageError>("Failed to store staged anchor")
}

/// The staged state, or the current one where nothing is staged.
async fn staged_state(repository: &Arc<RepositoryContext>) -> Result<Arc<State>, MergeError> {
    let (state_current, state_staged, _branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;
    Ok(state_staged.unwrap_or(state_current))
}

pub async fn merge_resolve_mine(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), StageError> {
    merge_resolve_side(
        repository,
        token,
        paths,
        stage::MergeParent::Mine,
        LoreLinkPinResolution::Mine,
    )
    .await
}

/// [`merge_resolve_mine`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_resolve_mine_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<(), StageError>> + Send + '_ {
    merge_resolve_mine(repository, token, paths)
}

pub async fn merge_resolve_theirs(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> Result<(), StageError> {
    merge_resolve_side(
        repository,
        token,
        paths,
        stage::MergeParent::Theirs,
        LoreLinkPinResolution::Theirs,
    )
    .await
}

/// [`merge_resolve_theirs`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_resolve_theirs_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: LoreArray<LoreString>,
) -> impl Future<Output = Result<(), StageError>> + Send + '_ {
    merge_resolve_theirs(repository, token, paths)
}

#[derive(Clone, Debug)]
pub struct MergeIntoOptions {
    /// Message to use
    pub message: String,
    /// Optional link path to scope the merge to a single linked repository
    pub link: Option<String>,
    /// Skip link discovery entirely; merge only the main repository.
    pub ignore_links: bool,
    /// Metadata keys carried from the current branch onto the revision created
    /// on the target branch.
    pub inherit_metadata: MetadataInherit,
    /// Metadata set on the revision created on the target branch, over the keys the merge carries
    /// and writes.
    pub metadata: MetadataEntries,
}

/// A change to a file or directory, as [`merge_metadata_task`] takes it.
pub(crate) struct ChangedFile {
    /// The path it ends at.
    path: RelativePath,
    /// The node of the source it takes, or `None` for the node the source holds at the path.
    source: Option<NodeID>,
    /// Whether the change leaves the same file at the path as before.
    in_place: bool,
    /// Whether the dependencies of the file are merged. Where they aren't, the copy goes onto whatever
    /// both states hold at the path.
    merges: bool,
}

impl ChangedFile {
    /// `change`, which takes node `source` of the source, or the one it holds at the path.
    pub(crate) fn new(change: &NodeChange, source: Option<NodeID>) -> Self {
        Self {
            path: change.path().clone(),
            source,
            in_place: stays_in_place(change),
            merges: true,
        }
    }

    /// `change`, as [`Self::new`] takes it, for a merge that merges no dependencies.
    pub(crate) fn copied(change: &NodeChange, source: Option<NodeID>) -> Self {
        Self {
            merges: false,
            ..Self::new(change, source)
        }
    }
}

/// The metadata [`merge_metadata_task`] copied for a file.
pub(crate) struct CopiedMetadata {
    /// The block of the source it read the metadata from.
    pub(crate) source_block: Arc<NodeFileMetadataBlock>,
    /// The copy, whose dependencies name the other files by their nodes in the source.
    pub(crate) file: CopiedFile,
}

/// Copies the file metadata of `file` in `state_source` onto its path in `state_staged`, where both
/// states hold it. `None` where either state holds nothing there, and for a merge that merges
/// dependencies, where both sides made the change and the source holds another file there than the
/// staged one, or where the staged one is of another kind, as where a merge loses a moved file at a
/// path it puts a directory at.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub(crate) fn merge_metadata_task(
    repository: Arc<RepositoryContext>,
    file: ChangedFile,
    state_source: Arc<State>,
    state_staged: Arc<State>,
) -> impl Future<Output = Result<Option<CopiedMetadata>, MergeError>> {
    async move {
        let source = match file.source {
            Some(node) => node,
            None => match state_source
                .locate_node(repository.clone(), file.path.as_str())
                .await
            {
                Ok(found) if found.is_valid() => found.identity().node,
                _ => {
                    lore_debug!(
                        "Merge metadata skipped due to missing 'source' node for {}",
                        file.path
                    );
                    return Ok(None);
                }
            },
        };
        let metadata_node = node::node_to_file_metadata(source);
        let source_block = state_source
            .block_file_metadata(
                repository.clone(),
                NodeFileMetadataBlock::index(metadata_node),
            )
            .await
            .forward::<MergeError>("deserializing metadata block")?;
        let held = source_block
            .read()
            .node(NodeFileMetadata::index(metadata_node))
            .metadata;

        let staged = match state_staged
            .locate_node(repository.clone(), file.path.as_str())
            .await
        {
            Ok(found) if found.is_valid() => found.identity().node,
            _ => {
                lore_debug!(
                    "Merge metadata skipped due to missing 'staged' node for {}",
                    file.path
                );
                return Ok(None);
            }
        };
        if file.merges && (file.source.is_none() || !held.is_zero()) {
            let (theirs, ours) = tokio::try_join!(
                state_source.live_node(&repository, source),
                state_staged.live_node(&repository, staged)
            )
            .forward::<MergeError>("reading a file both sides hold at a path")?;
            let one = theirs.zip(ours).is_some_and(|(theirs, ours)| {
                let alike = theirs.address.context == ours.address.context
                    || theirs.address.hash == ours.address.hash;
                theirs.node_type() == ours.node_type() && (alike || file.source.is_some())
            });
            if !one {
                return Ok(None);
            }
        }
        let own = state_staged
            .replace_file_metadata_hash(repository.clone(), staged, held)
            .await
            .forward::<MergeError>("deserializing staged metadata block")?;
        lore_trace!("Merged metadata for {}", file.path);
        Ok(Some(CopiedMetadata {
            source_block,
            file: CopiedFile {
                staged,
                source,
                held,
                own,
                in_place: file.in_place,
            },
        }))
    }
}

/// Whether the file `change` ends at is the one it starts from, changed or moved.
fn stays_in_place(change: &NodeChange) -> bool {
    change.from.mapping.node.is_valid_node_id()
        && change.from.address.context == change.to.address.context
}

/// Whether `changes` move a file, or put one in place of another.
fn relocates_files(changes: &[NodeChange]) -> bool {
    replaces_files(changes) || moves_files(changes)
}

/// Whether one of `changes` puts a file in place of another.
fn replaces_files(changes: &[NodeChange]) -> bool {
    changes.iter().any(|change| {
        change.action != FileAction::Delete
            && change.from.mapping.node.is_valid_node_id()
            && !stays_in_place(change)
    })
}

/// Whether one of `changes` moves a file, or two can move a directory or a link, which the diff
/// reports as deleted and added.
fn moves_files(changes: &[NodeChange]) -> bool {
    let (mut deletes, mut adds) = (false, false);
    changes.iter().any(|change| {
        let file = NodeFlags::File;
        deletes |= change.action == FileAction::Delete && !change.from.flags.contains(file);
        adds |= change.action == FileAction::Add && !change.to.flags.contains(file);
        change.action == FileAction::Move || (deletes && adds)
    })
}

/// What a merge changes in the files of one repository, for [`merge_file_metadata`].
pub(crate) struct MergedChanges<'a> {
    base: Hash,
    /// The tree of the revision merged into, which the staged tree is built on.
    target: &'a Arc<State>,
    /// The changes staged as the merged side made them.
    changes: Arc<Vec<NodeChange>>,
    /// The conflicts the merge settled by merging both sides' texts into the target's file, each
    /// the merged side's change and the target's.
    settled: &'a [(NodeChange, NodeChange)],
    /// The other conflicts, settled by the merge out of view or not, each alike.
    conflicts: &'a [(NodeChange, NodeChange)],
    /// The files of the grafts, whose metadata is copied already ([`apply_diff_grafts`]).
    grafted: CopiedFiles,
}

impl<'a> MergedChanges<'a> {
    /// `changes` from the revision of `target` onto it, with no conflict and no graft.
    pub(crate) fn onto(target: &'a Arc<State>, changes: Arc<Vec<NodeChange>>) -> Self {
        Self {
            base: target.revision(),
            target,
            changes,
            settled: &[],
            conflicts: &[],
            grafted: CopiedFiles::default(),
        }
    }
}

/// Copies the file metadata of each file `merged` changes from `state_source` onto `state_staged`,
/// and merges the dependencies of these files, of the grafted ones and of those whose texts were
/// merged ([`merge_copied`]).
///
/// With a conflict, the staged tree doesn't say yet which file ends on which node: each file keeps
/// the dependencies the merged side lists for it, by their nodes there, and a file in conflict the
/// target's metadata. So does each file of a merge that moves or replaces one.
async fn merge_file_metadata(
    repository: &Arc<RepositoryContext>,
    merged: MergedChanges<'_>,
    state_source: &Arc<State>,
    state_staged: &Arc<State>,
) -> Result<(), MergeError> {
    let MergedChanges {
        base,
        target,
        changes,
        settled,
        conflicts,
        grafted: mut copied,
    } = merged;
    let relocates = relocates_files(&changes);
    copied.extend(CopiedFiles::new(relocates));
    let merges = conflicts.is_empty() && !relocates;
    let mut tasks = JoinSet::new();
    // Another file can be at the path of a deleted one.
    let kept = changes
        .iter()
        .filter(|change| !merges || change.action != FileAction::Delete);
    for change in kept {
        lore_spawn!(
            tasks,
            merge_metadata_task(
                repository.clone(),
                if merges {
                    ChangedFile::new(change, state::merged_node(change, state_source))
                } else {
                    ChangedFile::copied(change, None)
                },
                state_source.clone(),
                state_staged.clone(),
            )
            .map(|copied| copied.map(|copied| copied.map(|copied| copied.file)))
        );
    }

    let mut failure = None;
    while let Some(result) = tasks.join_next().await {
        match result
            .map_err(|e| MergeError::internal_with_context(e, "task failure"))
            .and_then(|r| r)
        {
            Ok(file) => copied.add(file),
            Err(err) => failure = failure.or(Some(err)),
        }
    }

    if let Some(err) = failure {
        return Err(err);
    }
    if !conflicts.is_empty() {
        return Ok(());
    }
    let texts = |side: fn(&(NodeChange, NodeChange)) -> &NodeChange| {
        settled.iter().map(move |text| side(text).to.mapping.node)
    };
    for (state, nodes) in [
        (state_source, texts(|(source, _)| source)),
        (state_staged, texts(|(_, target)| target)),
    ] {
        load_records(repository, state, nodes)
            .await
            .forward::<MergeError>("reading the metadata of the merged texts")?;
    }
    for (source, target) in settled {
        let (source, staged) = (source.to.mapping.node, target.to.mapping.node);
        let metadata = async |state: &State, node| {
            state
                .file_metadata_hash(repository.clone(), node)
                .await
                .forward::<MergeError>("reading the metadata of a merged text")
        };
        copied.add(Some(CopiedFile {
            staged,
            source,
            held: metadata(state_source, source).await?,
            own: metadata(state_staged, staged).await?,
            in_place: true,
        }));
    }

    let trees = MergeTrees {
        base,
        source: state_source,
        target: target.revision(),
        target_tree: Some(target),
        staged: state_staged,
    };
    merge_copied(repository, trees, copied)
        .await
        .forward::<MergeError>("merging file dependencies")
}

/// Fails where a merge without a conflict can't read what merging the dependencies of the files it
/// changes reads, before it changes the working tree. One connected to its remote can read what its
/// store lacks, and reads nothing here. One that hasn't connected yet, as a cherry-pick hasn't, isn't
/// made to: that costs more than what is read here for a few files, and can fail. `trees` has the
/// target's tree as the merged one, and `grafted` the files of `grafts`.
///
/// A merge that changes a file with custom metadata is made on a tree of its own first
/// ([`merge_on_own_tree`]). One that moves or replaces a file merges no dependencies.
async fn check_dependencies_readable(
    repository: &Arc<RepositoryContext>,
    trees: MergeTrees<'_>,
    (changes, grafts, grafted): (&Arc<Vec<NodeChange>>, &[NodeChange], &CopiedFiles),
) -> Result<(), MergeError> {
    if let RemoteStatus::Connected(_) = repository.remote_status().await {
        return Ok(());
    }
    if grafted.relocates() || relocates_files(changes) {
        return Ok(());
    }
    let added = changes
        .iter()
        .filter(|change| change.action == FileAction::Add)
        .filter_map(|change| state::merged_node(change, trees.source));
    load_records(repository, trees.source, added)
        .await
        .forward::<MergeError>("reading the metadata of the added files")?;
    // Reading what the store lacks connects a client that can reach its remote.
    if let RemoteStatus::Connected(_) = repository.remote_status().await {
        return Ok(());
    }
    let mut files: Vec<NodeID> = grafted.files().iter().map(|file| file.source).collect();
    for change in changes.iter() {
        if change.action == FileAction::Delete {
            continue;
        }
        let node = match state::merged_node(change, trees.source) {
            Some(node) => Some(node),
            // Both sides made the change, and it names the target's node.
            None => {
                state::node_at_path(repository, trees.source, ROOT_NODE, change.path().as_str())
                    .await
                    .forward::<MergeError>("finding a file that both branches changed alike")?
            }
        };
        let Some(node) = node else { continue };
        // Where the target has metadata for a file the merged side adds, no dependencies are merged.
        // A record that can't be read here is read again in `hold_metadata`, which names the file.
        if change.action == FileAction::Add {
            let held = trees.source.file_metadata_hash(repository.clone(), node);
            if held.await.is_ok_and(|held| held.is_zero()) {
                continue;
            }
        }
        files.push(node);
    }
    files.retain(NodeIDExt::is_valid_node_id);
    if files.is_empty() {
        return Ok(());
    }
    let any = hold_metadata(repository, trees, &files).await;
    if any.forward::<MergeError>("reading the metadata of the files a merge changes")? {
        Box::pin(merge_on_own_tree(repository, trees, changes, grafts)).await?;
    }
    Ok(())
}

/// Merges `changes` and `grafts`, a merge without a conflict, with the metadata of its files, onto a
/// tree of the target read for it alone, which it drops: it reads what the merge itself does, and
/// changes no file. A cold path, for a client that isn't connected.
async fn merge_on_own_tree(
    repository: &Arc<RepositoryContext>,
    trees: MergeTrees<'_>,
    changes: &Arc<Vec<NodeChange>>,
    grafts: &[NodeChange],
) -> Result<(), MergeError> {
    let tree = state::State::deserialize(repository.clone(), trees.target)
        .await
        .forward::<MergeError>("reading the tree a merge changes")?;
    let (grafted, _) = copy_diff_grafts(repository, &tree, grafts).await?;
    // A merge stages what its view leaves out too.
    state::stage_tree_changes(&repository.to_full_tree_context(), &tree, changes)
        .await
        .forward::<MergeError>("merging the changes of files with metadata")?;
    let merged = MergedChanges {
        base: trees.base,
        grafted,
        ..MergedChanges::onto(trees.staged, changes.clone())
    };
    merge_file_metadata(repository, merged, trees.source, &tree).await?;
    Ok(())
}

/// Carry the keys `inherit` permits from the source revision onto the staged
/// state, and no others.
///
/// Runs before the operation writes the keys describing the revision it creates,
/// so one it does not write is left absent rather than inherited.
async fn merge_revision_metadata(
    repository: Arc<RepositoryContext>,
    state_source: Arc<State>,
    state_staged: Arc<State>,
    inherit: &MetadataInherit,
) -> Result<(), MergeError> {
    let metadata_hash = state_source.metadata_hash();
    if inherit.is_empty() || metadata_hash.is_zero() {
        state_staged.set_metadata_hash(Hash::default());
        return Ok(());
    }

    let mut metadata = Metadata::deserialize(repository.clone(), metadata_hash)
        .await
        .forward::<MergeError>("deserializing source revision metadata")?;

    if metadata.retain_inherited(inherit) == 0 {
        state_staged.set_metadata_hash(metadata_hash);
        return Ok(());
    }

    state_staged.set_metadata_hash(
        metadata
            .serialize(repository.clone())
            .await
            .forward::<MergeError>("serializing inherited revision metadata")?,
    );

    Ok(())
}

/// Merges the file metadata of the files `merged` changes, which leaves no conflict
/// ([`merge_file_metadata`]), and carries the keys of the revision's metadata `inherit` permits
/// ([`merge_revision_metadata`]).
pub(crate) async fn merge_metadata(
    repository: Arc<RepositoryContext>,
    merged: MergedChanges<'_>,
    state_source: Arc<State>,
    state_staged: Arc<State>,
    inherit: &MetadataInherit,
) -> Result<(), MergeError> {
    merge_file_metadata(&repository, merged, &state_source, &state_staged).await?;
    merge_revision_metadata(repository, state_source, state_staged, inherit).await
}

/// Record who performed the merge, leaving the key unset without an identity.
///
/// Called only by the branch-merge paths; a cherry-pick performs no merge.
fn stamp_merged_by(metadata: &mut Metadata, merger: &str) -> Result<(), MergeError> {
    if merger.is_empty() {
        return Ok(());
    }
    metadata
        .set_string(metadata::MERGED_BY, merger)
        .forward::<MergeError>("setting merged-by metadata")?;
    Ok(())
}

/// Link-scoped merge into: updates only the link pin on the target branch.
///
/// Instead of diffing all parent changes, this resolves the link in the current
/// and target states, updates the target's link pin to match the current state,
/// then commits and pushes the result to the target branch.
#[allow(clippy::too_many_arguments)]
async fn merge_into_link(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    target_branch: BranchId,
    message: String,
    state_current: Arc<State>,
    state_branch: Arc<State>,
    branch_latest: Hash,
    link_path: &str,
    inherit: &MetadataInherit,
    entries: &MetadataEntries,
) -> Result<(), MergeError> {
    // Resolve link in current state (source) to get the updated pin
    let link_path_owned = link_path.to_string();
    let current_link = link::resolve_link_at_path(&state_current, repository.clone(), link_path)
        .await
        .forward_with::<MergeError, _>(|| format!("link not found: {link_path_owned}"))?;

    // Prepare staged state from target branch latest
    let state_staged = state::State::deserialize(repository.clone(), state_branch.revision())
        .await
        .forward::<MergeError>("deserializing staged state")?;

    let target_link = link::resolve_link_at_path(&state_staged, repository.clone(), link_path)
        .await
        .forward_with::<MergeError, _>(|| format!("link not found: {link_path_owned}"))?;
    let link_path_rel =
        RelativePath::from_str(link_path).internal_with(|| format!("link: {link_path}"))?;
    link::stage_link_pin(
        repository.clone(),
        &state_staged,
        &current_link.link_context,
        link_path_rel,
        target_link.link_node,
        target_link.link_reference.signature,
        current_link.link_reference.signature,
        current_link.link_reference.branch,
        link::LinkMountSource::Node(current_link.link_node.child),
        link::LinkPinWrite::StateOnly,
    )
    .await
    .forward::<MergeError>("updating link pin")?;

    merge_revision_metadata(
        repository.clone(),
        state_current.clone(),
        state_staged.clone(),
        inherit,
    )
    .await?;

    let signature = commit_merge_into(
        &repository,
        token,
        &state_staged,
        target_branch,
        target_branch,
        [branch_latest, state_current.revision()],
        (message, entries),
    )
    .await?;

    let (mut revision, mut revision_number) = (signature, state_staged.revision_number());
    // A dry run pushes nothing: the push moves the branch on the remote.
    if !execution_context().globals().dry_run()
        && let Ok(remote) = repository.remote().await
    {
        (revision, revision_number) = push_merge_into(
            &repository,
            remote,
            &state_branch,
            &state_staged,
            signature,
            target_branch,
        )
        .await?;
    }

    LoreEvent::BranchMergeIntoRevision(LoreBranchMergeIntoRevisionEventData {
        revision,
        revision_number,
    })
    .send();

    Ok(())
}

/// Commits `state_staged`, the merge of `parents[1]` into `parents[0]`, on `branch` with
/// `message` and `entries`, writing nothing to the working tree. `rehash_branch` is the branch the
/// rehash commits linked content for. Returns the revision's signature.
async fn commit_merge_into(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_staged: &Arc<State>,
    branch: BranchId,
    rehash_branch: BranchId,
    parents: [Hash; 2],
    (message, entries): (String, &MetadataEntries),
) -> Result<Hash, MergeError> {
    let metadata_hash = state_staged.metadata_hash();
    let mut original_metadata = if metadata_hash.is_zero() {
        Metadata::new()
    } else {
        Metadata::deserialize(repository.clone(), metadata_hash)
            .await
            .forward::<MergeError>("deserializing metadata")?
    };
    stamp_merged_by(&mut original_metadata, &execution_context().user_id().await)?;

    let metadata = commit::prepare_commit_metadata(
        repository.clone(),
        original_metadata,
        branch,
        message,
        entries,
    )
    .await
    .forward::<MergeError>("preparing commit metadata")?;

    let (modified_times, delta) = commit::rehash_tree_in_operation(
        repository.clone(),
        token.share(),
        state_staged.clone(),
        metadata.clone(),
        rehash_branch,
    )
    .await
    .forward::<MergeError>("rehashing the merge revision")?;
    modified_times.discard();

    state_staged.reset_merge_conflict_flags();
    state_staged.set_parent_self(parents[0]);
    state_staged.set_parent_other(parents[1]);
    state_staged.set_metadata_hash(
        metadata
            .serialize(repository.clone())
            .await
            .forward::<MergeError>("serializing metadata")?,
    );

    let delta = delta.to_aligned::<NodeDelta>();
    commit::weave_changes(
        repository.clone(),
        state_staged.clone(),
        delta.as_type_slice::<NodeDelta>(),
    )
    .await
    .forward::<MergeError>("weaving history")?;

    state_staged
        .serialize_committed(repository.clone(), token)
        .await
        .forward::<MergeError>("serializing state")
}

/// Pushes `state_new`, committed on `state_branch`, to `branch`. Returns the revision the remote
/// holds and its number.
async fn push_merge_into(
    repository: &Arc<RepositoryContext>,
    remote: Arc<Connection>,
    state_branch: &Arc<State>,
    state_new: &Arc<State>,
    signature: Hash,
    branch: BranchId,
) -> Result<(Hash, u64), MergeError> {
    let fragments = state::collect_new_fragments(
        repository.clone(),
        state_branch.clone(),
        state_new.clone(),
        true,
        Arc::new(StoreRequestTracker::default()),
    )
    .await
    .forward::<MergeError>("collecting new fragments")?;

    let stats = Arc::new(PushProgress::new(execution_context().push_stats().clone()));
    let correlation_id = execution_context().globals().correlation_id.to_string();
    let storage_protocol = remote
        .session(repository.id, &correlation_id)
        .await
        .forward::<MergeError>("opening storage session")?;

    let missing_fragments = push_query(
        storage_protocol.clone(),
        fragments,
        remote.environment.max_query_batch(),
        execution_context().push_stats(),
    )
    .await
    .forward_any::<MergeError>("querying fragments")?;

    push_fragments(
        repository.clone(),
        storage_protocol,
        missing_fragments,
        stats,
    )
    .await
    .forward_any::<MergeError>("pushing fragments")?;

    push_merged_branch(repository, &remote, branch, signature).await
}

/// Moves `branch` on the remote to `signature`, a revision on top of its latest, and returns the
/// revision the remote holds and its number.
async fn push_merged_branch(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<Connection>,
    branch: BranchId,
    signature: Hash,
) -> Result<(Hash, u64), MergeError> {
    let response = remote
        .revision(repository.id)
        .await
        .forward::<MergeError>("acquiring revision protocol")?
        .branch_push(branch, signature, false, false)
        .await
        .map_err(refusal_as_internal)
        .forward::<MergeError>("pushing branch")?;

    if response.fast_forward_merged {
        return Err(MergeError::internal(format!(
            "Branch was fast-forward merged to revision {}",
            response.revision
        )));
    }
    if response.revision_number == 0 {
        return Err(MergeError::internal(format!(
            "Branch on remote has moved to revision {}",
            response.revision
        )));
    }
    Ok((response.revision, response.revision_number))
}

/// The links `merge into` brings in from one linked repository, with where they land.
struct IncomingLinksInto {
    link_context: Arc<RepositoryContext>,
    mounts: Vec<link::IncomingLink>,
    /// The revision the links land at.
    pin: Hash,
    /// Whether the repository holds no branch for the links to land on, which the merge creates
    /// at `pin`.
    missing_branch: bool,
    /// What the repository's merge, with the links it holds, committed for the links to land at.
    committed: CommittedInto,
}

/// What `merge into` commits for a linked repository's merge, with the links it holds.
#[derive(Default)]
struct CommittedInto {
    /// The merges to push, the innermost first.
    merged: Vec<LinkMergedInto>,
    /// The branches the links the nested merges bring in need.
    missing_branches: Vec<NestedMissingBranches>,
}

/// A linked repository's merge `merge into` commits, for it to push ahead of the main
/// repository's.
struct LinkMergedInto {
    link_context: Arc<RepositoryContext>,
    /// The branch the merge is committed on.
    branch: BranchId,
    state_branch: Arc<State>,
    state_new: Arc<State>,
    signature: Hash,
}

/// The following links `merge into` brings into `target_branch`, each repository's merged into
/// the branch they land on with the links it holds, as [`merge_incoming_into`] does. Before it
/// commits any, it refuses metadata over the size limit on each revision the merge commits, the
/// one on `target_branch` included ([`check_merge_metadata`]).
async fn merge_incoming_links_into(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_target: &Arc<State>,
    state_current: &Arc<State>,
    current_branch: BranchId,
    target_branch: BranchId,
    options: &MergeIntoOptions,
) -> Result<Vec<IncomingLinksInto>, MergeError> {
    // The target branch is merged into the current one, so it is the merge's base as well.
    let mut reached = FirstReaches::new();
    let incoming = plan_incoming_links(
        repository,
        (state_target, state_target, state_current),
        (current_branch, target_branch),
        &[repository.id],
        Some(&Mount::root()),
        &mut reached,
        LinkCheck::Commit,
    )
    .await?;
    // The merges are committed side by side, so none can pin another's.
    if let Some(shared) = reached
        .values()
        .filter(|reached| reached.shared)
        .min_by(|one, other| one.link_path.cmp(&other.link_path))
    {
        return Err(NotSupported {
            operation: format!(
                "merging into a branch where several links reach the repository of the link at \
                 {}. Switch to the target branch and merge this one with `lore branch merge \
                 start`",
                link::display_path(&shared.link_path)
            ),
        }
        .into());
    }
    let commit = Some(MergeCommit {
        message: &options.message,
        entries: Some(&options.metadata),
        longest_link_message: None,
    });
    check_merge_metadata(
        std::iter::once((repository, state_current.revision(), target_branch, commit)).chain(
            planned_merge_revisions(&[], &incoming).map(|(repository, source)| {
                (repository, source.revision, source.current_branch, commit)
            }),
        ),
        &options.inherit_metadata,
        &options.metadata,
    )
    .await?;
    merge_incoming_into(token, incoming, options).await
}

/// Merges the repository of each of `incoming` into the branch its links land on, with the links
/// it holds, and commits each merge there. A merge left with a conflict is refused, as
/// `merge into` has no working tree to resolve it in.
///
/// Each repository's merge is boxed: it holds a diff and a commit, and the path is taken only for
/// a link the merge brings in.
async fn merge_incoming_into(
    token: &RepositoryWriteToken,
    incoming: Vec<IncomingLinks>,
    options: &MergeIntoOptions,
) -> Result<Vec<IncomingLinksInto>, MergeError> {
    link::try_join_links(
        incoming
            .into_iter()
            .map(|incoming| {
                Box::pin(async move {
                    let IncomingLinks {
                        link_context,
                        mounts,
                        merge,
                    } = incoming;
                    let (pin, missing_branch, committed) = match merge {
                        IncomingMerge::Latest(pin) => (pin, false, CommittedInto::default()),
                        IncomingMerge::MissingBranch(pin) => (pin, true, CommittedInto::default()),
                        IncomingMerge::Joins => {
                            return Err(MergeError::internal(format!(
                                "joining the links at {} to a link merged before",
                                mounts[0].link_path
                            )));
                        }
                        IncomingMerge::Merge(source, nested) => {
                            let mut committed = CommittedInto::default();
                            let signature = commit_link_merge_into(
                                &link_context,
                                token,
                                source,
                                nested.map(|nested| *nested),
                                &mounts[0].link_path,
                                options,
                                &mut committed,
                            )
                            .await?;
                            (signature, false, committed)
                        }
                    };
                    Ok(IncomingLinksInto {
                        link_context,
                        mounts,
                        pin,
                        missing_branch,
                        committed,
                    })
                })
            })
            .collect(),
    )
    .await
}

/// The conflicts of a linked merge as [`crate::merge::merge_conflict_as_text`] merges them, `None`
/// where any is one it leaves a conflict. Read before any content, so that a merge refused for
/// one reads none.
async fn text_conflicts(
    conflicts: &[(NodeChange, NodeChange)],
) -> Result<Option<Vec<TextConflict<'_>>>, MergeError> {
    let read: Vec<_> = conflicts
        .iter()
        .map(|(source, target)| crate::merge::text_conflict(source, target, TextRules::Exact))
        .collect();
    let mut read = futures::stream::iter(read).buffered(MAX_CONCURRENT_TREE_TASKS);
    let mut text_conflicts = Vec::with_capacity(conflicts.len());
    while let Some(conflict) = read.next().await {
        let Some(conflict) = conflict.forward::<MergeError>("reading a conflict's nodes")? else {
            return Ok(None);
        };
        text_conflicts.push(conflict);
    }
    Ok(Some(text_conflicts))
}

/// Merges each of `conflicts` as text and stages it in `state` as `merge start` stages a merge it
/// resolved. `false` where any is left a conflict.
async fn stage_merged_texts(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    conflicts: &[TextConflict<'_>],
) -> Result<bool, MergeError> {
    let staged: Vec<_> = conflicts
        .iter()
        .map(|conflict| stage_merged_text(repository, state, conflict))
        .collect();
    let mut staged = futures::stream::iter(staged).buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
    while let Some(staged) = staged.next().await {
        if !staged? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn stage_merged_text(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    conflict: &TextConflict<'_>,
) -> Result<bool, MergeError> {
    let Some(text) = crate::merge::merge_conflict_as_text(conflict)
        .await
        .forward::<MergeError>("merging a file's sides as text")?
    else {
        return Ok(false);
    };
    let node = realize::merged_file_node(
        conflict.mine,
        conflict.source,
        conflict.target,
        false,
        false,
        true,
    );
    // Pushed with the linked merge, so another link refusing its merge leaves the remote as it was.
    let node = crate::merge::store_text(repository, node, text)
        .await
        .forward::<MergeError>("storing a merged file")?;
    stage::stage_single_node(
        repository.clone(),
        state.clone(),
        conflict.target.path().clone(),
        node,
        Arc::default(),
        None,
        FilterMode::View,
    )
    .await
    .forward::<MergeError>("staging a merged file")?;
    Ok(true)
}

/// Commits `source`, a merge of a linked repository, on the branch it merges into, writing nothing
/// to the working tree, and in it the merges `nested` plans for the links the repository holds,
/// committed first. A merge with a conflict [`text_conflicts`] or [`stage_merged_texts`] leaves a
/// conflict is refused. Adds the merges to push and the branches they need to `committed`, and
/// returns the revision committed. `shown_path` names the repository in errors.
#[allow(clippy::too_many_arguments)]
async fn commit_link_merge_into(
    link_context: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    source: MergeSource,
    nested: Option<NestedLinkMerges>,
    shown_path: &str,
    options: &MergeIntoOptions,
    committed: &mut CommittedInto,
) -> Result<Hash, MergeError> {
    let PreparedMerge { diff, .. } = prepare_merge(
        link_context.clone(),
        source,
        None,
        LinkCheck::Commit.settlement(),
    )
    .await?;
    if nested.is_none() && diff.is_empty() {
        return Ok(source.current_signature);
    }
    let Some(conflicts) = text_conflicts(&diff.conflicts).await? else {
        return Err(conflicting_link_into(shown_path));
    };
    let (state_branch, state_from, state_new) = tokio::try_join!(
        state::State::deserialize(link_context.clone(), source.current_signature),
        state::State::deserialize(link_context.clone(), source.revision),
        state::State::deserialize(link_context.clone(), source.current_signature),
    )
    .forward::<MergeError>("deserializing the linked merge's states")?;

    let grafted = apply_diff_grafts(link_context, &state_new, &diff.grafts).await?;
    let changes = Arc::new(diff.changes);
    sync::realize_changes(
        link_context.clone(),
        token,
        changes.clone(),
        Some(state_new.clone()),
        true,                       /* No changes on disk */
        Some(state_branch.clone()), /* The merge applies to the branch latest */
        Arc::new(sync::SyncRealizeStats::default()),
    )
    .await
    .forward::<MergeError>("realizing linked changes")?;
    if !stage_merged_texts(link_context, &state_new, &conflicts).await? {
        return Err(conflicting_link_into(shown_path));
    }
    merge_metadata(
        link_context.clone(),
        MergedChanges {
            base: diff.base,
            target: &state_branch,
            changes,
            settled: &diff.conflicts,
            conflicts: &[],
            grafted,
        },
        state_from,
        state_new.clone(),
        &options.inherit_metadata,
    )
    .await?;
    if let Some(nested) = nested {
        Box::pin(commit_nested_into(
            link_context,
            token,
            &state_new,
            source.current_branch,
            nested,
            shown_path,
            options,
            committed,
        ))
        .await?;
    }

    // The working tree holds none of the merge, so the commit takes each file from its node.
    let filter = Filter::excluding_all_from_view()
        .forward::<MergeError>("excluding the merge from the working tree")?;
    let signature = commit_merge_into(
        &Arc::new(link_context.to_filter_context(Arc::new(filter))),
        token,
        &state_new,
        source.current_branch,
        source.current_branch,
        [source.current_signature, source.revision],
        (options.message.clone(), &options.metadata),
    )
    .await?;
    committed.merged.push(LinkMergedInto {
        link_context: link_context.clone(),
        branch: source.current_branch,
        state_branch,
        state_new,
        signature,
    });
    Ok(signature)
}

/// The refusal of `merge into` where the linked repository at `link_path` conflicts.
fn conflicting_link_into(link_path: &str) -> MergeError {
    NotSupported {
        operation: format!(
            "merging into a branch whose linked repository at {link_path} conflicts with this \
             one. Switch to the target branch and merge this one with `lore branch merge start`"
        ),
    }
    .into()
}

/// Commits the merges `nested` plans for the links `state_new`, the merge of `link_context` on
/// `link_branch`, holds, and pins each in `state_new`, as [`stage_nested`] stages them. Adds the
/// merges to push and the branches they need to `committed`.
#[allow(clippy::too_many_arguments)]
async fn commit_nested_into(
    link_context: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_new: &Arc<State>,
    link_branch: BranchId,
    nested: NestedLinkMerges,
    shown_path: &str,
    options: &MergeIntoOptions,
    committed: &mut CommittedInto,
) -> Result<(), MergeError> {
    let rows = link::LinkRows::read(state_new, link_context.clone())
        .await
        .forward::<MergeError>("listing the merged link's links")?;
    let mut merged_nodes = Vec::with_capacity(nested.planned.len());
    for planned in nested.planned {
        let eligible = &planned.eligible;
        let Some(link_path) =
            merged_nested_link_path(link_context, &rows, eligible, link_branch).await?
        else {
            continue;
        };
        let OwnLinkMerge { source, nested, .. } = planned
            .own
            .ok_or_else(|| MergeError::internal("merging a repository several links reach"))?;
        let signature = commit_link_merge_into(
            &eligible.link_context,
            token,
            source,
            nested,
            eligible.shown_path(),
            options,
            committed,
        )
        .await?;
        stage_nested_link_pin(link_context, state_new, eligible, link_path, signature).await?;
        merged_nodes.push(eligible.link_reference.local_node);
    }

    let incoming = merge_incoming_into(token, nested.incoming, options).await?;
    let landed = land_incoming_links_into(link_context, state_new, incoming).await?;
    merged_nodes.extend(landed.nodes);
    for landed in landed.committed {
        committed.merged.extend(landed.merged);
        committed.missing_branches.extend(landed.missing_branches);
    }
    if !landed.missing_branches.is_empty() {
        committed.missing_branches.push(NestedMissingBranches {
            holder: link_context.clone(),
            holder_branch: link_branch,
            missing: landed.missing_branches,
        });
    }

    let (conflicts, _) = carry_link_pins(
        link_context,
        state_new,
        link_branch,
        &nested.state_source,
        nested.state_base,
        (&merged_nodes, &nested.chosen),
        false,
    )
    .await?;
    if !conflicts.is_empty() {
        return Err(conflicting_link_into(shown_path));
    }
    Ok(())
}

/// The links of one or more repositories `merge into` lands in a merge.
#[derive(Default)]
struct LandedIncomingLinksInto {
    nodes: Vec<NodeID>,
    /// What each landed repository's merge committed, its merges to push in turn.
    committed: Vec<CommittedInto>,
    /// The repositories that hold no branch for their links to land on.
    missing_branches: Vec<MissingBranch>,
}

/// Pins each link of `incoming` that `state_staged`, the merge into the target branch, holds at
/// the revision its repository's merge lands at.
async fn land_incoming_links_into(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    incoming: Vec<IncomingLinksInto>,
) -> Result<LandedIncomingLinksInto, MergeError> {
    let mut landed_links = LandedIncomingLinksInto::default();
    for into in incoming {
        let landed =
            landed_mounts(repository, state_staged, into.link_context.id, &into.mounts).await?;
        if landed.is_empty() {
            continue;
        }
        if into.missing_branch {
            landed_links.missing_branches.push(missing_branch(
                into.link_context.id,
                &landed,
                into.pin,
            ));
        }
        pin_landed_mounts(
            repository,
            state_staged,
            &into.link_context,
            &landed,
            into.pin,
            link::LinkPinWrite::StateOnly,
        )
        .await?;
        landed_links
            .nodes
            .extend(landed.iter().map(|landed| landed.node_id));
        landed_links.committed.push(into.committed);
    }
    Ok(landed_links)
}

/// Refuses with `BranchAdvanced` a merge into a target whose latest revision, `branch_latest`, the
/// history of `current_latest` on `current_branch` holds neither as a merged parent nor as the
/// parent it was made on, walking back to `branch_point` or to the first revision. A failure of
/// the walk itself keeps its own error.
#[lore_macro::test_pub]
async fn refuse_unmerged_target(
    repository: &Arc<RepositoryContext>,
    current_branch: BranchId,
    current_latest: Hash,
    branch_latest: Hash,
    branch_point: Hash,
) -> Result<(), MergeError> {
    let mut not_merged = false;
    let found = find::find_revision(
        repository.clone(),
        current_branch,
        current_latest,
        0,
        false,
        None,
        |state, _metadata| {
            if state.parent_other() == branch_latest || state.parent_self() == branch_latest {
                return find::FindMatchResult::Match;
            }
            let at_branch_point = state.revision() == branch_point;
            not_merged = at_branch_point || state.parent_self().is_zero();
            if at_branch_point {
                find::FindMatchResult::Abort
            } else {
                find::FindMatchResult::Continue
            }
        },
    )
    .await;
    const CONTEXT: &str = "searching this branch's history for the target's latest revision";
    match found {
        Ok(_) => Ok(()),
        Err(err) if not_merged => Err(MergeError::BranchAdvanced(
            BranchAdvanced {
                reason: "merge the target branch into this branch first".into(),
            }
            .chain_err_from(err, CONTEXT),
        )),
        Err(err) => Err(err).forward::<MergeError>(CONTEXT),
    }
}

/// Merges the current branch into `branch` and pushes the result.
///
/// The link-only merge `--link` asks for is boxed. Only that option reaches it, and inline it
/// would make every merge's future as large as its own.
pub async fn merge_into(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeIntoOptions,
) -> Result<(), MergeError> {
    let (state_current, _state_staged, current_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<MergeError>("deserializing current and staged state")?;

    if branch == current_branch {
        return Err(MergeError::internal("Cannot merge a branch with itself"));
    }

    let branch_latest = if let Some(remote) = absent_unless_refused::<_, _, MergeError>(
        repository.remote().await,
        "connecting to the remote",
    )? {
        branch::load_remote_latest(remote.clone(), repository.id, branch)
            .await
            .forward::<MergeError>("loading remote branch latest")?
    } else {
        Hash::default()
    };
    if branch_latest.is_zero() {
        return Err(MergeError::internal("Invalid branch latest revision"));
    }

    let branch_metadata = branch::metadata(repository.clone(), current_branch)
        .await
        .forward::<MergeError>("loading branch metadata")?;
    let stack = branch::stack(&branch_metadata);
    let branch_point = stack.first().map_or_default(|parent| parent.revision);
    if branch_point.is_zero() {
        return Err(MergeError::internal("Invalid branch"));
    }

    let current_latest = branch::load_latest(repository.clone(), current_branch)
        .await
        .forward::<MergeError>("loading branch latest")?;
    if current_latest == branch_latest {
        return Err(MergeError::internal("Invalid branch latest revision"));
    }

    refuse_unmerged_target(
        &repository,
        current_branch,
        current_latest,
        branch_latest,
        branch_point,
    )
    .await?;

    let state_branch = state::State::deserialize(repository.clone(), branch_latest)
        .await
        .forward::<MergeError>("deserializing branch state")?;

    // When --link is specified, we update only the link pin on the target branch
    // instead of diffing all changes. This avoids applying internal link changes
    // through the parent diff machinery.
    if let Some(ref link_path) = options.link {
        return Box::pin(merge_into_link(
            repository,
            token,
            branch,
            options.message.clone(),
            state_current,
            state_branch,
            branch_latest,
            link_path,
            &options.inherit_metadata,
            &options.metadata,
        ))
        .await;
    }

    let incoming_links = if options.ignore_links {
        warn_of_unmerged_links(&repository, &state_branch, &state_branch, &state_current).await?;
        Vec::new()
    } else {
        merge_incoming_links_into(
            &repository,
            token,
            &state_branch,
            &state_current,
            current_branch,
            branch,
            &options,
        )
        .await?
    };

    // Determine how to get from the branch latest state into our current state.
    // Diff over the full tree. A view-scoped diff drops the current branch's
    // out-of-view changes from the target branch.
    let full_tree = repository.to_full_tree_context();
    let mut changes = state::diff_collect(
        full_tree.clone(),
        state_branch.clone(),
        full_tree,
        state_current.clone(),
        None,
        FilterMode::View,
    )
    .await
    .forward::<MergeError>("running diff")?;

    // Link contents go through `merge into --link`.
    changes.retain(|c| c.belongs_to(repository.id));

    change::sort_by_path(&mut changes);

    let changes_count = changes.len();
    LoreEvent::BranchMergeIntoFileBegin(LoreBranchMergeIntoFileBeginEventData {
        count: changes_count,
    })
    .send();

    for change in &changes {
        let node = {
            if change.action == change::FileAction::Delete {
                let block = change
                    .from
                    .mapping
                    .state
                    .block(
                        change.from.mapping.repository.clone(),
                        NodeBlock::index(change.from.mapping.node),
                    )
                    .await
                    .forward::<MergeError>("deserializing block")?;
                block.node(Node::index(change.from.mapping.node))
            } else {
                let block = change
                    .to
                    .mapping
                    .state
                    .block(
                        change.to.mapping.repository.clone(),
                        NodeBlock::index(change.to.mapping.node),
                    )
                    .await
                    .forward::<MergeError>("deserializing block")?;
                block.node(Node::index(change.to.mapping.node))
            }
        };

        LoreEvent::BranchMergeIntoFile(LoreBranchMergeIntoFileEventData {
            path: LoreString::from(change.path()),
            action: change.action.into(),
            size: node.size,
            is_file: node.is_file() as u8,
            is_directory: node.is_directory() as u8,
            is_link: node.is_link() as u8,
        })
        .send();
    }

    LoreEvent::BranchMergeIntoFileEnd(LoreBranchMergeIntoFileEndEventData {
        count: changes_count,
    })
    .send();

    // Prepare the staged state, starting from the branch latest state
    let state_staged = state::State::deserialize(repository.clone(), state_branch.revision())
        .await
        .forward::<MergeError>("deserializing staged state")?;

    LoreEvent::BranchMergeIntoSyncBegin(LoreBranchMergeIntoSyncBeginEventData {
        count: changes_count,
    })
    .send();

    // Apply the changes on the state (but not disk)
    let stats = Arc::new(sync::SyncRealizeStats::default());
    sync::realize_changes(
        repository.clone(),
        token,
        Arc::new(changes.clone()),
        Some(state_staged.clone()),
        true,                       /* No changes on disk */
        Some(state_branch.clone()), /* The merge applies to the branch latest */
        stats,
    )
    .await
    .forward::<MergeError>("realizing changes")?;
    lore_debug!("Realized changes on state");

    // The target branch is required to be merged into this one already, so this
    // branch's rows are the newer ones. The working tree stays on the current
    // branch, so nothing is realized on disk.
    if !options.ignore_links {
        link::merge_link_pins(
            repository.clone(),
            &state_staged,
            branch,
            &state_current,
            link::LinkPinResolution::Incoming,
            link::LinkPinWrite::StateOnly,
            &[],
        )
        .await
        .forward::<MergeError>("carrying link pins into the target branch")?;
    }
    let landed_links = land_incoming_links_into(&repository, &state_staged, incoming_links).await?;

    LoreEvent::BranchMergeIntoSyncEnd(LoreBranchMergeIntoSyncEndEventData {
        count: changes_count,
    })
    .send();

    // Apply the metadata on the state
    merge_metadata(
        repository.clone(),
        MergedChanges::onto(&state_branch, Arc::new(changes.clone())),
        state_current.clone(),
        state_staged.clone(),
        &options.inherit_metadata,
    )
    .await?;
    lore_debug!("Merged metadata on state");

    let signature = commit_merge_into(
        &repository,
        token,
        &state_staged,
        branch,
        current_branch,
        [branch_latest, state_current.revision()],
        (options.message.clone(), &options.metadata),
    )
    .await?;
    let state_new = state_staged;

    // Check missing fragments on server
    lore_debug!(
        "Calculating new fragments from {} to {}",
        state_branch.revision(),
        state_new.revision()
    );
    let fragments = state::collect_new_fragments(
        repository.clone(),
        state_branch.clone(),
        state_new.clone(),
        true, /* Ignore already durably stored fragments */
        Arc::new(StoreRequestTracker::default()),
    )
    .await
    .forward::<MergeError>("collecting new fragments")?;

    let mut revision = signature;
    let mut revision_number = state_new.revision_number();

    // A dry run pushes nothing: the push moves the branch on the remote.
    if !execution_context().globals().dry_run()
        && let Ok(remote) = repository.remote().await
    {
        let stats = Arc::new(PushProgress::new(execution_context().push_stats().clone()));

        LoreEvent::BranchMergeIntoFragmentBegin(LoreBranchMergeIntoFragmentBeginEventData {
            fragments: fragments.len() as u64,
        })
        .send();

        let correlation_id = execution_context().globals().correlation_id.to_string();
        let storage_protocol = remote
            .session(repository.id, &correlation_id)
            .await
            .forward::<MergeError>("opening storage session")?;
        let missing_fragments = push_query(
            storage_protocol.clone(),
            fragments,
            remote.environment.max_query_batch(),
            execution_context().push_stats(),
        )
        .await
        .forward_any::<MergeError>("querying fragments")?;

        let mut push_task = lore_spawn!({
            let repository = repository.clone();
            let stats = stats.clone();
            async move { push_fragments(repository, storage_protocol, missing_fragments, stats).await }
        });

        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                _ = ticker.tick() => {
                    LoreEvent::BranchMergeIntoFragmentProgress(LoreBranchMergeIntoFragmentProgressEventData {
                        complete: stats.complete(),
                        count: stats.count(),
                    }).send();
                },
                result = &mut push_task => {
                    break result.map_err(|e| MergeError::internal_with_context(e, "task failure"))?;
                }
            }
        };
        result.forward_any::<MergeError>("pushing fragments")?;

        LoreEvent::BranchMergeIntoFragmentEnd(LoreBranchMergeIntoFragmentEndEventData {
            fragments: stats.complete(),
        })
        .send();

        // Linked repositories change only once nothing but the push can fail, and before it, so
        // the published target never holds a link with no branch to push to, or pinned at a
        // revision its branch does not hold. A linked merge pins the nested branches and the
        // merges of the links it holds, which are created and pushed ahead of it.
        let nested: Vec<_> = landed_links
            .committed
            .iter()
            .flat_map(|committed| &committed.missing_branches)
            .map(NestedMissingBranches::merged_links)
            .collect();
        create_merged_links_branches(&nested, current_branch).await?;
        link::try_join_links(
            landed_links
                .committed
                .iter()
                .map(async |committed| {
                    for merged in &committed.merged {
                        let link_remote = merged
                            .link_context
                            .remote()
                            .await
                            .forward::<MergeError>("connecting to the linked repository")?;
                        push_merge_into(
                            &merged.link_context,
                            link_remote,
                            &merged.state_branch,
                            &merged.state_new,
                            merged.signature,
                            merged.branch,
                        )
                        .await?;
                    }
                    Ok::<_, MergeError>(())
                })
                .collect(),
        )
        .await?;
        create_merged_links_branches(
            &[link::MergedLinks {
                holder: &repository,
                incoming: &landed_links.missing_branches,
                branch,
            }],
            current_branch,
        )
        .await?;

        (revision, revision_number) =
            push_merged_branch(&repository, &remote, branch, signature).await?;
    }

    LoreEvent::BranchMergeIntoRevision(LoreBranchMergeIntoRevisionEventData {
        revision,
        revision_number,
    })
    .send();

    Ok(())
}

/// [`merge_into`] for cross-crate use.
#[lore_macro::boxed_in_debug]
pub fn merge_into_boxed_in_debug(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: BranchId,
    options: MergeIntoOptions,
) -> impl Future<Output = Result<(), MergeError>> + Send + '_ {
    merge_into(repository, token, branch, options)
}
