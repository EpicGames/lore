// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::Ordering;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::errors::*;
use crate::event;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::with_write_operation;
use crate::lore::Address;
use crate::node::NodeFlags;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::stage::StageStats;
use crate::stage::stage_delete;
use crate::state;
use crate::store::StoreObliterateStats;
use crate::util::path::RelativePath;

#[cfg(not(feature = "test-util"))]
mod impact;
#[cfg(feature = "test-util")]
pub mod impact;

/// Data for the event emitted when file content is obliterated.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileObliterateEventData {
    /// Address of the obliterated content.
    pub address: Address,
    /// Number of fragments removed.
    pub num_fragments: usize,
    /// Number of payloads removed.
    pub num_payloads: usize,
}

#[error_set]
pub enum ObliterateError {
    Cancelled,
    LinkPinsDiverge,
    InvalidArguments,
    InvalidPath,
    InvalidAddress,
    FileNotFound,
    AddressNotFound,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Disconnected,
    Divergent,
    IdenticalMetadata,
    InvalidNodeHierarchy,
    LayerNotFound,
    LinkNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    Maintenance,
    MaxHistorySearchDepth,
    NodeNotFound,
    NoRemote,
    NotALayer,
    NotALink,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotFound,
    NothingStaged,
    NotSupported,
    Oversized,
    PayloadNotFound,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    RevisionNotFound,
    SharedStoreNotFound,
    SlowDown,
    TokenNotFound,
    WriteRequired,
    MissingIdentity,
}

pub(crate) async fn obliterate_file(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    path: String,
) -> Result<(), ObliterateError> {
    let relative_path = RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
        .forward::<ObliterateError>("resolving user path")?;

    let (current_revision, _current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<ObliterateError>("Failed to deserialize current revision anchor")?;

    let staged_revision = crate::instance::load_staged_revision(&repository)
        .await
        .ok()
        .flatten()
        .unwrap_or(current_revision);

    let state =
        state::State::deserialize_staged(repository.clone(), staged_revision, current_revision)
            .await
            .forward::<ObliterateError>("Failed to deserialize state")?;

    let found = state
        .locate_node(repository.clone(), relative_path.as_str())
        .await
        .map_err(|err| {
            forward_refusal_or(err, "finding the node", |_err| {
                ObliterateError::from(FileNotFound {
                    resource: relative_path.to_string(),
                })
            })
        })?;

    if !found.is_valid() {
        return Err(FileNotFound {
            resource: relative_path.to_string(),
        }
        .into());
    }

    // TODO(vri): UCS-18010 - Implement obliterate for links
    let Some(node_id) = found.own_node() else {
        return Err(NotSupported {
            operation: format!(
                "obliterating {relative_path} inside a link - obliterate it by address in the linked \
                 repository"
            ),
        }
        .into());
    };

    let node = state
        .node(repository.clone(), node_id)
        .await
        .map_err(|err| {
            forward_refusal_or(err, "reading the node", |_err| {
                ObliterateError::from(FileNotFound {
                    resource: relative_path.to_string(),
                })
            })
        })?;

    if !node.is_file() {
        return Err(InvalidPath {
            path: relative_path.to_string(),
        }
        .into());
    }

    obliterate_address(repository.clone(), token, node.address).await?;

    with_write_operation(&repository, token, async |operation| {
        operation
            .remove_recursive(&relative_path)
            .await
            .forward::<ObliterateError>("Failed to remove the obliterated path")
    })
    .await?;

    let stage_stats = Arc::new(StageStats::default());

    stage_delete(
        repository.clone(),
        state.clone(),
        relative_path.clone(),
        node_id,
        NodeFlags::NoFlags,
        stage_stats,
        None,
    )
    .await
    .forward::<ObliterateError>("Failed to stage deleted path")?;
    if state.holds_promoted_moves() {
        Box::pin(crate::file::stage::stage_promoted_moves_of_call(
            &repository,
            &state,
            None,
        ))
        .await
        .forward::<ObliterateError>("Failed to stage the move of a directory the path is in")?;
    }

    let signature = state
        .serialize(repository.clone(), token)
        .await
        .forward::<ObliterateError>("Failed to serialize staged obliterate state")?;
    crate::instance::store_staged_anchor(&repository, signature)
        .await
        .forward::<ObliterateError>("Failed to serialize revision anchor")?;

    Ok(())
}

/// Boxed version of [`obliterate_file`] for cross-crate use.
pub fn obliterate_file_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    path: String,
) -> crate::BoxFuture<'_, Result<(), ObliterateError>> {
    Box::pin(obliterate_file(repository, token, path))
}

/// Obliterates `address` on the remote, then in the local store. A remote that refuses the caller
/// or fails the request makes the obliterate fail without removing local content. A remote that
/// does not hold the address counts as obliterated. An obliterate that fails after remote removal
/// therefore completes on retry. An unreachable remote keeps its copy. `token` is the
/// repository's write token, taken as an argument so a caller without one does not compile. In
/// builds with debug assertions, where the context holds its own token, this asserts that `token`
/// is the same authority as that token before any removal
/// ([`RepositoryContext::debug_assert_write_token`]).
pub(crate) async fn obliterate_address(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    address: Address,
) -> Result<(), ObliterateError> {
    repository.debug_assert_write_token(token);
    impact::warn(&repository, address).await;

    let stats = Arc::new(StoreObliterateStats::default());

    // Obliterating removes the content here and on the remote, for good. A dry run reports the
    // address with nothing counted.
    if !crate::lore::execution_context().globals().dry_run() {
        if let Some(remote) = absent_unless_refused::<_, _, ObliterateError>(
            repository.remote().await,
            "connecting to the remote",
        )? && let Some(admin) = absent_unless_refused::<_, _, ObliterateError>(
            remote.admin(repository.id).await,
            "opening the remote admin service",
        )? {
            admin
                .obliterate(address)
                .await
                .or_else(|err| if err.is_not_found() { Ok(()) } else { Err(err) })
                .forward_with::<ObliterateError, _>(|| {
                    format!("Failed to obliterate a remote address: {address}")
                })?;
        }

        repository
            .immutable_store()
            .obliterate(repository.id, address, stats.clone())
            .await
            .forward_with::<ObliterateError, _>(|| {
                format!("Failed to obliterate an address: {address}")
            })?;
    }

    event::LoreEvent::FileObliterate(LoreFileObliterateEventData {
        address,
        num_fragments: stats.num_fragments.load(Ordering::Relaxed),
        num_payloads: stats.num_payloads.load(Ordering::Relaxed),
    })
    .send();

    Ok(())
}

/// Boxed version of [`obliterate_address`] for cross-crate use.
pub fn obliterate_address_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    address: Address,
) -> crate::BoxFuture<'_, Result<(), ObliterateError>> {
    Box::pin(obliterate_address(repository, token, address))
}
