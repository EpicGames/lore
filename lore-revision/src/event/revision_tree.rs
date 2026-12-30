// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Per-call event data for the low-level memory-based revision control API.
//!
//! Each verb in the `lore_revision_tree_*` namespace terminates a call with
//! one of these events. Successful reads (`resolve_path`, `list_children`,
//! `node_info`, `node_path`, `metadata_get`, `link_list`) carry the result on the event
//! payload; writes (`add`, `delete`, `modify`, `move`, `metadata_set`,
//! `commit`, `close`) carry an outcome discriminator. All structs are
//! `#[repr(C)]` PODs that cbindgen emits into the public capi header.

use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use serde::Serialize;

use crate::event::LoreErrorCode;
use crate::interface::LoreMetadata;
use crate::interface::LoreString;
use crate::node::NodeID;

/// Delivered on successful `lore_revision_tree_load`. Carries the registry
/// id the caller must pass to subsequent verbs against this revision tree.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeLoadedEventData {
    /// Registry id for the loaded revision tree.
    pub handle_id: u64,
}

/// Terminal per-call event for `resolve_path`. On success `error_code ==
/// None`, `node_id` is the resolved node, and `repository`/`revision` identify
/// the tree it belongs to (they differ from the handle's when the path crosses
/// a link). On failure `node_id` is undefined and `error_code` is populated.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeResolvePathCompleteEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The resolved node.
    pub node_id: NodeID,
    /// Repository the resolved node belongs to.
    pub repository: RepositoryId,
    /// Revision the resolved node belongs to.
    pub revision: Hash,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Per-child event from `list_children`, one per child the listing reaches;
