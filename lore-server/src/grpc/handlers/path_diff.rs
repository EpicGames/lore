// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_proto::Conflict;
use lore_proto::Path;
use lore_proto::PathDiff;
use lore_proto::PathType;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::link;
use lore_revision::link::LinkPinChange;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeFlags;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_telemetry::tracing::fields::REPOSITORY_ID;
use tonic::Status;
use tracing::warn;

use crate::grpc::FilterSlowDownExt;

pub fn node_flags_to_type(flags: NodeFlags) -> i32 {
    if flags.contains(NodeFlags::File) {
        PathType::File as i32
    } else if flags.contains(NodeFlags::Link) {
        PathType::Link as i32
    } else {
        PathType::Directory as i32
    }
}

/// The partition is empty when the change resolves under the request's own
/// repository, so a consumer can default to the request's repository id.
fn link_partition(change: &NodeChange, parent_repository_id: RepositoryId) -> Bytes {
    let target = change.content_repository_id();
    if target == parent_repository_id {
        Bytes::new()
    } else {
        Bytes::from(target)
    }
}

pub async fn map_to_path_diff(
    change: &NodeChange,
    parent_repository_id: RepositoryId,
) -> Option<PathDiff> {
    let (from, to) = match change.action {
        FileAction::Delete => (Some(path_of(change, &change.from).await), None),
        FileAction::Add => (None, Some(path_of(change, &change.to).await)),
        FileAction::Keep => (
            Some(path_of(change, &change.from).await),
            Some(path_of(change, &change.to).await),
        ),
        _ => {
            // TODO(mjansson): handle MOVE, for which we need to have 2 paths, so the existing NodeChange doesn't work
            // TODO(parroyo): do we want to handle Copy ?
            warn!("unhandled action {:?}", change.action);
            return None;
        }
    };
    let tracking = to
        .as_ref()
        .or(from.as_ref())
        .is_some_and(|side| side.tracking);
    Some(PathDiff {
        from,
        to,
        automerged: change.flags.is_conflict_automerged(),
        link_partition: link_partition(change, parent_repository_id),
        tracking,
    })
}

async fn path_of(change: &NodeChange, side: &NodeChangeState) -> Path {
    Path {
        path: change.path().to_string(),
        address: side.address.into(),
        r#type: node_flags_to_type(side.flags),
        tracking: side.is_tracking_link().await,
    }
}

/// A link's content is the revision it is pinned to, so `address` carries that
/// revision under the linked repository's context.
pub fn link_pin_change_to_path_diff(
    pin_change: &LinkPinChange,
    parent_repository_id: RepositoryId,
) -> PathDiff {
    let side = |revision: Hash, tracking: bool| {
        Some(Path {
            path: pin_change.link_path.clone(),
            address: Address {
                hash: revision,
                context: pin_change.link_repository.into(),
            }
            .into(),
            r#type: PathType::Link as i32,
            tracking,
        })
    };

    PathDiff {
        from: side(pin_change.revision_from, pin_change.tracking_from),
        to: side(pin_change.revision_to, pin_change.tracking_to),
        automerged: false,
        link_partition: if pin_change.link_repository == parent_repository_id {
            Bytes::new()
        } else {
            Bytes::from(pin_change.link_repository)
        },
        tracking: pin_change.tracking_to,
    }
}

/// Entries to prepend to a diff response for the links that move only their branch between
/// `state_from` and `state_to`.
///
/// A failure here fails the diff. Reporting the content changes alone would
/// claim no pin moved, which is indistinguishable from a pin that genuinely
/// did not move, and the response has no way to say it is incomplete.
pub async fn link_pin_path_diffs(
    repository: &Arc<RepositoryContext>,
    state_from: &Arc<State>,
    state_to: &Arc<State>,
    parent_repository_id: RepositoryId,
) -> Result<Vec<PathDiff>, Status> {
    let pin_changes = link::diff_link_branches(repository.clone(), state_from, state_to)
        .await
        .filter_slow_down()?
        .map_err(|err| {
            warn!(
                {REPOSITORY_ID} = %repository.id, ?err,
                "Failed to compare link pins",
            );
            Status::internal(err.to_string())
        })?;
    Ok(pin_changes
        .iter()
        .map(|pin_change| link_pin_change_to_path_diff(pin_change, parent_repository_id))
        .collect())
}

pub async fn map_to_conflict(
    conflict: &(NodeChange, NodeChange),
    parent_repository_id: RepositoryId,
) -> Option<Conflict> {
    Some(Conflict {
        diff_base: map_to_path_diff(&conflict.0, parent_repository_id).await,
        diff_compare: map_to_path_diff(&conflict.1, parent_repository_id).await,
    })
}
