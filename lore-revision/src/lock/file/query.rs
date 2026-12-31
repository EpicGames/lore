// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::auth;
use crate::branch;
use crate::errors::*;
use crate::filter::FilterMode;
use crate::interface::LoreString;
use crate::lock::causal_client;
use crate::lock::causal_client::LockSurface;
use crate::lock::causal_client::lock_surface;
use crate::lock::causal_client::route;
use crate::lock::util::lock_path_filters;
use crate::lock::util::lock_path_node;
use crate::lock::util::lock_tree;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::lore_trace;
use crate::repository::RepositoryContext;
use crate::util::path::RelativePath;

#[derive(Clone, Debug)]
pub struct QueryOptions {
    pub branch: String,
    pub owner: String,
    pub path: String,
}

#[error_set]
pub enum QueryError {
    Cancelled,
    Disconnected,
    InvalidArguments,
    SlowDown,
    Unavailable,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    InvalidPath,
    Oversized,
    PayloadNotFound,
    InvalidNodeHierarchy,
    NodeNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    RevisionNotFound,
}

/// Data for an event that marks the start of a lock query result.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileQueryBeginEventData {
    /// Number of query entries that follow.
    pub count: u64,
}

/// Data for an event reporting a single lock matched by a query.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileQueryEventData {
    /// Identifier of the branch the lock belongs to.
    pub branch: BranchId,
    /// Path the lock applies to.
    pub path: LoreString,
    /// Identifier of the user that holds the lock.
    pub owner: LoreString,
    /// Lock acquisition time in milliseconds since the Unix epoch, or zero if unavailable.
    pub locked_at: u64,
    /// When the lock expires, in milliseconds since the Unix epoch, or zero if unavailable: a lock
    /// of a server that doesn't serve causal locks doesn't expire.
    pub expires_at: u64,
}

/// Reports the locks the remote holds on `options.branch`, filtered by owner or by path, through
/// the lock service the remote serves ([`lock_surface`]). Without a branch, the original lock
/// service reports those on every branch, and the causal lock service those in the scope of the
/// branch the instance is on. Where a path is given, the original lock service reports the lock on
/// the path on `options.branch`, the branch the instance is on where empty, and the causal lock
/// service the lock on the path's file, held by `options.branch` where given and by any branch of
/// the file's scope otherwise. An owner and a path together are refused as [`InvalidArguments`],
/// before the remote is asked, since it answers no query naming both.
pub async fn query(
    repository: Arc<RepositoryContext>,
    options: QueryOptions,
) -> Result<(), QueryError> {
    if !options.owner.is_empty() && !options.path.is_empty() {
        return Err(InvalidArguments {
            reason: "--owner can't be combined with --path".to_string(),
        }
        .into());
    }
    let remote = repository
        .remote()
        .await
        .forward::<QueryError>("Unable to check lock status while offline")?;
    if lock_surface(&remote.environment) == LockSurface::Causal {
        return query_causal(repository, remote, options).await;
    }

    let mut branch = if options.branch.is_empty() {
        None
    } else {
        let resolved = branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward_any::<QueryError>("Invalid branch")?;
        Some(resolved.id)
    };

    let owner = if options.owner.is_empty() {
        None
    } else {
        let owner_id = auth::userinfo::user_id(repository.clone(), &options.owner)
            .await
            .forward::<QueryError>("Failed to resolve user id from user name")?;

        Some(owner_id)
    };

    let relative_path = if options.path.is_empty() {
        None
    } else {
        let relative_path =
            RelativePath::new_from_user_path(repository.require_path()?, options.path.as_str())
                .forward_with::<QueryError, _>(|| format!("Invalid path: {}", options.path))?;

        if !execution_context().globals().force() {
            let (state, current_branch) = lock_tree(&repository)
                .await
                .forward_any::<QueryError>("Failed to deserialize state")?;
            if lock_path_node(&repository, &state, &relative_path, FilterMode::Full)
                .await
                .forward_any::<QueryError>("checking a lock path against the filter")?
                .is_none()
            {
                lore_trace!("Path excluded by filter: {}", relative_path.as_str());
                return Ok(());
            }
            branch = branch.or(Some(current_branch));
        } else if branch.is_none() {
            let (_, current_branch) =
                crate::instance::load_current_anchor(&repository)
                    .await
                    .forward_any::<QueryError>("reading the branch the instance is on")?;
            branch = Some(current_branch);
        }
        Some(relative_path.to_string())
    };

    let mut response = remote
        .lock(repository.id)
        .await
        .forward_with::<QueryError, _>(|| {
            format!("Failed to connect to remote {}", remote.remote_url())
        })?
        .query(branch, owner.as_deref(), relative_path.as_deref())
        .await
        .forward::<QueryError>("Failed to query lock status")?;

    response.sort_by(|lock_a, lock_b| {
        lock_a
            .resource
            .description
            .cmp(&lock_b.resource.description)
    });

    causal_client::emit_query(
        response
            .into_iter()
            .map(|lock| causal_client::ListedLock {
                path: lock.resource.description,
                branch: lock.resource.branch,
                owner: lock.owner,
                acquired_at: lock.locked_at,
                expires_at: 0,
            })
            .collect(),
    );
    Ok(())
}

