// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use crate::branch;
use crate::errors::*;
use crate::event::LoreErrorCode;
use crate::interface::LoreArray;
use crate::interface::LoreString;
use crate::lock::causal_client;
use crate::lock::causal_client::route;
use crate::lock::util::release_path_filters;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::state::State;

#[derive(Clone, Debug)]
pub struct RenewOptions {
    /// The files whose locks to renew; empty for every lock the branch holds for the caller.
    pub paths: LoreArray<LoreString>,
    /// The branch that holds the locks, by name or id; empty for the one the instance is on.
    pub branch: String,
}

#[error_set]
pub enum RenewError {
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
    Oversized,
    BranchAdvanced,
    PayloadNotFound,
    InvalidPath,
    InvalidNodeHierarchy,
    NodeNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    RevisionNotFound,
    BranchNotFound,
    FileNotFound,
    LockNotFound,
}

/// Data for an event that marks the start of the report of the locks a renewal renewed or, in a dry
/// run, of those the call would ask to renew.
#[repr(C)]
#[derive(
    Clone, Default, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileRenewBeginEventData {
    /// Number of renewal entries that follow. Zero where there was no lock to renew.
    pub count: u64,
}

/// Data for an event reporting a file whose lock was renewed or, in a dry run, whose lock the call
/// would ask to renew.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileRenewEventData {
    /// The path of the file, or `file <file ID>` where the call named no path and the instance's
    /// revision doesn't hold the file, or its files' paths can't be read.
    pub path: LoreString,
    /// When the renewed lock expires, in milliseconds since the Unix epoch. Zero in a dry run.
    pub expires_at: u64,
}

/// Data for an event reporting a file whose lock a renewal didn't renew, as the branch doesn't hold
/// it for the caller.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLockFileNotRenewedEventData {
    /// The path of the file, or `file <file ID>`, as `LORE_EVENT_LOCK_FILE_RENEW` names it.
    pub path: LoreString,
    /// The error code of the reason: `LORE_ERROR_CODE_LOCK_NOT_FOUND`.
    pub error_code: LoreErrorCode,
}

/// Renews the leases of the locks `options.branch`, the branch the instance is on where empty,
/// holds for the caller on `options.paths`, each in the repository that owns its file
/// ([`causal_client::renew`]), or, with no paths, of every lock it holds for the caller in
/// `repository`. Reports each file, those whose locks the branch doesn't hold for the caller apart
/// from those renewed, and where there is any of the former, fails as [`LockNotFound`] once it has
/// renewed the others.
///
/// The instance's view has no say in which of the paths it renews ([`release_path_filters`]).
/// Without `--force`, it leaves out a path the ignore rules name that the instance's revision
/// doesn't hold, emitting a `LoreEvent::FilterExclude`, and fails as [`FileNotFound`], before it
/// renews any lock, for any other path the revision doesn't hold. With `--force`, it fails so for
/// an ignored one too. Where it leaves every path out, it asks the server to renew nothing and
/// reports no lock. A dry run reports the locks it would ask to renew, and renews none. Fails as
/// [`InvalidArguments`] where the server doesn't serve causal locks.
pub async fn renew(
    repository: Arc<RepositoryContext>,
    options: RenewOptions,
) -> Result<(), RenewError> {
    let remote = repository
        .remote()
        .await
        .forward::<RenewError>("Unable to renew lock while offline")?;
    if !remote.environment.causal_locks() {
        return Err(InvalidArguments {
            reason: "renewing a lock needs a server that serves causal locks".to_string(),
        }
        .into());
    }
    let (tree, current_branch) = causal_client::committed_tree(&repository)
        .await
        .forward_any::<RenewError>("Failed to deserialize state")?;
    let branch = if options.branch.is_empty() {
        current_branch
    } else {
        branch::resolve(repository.clone(), options.branch.as_str())
            .await
            .forward_any::<RenewError>("Invalid branch")?
            .id
    };
    if options.paths.is_empty() {
        return renew_all_of_branch(&repository, &remote, &tree, branch).await;
    }
    let paths = causal_client::relative_paths(&repository, options.paths.as_slice())
        .forward::<RenewError>("Invalid path")?;
    let filters = release_path_filters(execution_context().globals().force());
    let routes = route::route_files(&repository, &tree, branch, &paths, filters)
        .await
        .forward::<RenewError>("resolving the files whose locks to renew")?;
    if !routes.names_any_file()? {
        lore_debug!("No paths to renew lock on");
        return Ok(());
    }
    if execution_context().globals().dry_run() {
        let entries = routes.repositories.iter().flat_map(|route| &route.entries);
        causal_client::emit_planned_renewals(entries.map(|entry| entry.path.as_str()));
        return Ok(());
    }
    let all = causal_client::renew(&remote, &routes)
        .await
        .forward::<RenewError>("Failed to renew the locks")?;
    renewed_all(all)
}

/// Fails as [`LockNotFound`] where `all`, whether each file a renewal reported had its lock renewed,
/// is false.
fn renewed_all(all: bool) -> Result<(), RenewError> {
    if all {
        Ok(())
    } else {
        Err(LockNotFound.into())
    }
}

/// Renews every lock `branch` holds for the caller in `repository`: those a query lists
/// ([`causal_client::held_for_caller`]), so a lock gone before the query isn't reported, and one
/// gone since is. Names each file by the path `tree` holds it at once its lock is renewed, as a
/// failure to name it doesn't undo the renewal. A dry run reports the locks the query lists.
async fn renew_all_of_branch(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<lore_transport::Connection>,
    tree: &Arc<State>,
    branch: BranchId,
) -> Result<(), RenewError> {
    let lock = remote
        .lock(repository.id)
        .await
        .forward::<RenewError>("connecting to the lock service")?;
    let file_ids = causal_client::held_for_caller(remote, lock.as_ref(), branch)
        .await
        .forward::<RenewError>("listing the locks to renew")?;
    if execution_context().globals().dry_run() {
        let paths = causal_client::paths_named(repository, tree, &file_ids)
            .await
            .forward::<RenewError>("naming the files whose locks to renew")?;
        causal_client::emit_planned_renewals(paths.iter().map(String::as_str));
        return Ok(());
    }
    let expiries = causal_client::renew_on(lock.as_ref(), branch, &file_ids)
        .await
        .forward::<RenewError>("Failed to renew the locks")?;
    let all = causal_client::report_renewed(repository, tree, &file_ids, &expiries)
        .await
        .forward::<RenewError>("naming the files whose locks were renewed")?;
    renewed_all(all)
}

/// [`renew`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub fn renew_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: RenewOptions,
) -> impl Future<Output = Result<(), RenewError>> + Send + 'static {
    renew(repository, options)
}