/// moves and deletions on the same handle beside the listing may have a child
/// reported twice (`lore_revision_tree_list_children`). The caller correlates
/// entries by `id` and detects end-of-list via the trailing `Complete` event.
#[repr(C)]
#[derive(
    Clone, Debug, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeChildEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The child node.
    pub node_id: NodeID,
    /// The name of the child node.
    pub name: LoreString,
    /// The parent node.
    pub parent_id: NodeID,
    /// The kind of node.
    pub kind: u32,
    /// The change staged on the node, as a `LoreNodeStagedAction`. A child
    /// staged for deletion is still listed, carrying the deletion here.
    pub staged_action: u32,
    /// The node's mode, bits 0 to 12, the caller's, of which Lore reads bit 0 as the executable
    /// bit. Bits 13 to 15, which Lore reserves, read as zero.
    pub mode: u16,
    /// The size of the node's content in bytes.
    pub size: u64,
    /// The address of the node's content.
    pub address: Address,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Terminal per-call event for `revision_info` (the `lore_revision_tree_info`
/// verb). Carries the loaded revision's record-level metadata: the parent
/// revision signatures (from the State) plus the creation timestamp, author
/// identity, and metadata key count (from the Metadata fragment), alongside the
/// `(repository, revision)` the handle represents. On failure the fields are
/// zeroed and `error_code` is populated. This is revision-scoped, not
/// node-scoped — it takes no node id.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeInfoEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// Repository the revision belongs to.
    pub repository: RepositoryId,
    /// The loaded revision.
    pub revision: Hash,
    /// The parent revision signatures.
    pub parent: [Hash; 2],
    /// The time the revision was created.
    pub creation_timestamp: i64,
    /// The identity of the revision's author.
    pub author_identity: LoreString,
    /// The number of metadata keys on the revision.
    pub metadata_key_count: u32,
    /// The outcome: the code of the failure that ended it, while `Complete` reports the
    /// verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-call event for `node_info`. On success `error_code == None` and
/// the per-node record matches `list_children` plus the preserved `file_id`
/// (the `address.context` slot of the node's original add), with
/// `repository`/`revision` identifying the tree the node belongs to (the
/// handle's own — `node_info` does not follow links). The record is uniform
/// across every node id, including the root; revision-level metadata is a
/// separate concern served by `lore_revision_tree_info`. On failure the record
/// is undefined and `error_code` is populated.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeNodeInfoEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The queried node.
    pub node_id: NodeID,
    /// Repository the node belongs to.
    pub repository: RepositoryId,
    /// Revision the node belongs to.
    pub revision: Hash,
    /// The name of the node.
    pub name: LoreString,
    /// The parent node.
    pub parent_id: NodeID,
    /// The kind of node.
    pub kind: u32,
    /// The change staged on the node, as a `LoreNodeStagedAction`. A node
    /// staged for deletion still reports, carrying the deletion here.
    pub staged_action: u32,
    /// The node's mode, bits 0 to 12, the caller's, of which Lore reads bit 0 as the executable
    /// bit. Bits 13 to 15, which Lore reserves, read as zero.
    pub mode: u16,
    /// The size of the node's content in bytes.
    pub size: u64,
    /// The address of the node's content.
    pub address: Address,
    /// The preserved file id of the node.
    pub file_id: Context,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-call event for `node_path`. On success `error_code == None` and
/// `path` is the reconstructed UTF-8 path from the root to the queried node,
/// with `repository`/`revision` identifying the tree it was reconstructed in
/// (the handle's own — `node_path` walks within the handle's revision and does
/// not follow links). On failure `path` is empty and `error_code` is populated.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeNodePathEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// Repository the path was reconstructed in.
    pub repository: RepositoryId,
    /// Revision the path was reconstructed in.
    pub revision: Hash,
    /// The reconstructed path from the root to the queried node.
    pub path: LoreString,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Terminal event for a batch write call as a whole, carrying the `batch_id` the
/// call was submitted under rather than any entry's `entry_id`.
///
/// Every batch write verb emits exactly one of these, after any per-entry
/// terminals and before `Complete`. The error code is `NONE` when the call did
/// what it was asked; otherwise it names a failure belonging to the call rather
/// than to a single entry, such as an unknown or closed handle. A per-entry
/// failure is reported on that entry's own terminal instead.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeBatchCompleteEventData {
    /// Correlation id the call was submitted under
    pub batch_id: u64,
    /// The outcome of the call as a whole
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `add`. On success `node_id` is the
/// newly-allocated child; on failure it is the invalid-node sentinel, since
/// nothing was created. The call as a whole reports separately on
/// `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeAddCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The newly-added node.
    pub node_id: NodeID,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `delete`. The call as a whole reports
/// separately on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeDeleteCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// How many nodes the entry's subtree removed, staged and discarded
    /// together. Zero on failure, whatever part of the subtree was removed.
    pub node_count: u64,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `lore_revision_tree_modify` and `lore_revision_tree_link_update`.
/// On success `node_id` echoes the node the entry names so the caller can chain operations without
/// re-resolving; on failure it is the invalid-node sentinel. The call as a whole reports separately
/// on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeModifyCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The modified node.
    pub node_id: NodeID,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `move`. `node_id` echoes the moved node so
/// the caller observes that `file_id` is preserved across the reparent. The
/// call as a whole reports separately on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeMoveCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The moved node.
    pub node_id: NodeID,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `metadata_set`. The call as a whole reports
/// separately on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeMetadataSetCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The outcome: the code of the failure that ended it, while `Complete` reports the
    /// verb's own code.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `metadata_clear`. `removed` says whether the key
/// was there to begin with: clearing an absent key is a no-op success, so the
/// error code alone cannot tell the two apart. The call as a whole reports
/// separately on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeMetadataClearCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// `1` when the key was present and has been removed, `0` when it was absent
    /// and the entry was a no-op.
    pub removed: u8,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Per-entry event carrying a metadata value from `metadata_get`. The
/// missing-key case emits no value event and lets the trailing `Complete`
/// fire on its own.
#[repr(C)]
#[derive(
    Clone, Debug, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeMetadataGetCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The metadata key.
    pub key: LoreString,
    /// The metadata value.
    pub value: LoreMetadata,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Terminal per-call event for `commit`. On success `revision_hash` is the
/// newly-committed revision and `new_tip_hash` is `Hash::default()`.
///
/// A non-zero `new_tip_hash` means the branch had advanced past the revision
/// the handle was built on, and carries the tip to reload from so the caller
/// needs no extra `branch::load_latest` round-trip. It is the only signal for
/// that case: no `LoreErrorCode` value names a tip collision, so `error_code`
/// reports `Internal` with the reason in the completion detail — the same code
/// the file-system commit returns.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeCommitCompleteEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The newly-committed revision.
    pub revision_hash: Hash,
    /// The observed branch tip when the branch had advanced.
    pub new_tip_hash: Hash,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Terminal per-call event for `close`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeCloseCompleteEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Header for `list_children`, emitted once before any child event. Carries
/// the `(repository, revision)` the listing targets — the handle's own tree,
/// or a link target's tree after the link is resolved — so the caller can
/// reopen that tree to act on the children's node ids. On failure carries the
/// outcome with a zeroed `repository`/`revision` and no children follow.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeListChildrenBeginEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// Repository the listed children belong to.
    pub repository: RepositoryId,
    /// Revision the listed children belong to.
    pub revision: Hash,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// Per-link event from `link_list`, one per row of the tree's link list whose node is a live link,
/// in the order the list holds them. The caller correlates entries by `id` and detects the end of
/// the list by the trailing `Complete` event.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeLinkEventData {
    /// Correlation id of the originating call.
    pub id: u64,
    /// The link node.
    pub node_id: NodeID,
    /// The linked repository.
    pub repository: RepositoryId,
    /// The revision of the linked repository the link pins, as the link list holds it.
    pub revision: Hash,
    /// The branch of the linked repository the link follows, zero where it follows the branch of
    /// the revision holding it.
    pub branch: BranchId,
    /// The link flags. Bit 0 set: the link does not follow its parent onto new branches.
    pub flags: u32,
    /// The folder the link exposes, as the link node holds it: a node id of the revision the
    /// link node names, the root node where the link exposes the whole linked repository.
    pub source_node_id: NodeID,
    /// The outcome of the call.
    pub error_code: LoreErrorCode,
}

