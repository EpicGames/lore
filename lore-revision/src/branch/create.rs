// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::text::fold_eq;
use lore_base::types::BranchPoint;
use lore_error_set::prelude::*;

use super::execution_context;
use crate::branch;
use crate::branch::BranchError;
use crate::branch::CreateScope;
use crate::branch::CreatedBranch;
use crate::errors::*;
use crate::layer;
use crate::lock::causal_client::moves;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore_debug;
use crate::lore_info;
use crate::repository::BranchSwitchOptions;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::scope;
use crate::scope::Scope;
use crate::scope::ScopeId;
use crate::state::State;
use crate::util;

#[error_set]
pub enum CreateError {
    Cancelled,
    LinkPinsDiverge,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    FileNotFound,
    RevisionNotFound,
    BranchNotFound,
    BranchAlreadyExists,
    WriteRequired,
    Oversized,
    InvalidPath,
    InvalidNodeHierarchy,
    InvalidArguments,
    AddressNotFound,
    PayloadNotFound,
    AlreadyLinked,
    LayerNotFound,
    Disconnected,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotSupported,
    SlowDown,
    Maintenance,
    BranchAdvanced,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    IdenticalMetadata,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotALayer,
    NotALink,
    NotConnected,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

/// Creates the branch `branch` off the instance's current branch and makes it current. Where
/// [`branch::create_at`] fails with [`BranchAlreadyExists`], so does the create, unless `force`
/// replaces the branch. The refusals and [`InvalidArguments`] of `create_at` are forwarded, and its
/// other failures are reported as `Internal`. A restored branch is switched to, at the revision it
/// left off at.
///
/// A forced replace first checks the pins of the links ([`branch::check_linked_branches`]), so a
/// create they refuse leaves the branch as it is. It doesn't check the layers, whose branches are
/// created last, as in any create, so one that fails there has replaced the branch. The check is
/// boxed, as few creates replace a branch. It forwards every failure, and so does the lookup of the
/// branch to replace, but for one that finds none, which fails with [`BranchAlreadyExists`].
///
/// The replace then archives the branch that has the name, in the local store and, where it can, on
/// the remote ([`branch::archive_reporting`]), and creates the new one. The failures of that create
/// are forwarded but for one. Where an archive failed and that create still finds the name taken,
/// the replace fails with the archive's error and its code, the local archive's where both failed:
/// [`DeleteProtected`], [`DeleteDefault`] or [`DeleteCurrent`] for a branch no archive takes, or
/// the failure of the local store or the remote. Where the remote's archive failed and the create
/// finds the name free, as where the remote can't be reached, it goes through, and the remote may
/// keep the branch.
///
/// Where `scope` names a scope, by ID or by name, the remote looks it up
/// ([`scope::remote::resolve`]) before anything is written, and the branch's local metadata records
/// its ID, which the push that creates or restores the branch on the remote names, a restored
/// branch included. A scope the remote doesn't hold, or a name that names no live scope, fails with
/// `NotFound`, and an archived scope named by ID with [`InvalidArguments`]. Without `scope`, a new
/// branch records none, and the remote has it inherit its scope, and a restored branch keeps its
/// scope. A create that doesn't restore a branch sends
/// [`LoreEvent::BranchScope`](crate::event::LoreEvent::BranchScope) once the branch is created: the
/// named scope, or the one the branch inherits as the local store knows it, as
/// [`branch::scope_report::report_scope`] reports it, which sends nothing where the local store
/// fails to read it.
///
/// The uncommitted edits of the instance come to the created branch, and the locks on their files
/// stay with the branch they came from, which the create warns of last
/// ([`moves::warn_of_locks_left`]).
#[allow(clippy::too_many_arguments)]
pub async fn create(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: String,
    branch_id: Option<BranchId>,
    category: String,
    scope: Option<&str>,
    force: bool,
) -> Result<(), CreateError> {
    let (current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<CreateError>("loading current anchor")?;

    if current_revision.is_zero() {
        return Err(CreateError::internal(
            "Unable to create a branch without a previous revision, commit something first",
        ));
    }

    let (scope_id, scope_name, inherited) = match scope {
        Some(scope) => {
            let named = Box::pin(named_scope(&repository, scope)).await?;
            (named.id, named.name, false)
        }
        None => (ScopeId::default(), String::new(), true),
    };

    let branch_id = branch_id.unwrap_or_else(|| Context::from(uuid::Uuid::now_v7()));
    let user_id = execution_context().user_id().await;
    let dry_run = execution_context().globals().dry_run();

    let parent_metadata = branch::metadata(repository.clone(), current_branch)
        .await
        .forward::<CreateError>("loading parent branch metadata")?;
    let stack = branch::child_stack(
        BranchPoint {
            branch: current_branch,
            revision: current_revision,
        },
        &parent_metadata,
    );

    // Create the branch
    let created = match branch::create_at(
        repository.clone(),
        token,
        branch_id,
        branch.as_str(),
        category.as_str(),
        user_id.as_str(),
        util::time::timestamp(),
        stack.clone(),
        create_scope(inherited, scope_id),
        dry_run,
        true, /* Create linked repositories branches */
    )
    .await
    {
        Ok(created) => Some(created),
        Err(err) if err.is_branch_already_exists() => {
            if force {
                // The create fails on the name before it reaches the links, so a refusal there
                // would come after the branch it replaces is archived.
                Box::pin(branch::check_linked_branches(
                    &repository,
                    token,
                    branch_id,
                    branch.as_str(),
                    category.as_str(),
                    current_revision,
                ))
                .await
                .forward::<CreateError>("checking the linked repositories for force-recreate")?;
            }
            // A forced dry run reports the branch as recreated at the current revision, which
            // heads its stack: the delete below reaches the remote, which no dry run may change.
            if force && dry_run {
                crate::event::LoreEvent::BranchCreate(branch::LoreBranchCreateEventData {
                    name: branch.as_str().into(),
                    latest: current_revision,
                    is_commit: 0,
                })
                .send();
                None
            } else if force {
                match branch::resolve(repository.clone(), branch.as_str()).await {
                    Ok(resolved) => {
                        // A mapping the branch's metadata doesn't account for is released alone:
                        // archiving the branch would archive it under its own name.
                        let stale = match branch::release_unless(
                            repository.clone(),
                            resolved.id,
                            branch.as_str(),
                            branch::accounts_for_name,
                        )
                        .await
                        {
                            Ok(stale) => stale,
                            Err(err) if err.is_branch_not_found() => false,
                            Err(err) => {
                                return Err(err).forward::<CreateError>(
                                    "releasing the name for force-recreate",
                                );
                            }
                        };
                        let failed = if stale {
                            lore_info!(
                                "Released the name {branch}, which mapped to branch {} named otherwise",
                                resolved.id
                            );
                            None
                        } else {
                            // A dry run takes the branch above, so this archive reaches the remote.
                            let (archived, remote) =
                                branch::archive_reporting(repository.clone(), resolved.id, || {
                                    branch::archive_remote(&repository, resolved.id)
                                })
                                .await;
                            if let Err(err) = &archived {
                                lore_debug!("Failed to delete existing local branch: {err}");
                            }
                            if let Err(err) = &remote {
                                lore_debug!(
                                    "Failed to archive the existing branch on the remote: {err}"
                                );
                            }
                            failed_archive(archived, remote)
                        };

                        // Retry the creation
                        let created = branch::create_at(
                            repository.clone(),
                            token,
                            branch_id,
                            branch.as_str(),
                            category.as_str(),
                            user_id.as_str(),
                            util::time::timestamp(),
                            stack.clone(),
                            create_scope(inherited, scope_id),
                            false,
                            true, /* Create linked repositories branches */
                        )
                        .await;
                        Some(retried_create(created, branch.as_str(), failed)?)
                    }
                    Err(err) => {
                        if !err.is_branch_not_found() {
                            return Err(err).forward("resolving branch for force-recreate");
                        }
                        return Err(CreateError::BranchAlreadyExists(
                            BranchAlreadyExists {
                                branch: branch.clone(),
                            }
                            .chain_err_from(err, "failed to resolve branch for force-recreate"),
                        ));
                    }
                }
            } else {
                // Still try to create branch in layers, in case branch does not exist in them, but ignore errors
                let _ = layer_branch_create(
                    repository.clone(),
                    token,
                    branch.clone(),
                    branch_id,
                    category,
                )
                .await;
                return Err(CreateError::from(BranchAlreadyExists { branch }));
            }
        }
        Err(err) if is_refusal(&err) || err.is_invalid_arguments() => {
            return Err(err).forward::<CreateError>("creating branch");
        }
        Err(err) => return Err(CreateError::internal_with_context(err, "creating branch")),
    };

    layer_branch_create(
        repository.clone(),
        token,
        branch.clone(),
        branch_id,
        category,
    )
    .await?;

    let restored = created.as_ref().is_some_and(|created| created.restored);
    // Linked branches can move the new branch past the current revision.
    let (head, staged) = match created {
        Some(created) if created.restored && !dry_run => {
            // A restore is rare, so the switch is boxed rather than held by every create.
            return Box::pin(crate::repository::branch_switch(
                repository.clone(),
                token,
                branch.clone(),
                BranchSwitchOptions::default(),
            ))
            .await
            .map(|_| ())
            .forward_any_with::<CreateError, _>(|| {
                format!(
                    "switching to the restored branch, which `lore branch switch {branch}` retries"
                )
            });
        }
        Some(created) if !created.head.is_zero() => (created.head, created.staged),
        _ => (current_revision, None),
    };

    if let Some(staged) = staged {
        crate::instance::store_staged_anchor(&repository, staged)
            .await
            .forward::<CreateError>("storing staged anchor")?;
    }

    crate::instance::store_current_anchor_branch(&repository, branch_id)
        .await
        .forward::<CreateError>("storing current anchor branch")?;
    crate::instance::store_current_anchor(&repository, head)
        .await
        .forward::<CreateError>("storing current anchor")?;

    if !restored {
        if inherited {
            branch::scope_report::report_scope(&repository, branch_id, None, &stack).await;
        } else {
            branch::scope_report::send_branch_scope(
                &repository,
                branch_id,
                scope_id,
                &scope_name,
                false,
            );
        }
    }
    let edited = Box::pin(moves::edits_on(&repository, current_branch)).await;
    Box::pin(moves::warn_of_locks_left(
        &repository,
        edited,
        current_branch,
        branch_id,
    ))
    .await;
    Ok(())
}

/// [`create`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn create_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    token: &'a RepositoryWriteToken,
    branch: String,
    branch_id: Option<BranchId>,
    category: String,
    scope: Option<&'a str>,
    force: bool,
) -> impl Future<Output = Result<(), CreateError>> + Send + 'a {
    create(repository, token, branch, branch_id, category, scope, force)
}

