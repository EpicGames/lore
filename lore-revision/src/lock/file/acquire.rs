// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::sync::Arc;

use lore_base::cancellation::no_cancel;
use lore_base::lore_spawn;
use lore_base::types::LockData;
use lore_error_set::prelude::*;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::auth;
use crate::branch;
use crate::errors::*;
use crate::event;
use crate::event::LoreErrorCode;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lock;
use crate::lock::causal_client;
use crate::lock::causal_client::LockSurface;
use crate::lock::causal_client::acquisition::AcquirePolicy;
use crate::lock::causal_client::lock_surface;
use crate::lock::causal_client::not_acquired_event;
use crate::lock::causal_client::route;
use crate::lock::file::release::unlock_original;
use crate::lock::util::assemble_resource_for_path;
use crate::lock::util::fold_batch_results;
use crate::lock::util::lock_batch_size;
use crate::lock::util::lock_path_filters;
use crate::lock::util::lock_path_node;
use crate::lock::util::lock_tree;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_trace;
use crate::repository::RepositoryContext;
use crate::scope::ScopeId;
use crate::util::path::RelativePath;

#[derive(Clone, Debug)]
pub struct AcquireOptions {
    pub paths: LoreArray<LoreString>,
    pub branch: String,
    /// The user the locks are held for, by name or id, where it isn't the caller.
    pub owner: String,
    /// Under the causal lock service, confirm the locks each part grants even where others are
    /// denied, and run every part, rather than stop at the first part with a denial.
    pub partial: bool,
    /// Under the causal lock service, ask for a lock the caught-up check finds indeterminate.
    pub override_indeterminate: bool,
}

#[error_set]
pub enum AcquireError {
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
    LockChainBehind,
    LockContention,
    LockIndeterminate,
}

/// Data for an event that marks the start of a lock acquire report.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileAcquireBeginEventData {
    /// Number of acquire entries that follow.
    pub count: u64,
    /// Whether the entries that follow were already owned.
    pub ignored: u8,
}

/// Data for an event reporting a path whose lock is being acquired.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileAcquireEventData {
    /// The path whose lock is being acquired.
    pub path: LoreString,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
/// Why a lock acquisition didn't take a file's lock, or that it can't tell whether it did, as
/// `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED` reports it in a `uint8_t`. The values are stable. `0` is
/// never sent.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoreLockFileNotAcquiredReason {
    /// Another branch of the scope, or another user on the branch, holds the lock.
    Contention = 1,
    /// The branch is behind the file's chain latest.
    ChainBehind = 2,
    /// The branch, or the instance's revision, doesn't have the file, or the file is behind a link
    /// that doesn't follow the branch.
    NotInBranch = 3,
    /// The file isn't unmergeable.
    NotUnmergeable = 4,
    /// The branch couldn't be placed ahead of or behind the file's chain latest.
    Indeterminate = 5,
    /// The file's reservation lapsed before the acquisition confirmed it.
    NotConfirmed = 6,
    /// The lock didn't move from the branch it was asked to move from.
    NotMoved = 7,
    /// The transaction the file was part of didn't take its lock: it was cancelled for another
    /// file's denial; it failed, was cancelled, or was refused at its confirm before taking the
    /// lock; it was refused at the server's cap where the cap couldn't cut it; or its confirm
    /// failed and the file's lock reads back as not held.
    Cancelled = 8,
    /// The transaction the file would have been part of never opened, as the acquisition stopped
    /// before it.
    NotOpened = 9,
    /// The transaction's confirm failed, and the file's lock couldn't be read afterwards, or read
    /// back as a reservation the confirm hadn't yet taken, or as held by the branch where the
    /// caller's user id is empty, so whether the branch holds it is unknown; or, through the
    /// original lock service, the release of the locks the call took didn't release it, so the
    /// lock may remain held.
    Unknown = 10,
}

impl LoreLockFileNotAcquiredReason {
    /// The error code of a reason that names a denial, `None` for a cancelled transaction, one
    /// never opened and an unknown lock, which report the code that stopped the acquisition.
    pub fn error_code(self) -> Option<LoreErrorCode> {
        match self {
            Self::Contention | Self::NotConfirmed | Self::NotMoved => {
                Some(LoreErrorCode::LockContention)
            }
            Self::ChainBehind => Some(LoreErrorCode::LockChainBehind),
            Self::NotInBranch => Some(LoreErrorCode::FileNotFound),
            Self::NotUnmergeable => Some(LoreErrorCode::InvalidArguments),
            Self::Indeterminate => Some(LoreErrorCode::LockIndeterminate),
            Self::Cancelled | Self::NotOpened | Self::Unknown => None,
        }
    }

