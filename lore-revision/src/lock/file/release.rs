// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::auth;
use crate::branch;
use crate::errors::*;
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
use crate::lock::util::lock_path_node;
use crate::lock::util::lock_tree;
use crate::lock::util::release_path_filters;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_trace;
use crate::repository::RepositoryContext;
use crate::util::path::RelativePath;

#[derive(Clone, Debug)]
pub struct ReleaseOptions {
    pub paths: LoreArray<LoreString>,
    pub branch: String,
    pub owner: String,
    pub owner_id: String,
    /// Under the causal lock service with `--force`, the user, by name or id, whose every lock in
    /// the repository to release whoever holds it.
    pub holder: String,
}

#[error_set]
pub enum ReleaseError {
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
    Oversized,
    RevisionNotFound,
    WriteRequired,
    NotConnected,
    PayloadNotFound,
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

/// Data for an event that marks the start of a lock release report.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileReleaseBeginEventData {
    /// Number of release entries that follow.
    pub count: u64,
    /// Whether no matching lock was found to release.
    pub not_found: u8,
}

/// Data for an event reporting a path whose lock is being released.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileReleaseEventData {
    /// The path whose lock is being released.
    pub path: LoreString,
}

/// Releases the locks on `options.paths` that `options.branch`, the branch the instance is on
/// where empty, holds, through the lock service the remote serves ([`lock_surface`]).
///
/// The instance's view has no say in which of the paths it releases ([`release_path_filters`]).
/// Without `--force`, it leaves out a path the ignore rules name that the instance's tree doesn't
/// track, emitting a `LoreEvent::FilterExclude`, and fails for any other path the tree doesn't hold.
/// Where it leaves every path out, it asks the server nothing and reports no release.
///
/// Through the causal lock service, each path is resolved through its links to the repository that
/// owns its file, and released there ([`causal_client::release`]). With `--force`, the paths' locks
/// are released whoever holds them ([`causal_client::force_release`]), and with `options.holder`
/// and no paths every lock that user holds in the repository is; with `--force` and neither, every
/// lock the branch holds is released, only those held for the user `options.owner_id` or
/// `options.owner` names where one is given. A forced release releases the caller's own locks
/// through `Release`, which needs only that the caller holds them, and other users' through
/// `ForceRelease`, which needs a repository `Owner` or `Admin`; on a connection without
/// authentication, whose server records every caller as one user, it releases every lock through
/// `Release`. `options.holder` always goes through `ForceRelease`, needs the causal lock service
/// and `--force`, and refuses paths, a branch and an owner beside it with [`InvalidArguments`],
/// before any request.
pub async fn release(
    repository: Arc<RepositoryContext>,
    options: ReleaseOptions,
) -> Result<(), ReleaseError> {
    let remote = repository
        .remote()
        .await
        .forward::<ReleaseError>("Unable to release lock while offline")?;
    match lock_surface(&remote.environment) {
        LockSurface::Causal => release_causal(repository, remote, options).await,
        LockSurface::Original if !options.holder.is_empty() => Err(InvalidArguments {
            reason: "--holder needs a server that serves causal locks".to_string(),
        }
        .into()),
        LockSurface::Original => release_original(repository, remote, options).await,
    }
}

/// [`release`] through the causal lock service on `remote`.
async fn release_causal(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: ReleaseOptions,
) -> Result<(), ReleaseError> {
    let force = execution_context().globals().force();
    if !options.holder.is_empty() {
        if !force
            || !options.paths.is_empty()
            || !options.branch.is_empty()
            || !options.owner.is_empty()
            || !options.owner_id.is_empty()
        {
            return Err(InvalidArguments {
                reason: "--holder releases every lock of its user in the repository, with --force \
                         and no paths, branch or owner"
                    .to_string(),
            }
            .into());
        }
        let holder = auth::userinfo::user_id(repository.clone(), &options.holder)
            .await
            .forward::<ReleaseError>("Failed to resolve user id from user name")?;
        return release_of_holder(&repository, &remote, holder).await;
    }
    let (tree, current_branch) = committed_tree(&repository).await?;
    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<ReleaseError>("Invalid branch")?
            .id
    };
    if options.paths.is_empty() {
        if !force {
            return Ok(());
        }
        let owner = owner_id(&repository, options.owner_id, &options.owner).await?;
        return release_of_branch(
            &repository,
            &remote,
            &tree,
            branch,
            owner.unwrap_or_default(),
        )
        .await;
    }
    let paths = causal_client::relative_paths(&repository, options.paths.as_slice())
        .forward::<ReleaseError>("Invalid path")?;
    let filters = release_path_filters(force);
    let routes = route::route(&repository, &tree, branch, &paths, filters)
        .await
        .forward::<ReleaseError>("resolving the files to release")?;
    if let Some((path, _)) = routes.no_entry.first() {
        return Err(FileNotFound {
            resource: path.clone(),
        }
        .into());
    }
    if routes.repositories.is_empty() {
        lore_debug!("No paths to release lock on");
        return Ok(());
    }
    if execution_context().globals().dry_run() {
        let paths: Vec<String> = routes
            .repositories
            .iter()
            .flat_map(|route| route.entries.iter().map(|entry| entry.path.clone()))
            .collect();
        causal_client::emit_planned(paths);
        return Ok(());
    }
    let released = if force {
        let caller = causal_client::caller_user(&remote).await;
        causal_client::force_release(&remote, &routes, caller.as_deref()).await
    } else {
        causal_client::release(&remote, &routes).await
    };
    released.forward::<ReleaseError>("Failed to release the lock")
}

