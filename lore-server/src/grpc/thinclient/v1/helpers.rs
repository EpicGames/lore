// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Helpers shared by `lore.thin_client.v1` RPC handlers.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Hash;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::thin_client::v1 as thin_client_v1;
use lore_proto::lore::thin_client::v1::revision_diff_request;
use lore_proto::lore::thin_client::v1::revision_info_request;
use lore_proto::lore::thin_client::v1::revision_tree_request;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::interface::LoreNodeType;
use lore_revision::link::LinkPinChange;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::node::NodeFlags;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_telemetry::tracing::fields::BRANCH_ID;
use lore_telemetry::tracing::fields::METADATA;
use lore_telemetry::tracing::fields::REPOSITORY_ID;
use lore_telemetry::tracing::fields::REVISION;
use tonic::Status;
use tracing::debug;
use tracing::warn;

use crate::grpc::FilterCancelledExt;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::warn_error_to_status;

/// Normalised form of the per-RPC `oneof` (identifier | signature) used
/// by the thin-client surface. Lets handlers share resolution code
/// regardless of which request type's Query they originated from.
pub(super) enum RevisionSpec {
    Signature(Bytes),
    Identifier(model_v1::RevisionIdentifier),
}

impl From<revision_info_request::Query> for RevisionSpec {
    fn from(query: revision_info_request::Query) -> Self {
        match query {
            revision_info_request::Query::Signature(sig) => Self::Signature(sig),
            revision_info_request::Query::Identifier(id) => Self::Identifier(id),
        }
    }
}

impl From<revision_tree_request::Query> for RevisionSpec {
    fn from(query: revision_tree_request::Query) -> Self {
        match query {
            revision_tree_request::Query::Signature(sig) => Self::Signature(sig),
            revision_tree_request::Query::Identifier(id) => Self::Identifier(id),
        }
    }
}

impl From<revision_diff_request::QueryFrom> for RevisionSpec {
    fn from(query: revision_diff_request::QueryFrom) -> Self {
        match query {
            revision_diff_request::QueryFrom::SignatureFrom(sig) => Self::Signature(sig),
            revision_diff_request::QueryFrom::IdentifierFrom(id) => Self::Identifier(id),
        }
    }
}

impl From<revision_diff_request::QueryTo> for RevisionSpec {
    fn from(query: revision_diff_request::QueryTo) -> Self {
        match query {
            revision_diff_request::QueryTo::SignatureTo(sig) => Self::Signature(sig),
            revision_diff_request::QueryTo::IdentifierTo(id) => Self::Identifier(id),
        }
    }
}

/// Resolves a `RevisionSpec` to a concrete revision `Hash`.
///
/// Signature queries pass through; identifier queries with `number == 0`
/// resolve to the branch's latest revision via `branch::load_latest`;
/// non-zero numbers resolve through the step acceleration structures,
/// falling back to a full history walk. The `is_not_found` / non-not-found
/// split routes user-input misses to `Status::not_found` (quiet) and
/// server-side faults to `Status::internal` (with structured warn).
pub(super) async fn resolve_signature(
    repository: &Arc<RepositoryContext>,
    spec: RevisionSpec,
    history_step_size: u64,
    acceleration: crate::grpc::server::RevisionListAcceleration,
) -> Result<Hash, Status> {
    match spec {
        RevisionSpec::Signature(signature) => crate::grpc::revision_signature(signature),
        RevisionSpec::Identifier(identifier) => {
            let branch_id = BranchId::from(&identifier.branch_id);
            if identifier.number == 0 {
                debug!({BRANCH_ID} = %branch_id, "Resolving branch latest");
                branch::load_latest(repository.clone(), branch_id)
                    .await
                    .filter_slow_down()?
                    .map_err(|err| {
                        if err.is_branch_not_found() {
                            Status::not_found(format!("Branch {branch_id} not found"))
                        } else {
                            warn!(
                                {REPOSITORY_ID} = %repository.id, {BRANCH_ID} = %branch_id, ?err,
                                "Failed to load branch latest revision",
                            );
                            warn_error_to_status(&err, |e| Status::internal(e.to_string()))
                        }
                    })
            } else {
                crate::cache::revision::resolve_revision_number(
                    repository,
                    branch_id,
                    identifier.number,
                    history_step_size,
                    acceleration,
                )
                .await
                .filter_slow_down()?
                .filter_cancelled()?
                .map_err(|err| {
                    if err.is_not_found() || err.is_revision_not_found() {
                        Status::not_found(format!(
                            "Revision {branch_id}@{} not found",
                            identifier.number
                        ))
                    } else {
                        warn!(
                            {REPOSITORY_ID} = %repository.id,
                            {BRANCH_ID} = %branch_id,
                            number = identifier.number,
                            ?err,
                            "Failed to resolve revision identifier",
                        );
                        warn_error_to_status(&err, |e| Status::internal(e.to_string()))
                    }
                })
            }
        }
    }
}