    /// Whether the reason is a grant whose lock the confirm didn't take: a reservation that
    /// lapsed, or a lock that didn't move.
    pub fn is_reservation_lost(self) -> bool {
        matches!(self, Self::NotConfirmed | Self::NotMoved)
    }
}

/// Data for an event reporting a file whose lock an acquisition didn't take, whose lock it
/// couldn't read after a confirm that failed, or whose lock it took and its release didn't
/// release.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileNotAcquiredEventData {
    /// The path the call named the file by.
    pub path: LoreString,
    /// The error code of the reason: `LORE_ERROR_CODE_LOCK_CONTENTION` for contention, a
    /// reservation that lapsed and a lock that didn't move, `LORE_ERROR_CODE_LOCK_CHAIN_BEHIND`,
    /// `LORE_ERROR_CODE_FILE_NOT_FOUND` for a file not in the branch,
    /// `LORE_ERROR_CODE_INVALID_ARGUMENTS` for a file that isn't unmergeable,
    /// `LORE_ERROR_CODE_LOCK_INDETERMINATE`, and the code the call fails with for a cancelled
    /// transaction, one never opened and an unknown lock.
    pub error_code: LoreErrorCode,
    /// Why, as a `lore_lock_file_not_acquired_reason_t`.
    pub reason: u8,
    /// For contention, the branch holding the lock; zero otherwise.
    pub holder_branch: BranchId,
    /// For contention, the user holding the lock; empty otherwise.
    pub holder: LoreString,
    /// For a branch behind or indeterminate, the revision of the file's chain latest; zero
    /// otherwise.
    pub latest: Hash,
    /// For a branch behind or indeterminate, the scope of the chain latest; zero otherwise.
    pub scope: ScopeId,
}

/// Acquires the locks on `options.paths` for `options.branch`, the branch the instance is on where
/// empty, through the lock service the remote serves ([`lock_surface`]). It connects to the remote
/// before it checks the paths, to learn which lock service serves it, so an acquisition whose every
/// path the view filter leaves out pays that one connection.
///
/// Through the causal lock service, each path is resolved through its links to the repository
/// that owns its file, and each such repository's files are acquired there, in parts past the
/// server's cap, as [`causal_client::acquire`] describes: by default a denial cancels its part and
/// stops the command, keeping what earlier parts took, and with `options.partial` every part keeps
/// its grants.
///
/// A dry run reports every path the command would ask for, as the server alone decides which locks
/// it would take, and contacts no remote.
pub async fn acquire(
    repository: Arc<RepositoryContext>,
    options: AcquireOptions,
) -> Result<(), AcquireError> {
    if execution_context().globals().dry_run() {
        if let Some(resources) = original_resources(&repository, &options).await? {
            report_would_acquire(&resources);
        }
        return Ok(());
    }
    let remote = repository
        .remote_unless_cancelled()
        .await
        .forward::<AcquireError>("Unable to acquire lock while offline");
    match remote {
        Ok(remote) if lock_surface(&remote.environment) == LockSurface::Causal => {
            acquire_causal(repository, remote, options).await
        }
        Err(err) if err.is_cancelled() => Err(err),
        remote => acquire_original(repository, remote, options).await,
    }
}

/// [`acquire`] through the causal lock service on `remote`.
async fn acquire_causal(
    repository: Arc<RepositoryContext>,
    remote: Arc<lore_transport::Connection>,
    options: AcquireOptions,
) -> Result<(), AcquireError> {
    let (tree, current_branch) = causal_client::committed_tree(&repository)
        .await
        .forward::<AcquireError>("Failed to deserialize state")?;
    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<AcquireError>("Invalid branch")?
            .id
    };
    let owner = if options.owner.is_empty() {
        String::new()
    } else {
        auth::userinfo::user_id(repository.clone(), &options.owner)
            .await
            .forward::<AcquireError>("Failed to resolve user id from user name")?
    };
    let paths = causal_client::relative_paths(&repository, options.paths.as_slice())
        .forward::<AcquireError>("Invalid path")?;
    let force = execution_context().globals().force();
    let routes = route::route(&repository, &tree, branch, &paths, lock_path_filters(force))
        .await
        .forward::<AcquireError>("resolving the files to lock")?;
    let caller = if owner.is_empty() {
        causal_client::caller_user(&remote).await
    } else {
        None
    };
    let policy = AcquirePolicy {
        partial: options.partial,
        override_indeterminate: options.override_indeterminate,
        owner,
        caller,
    };
    causal_client::acquire(&routes, &policy, |repository| remote.lock(repository)).await
}