/// The id of the user a release names: `owner_id` where it isn't empty, else the id of the user
/// `owner` names, `None` where both are empty.
async fn owner_id(
    repository: &Arc<RepositoryContext>,
    owner_id: String,
    owner: &str,
) -> Result<Option<String>, ReleaseError> {
    if !owner_id.is_empty() {
        return Ok(Some(owner_id));
    }
    if owner.is_empty() {
        return Ok(None);
    }
    auth::userinfo::user_id(repository.clone(), owner)
        .await
        .map(Some)
        .forward::<ReleaseError>("Failed to resolve user id from user name")
}

/// Releases every lock `holder` holds in `repository`, whoever holds it, through `ForceRelease`. A
/// dry run reports the locks a query lists for `holder`, its held locks only: the release also
/// removes its reservations, which the query leaves out.
async fn release_of_holder(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<lore_transport::Connection>,
    holder: String,
) -> Result<(), ReleaseError> {
    let lock = remote
        .lock(repository.id)
        .await
        .forward::<ReleaseError>("connecting to the lock service")?;
    let dry_run = execution_context().globals().dry_run();
    if dry_run {
        let file_ids: Vec<bytes::Bytes> = lock
            .causal_query(&lore_proto::lore::lock::v1::QueryRequest {
                branch: bytes::Bytes::new(),
                owner: holder,
                scope_id: bytes::Bytes::new(),
            })
            .await
            .forward::<ReleaseError>("Failed to query the locks")?
            .into_iter()
            .map(|held| held.file_id)
            .collect();
        let (tree, _) = committed_tree(repository).await?;
        causal_client::emit_planned(named(repository, &tree, &file_ids).await?);
        return Ok(());
    }
    let request = lore_proto::lore::lock::v1::ForceReleaseRequest {
        scope_id: bytes::Bytes::new(),
        file_ids: Vec::new(),
        owner: holder,
        branch: bytes::Bytes::new(),
    };
    let (tree, _) = committed_tree(repository).await?;
    force_release_emitting(repository, &tree, lock.as_ref(), &request).await
}

/// Releases the locks `request` names through `ForceRelease` on `lock`, and emits the files of
/// `repository` it released, named in `tree`, those before a failure included, before it answers
/// how it ended.
async fn force_release_emitting(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<crate::state::State>,
    lock: &dyn lore_transport::Lock,
    request: &lore_proto::lore::lock::v1::ForceReleaseRequest,
) -> Result<(), ReleaseError> {
    let released = std::sync::Mutex::new(Vec::new());
    let result = lock.force_release(request, &released).await;
    report_released(
        repository,
        tree,
        released
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        result,
    )
    .await
}

/// Emits the files of `released`, named in `tree`, the instance's committed revision of
/// `repository`, as the locks a release released, where `result` succeeded or the release released
/// any, and fails as `result` failed. Where naming the files fails, they are emitted by their ids,
/// and the call fails as `result` failed or, where it succeeded, as the naming failed.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn report_released<'a>(
    repository: &'a Arc<RepositoryContext>,
    tree: &'a Arc<crate::state::State>,
    released: Vec<bytes::Bytes>,
    result: Result<(), lore_transport::CausalLockError>,
) -> impl Future<Output = Result<(), ReleaseError>> + 'a {
    async move {
        let mut naming = Ok(());
        if result.is_ok() || !released.is_empty() {
            let mut paths = match named(repository, tree, &released).await {
                Ok(paths) => paths,
                Err(err) => {
                    naming = Err(err);
                    released
                        .iter()
                        .map(|file_id| causal_client::name_by_id(file_id))
                        .collect()
                }
            };
            causal_client::emit_released(&mut paths);
        }
        result.forward::<ReleaseError>("Failed to release the locks")?;
        naming
    }
}

