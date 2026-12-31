// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_base::types::LockData;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::branch;
use crate::errors::*;
use crate::event;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lock;
use crate::lock::causal_client;
use crate::lock::causal_client::LockSurface;
use crate::lock::causal_client::lock_surface;
use crate::lock::causal_client::route;
use crate::lock::util::assemble_resource_for_path;
use crate::lock::util::fold_batch_results;
use crate::lock::util::lock_batch_size;
use crate::lock::util::lock_path_filters;
use crate::lock::util::lock_path_node;
use crate::lock::util::lock_tree;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_trace;
use crate::path::emit_path_ignore;
use crate::repository::RepositoryContext;
use crate::runtime::execution_context;
use crate::util::path::RelativePath;

#[derive(Clone, Debug)]
pub struct StatusOptions {
    pub paths: LoreArray<LoreString>,
    pub branch: String,
}

#[error_set]
pub enum StatusError {
    Cancelled,
    LinkPinsDiverge,
    Disconnected,
    InvalidArguments,
    SlowDown,
    Unavailable,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    NoRemote,
    NotSupported,
    AddressNotFound,
    InvalidNodeHierarchy,
    InvalidPath,
    LinkNotFound,
    NodeNotFound,
    NotConnected,
    Oversized,
    PayloadNotFound,
    RevisionNotFound,
    WriteRequired,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    FileNotFound,
    IdenticalMetadata,
    LayerNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotALayer,
    NotALink,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

/// Data for an event that marks the start of a lock status report.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileStatusBeginEventData {
    /// Number of status entries that follow.
    pub count: u64,
}

/// Data for an event reporting the lock status of a single path.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileStatusEventData {
    /// Path the status applies to.
    pub path: LoreString,
    /// Identifier of the user that holds the lock.
    pub owner: LoreString,
    /// Lock acquisition time in milliseconds since the Unix epoch, or zero if unavailable.
    pub locked_at: u64,
}

/// Reports the lock on each of `options.paths`, through the lock service the remote serves
/// ([`lock_surface`]). Through the causal lock service, each path is resolved through its links
/// to the repository that owns its file, and the held lock on the file in the scope of
/// `options.branch`, the branch the instance is on where empty, is reported whichever branch of
/// the scope holds it ([`causal_client::status`]). A path the instance's revision doesn't hold, or
/// one behind a link that doesn't follow the branch, is reported as ignored, and a path that names
/// a directory fails as [`InvalidPath`].
pub async fn status(
    repository: Arc<RepositoryContext>,
    options: StatusOptions,
) -> Result<(), StatusError> {
    let remote = repository
        .remote()
        .await
        .forward::<StatusError>("Unable to check lock status while offline")?;
    match lock_surface(&remote.environment) {
        LockSurface::Causal => status_causal(repository, remote, options).await,
        LockSurface::Original => status_original(repository, remote, options).await,
    }
}

/// [`status`] through the causal lock service on `remote`.
async fn status_causal(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: StatusOptions,
) -> Result<(), StatusError> {
    let (tree, current_branch) = causal_client::committed_tree(&repository)
        .await
        .forward::<StatusError>("Failed to deserialize state")?;
    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<StatusError>("Invalid branch")?
            .id
    };
    let paths = causal_client::relative_paths(&repository, options.paths.as_slice())
        .forward::<StatusError>("Invalid path")?;
    let force = execution_context().globals().force();
    let routes = route::route(&repository, &tree, branch, &paths, lock_path_filters(force))
        .await
        .forward::<StatusError>("resolving the files to report")?;
    causal_client::status(&remote, &routes)
        .await
        .forward_any::<StatusError>("Failed to fetch lock status")
}