/// Reports each lock of `taken` that `released`, sorted, doesn't name as not acquired, as
/// [`LoreLockFileNotAcquiredReason::Unknown`] with the code of `failed`, since it may remain held.
/// One binary search of `released` per lock.
fn report_unreleased(taken: &[lock::LockResource], released: &[String], failed: &AcquireError) {
    let stopped = LoreErrorCode::from_ffi_code(failed.ffi_code());
    for resource in taken {
        if released
            .binary_search_by(|path| path.as_str().cmp(resource.description.as_str()))
            .is_err()
        {
            not_acquired_event(
                &resource.description,
                LoreLockFileNotAcquiredReason::Unknown,
                None,
                stopped,
            )
            .send();
        }
    }
}

/// [`acquire`] through the original lock service on `remote`. A remote that couldn't be reached
/// fails the acquisition once its paths are checked, so an acquisition whose every path the filter
/// leaves out succeeds offline. Where a batch fails, it releases the locks the other batches took,
/// to its end under a cancel, bounded by the transport's retries of a throttled request and its
/// reconnects, and keeps those the caller held before. A lock a request took whose answer didn't
/// arrive, or said the lock store was unavailable, stays held. The acquisition fails with
/// `Cancelled` where a batch was cancelled, and otherwise with a failed batch's failure, even where
/// that release fails in part or whole: it reports each lock the release released, logs a release
/// whose every request failed, and reports each other lock it asked to release not acquired, as
/// [`LoreLockFileNotAcquiredReason::Unknown`], since it may remain held ([`report_unreleased`]).
async fn acquire_original(
    repository: Arc<RepositoryContext>,
    remote: Result<Arc<lore_transport::Connection>, AcquireError>,
    options: AcquireOptions,
) -> Result<(), AcquireError> {
    let Some(mut resources) = original_resources(&repository, &options).await? else {
        return Ok(());
    };
    let remote = remote?;
    let owner = if options.owner.is_empty() {
        None
    } else {
        let owner = auth::userinfo::user_id(repository.clone(), &options.owner)
            .await
            .forward::<AcquireError>("Failed to resolve user id from user name")?;
        Some(owner)
    };

    let resources_values = resources.values().cloned().collect::<Vec<_>>();
    let batch_iterator = resources_values.chunks(lock_batch_size(&remote.environment));
    let num_batches = batch_iterator.len();

    let mut batches: JoinSet<Result<Vec<LockData>, AcquireError>> = JoinSet::new();
    let mut batches_results = Vec::with_capacity(num_batches);
    for batch_resources in batch_iterator {
        let batch_resources = batch_resources.to_vec();
        let owner = owner.clone();
        let remote = remote.clone();
        let repository_id = repository.id;
        lore_spawn!(batches, async move {
            let response = remote
                .lock(repository_id)
                .await
                .forward_with::<AcquireError, _>(|| {
                    format!("Failed to connect to remote {}", remote.remote_url())
                })?
                .lock(&batch_resources, owner.as_deref())
                .await
                .forward::<AcquireError>("Failed to acquire the lock")?;

            Ok(response)
        });
    }

    let mut task_error: Result<(), AcquireError> = Ok(());
    while let Some(task_result) = batches.join_next().await {
        if let Ok(result) = task_result {
            batches_results.push(result);
        } else {
            task_error = Err(AcquireError::internal("Failed executing batch task"));
        }
    }
    task_error?;
    if let Some(cancelled) = batches_results
        .iter()
        .position(|result| result.as_ref().is_err_and(AcquireError::is_cancelled))
    {
        batches_results.swap(0, cancelled);
    }

    let (mut locks, num_batch_success, first_batch_error) =
        fold_batch_results(batches_results, resources.len());
    let num_batch_failed = num_batches - num_batch_success;

    if num_batch_failed > 0 {
        lore_error!("Failed to lock-acquire {num_batch_failed} batch(es) out of {num_batches}");

        let failed = first_batch_error
            .unwrap_or_else(|| AcquireError::internal("Failed to acquire the lock"));
        if !locks.is_empty() {
            lore_debug!("Releasing the {} lock(s) the command took", locks.len());

            let _give_back = no_cancel();
            let taken: Vec<lock::LockResource> =
                locks.into_iter().map(|lock| lock.resource).collect();
            let released = unlock_original(repository.id, &remote, &taken)
                .await
                .unwrap_or_else(|error| {
                    lore_error!(
                        "Failed to release the {} lock(s) the command took, which may remain held: {error}",
                        taken.len()
                    );
                    Vec::new()
                });
            report_unreleased(&taken, &released, &failed);
        }

        return Err(failed);
    }

    locks.sort_by(|lock_a, lock_b| {
        lock_a
            .resource
            .description
            .cmp(&lock_b.resource.description)
    });

    // Generate structured output for locks successfully acquired
    lore_debug!("Locked {} path(s)", locks.len());
    if !locks.is_empty() {
        event::LoreEvent::LockFileAcquireBegin(LoreLockFileAcquireBeginEventData {
            count: locks.len() as u64,
            ignored: 0,
        })
        .send();
    }
    for lock in locks {
        let path = lock.resource.description;

        // From the requested paths, remove those successfully locked
        resources.remove(&path);

        event::LoreEvent::LockFileAcquire(LoreLockFileAcquireEventData { path: path.into() })
            .send();
    }

    // Generate structured output for locks already owned by the user.
    if !resources.is_empty() {
        event::LoreEvent::LockFileAcquireBegin(LoreLockFileAcquireBeginEventData {
            count: resources.len() as u64,
            ignored: 1,
        })
        .send();
    }
    for (key, _) in resources {
        event::LoreEvent::LockFileAcquire(LoreLockFileAcquireEventData { path: key.into() }).send();
    }

    Ok(())
}

