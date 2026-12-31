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
use crate::lock::file::status::read_original;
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
use crate::lore_warn;
use crate::repository::RepositoryContext;
use crate::util::path::RelativePath;

#[derive(Clone, Debug)]
pub struct ReleaseOptions {
    pub paths: LoreArray<LoreString>,
    pub branch: String,
    /// The user, by name or id, whose locks alone to release; empty for no user.
    pub owner: String,
    /// The id of that user, which counts in place of `owner`; empty for none.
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
/// With `options.owner_id` or `options.owner`, it releases only the locks held for that user, as
/// the service records the holder: a path whose lock the user doesn't hold counts as one without
/// a lock. It resolves the user before it releases any lock, and beside paths fails with
/// [`InvalidArguments`] where `options.owner` names no known user ([`known_owner_id`]).
///
/// Through the causal lock service, each path is resolved through its links to the repository that
/// owns its file, and released there ([`release_routed`]): the caller's own lock alone, or with
/// `--force` whoever holds it. With `--force` and `options.holder` and no paths, every lock that
/// user holds in the repository is released; with `--force` and neither, every lock the branch
/// holds. A forced release releases the caller's own locks through `Release`, which needs only
/// that the caller holds them, and other users' through `ForceRelease`, which needs a repository
/// `Owner` or `Admin`. `options.holder` always goes through `ForceRelease`, needs the causal lock
/// service and `--force`, and refuses paths, a branch and an owner beside it with
/// [`InvalidArguments`], before any request.
///
/// Through the original lock service, whose release can't name a user, a release of paths for a
/// user reads the paths' locks first ([`held_by_owner`]), which costs one request for each request
/// the release would make, and asks for those the user holds alone. It fails, releasing none,
/// where any of those reads fails. A lock that passes to another user between its read and its
/// release can be released, and the read can lag behind a lock just taken or handed over.
///
/// A dry run of paths reports each of them, without asking the server, but for a user: where the
/// release would read the locks to find that user's, it reads them and reports those of them the
/// user holds or has reserved, or that it found none, and where the release would ask the server
/// nothing, it reports that it found none.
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
        let owner = owner_id(&repository, &options.owner_id, &options.owner).await?;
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
    if !routes.names_any_file()? {
        lore_debug!("No paths to release lock on");
        return Ok(());
    }
    let owner = known_owner_id(&repository, &options.owner_id, &options.owner).await?;
    release_routed(&remote, &routes, owner).await
}

/// Releases the locks on the files of `routes` through the causal lock service on `remote`, only
/// those held for the user of id `owner` where one is given, or, in a dry run, reports them.
///
/// A release that isn't forced releases the caller's own locks alone. For a user the caller doesn't
/// act as ([`causal_client::OwnLocks::is_caller`]), it asks the server nothing, warns that it needs
/// `--force`, and reports that it found no lock. For the caller, it reads no lock where the server
/// is known to record them as `owner` ([`causal_client::OwnLocks::is_recorded_as`]). A server
/// without authentication may record every caller as [`lock::UNAUTHENTICATED_USER`], so it reads
/// the locks first there and asks for those held for `owner` alone. Such a lock shows that the
/// server records its callers by the users they send, unless it stopped doing so since the lock
/// was taken, so its `Release` leaves a lock that passes to another user held.
///
/// On a connection without authentication, a forced release releases every lock through `Release`,
/// but those held for an `owner` who can't be the caller through `ForceRelease`, which such a
/// server refuses. For [`lock::UNAUTHENTICATED_USER`] it sends no identity, which has every such
/// server record the caller as that user, so it releases that user's locks alone.
///
/// A dry run for an `owner` reads the locks where the release does, and reports each the release
/// would ask for, whether or not the caller may release it. Any other dry run asks the server
/// nothing, and reports every file, or none where the release would ask nothing either.
async fn release_routed(
    remote: &Arc<lore_transport::Connection>,
    routes: &route::Routes,
    owner: Option<String>,
) -> Result<(), ReleaseError> {
    let execution = execution_context();
    let force = execution.globals().force();
    let own = match &owner {
        Some(_) => causal_client::OwnLocks::of(remote),
        None => causal_client::OwnLocks::default(),
    };
    if !force
        && let Some(owner) = &owner
        && !own.is_caller(owner)
    {
        lore_warn!(
            "Without --force, a release releases only your own locks, so none of another user's"
        );
        causal_client::emit_released(&mut []);
        return Ok(());
    }
    let read_for = owner
        .as_deref()
        .filter(|owner| force || !own.is_recorded_as(owner));
    if execution.globals().dry_run() {
        if let Some(owner) = read_for {
            let locks = causal_client::locks_on_routes(remote, routes, |route, status| {
                status.holder_owner == owner && (force || status.holder == route.branch.as_ref())
            })
            .await
            .forward::<ReleaseError>("reading the locks to release")?;
            let mut paths: Vec<String> = locks.into_iter().map(|lock| lock.path).collect();
            causal_client::emit_released(&mut paths);
            return Ok(());
        }
        let entries = routes.repositories.iter().flat_map(|route| &route.entries);
        causal_client::emit_planned(entries.map(|entry| entry.path.clone()).collect());
        return Ok(());
    }
    let released = if force {
        let caller = match &owner {
            None => causal_client::caller_user(remote).await,
            Some(owner) if own.unauthenticated && own.holds(owner) => None,
            Some(_) => Some(own.user),
        };
        causal_client::force_release(remote, routes, caller.as_deref(), owner.as_deref()).await
    } else {
        causal_client::release(remote, routes, read_for).await
    };
    released.forward::<ReleaseError>("Failed to release the lock")
}

