// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Moving locks between branches: the locks a branch holds that an acquisition naming no file
//! moves, and the warning a command that carried edits to another branch gives of the locks it left
//! on the branch they came from.
use std::fmt::Write;
use std::sync::Arc;

use lore_base::cancellation::unless_cancelled;
use lore_error_set::prelude::*;
use lore_proto::lore::lock::v1;
use lore_transport::Connection;

use super::OwnLocks;
use super::denial::argument;
use super::files_named;
use super::held_locks;
use super::name_by_id;
use super::route::LockEntry;
use super::route::NoEntry;
use super::route::OwningRepository;
use super::route::Routes;
use super::route::in_file_order;
use super::route::routed_scope;
use super::route::scope_at;
use crate::branch;
use crate::branch::BranchError;
use crate::branch::scope_report::local_scope;
use crate::change::FileAction;
use crate::change::NodeChange;
use crate::change::NodeChangeState;
use crate::errors::BranchNotFound;
use crate::errors::InvalidArguments;
use crate::filter::FilterMode;
use crate::interface::LoreGlobalArgs;
use crate::lock::file::acquire::AcquireError;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_warn;
use crate::metadata::branch::uncached_remote_metadata_hash;
use crate::repository::RemoteStatus;
use crate::repository::RepositoryContext;
use crate::scope::ScopeId;
use crate::scope::default_scope_id;
use crate::state;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;

/// Routes, for an acquisition on `branch`, every lock of `own`, the caller's, that `from` holds in
/// `repository`, as one `Query` on `remote` lists them, for the caller alone where the server
/// authenticates its callers, and otherwise for every user ([`OwnLocks::retain_in`]): each file by
/// the node and path `tree`, the instance's committed revision, holds it at, found with one pass
/// over the nodes of `tree`, and a file it doesn't hold, named by its id, as
/// [`NoEntry::NotInRevision`]. The locks `from` holds in linked repositories are left out. A branch
/// the remote doesn't hold holds no lock. No route where there is no lock.
pub async fn route_held(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<Connection>,
    tree: &Arc<State>,
    branch: BranchId,
    from: BranchId,
    own: &OwnLocks,
) -> Result<Routes, AcquireError> {
    let lock = remote
        .lock(repository.id)
        .await
        .forward::<AcquireError>("connecting to the lock service")?;
    let listed = lock
        .causal_query(&v1::QueryRequest {
            branch: from.into(),
            owner: own.recorded().unwrap_or_default().to_owned(),
            ..Default::default()
        })
        .await;
    let mut held = match listed {
        Err(error) if error.is_not_found() => Vec::new(),
        listed => listed.forward::<AcquireError>("listing the locks to move")?,
    };
    own.retain_in(&mut held, |lock| &lock.holder_owner);
    let mut routes = Routes::default();
    if held.is_empty() {
        return Ok(routes);
    }
    let mut files = files_named(repository, tree, held.iter().map(|lock| &lock.file_id))
        .await
        .forward::<AcquireError>("finding the files of the locks to move")?;
    let mut entries = Vec::with_capacity(files.len());
    for lock in &held {
        let found = <[u8; 16]>::try_from(lock.file_id.as_ref())
            .ok()
            .and_then(|file| files.remove_entry(&file));
        match found {
            Some((file, (node_id, path))) => entries.push(LockEntry {
                file_id: file.into(),
                node_id,
                path,
            }),
            None => routes
                .no_entry
                .push((name_by_id(&lock.file_id), NoEntry::NotInRevision)),
        }
    }
    if entries.is_empty() {
        return Ok(routes);
    }
    in_file_order(&mut entries);
    routes.repositories.push(OwningRepository {
        repository: repository.clone(),
        revision: tree.revision(),
        branch,
        scope: Box::pin(routed_scope(repository.clone(), branch))
            .await
            .forward::<AcquireError>("reading the scope of the branch that takes the locks")?,
        entries,
    });
    Ok(routes)
}

/// Refuses, as invalid arguments, a move to `branch` of the locks `from` holds in `repository`
/// where the two are in different scopes, as the server refuses it at the open of an acquisition:
/// for a move the server doesn't check, whose callers box it as a cold path. A branch the remote
/// doesn't hold yet is in the scope it names or inherits ([`pushed_scope`]). A `from` that neither
/// the instance nor the remote knows passes, as it holds no lock.
pub async fn check_source_scope(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    from: BranchId,
) -> Result<(), AcquireError> {
    let from_scope = match pushed_scope(repository, from).await {
        Err(error) if error.is_branch_not_found() => return Ok(()),
        scope => scope.forward::<AcquireError>("reading the scope of the branch to move from")?,
    };
    let scope = pushed_scope(repository, branch)
        .await
        .forward::<AcquireError>("reading the scope of the branch that takes the locks")?;
    if from_scope != scope {
        return Err(InvalidArguments {
            reason: "The branch to move locks from is in another scope".to_string(),
        }
        .into());
    }
    Ok(())
}