/// The resources of the original lock service that `options.paths` name on `options.branch`, the
/// branch the instance is on where empty, keyed by path, each path checked against the instance's
/// committed revision and the filter. `None` where the filter leaves every path out.
async fn original_resources(
    repository: &Arc<RepositoryContext>,
    options: &AcquireOptions,
) -> Result<Option<HashMap<String, lock::LockResource>>, AcquireError> {
    let (state, current_branch) = lock_tree(repository)
        .await
        .forward::<AcquireError>("Failed to deserialize state")?;

    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        let resolved = branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward::<AcquireError>("Invalid branch")?;
        resolved.id
    };

    let mut resources = HashMap::<String, lock::LockResource>::with_capacity(options.paths.len());

    lore_debug!("Inspecting {} path(s)", options.paths.len());
    let filters = lock_path_filters(execution_context().globals().force());
    for path in options.paths.as_slice().iter() {
        let relative_path =
            RelativePath::new_from_user_path(repository.require_path()?, path.as_str())
                .forward_with::<AcquireError, _>(|| format!("Invalid path: {}", path.as_str()))?;

        let Some(node) = lock_path_node(repository, &state, &relative_path, filters)
            .await
            .forward::<AcquireError>("checking a lock path against the filter")?
        else {
            lore_trace!("Path excluded by filter: {}", relative_path.as_str());
            continue;
        };

        node.forward_with::<AcquireError, _>(|| format!("Invalid path: {}", path.as_str()))?;
        if relative_path.is_empty() {
            return Err(AcquireError::internal(format!(
                "Invalid path: {}",
                path.as_str()
            )));
        }

        let resource = assemble_resource_for_path(relative_path.as_str(), branch);
        resources.insert(relative_path.to_string(), resource);
    }

    if resources.is_empty() {
        lore_debug!("No paths to acquire lock on");
        return Ok(None);
    }
    Ok(Some(resources))
}

/// Reports every path of `resources` as a lock the acquisition would take, as only the server
/// decides which locks it takes.
fn report_would_acquire(resources: &HashMap<String, lock::LockResource>) {
    let mut paths = resources.keys().cloned().collect::<Vec<_>>();
    paths.sort();

    event::LoreEvent::LockFileAcquireBegin(LoreLockFileAcquireBeginEventData {
        count: paths.len() as u64,
        ignored: 0,
    })
    .send();

    for path in paths {
        event::LoreEvent::LockFileAcquire(LoreLockFileAcquireEventData { path: path.into() })
            .send();
    }
}

/// [`acquire`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn acquire_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: AcquireOptions,
) -> impl Future<Output = Result<(), AcquireError>> + Send + 'static {
    acquire(repository, options)
}