/// Releases the locks `branch` holds in `repository`, those held for `owner` where it isn't empty
/// and all of them otherwise: the locks a query lists, named in `tree`. Those the query lists as
/// held for the caller are released through `Release`, and the others through `ForceRelease` in the
/// scope the query answered them in, on the condition that the branch, and the user `owner` names,
/// still hold them, so that a lock that changed hands after the query stays held; on a connection
/// without authentication every lock goes through `Release` ([`causal_client::caller_user`]). A dry
/// run reports the locks the query lists.
async fn release_of_branch(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<lore_transport::Connection>,
    tree: &Arc<crate::state::State>,
    branch: crate::lore::BranchId,
    owner: String,
) -> Result<(), ReleaseError> {
    let lock = remote
        .lock(repository.id)
        .await
        .forward::<ReleaseError>("connecting to the lock service")?;
    let query = lore_proto::lore::lock::v1::QueryRequest {
        branch: branch.into(),
        owner,
        scope_id: bytes::Bytes::new(),
    };
    let listed = lock
        .causal_query(&query)
        .await
        .forward::<ReleaseError>("Failed to query the locks")?;
    let dry_run = execution_context().globals().dry_run();
    if dry_run {
        let file_ids: Vec<bytes::Bytes> = listed.into_iter().map(|held| held.file_id).collect();
        causal_client::emit_planned(named(repository, tree, &file_ids).await?);
        return Ok(());
    }
    let caller = causal_client::caller_user(remote).await;
    let (own, others): (Vec<_>, Vec<_>) = listed.into_iter().partition(|held| {
        caller
            .as_ref()
            .is_none_or(|caller| held.holder_owner == *caller)
    });
    let force = others
        .first()
        .map(|first| first.scope_id.clone())
        .map(|scope_id| lore_proto::lore::lock::v1::ForceReleaseRequest {
            scope_id,
            file_ids: others.into_iter().map(|held| held.file_id).collect(),
            owner: query.owner,
            branch: query.branch,
        });
    let mut released =
        Vec::with_capacity(own.len() + force.as_ref().map_or(0, |request| request.file_ids.len()));
    let entries = own
        .into_iter()
        .map(|held| lore_proto::lore::lock::v1::Entry {
            file_id: held.file_id,
            node_id: 0,
        })
        .collect::<Vec<_>>();
    let result = causal_client::release_own_then_others(
        lock.as_ref(),
        vec![(branch, entries)],
        force,
        &mut |file_id| released.push(file_id.clone()),
    )
    .await;
    report_released(repository, tree, released, result).await
}

/// The committed revision of the instance of `repository`, and the branch it is on.
async fn committed_tree(
    repository: &Arc<RepositoryContext>,
) -> Result<(Arc<crate::state::State>, crate::lore::BranchId), ReleaseError> {
    causal_client::committed_tree(repository)
        .await
        .forward::<ReleaseError>("Failed to deserialize state")
}

/// The paths `tree`, the instance's committed revision of `repository`, holds the files of
/// `file_ids` at, a file it doesn't hold named by its id.
async fn named(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<crate::state::State>,
    file_ids: &[bytes::Bytes],
) -> Result<Vec<String>, ReleaseError> {
    causal_client::paths_named(repository, tree, file_ids)
        .await
        .forward_any::<ReleaseError>("naming the released files")
}