/// The scope `branch` of `repository` is in, or gets once it is pushed, as the server decides it:
/// the one the remote's metadata records ([`remote_scope_of`]), and for a branch the remote doesn't
/// hold, the one its local metadata names, or else that of the first branch of its stack the remote
/// holds. Fails as `BranchNotFound` where the instance doesn't know the branch either. One
/// `BranchMetadataGet` and one read of the metadata blob for each branch it asks for.
async fn pushed_scope(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ScopeId, BranchError> {
    if let Some(scope) = remote_scope_of(repository, branch).await? {
        return Ok(scope);
    }
    let Some((_, metadata)) = branch::local_metadata(repository.clone(), branch).await? else {
        return Err(BranchNotFound {
            branch: branch.to_string(),
        }
        .into());
    };
    if let Some(scope) = branch::recorded_scope(&metadata)? {
        return Ok(scope);
    }
    let default = default_scope_id(repository.id);
    let stack = branch::stack(&metadata);
    branch::first_scope_in_stack(&stack, default, |branch| {
        remote_scope_of(repository, branch)
    })
    .await
}

/// The scope the remote's metadata of `branch` records, and `None` where the remote doesn't hold
/// the branch. Leaves the local record of the branch as it is. A cancel ends the wait for the
/// metadata's hash.
async fn remote_scope_of(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Option<ScopeId>, BranchError> {
    match unless_cancelled(uncached_remote_metadata_hash(repository, branch)).await? {
        Err(error) if error.is_branch_not_found() => Ok(None),
        hash => scope_at(repository, hash?).await,
    }
}

/// Whether a command under `globals` asks the server for the locks it leaves: not where it is
/// offline, local or a dry run.
pub fn warns_of_locks_left(globals: &LoreGlobalArgs) -> bool {
    !globals.offline_or_local() && !globals.dry_run()
}

/// The files of the revision the instance of `repository` is on that hold an uncommitted edit, a
/// change marked dirty or staged, in the repository or in one it links, for [`warn_of_locks_left`]
/// once the instance has left `left`, the branch the edits come from. A command that marks the
/// edits again on another revision reads them before it does, as a move is an add there. Empty
/// where [`warns_of_locks_left`] says the command doesn't warn, where the instance is connected to
/// a remote that doesn't serve causal locks, and where the read fails, which is logged at debug.
///
/// The check of the remote waits for no connection. Costs one read of the staged anchor where
/// nothing is marked or staged, as which a failed read of it counts, and otherwise a comparison of
/// the staged state with the instance's revision.
pub async fn edits_on(
    repository: &Arc<RepositoryContext>,
    left: BranchId,
) -> Vec<OwningRepository> {
    if !warns_of_locks_left(execution_context().globals())
        || matches!(
            repository.remote_status().await,
            RemoteStatus::Connected(remote) if !remote.environment.causal_locks()
        )
    {
        return Vec::new();
    }
    edited_files(repository, left)
        .await
        .unwrap_or_else(|error| {
            lore_debug!("Couldn't list the edits carried from branch {left}: {error}");
            Vec::new()
        })
}

/// Warns of each file of `edited`, as [`edits_on`] read them on `left`, the branch the instance of
/// `repository` was on before a command moved it to `now`, whose lock `left` holds for the caller,
/// with the command that moves the lock to `now`, or, where `now` is in another scope, where no
/// lock moves, the command that takes a lock there.
///
/// Where there is such an edit, waits for the connection to the remote and, where the remote serves
/// causal locks, reads the locks on those files with one `Status` stream for each repository, and
/// where one is left, the scope of `now`, from the remote where the instance holds no metadata of
/// it. A failure is logged at debug, and warns of nothing.
pub async fn warn_of_locks_left(
    repository: &Arc<RepositoryContext>,
    edited: Vec<OwningRepository>,
    left: BranchId,
    now: BranchId,
) {
    if edited.is_empty() {
        return;
    }
    let remote = match repository.remote_unless_cancelled().await {
        Ok(remote) if remote.environment.causal_locks() => remote,
        Ok(_) => return,
        Err(error) => {
            lore_debug!("Couldn't ask which locks branch {left} holds: {error}");
            return;
        }
    };
    let own = OwnLocks::of(&remote);
    let mut movable = Vec::new();
    let mut apart = Vec::new();
    for mut files in edited {
        let mut locks = match locks_on(&remote, &mut files).await {
            Ok(locks) => locks,
            Err(error) => {
                lore_debug!(
                    "Couldn't read the locks on the edits carried in repository {}: {error}",
                    files.repository.id
                );
                continue;
            }
        };
        own.retain_in(&mut locks, |lock| &lock.owner);
        let mut held = locks
            .into_iter()
            .filter(|lock| lock.branch == left)
            .map(|lock| lock.path)
            .peekable();
        if held.peek().is_none() {
            continue;
        }
        match known_scope(&files.repository, now).await {
            Ok(scope) if scope != files.scope => apart.extend(held),
            Ok(_) => movable.extend(held),
            Err(error) => lore_debug!("Couldn't read the scope of branch {now}: {error}"),
        }
    }
    if movable.is_empty() && apart.is_empty() {
        return;
    }
    let name = branch::display_name(repository.clone(), left).await;
    if !movable.is_empty() {
        lore_warn!(
            "Branch {name} still holds your locks on files whose edits came with you. Once this \
             branch is on the server, move them to it from the root of the repository with:{}",
            commands(&format!("--from {} ", argument(&name)), &mut movable)
        );
    }
    if !apart.is_empty() {
        lore_warn!(
            "Branch {name} still holds your locks on files whose edits came with you, and no lock \
             moves to this branch, which is in another scope. Once it is on the server, lock them \
             there from the root of the repository with:{}",
            commands("", &mut apart)
        );
    }
}

/// A line for each of `paths`, in order, with the command that acquires its lock under `options`,
/// which end with a space where there are any.
fn commands(options: &str, paths: &mut [String]) -> String {
    paths.sort_unstable();
    let mut lines = String::new();
    for path in paths {
        let _ = write!(lines, "\n  lore lock acquire {options}{}", argument(path));
    }
    lines
}

/// The scope of `branch` in `repository` as its metadata records it, read from the remote where the
/// instance holds none, or the scope it inherits where the remote doesn't hold it yet
/// ([`local_scope`]).
async fn known_scope(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ScopeId, BranchError> {
    let metadata = branch::metadata(repository.clone(), branch).await?;
    let stack = branch::stack(&metadata);
    local_scope(repository.clone(), branch, &stack)
        .await
        .map(|(scope, _inherited)| scope)
}

/// The files of the instance's revision with an uncommitted edit, by the repository that owns them,
/// each at the path the revision holds it at, with `left` as the branch whose locks are asked for.
async fn edited_files(
    repository: &Arc<RepositoryContext>,
    left: BranchId,
) -> Result<Vec<OwningRepository>, StateError> {
    let mut edited: Vec<OwningRepository> = Vec::new();
    let Some(staged) = crate::instance::load_staged_revision(repository)
        .await
        .forward_any::<StateError>("reading the staged changes")?
        .filter(|staged| !staged.is_zero())
    else {
        return Ok(edited);
    };
    let (revision, _) = crate::instance::load_current_anchor(repository)
        .await
        .forward::<StateError>("reading the revision the instance is on")?;
    let current = State::deserialize(repository.clone(), revision).await?;
    let staged = State::deserialize_staged(repository.clone(), staged, revision).await?;
    let walked = repository.clone();
    let mut changes = state::ChangeStream::spawn(async move |changes| {
        state::diff(
            walked.clone(),
            current,
            walked,
            staged,
            None,
            None,
            &changes,
            FilterMode::CHANGES,
        )
        .await
    });
    loop {
        let Some(change) = changes.next().await else {
            break;
        };
        let Some((file, path)) = edited_file(&change) else {
            continue;
        };
        let owner = &file.mapping.repository;
        let at = edited
            .iter()
            .position(|files| files.repository.id == owner.id)
            .unwrap_or_else(|| {
                edited.push(OwningRepository {
                    repository: owner.clone(),
                    revision: file.mapping.state.revision(),
                    branch: left,
                    scope: ScopeId::default(),
                    entries: Vec::new(),
                });
                edited.len() - 1
            });
        edited[at].entries.push(LockEntry {
            file_id: file.address.context,
            node_id: file.mapping.node,
            path: path.as_str().to_owned(),
        });
    }
    changes.finish().await?;
    for files in &mut edited {
        in_file_order(&mut files.entries);
    }
    Ok(edited)
}

/// The file of the instance's revision that `change`, a change to its staged state, edits, with the
/// path the revision holds it at; `None` for a file the change adds, a directory, a link, and a
/// change neither staged nor marked dirty. A move marked dirty comes as a delete, with no mark, of
/// the file where it stood and an add where it stands. A staged move comes as one change, which
/// carries the file on the side it moved to alone.
fn edited_file(change: &NodeChange) -> Option<(&NodeChangeState, &RelativePath)> {
    let (file, path) = match change.action {
        FileAction::Add | FileAction::Copy => return None,
        FileAction::Move => (&change.to, change.move_source()?),
        FileAction::Delete => (&change.from, &change.from.mapping.path),
        _ if change.flags.is_stage() || change.flags.is_dirty() => {
            (&change.from, &change.from.mapping.path)
        }
        _ => return None,
    };
    let named = !file.flags.is_directory_or_link() && !file.address.context.is_zero();
    named.then_some((file, path))
}

/// The locks held on `files`, whoever holds them, in the scope of its branch, which it reads
/// ([`routed_scope`]) into `files`; none where the repository has no such branch.
async fn locks_on(
    remote: &Arc<Connection>,
    files: &mut OwningRepository,
) -> Result<Vec<super::ListedLock>, lore_transport::CausalLockError> {
    files.scope = match routed_scope(files.repository.clone(), files.branch).await {
        Err(error) if error.is_branch_not_found() => return Ok(Vec::new()),
        scope => scope.forward_any::<lore_transport::CausalLockError>(
            "reading the scope of the branch the edits came from",
        )?,
    };
    held_locks(remote, files).await
}