/// [`status`] through the original lock service on `remote`.
async fn status_original(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: StatusOptions,
) -> Result<(), StatusError> {
    let (state, current_branch) = lock_tree(&repository)
        .await
        .forward::<StatusError>("Failed to deserialize state")?;

    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        let resolved = branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<StatusError>("Invalid branch")?;
        resolved.id
    };

    let mut resources = HashSet::<lock::LockResource>::with_capacity(options.paths.len());

    lore_debug!("Inspecting {} path(s)", options.paths.len());
    let filters = lock_path_filters(execution_context().globals().force());
    for path in options.paths.as_slice().iter() {
        let relative_path =
            RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
                .forward_with::<StatusError, _>(|| format!("Invalid path: {}", path.as_str()))?;

        let Some(node) = lock_path_node(&repository, &state, &relative_path, filters)
            .await
            .forward::<StatusError>("checking a lock path against the filter")?
        else {
            lore_trace!("Path excluded by filter: {}", relative_path.as_str());
            continue;
        };

        if node.is_err() || relative_path.is_empty() {
            emit_path_ignore(path.as_str()).await;
            lore_debug!("Ignoring invalid path, not found in repository: {path}");
            continue;
        }

        let resource = assemble_resource_for_path(relative_path.as_str(), branch);
        resources.insert(resource);
    }

    let mut locks = read_original(repository.id, &remote, Vec::from_iter(resources)).await?;

    locks.sort_by(|lock_a, lock_b| {
        lock_a
            .resource
            .description
            .cmp(&lock_b.resource.description)
    });

    event::LoreEvent::LockFileStatusBegin(LoreLockFileStatusBeginEventData {
        count: locks.len() as u64,
    })
    .send();

    lore_debug!("Received {} path(s)", locks.len());
    for lock in locks {
        let path = &lock.resource.description;

        event::LoreEvent::LockFileStatus(LoreLockFileStatusEventData {
            path: path.into(),
            owner: LoreString::from(&lock.owner),
            locked_at: lock.locked_at,
        })
        .send();
    }

    Ok(())
}

/// The locks held on `resources` of the repository `repository_id`, as the original lock service on
/// `remote` answers them, in batches sent at once. Fails where any batch fails, and makes no
/// request where there is no resource.
pub(crate) async fn read_original(
    repository_id: RepositoryId,
    remote: &Arc<lore_transport::Connection>,
    resources: Vec<lock::LockResource>,
) -> Result<Vec<LockData>, StatusError> {
    let resources_count = resources.len();
    let batch_size = lock_batch_size(&remote.environment);
    let num_batches = resources_count.div_ceil(batch_size);
    let mut resources = resources.into_iter();

    let mut batches: JoinSet<Result<Vec<LockData>, StatusError>> = JoinSet::new();
    let mut batches_results = Vec::with_capacity(num_batches);
    for _ in 0..num_batches {
        let batch_resources: Vec<lock::LockResource> =
            resources.by_ref().take(batch_size).collect();
        let remote = remote.clone();
        lore_spawn!(batches, async move {
            let response = remote
                .lock(repository_id)
                .await
                .forward_with::<StatusError, _>(|| {
                    format!("Failed to connect to remote {}", remote.remote_url())
                })?
                .status(&batch_resources)
                .await
                .forward::<StatusError>("Failed to fetch lock status")?;

            Ok(response)
        });
    }

    let mut task_error: Result<(), StatusError> = Ok(());
    while let Some(task_result) = batches.join_next().await {
        if let Ok(result) = task_result {
            batches_results.push(result);
        } else {
            task_error = Err(StatusError::internal("Failed executing batch task"));
        }
    }
    task_error?;

    let (locks, num_batch_success, first_batch_error) =
        fold_batch_results(batches_results, resources_count);
    let num_batch_failed = num_batches - num_batch_success;

    if num_batch_failed > 0 {
        lore_error!("Failed to status {num_batch_failed} batch(es) out of {num_batches}");

        return Err(first_batch_error
            .unwrap_or_else(|| StatusError::internal("Failed to fetch lock status")));
    }

    Ok(locks)
}

/// [`status`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn status_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: StatusOptions,
) -> impl Future<Output = Result<(), StatusError>> + Send + 'static {
    status(repository, options)
}