/// Resolves a `RevisionSpec` to `(signature, identifier)` by walking
/// the revision's `State` + `Metadata`. The returned identifier carries
/// the per-branch revision number and the branch id derived from the
/// metadata blob, so signature-only queries can echo the resolved
/// `(branch, number)` back in their response header.
pub(super) async fn resolve_to_identifier(
    repository: &Arc<RepositoryContext>,
    spec: RevisionSpec,
    history_step_size: u64,
    acceleration: crate::grpc::server::RevisionListAcceleration,
) -> Result<(Hash, model_v1::RevisionIdentifier), Status> {
    let signature = resolve_signature(repository, spec, history_step_size, acceleration).await?;
    debug!({REVISION} = %signature, "Loaded resolved signature");
    let identifier = identifier_for_signature(repository, signature).await?;
    Ok((signature, identifier))
}

/// Walks the `State` + `Metadata` for a known-resolved `signature` and
/// returns the `(branch, number)` identifier. Use when you already have
/// a `Hash` in hand (e.g. for a 3-way diff base) and want to fill in
/// its proto identifier for a response header.
pub(super) async fn identifier_for_signature(
    repository: &Arc<RepositoryContext>,
    signature: Hash,
) -> Result<model_v1::RevisionIdentifier, Status> {
    if signature.is_zero() {
        return Ok(model_v1::RevisionIdentifier {
            branch_id: BranchId::default().into(),
            number: 0,
        });
    }

    let state = State::deserialize(repository.clone(), signature)
        .await
        .filter_slow_down()?
        .map_err(|err| {
            if err.is_not_found() {
                Status::not_found(format!("Revision {signature} not found"))
            } else {
                warn!(
                    {REPOSITORY_ID} = %repository.id, {REVISION} = %signature, ?err,
                    "Failed to deserialize revision state",
                );
                warn_error_to_status(&err, |e| Status::internal(e.to_string()))
            }
        })?;
    let metadata_hash = state.metadata_hash();
    let metadata = Metadata::deserialize(repository.clone(), metadata_hash)
        .await
        .filter_slow_down()?
        .map_err(|err| {
            warn!(
                {REPOSITORY_ID} = %repository.id,
                {REVISION} = %signature,
                {METADATA} = %metadata_hash,
                ?err,
                "Failed to deserialize revision metadata",
            );
            warn_error_to_status(&err, |e| Status::internal(e.to_string()))
        })?;
    let branch_id = metadata.get_branch().map_err(|err| {
        warn!(
            {REPOSITORY_ID} = %repository.id,
            {REVISION} = %signature,
            {METADATA} = %metadata_hash,
            ?err,
            "Revision metadata missing branch field",
        );
        warn_error_to_status(&err, |e| Status::internal(e.to_string()))
    })?;

    Ok(model_v1::RevisionIdentifier {
        branch_id: branch_id.into(),
        number: state.revision_number(),
    })
}

/// Maps internal `NodeFlags` to the v1 `NodeType` enum used by
/// `TreeNode` and `DiffChange`.
pub(super) fn node_flags_to_node_type(flags: NodeFlags) -> thin_client_v1::NodeType {
    match flags.node_type() {
        // The v1 wire has no symbolic-link kind: a versioned symbolic link rides as a file.
        LoreNodeType::File | LoreNodeType::SymbolicLink => thin_client_v1::NodeType::File,
        LoreNodeType::Link => thin_client_v1::NodeType::Link,
        LoreNodeType::Directory => thin_client_v1::NodeType::Directory,
    }
}

/// Maps internal `FileAction` to the v1 `Action` enum.
fn file_action_to_v1_action(action: FileAction) -> thin_client_v1::Action {
    match action {
        FileAction::Add => thin_client_v1::Action::Add,
        FileAction::Delete => thin_client_v1::Action::Delete,
        FileAction::Move => thin_client_v1::Action::Move,
        FileAction::Copy => thin_client_v1::Action::Copy,
        // A graft is internal to the merge walk, so this is unreachable on the
        // diff paths. Report a modification rather than widen the wire enum.
        FileAction::Keep | FileAction::Graft => thin_client_v1::Action::Keep,
    }
}

/// Convert an internal `NodeChange` into a v1 `DiffChange`. The
/// `to.flags` drive `node_type` for non-delete actions; for deletes
/// `from.flags` is the surviving record of what the path used to be.
///
/// `link_repository_index` is passed through verbatim; the handler
/// resolves it, since the per-stream partition table lives there.
#[lore_macro::test_pub]
pub(super) async fn node_change_to_diff_change(
    change: &NodeChange,
    link_repository_index: u32,
) -> thin_client_v1::DiffChange {
    let action = file_action_to_v1_action(change.action);
    let node_type = match action {
        thin_client_v1::Action::Delete => node_flags_to_node_type(change.from.flags),
        _ => node_flags_to_node_type(change.to.flags),
    };
    let path_from = change.move_source().map_or_default(|p| p.to_string());
    let content_from = (action != thin_client_v1::Action::Add).then(|| change.from.address.into());
    let content_to = (action != thin_client_v1::Action::Delete).then(|| change.to.address.into());
    thin_client_v1::DiffChange {
        path: change.path().to_string(),
        path_from,
        action: action as i32,
        node_type: node_type as i32,
        content_from,
        content_to,
        automerged: change.flags.is_conflict_automerged(),
        link_repository_index,
        tracking: change.is_tracking_link().await,
    }
}