/// The failure of the archive of a branch whose results are `local` in the local store and `remote`
/// on the remote: the local one's where both failed. [`BranchNotFound`] from the local store is no
/// failure, as `Ok(false)` from the remote isn't: there was no live branch to archive.
fn failed_archive(
    local: Result<(), BranchError>,
    remote: Result<bool, BranchError>,
) -> Option<BranchError> {
    local
        .err()
        .filter(|err| !err.is_branch_not_found())
        .or(remote.err())
}

/// `created`, the answer of the create of `name` a forced create makes after its archive of the
/// branch that has the name, where `archive` is that archive's failure, if any: the create fails
/// with `archive` where it still finds the name taken. A create given the ID of a live branch of
/// another name fails naming that branch, whatever became of the archive, and keeps its error.
fn retried_create(
    created: Result<CreatedBranch, BranchError>,
    name: &str,
    archive: Option<BranchError>,
) -> Result<CreatedBranch, CreateError> {
    match (created, archive) {
        (Err(BranchError::BranchAlreadyExists(held)), Some(archive))
            if fold_eq(&held.branch, name) =>
        {
            Err(archive).forward::<CreateError>("archiving the branch to replace")
        }
        (created, _) => created.forward::<CreateError>("retrying branch creation after delete"),
    }
}