/// [`query`] through the causal lock service on `remote`. A path is resolved through its links to
/// the repository that owns its file, whose lock is reported where the branch, or, without
/// `options.branch`, any branch of the current branch's scope, holds it.
#[lore_macro::test_pub]
async fn query_causal(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: QueryOptions,
) -> Result<(), QueryError> {
    let (tree, current_branch) = causal_client::committed_tree(&repository)
        .await
        .forward_any::<QueryError>("Failed to deserialize state")?;
    let branch = if options.branch.is_empty() {
        None
    } else {
        Some(
            branch::resolve(repository.clone(), options.branch.as_str())
                .await
                .forward_any::<QueryError>("Invalid branch")?
                .id,
        )
    };
    let owner = if options.owner.is_empty() {
        String::new()
    } else {
        auth::userinfo::user_id(repository.clone(), &options.owner)
            .await
            .forward::<QueryError>("Failed to resolve user id from user name")?
    };
    if !options.path.is_empty() {
        return query_path(
            &repository,
            &remote,
            &tree,
            branch,
            current_branch,
            &options,
        )
        .await;
    }
    let request = if let Some(branch) = branch {
        lore_proto::lore::lock::v1::QueryRequest {
            branch: branch.into(),
            owner,
            scope_id: bytes::Bytes::new(),
        }
    } else {
        let scope = causal_client::route::routed_scope(repository.clone(), current_branch)
            .await
            .forward_any::<QueryError>("reading the scope of the branch")?;
        lore_proto::lore::lock::v1::QueryRequest {
            branch: bytes::Bytes::new(),
            owner,
            scope_id: scope.into(),
        }
    };
    causal_client::query(&repository, &remote, &tree, &request)
        .await
        .forward_any::<QueryError>("Failed to query lock status")
}

/// The lock on the file of `options.path`, reported where `branch` holds it, or, for a file behind
/// a link, the branch of the linked repository `branch` resolves to there; any branch of the
/// file's scope where `branch` is `None`.
async fn query_path(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<lore_transport::Connection>,
    tree: &Arc<crate::state::State>,
    branch: Option<BranchId>,
    current_branch: BranchId,
    options: &QueryOptions,
) -> Result<(), QueryError> {
    let path = RelativePath::new_from_user_path(repository.require_path()?, options.path.as_str())
        .forward_with::<QueryError, _>(|| format!("Invalid path: {}", options.path))?;
    let force = execution_context().globals().force();
    let routes = route::route(
        repository,
        tree,
        branch.unwrap_or(current_branch),
        std::slice::from_ref(&path),
        lock_path_filters(force),
    )
    .await
    .forward_any::<QueryError>("resolving the file to query")?;
    let mut listed = Vec::new();
    for route in &routes.repositories {
        let held = causal_client::held_locks(remote, route)
            .await
            .forward_any::<QueryError>("Failed to query lock status")?;
        listed.extend(
            held.into_iter()
                .filter(|lock| branch.is_none() || lock.branch == route.branch),
        );
    }
    causal_client::emit_query(listed);
    Ok(())
}

/// [`query`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn query_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: QueryOptions,
) -> impl Future<Output = Result<(), QueryError>> + Send + 'static {
    query(repository, options)
}
