// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::str::FromStr;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_proto::lore::repository::v1::RepositoryRenameRequest;
use lore_proto::lore::repository::v1::RepositoryRenameResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::lore::execution_context;
use lore_revision::metadata::Metadata;
use lore_revision::notification::NotificationSender;
use lore_revision::repository;
use lore_revision::repository::MetadataSwap;
use lore_revision::repository::NameBind;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::no_link_traversal;
use lore_telemetry::InstrumentProvider;
use tonic::Code;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::info;
use tracing::warn;

use super::repository_create::check_name;
use super::repository_get::repository_load_metadata;
use super::repository_get::repository_load_name;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::RepositoryAdministration;
use crate::grpc::ServerResultExt;
use crate::grpc::check_request_cancelled;
use crate::grpc::extract_authorization_header;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_user_id;
use crate::grpc::none_or_status;
use crate::grpc::repository_administration;
use crate::grpc::requested_repository_id;
use crate::util::setup_execution;

/// Attempts of the name-only metadata swap. A retry follows only a concurrent change to another
/// metadata key, and the bound keeps a stream of such changes from holding the call.
#[lore_macro::test_pub]
const METADATA_SWAP_ATTEMPTS: usize = 4;

/// `lore.repository.v1.RepositoryService.RepositoryRename` handler.
///
/// Follows the three-phase order in `docs/proposals/2026-11-19-repository-rename.md`
/// (*Order of a rename*): local checks, then registry, then local writes. Checking the new name
/// can still clear a stale mapping to another repository before the registry call, as any lookup
/// by name does.
#[tracing::instrument(name = "RepositoryRename::v1::handle", skip_all)]
pub async fn handler(
    request: Request<RepositoryRenameRequest>,
    registry: &RepositoryRegistry,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    notification_sender: &Arc<dyn NotificationSender>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    instrument_provider: &impl InstrumentProvider,
) -> Result<Response<RepositoryRenameResponse>, Status> {
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let authorization = extract_authorization_header(&request);
    let (_metadata, extensions, req) = request.into_parts();

    let id = requested_repository_id(&req.id)?;
    let name = req.name;
    check_name(&name, id)?;
    if RepositoryId::from_str(&name).is_ok_and(|parsed| parsed.is_zero()) {
        return Err(Status::invalid_argument("Invalid repository name"));
    }

    let execution = setup_execution(module_path!(), correlation_id, user_id);
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        id,
        no_link_traversal(),
    ));

    LORE_CONTEXT
        .scope(execution, async move {
            // Asked before the load, so a repository the caller's grants do not
            // reach is answered as a missing one.
            let administration = repository_administration(authorizer, &extensions, id).await?;
            if administration == RepositoryAdministration::Unreachable {
                return Err(repository_not_found(id));
            }

            let (metadata, metadata_hash) = load_metadata(repository.clone()).await?;

            let user_id = execution_context().user_id().await;
            if !administration.permits(&metadata.creator, &user_id) {
                info!(
                    repository_id = %id,
                    user_id,
                    creator = metadata.creator,
                    "Repository rename refused"
                );
                return Err(Status::permission_denied("Not repository owner"));
            }

            check_name_free(repository.clone(), &name).await?;
            if name.len() > metadata.name.len() {
                check_renamed_size(repository.clone(), metadata_hash, &name).await?;
            }

            check_request_cancelled()?;
            registry.rename(authorization, id, &name).await?;

            let bind = bind_new_name(repository.clone(), &name).await?;
            let previous_name = if metadata.name == name {
                if let Err(status) = check_name_held(repository.clone(), &name).await {
                    return Err(unbind_after_lost_write(repository, &name, bind, status).await);
                }
                ""
            } else {
                let swapped = match swap_metadata_name(
                    repository.clone(),
                    metadata_hash,
                    &metadata.name,
                    &name,
                )
                .await
                {
                    Ok(swapped) => swapped,
                    Err(status) => {
                        return Err(unbind_after_lost_write(repository, &name, bind, status).await);
                    }
                };
                // Past the metadata write a repeat no longer knows the old name, so a failed
                // unbind cannot fail the call.
                unbind_name(repository.clone(), &metadata.name).await;
                if swapped { metadata.name.as_str() } else { "" }
            };

            notification_sender
                .repository_renamed(id, &name, previous_name, &user_id)
                .await;

            info!(
                repository_id = %id,
                previous_name = metadata.name,
                name,
                "Renamed repository"
            );

            instrument_provider
                .counter("num_repositories_renamed")
                .add(1, &[]);

            Ok(Response::new(RepositoryRenameResponse {}))
        })
        .await
}

fn repository_not_found(id: RepositoryId) -> Status {
    Status::not_found(format!("Repository {id} not found"))
}

/// Does not consult the name index, so a repository whose own name maps to another repository
/// (e.g. after a lost create race) can still be renamed by ID.
async fn load_metadata(
    repository: Arc<RepositoryContext>,
) -> Result<(RepositoryMetadata, Hash), Status> {
    let id = repository.id;
    none_or_status(repository_load_metadata(repository).await, |err| {
        err.is_address_not_found() || err.is_repository_not_found()
    })?
    .ok_or_else(|| repository_not_found(id))
}