/// [`release`] through the original lock service on `remote`.
async fn release_original(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: ReleaseOptions,
) -> Result<(), ReleaseError> {
    let (state, current_branch) = lock_tree(&repository)
        .await
        .forward::<ReleaseError>("Failed to deserialize state")?;

    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        let resolved = branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<ReleaseError>("Invalid branch")?;
        resolved.id
    };

    let owner = owner_id(&repository, options.owner_id, &options.owner).await?;

    let mut resources = HashSet::<lock::LockResource>::with_capacity(options.paths.len());
    let force = execution_context().globals().force();
    let filters = release_path_filters(force);
    if !options.paths.is_empty() {
        // Every path is checked before any lock is released, so that a path that fails the check
        // releases none.

        lore_debug!("Inspecting {} path(s)", options.paths.len());
        for path in options.paths.as_slice().iter() {
            let relative_path = RelativePath::new_from_user_path(
                repository.require_path()?,
                path.as_str(),
            )
            .forward_with::<ReleaseError, _>(|| format!("Invalid path: {}", path.as_str()))?;
            if !force {
                let Some(node) = lock_path_node(&repository, &state, &relative_path, filters)
                    .await
                    .forward::<ReleaseError>("checking a lock path against the filter")?
                else {
                    lore_trace!("Path excluded by filter: {}", relative_path.as_str());
                    continue;
                };

                let missing = match node {
                    Ok(_) => false,
                    Err(err) if err.is_node_not_found() => true,
                    Err(err) => {
                        return Err(err.forward::<ReleaseError>("reading a lock path's node"));
                    }
                };
                if missing || relative_path.is_empty() {
                    lore_error!(
                        "Path not found in repository. Use --force if file was deleted while being locked."
                    );
                    return Err(ReleaseError::internal(format!(
                        "Invalid path: {}",
                        path.as_str()
                    )));
                }
            }

            let resource = assemble_resource_for_path(relative_path.as_str(), branch);
            resources.insert(resource);
        }
    } else if force {
        // If there are no paths and --force flag IS enabled we attempt to release all locks for
        // i) the current branch or the branch passed in by the --branch option
        // ii) the current user or the user passed in by the --owner option

        let response = remote
            .lock(repository.id)
            .await
            .forward_with::<ReleaseError, _>(|| {
                format!("Failed to connect to remote {}", remote.remote_url())
            })?
            .query(Some(branch), owner.as_deref(), None)
            .await
            .forward::<ReleaseError>("Failed to query the locks")?;

        for lock in response.iter() {
            let relative_path = &lock.resource.description;
            let resource = assemble_resource_for_path(relative_path.as_str(), branch);
            resources.insert(resource);
        }
    }

    if resources.is_empty() {
        lore_debug!("No paths to release lock on");
        return Ok(());
    }

    // We cannot know which locks are going to be released without contacting the server, so every path is reported as a would-be release.
    if execution_context().globals().dry_run() {
        let paths = resources
            .iter()
            .map(|resource| resource.description.clone())
            .collect::<Vec<_>>();
        causal_client::emit_planned(paths);

        return Ok(());
    }

    unlock_original(repository.id, &remote, &Vec::from_iter(resources))
        .await
        .map(drop)
}

/// Releases the locks on `resources` of the repository `repository_id` through the original lock
/// service on `remote`, in batches sent at once, and reports each released path. Answers the paths
/// of the locks it released, sorted, the vector the report is built from. Fails only when every
/// batch fails, so `resources` must not be empty.
pub(crate) async fn unlock_original(
    repository_id: RepositoryId,
    remote: &Arc<lore_transport::Connection>,
    resources: &[lock::LockResource],
) -> Result<Vec<String>, ReleaseError> {
    lore_debug!("Unlocking {} path(s)", resources.len());

    let resources_count = resources.len();
    let batch_iterator = resources.chunks(lock_batch_size(&remote.environment));
    let num_batches = batch_iterator.len();

    let mut batches: JoinSet<Result<Vec<lock::LockResource>, ReleaseError>> = JoinSet::new();
    let mut batches_results = Vec::with_capacity(num_batches);
    for batch_resources in batch_iterator {
        let batch_resources = batch_resources.to_vec();
        let remote = remote.clone();
        lore_spawn!(batches, async move {
            let response = remote
                .lock(repository_id)
                .await
                .forward_with::<ReleaseError, _>(|| {
                    format!("Failed to connect to remote {}", remote.remote_url())
                })?
                .unlock(&batch_resources)
                .await
                .forward::<ReleaseError>("Failed to release the lock")?;

            Ok(response)
        });
    }

    let mut task_error: Result<(), ReleaseError> = Ok(());
    while let Some(task_result) = batches.join_next().await {
        if let Ok(result) = task_result {
            batches_results.push(result);
        } else {
            task_error = Err(ReleaseError::internal("Failed executing batch task"));
        }
    }
    task_error?;

    let (unlocks, num_batch_success, first_batch_error) =
        fold_batch_results(batches_results, resources_count);
    let num_batch_failed = num_batches - num_batch_success;

    if num_batch_failed > 0 {
        lore_error!("Failed to lock-release {num_batch_failed} batch(es) out of {num_batches}");
    }

    if num_batch_success == 0 {
        return Err(first_batch_error
            .unwrap_or_else(|| ReleaseError::internal("Failed to release the lock")));
    }

    lore_debug!("Unlocked {} path(s)", unlocks.len());
    let mut released: Vec<String> = unlocks
        .into_iter()
        .map(|unlock| unlock.description)
        .collect();
    causal_client::emit_released(&mut released);
    Ok(released)
}

/// [`release`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn release_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: ReleaseOptions,
) -> impl Future<Output = Result<(), ReleaseError>> + Send + 'static {
    release(repository, options)
}