/// Terminal per-entry event for `symbolic_link_set`. On success `node_id` echoes the created or
/// repointed symbolic link node; on failure it is the invalid-node sentinel, since nothing was
/// written. The call as a whole reports separately on `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeSymbolicLinkSetCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The created or repointed symbolic link node.
    pub node_id: NodeID,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}

/// How a symbolic link resolved in `symbolic_link_get`, as the versioned symbolic links proposal
/// fixes the outcomes.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreSymbolicLinkResolution {
    /// The text resolves to a file node.
    #[default]
    File = 0,
    /// The text resolves to a directory node.
    Directory = 1,
    /// The text breaks a rule at the link's depth, or the node sits at the root ignore file's path.
    Invalid = 2,
    /// The text is valid but names no node, needs too many hops, or passes through a link that
    /// is invalid or broken.
    Broken = 3,
    /// The text can't be resolved in this session.
    Unresolved = 4,
}

/// Terminal per-entry event for `symbolic_link_get`: the node's stored target text and its
/// resolution in the tree the handle reads. The call as a whole reports separately on
/// `RevisionTreeBatchComplete`.
#[repr(C)]
#[derive(
    Clone, Debug, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionTreeSymbolicLinkGetCompleteEventData {
    /// Correlation id of the entry this reports, not of the call.
    pub entry_id: u64,
    /// The symbolic link node asked about.
    pub node_id: NodeID,
    /// The node's stored target text, as committed.
    pub target: LoreString,
    /// What the text resolves to in this tree.
    pub resolution: LoreSymbolicLinkResolution,
    /// The outcome: on a failure of the State, any code of the State's error set, while
    /// `Complete` reports the verb's own code.
    pub error_code: LoreErrorCode,
}