/// A link's content is the revision it is pinned to, which lives in the
/// linked repository rather than this one.
#[lore_macro::test_pub]
pub(super) fn link_pin_change_to_diff_change(
    pin_change: &LinkPinChange,
    link_repository_index: u32,
) -> thin_client_v1::DiffChange {
    let pinned_address = |revision: Hash| model_v1::Address {
        hash: revision.into(),
        context: pin_change.link_repository.into(),
    };
    thin_client_v1::DiffChange {
        path: pin_change.link_path.clone(),
        path_from: String::new(),
        action: thin_client_v1::Action::Keep as i32,
        node_type: thin_client_v1::NodeType::Link as i32,
        content_from: Some(pinned_address(pin_change.revision_from)),
        content_to: Some(pinned_address(pin_change.revision_to)),
        automerged: false,
        link_repository_index,
        tracking: pin_change.tracking_to,
    }
}

/// Convert a 3-way merge conflict pair `(base→from, base→to)` into a
/// v1 `DiffConflict`. The pair's `from.address` on both halves is the
/// common-ancestor content for that path, so `change_from.content_from
/// == change_to.content_from` per the proto contract. The two halves
/// take separate indices: they can land in different partitions.
#[lore_macro::test_pub]
pub(super) async fn diff_conflict_from_pair(
    pair: &(NodeChange, NodeChange),
    link_repository_index_from: u32,
    link_repository_index_to: u32,
) -> thin_client_v1::DiffConflict {
    thin_client_v1::DiffConflict {
        change_from: Some(node_change_to_diff_change(&pair.0, link_repository_index_from).await),
        change_to: Some(node_change_to_diff_change(&pair.1, link_repository_index_to).await),
    }
}

/// The `Revision` record of revision `signature`, number `number` on branch `branch_id`, with the
/// commit message, timestamp and committer its `metadata` holds. A text field that is not valid
/// UTF-8 is left empty. Every other entry whose key is valid UTF-8 goes to `other`.
#[lore_macro::test_pub]
pub(super) fn revision_record(
    signature: Hash,
    number: u64,
    branch_id: BranchId,
    metadata: &Metadata,
    mut other: impl FnMut(&str, &[u8], MetadataType),
) -> thin_client_v1::Revision {
    let mut revision = thin_client_v1::Revision {
        signature: signature.into(),
        identifier: Some(model_v1::RevisionIdentifier {
            branch_id: branch_id.into(),
            number,
        }),
        number,
        ..Default::default()
    };
    metadata.walk(|key, value, value_type| {
        let Ok(key) = std::str::from_utf8(key) else {
            return;
        };
        match key {
            metadata::MESSAGE => {
                revision.commit_message = std::str::from_utf8(value).unwrap_or_default().to_owned();
            }
            metadata::TIMESTAMP => {
                if let Ok(timestamp) = <[u8; 8]>::try_from(value) {
                    revision.timestamp = u64::from_le_bytes(timestamp);
                }
            }
            metadata::COMMITTED_BY => {
                revision.committed_by = std::str::from_utf8(value).unwrap_or_default().to_owned();
            }
            _ => other(key, value, value_type),
        }
    });
    revision
}

/// Per-stream map of linked-repository `RepositoryId` to its assigned index. The parent repository
/// is index 0 and never stored here.
#[lore_macro::test_pub]
pub(super) struct PartitionTable {
    parent_repository_id: RepositoryId,
    entries: HashMap<RepositoryId, u32>,
}

impl PartitionTable {
    #[lore_macro::test_pub]
    pub(super) fn new(parent_repository_id: RepositoryId) -> Self {
        Self {
            parent_repository_id,
            entries: HashMap::new(),
        }
    }

    /// The index of `partition` on the stream: 0 for the parent repository, or the index it was
    /// first given. On first sight it takes the next index, and the `DiffPartition` announcing it is
    /// returned for the stream to send before the index.
    pub(super) fn resolve(
        &mut self,
        partition: RepositoryId,
    ) -> (u32, Option<thin_client_v1::DiffPartition>) {
        if partition == self.parent_repository_id {
            return (0, None);
        }
        if let Some(&index) = self.entries.get(&partition) {
            return (index, None);
        }
        let index = (self.entries.len() as u32) + 1;
        self.entries.insert(partition, index);
        let announcement = thin_client_v1::DiffPartition {
            index,
            link_partition: Bytes::from(partition),
        };
        (index, Some(announcement))
    }
}