/// Checked before the registry call because an oversized metadata blob would fail every repeat.
async fn check_renamed_size(
    repository: Arc<RepositoryContext>,
    metadata_hash: Hash,
    name: &str,
) -> Result<(), Status> {
    let mut metadata = Metadata::deserialize(repository.clone(), metadata_hash)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!(
                "Failed to read repository {} metadata: {err}",
                repository.id
            ))
        })?;
    metadata
        .set_string(repository::NAME, name)
        .and_then(|()| metadata.check_size())
        .map_err(|err| Status::invalid_argument(format!("Repository name {name}: {err}")))
}

/// Only delegates to `repository_load_name` when `name` maps to another repository: that clears a
/// stale mapping so `bind_new_name` does not abort, while leaving this repository's own mapping
/// untouched until after the registry call.
async fn check_name_free(repository: Arc<RepositoryContext>, name: &str) -> Result<(), Status> {
    if RepositoryId::from_str(name).is_ok_and(|parsed| parsed == repository.id) {
        return Ok(());
    }
    let name_repository = Arc::new(repository.to_server_context(RepositoryId::default()));
    let Some(bound) = none_or_status(
        repository::id_from_name(name_repository, name).await,
        |err| err.is_address_not_found(),
    )?
    else {
        return Ok(());
    };
    if bound == repository.id {
        return Ok(());
    }
    let holder = none_or_status(
        repository_load_name(repository.clone(), name, None, None).await,
        |err| err.is_address_not_found() || err.is_repository_not_found(),
    )?;
    match holder {
        Some((holder, _, _)) if holder != repository.id => Err(Status::already_exists(format!(
            "Repository name {name} is held by another repository"
        ))),
        _ => Ok(()),
    }
}

async fn bind_new_name(repository: Arc<RepositoryContext>, name: &str) -> Result<NameBind, Status> {
    let bind = repository::bind_name_to_id(repository.clone(), name, repository.id)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!(
                "Failed to bind repository name {name} to {}: {err}",
                repository.id
            ))
        })?;
    match bind {
        NameBind::HeldByOther(_) => Err(Status::aborted(format!(
            "Repository name {name} was taken by another repository during the rename"
        ))),
        NameBind::Bound | NameBind::AlreadyBound => Ok(bind),
    }
}

/// Retries CAS while another writer only changed a non-name key so concurrent metadata edits
/// survive the rename. Returns `Ok(true)` if this call installed the new name, and `Ok(false)` if
/// a concurrent writer already held `name` in a different metadata blob.
async fn swap_metadata_name(
    repository: Arc<RepositoryContext>,
    mut expected: Hash,
    previous_name: &str,
    name: &str,
) -> Result<bool, Status> {
    let id = repository.id;
    for _ in 0..METADATA_SWAP_ATTEMPTS {
        let swap = match repository::metadata_set_name(repository.clone(), expected, name)
            .await
            .filter_slow_down()?
        {
            // `check_renamed_size` passed for the loaded metadata, so a later blob grew.
            Err(err) if err.is_oversized() => {
                return Err(Status::aborted(format!(
                    "Repository {id} metadata grew too large to rename during the rename"
                )));
            }
            swap => swap.warn_map_err(|err| {
                Status::internal(format!("Failed to rename repository {id} metadata: {err}"))
            })?,
        };
        let current = match swap {
            MetadataSwap::Updated(_) => return Ok(true),
            MetadataSwap::Lost { current } if current.is_zero() => {
                return Err(repository_not_found(id));
            }
            MetadataSwap::Lost { current } => current,
        };
        let current_name = repository::metadata(repository.clone(), current)
            .await
            .filter_slow_down()?
            .warn_map_err(|err| {
                Status::internal(format!("Failed to read repository {id} metadata: {err}"))
            })?
            .name;
        if current_name == name {
            return Ok(false);
        }
        if current_name != previous_name {
            return Err(Status::aborted(format!(
                "Repository {id} was renamed to {current_name} during the rename"
            )));
        }
        expected = current;
    }
    Err(Status::aborted(format!(
        "Repository {id} metadata kept changing during the rename"
    )))
}

/// Re-reads the metadata after binding on a same-name rename so a concurrent delete or rename to
/// another name does not answer `OK`.
async fn check_name_held(repository: Arc<RepositoryContext>, name: &str) -> Result<(), Status> {
    let (metadata, _) = load_metadata(repository.clone()).await?;
    if metadata.name == name {
        return Ok(());
    }
    Err(Status::aborted(format!(
        "Repository {} was renamed to {} during the rename",
        repository.id, metadata.name
    )))
}

/// After a store error the metadata swap may have landed, so the mapping is kept. Removing a
/// mapping this call bound can drop one that a concurrent rename to `name` reused; the next
/// lookup by ID repairs it (LEP *Risks*).
async fn unbind_after_lost_write(
    repository: Arc<RepositoryContext>,
    name: &str,
    bind: NameBind,
    status: Status,
) -> Status {
    if bind == NameBind::Bound && matches!(status.code(), Code::Aborted | Code::NotFound) {
        unbind_name(repository, name).await;
    }
    status
}

async fn unbind_name(repository: Arc<RepositoryContext>, name: &str) {
    let id = repository.id;
    if let Err(err) = repository::unbind_name_to_id(repository, name, id).await {
        warn!(repository_id = %id, name, %err, "Failed to remove repository name mapping");
    }
}