/// The live scope `scope` names, by ID or by name, as the remote answers it
/// ([`scope::remote::resolve`]). An archived scope, which only its ID names, fails with
/// [`InvalidArguments`]: a branch inherits an archived scope, and no create names one.
///
/// Boxed by its caller, since a create that names a scope is the rare one.
async fn named_scope(
    repository: &Arc<RepositoryContext>,
    scope: &str,
) -> Result<Scope, CreateError> {
    let named = scope::remote::resolve(repository, scope)
        .await
        .forward_any::<CreateError>("looking up the scope the branch is created in")?;
    if named.archived {
        return Err(CreateError::from(InvalidArguments {
            reason: format!(
                "scope {} is archived, and a branch can't be created in it",
                named.id
            ),
        }));
    }
    Ok(named)
}

/// The scope a create gives the branch: `scope`, the scope it names, unless the branch
/// `inherited` its scope, which names none.
fn create_scope(inherited: bool, scope: ScopeId) -> CreateScope {
    if inherited {
        CreateScope::Inherited
    } else {
        CreateScope::Named(Some(scope))
    }
}

async fn layer_branch_create(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    branch: String,
    branch_id: BranchId,
    category: String,
) -> Result<(), CreateError> {
    let layers = layer::list_with_context(repository.clone())
        .await
        .forward::<CreateError>("listing layers")?;

    lore_debug!(
        "Creating branch {branch} for layers {:?}",
        layers.iter().map(|(layer, _)| layer).collect::<Vec<_>>()
    );

    for (layer, layer_repository) in layers {
        let user_id = execution_context().user_id().await;

        let current_revision = State::deserialize(layer_repository.clone(), layer.current)
            .await
            .forward::<CreateError>("deserializing layer current state")?;
        let current_branch = current_revision.branch(layer_repository.clone()).await;
        if current_branch == branch_id {
            lore_debug!(
                "Layer for repository {} already on branch, not creating",
                layer.repository
            );
            continue;
        }

        let parent_metadata = branch::metadata(repository.clone(), current_branch)
            .await
            .forward::<CreateError>("loading layer parent branch metadata")?;
        let stack = branch::child_stack(
            BranchPoint {
                branch: current_branch,
                revision: current_revision.revision(),
            },
            &parent_metadata,
        );

        match branch::create(
            layer_repository,
            token,
            branch_id,
            branch.as_str(),
            category.as_str(),
            user_id.as_str(),
            util::time::timestamp(),
            stack,
            execution_context().globals().dry_run(),
            true, /* Create linked repositories branches */
        )
        .await
        {
            Ok(_id) => {}
            Err(err) if err.is_branch_already_exists() => {
                // TODO(mjansson): Ok if layer branch already exist, but switch to the branch
                return Err(CreateError::internal(
                    "Failed to create branch in layer, branch already exist",
                ));
            }
            Err(err) if is_refusal(&err) => {
                return Err(err).forward::<CreateError>("creating branch in layer");
            }
            Err(err) => {
                return Err(CreateError::internal_with_context(
                    err,
                    "creating branch in layer",
                ));
            }
        }
    }

    Ok(())
}