/// The id of the user a release names: `id` where it isn't empty, else the id of the user `owner`
/// names, `None` where both are empty.
async fn owner_id(
    repository: &Arc<RepositoryContext>,
    id: &str,
    owner: &str,
) -> Result<Option<String>, ReleaseError> {
    if !id.is_empty() {
        return Ok(Some(id.to_owned()));
    }
    if owner.is_empty() {
        return Ok(None);
    }
    auth::userinfo::user_id(repository.clone(), owner)
        .await
        .map(Some)
        .forward::<ReleaseError>("Failed to resolve user id from user name")
}

/// As [`owner_id`], but fails with [`InvalidArguments`] where the remote's user directory knows no
/// single user of the name `owner` and none of that id ([`auth::userinfo::known_user_id`]), rather
/// than take the name as an id.
async fn known_owner_id(
    repository: &Arc<RepositoryContext>,
    id: &str,
    owner: &str,
) -> Result<Option<String>, ReleaseError> {
    if !id.is_empty() || owner.is_empty() {
        return owner_id(repository, id, owner).await;
    }
    let known = auth::userinfo::known_user_id(repository.clone(), owner)
        .await
        .forward::<ReleaseError>("Failed to resolve user id from user name")?;
    if known.is_none() {
        return Err(InvalidArguments {
            reason: format!("no user, or more than one, has the name or ID {owner}"),
        }
        .into());
    }
    Ok(known)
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
            let (mut paths, named) = causal_client::paths_or_ids(repository, tree, &released).await;
            naming = named.forward_any::<ReleaseError>("naming the released files");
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

/// Those of `resources` of the repository `repository_id` whose lock the original lock service on
/// `remote` holds for the user of id `owner`, as it answers one `Status` request for each batch.
async fn held_by_owner(
    repository_id: RepositoryId,
    remote: &Arc<lore_transport::Connection>,
    resources: Vec<lock::LockResource>,
    owner: &str,
) -> Result<Vec<lock::LockResource>, ReleaseError> {
    let locks = read_original(repository_id, remote, resources)
        .await
        .forward::<ReleaseError>("reading the locks to release")?;
    Ok(locks
        .into_iter()
        .filter(|lock| lock.owner == owner)
        .map(|lock| lock.resource)
        .collect())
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
        let owner = owner_id(&repository, &options.owner_id, &options.owner).await?;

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
    let mut resources = Vec::from_iter(resources);
    if !options.paths.is_empty()
        && let Some(owner) = known_owner_id(&repository, &options.owner_id, &options.owner).await?
    {
        resources = held_by_owner(repository.id, &remote, resources, &owner).await?;
        if resources.is_empty() {
            causal_client::emit_released(&mut []);
            return Ok(());
        }
    }

    // Only the server knows which paths have a lock, so a dry run reports every path it would ask
    // for.
    if execution_context().globals().dry_run() {
        let paths = resources
            .iter()
            .map(|resource| resource.description.clone())
            .collect::<Vec<_>>();
        causal_client::emit_planned(paths);

        return Ok(());
    }

    unlock_original(repository.id, &remote, &resources)
        .await
        .map(drop)
}

/// Releases the locks held on `resources` of the repository `repository_id` through the original
/// lock service on `remote`, in batches sent at once, and reports each released path, or that none
/// of `resources` has a lock. Answers the paths of the locks it released, sorted, the vector the
/// report is built from. A batch that names a lock another user holds when the server checks it
/// fails and releases nothing, unless the caller is a repository `Owner` or `Admin`. Fails,
/// reporting nothing, where a batch fails and no other releases a lock, since the failed batch's
/// locks may be held.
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

    if unlocks.is_empty()
        && let Some(error) = first_batch_error
    {
        return Err(error);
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
