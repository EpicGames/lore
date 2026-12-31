// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::str::FromStr;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_proto::RepositoryCreateRequest;
use lore_proto::RepositoryCreateResponse;
use lore_revision::branch;
use lore_revision::lore::RepositoryId;
use lore_revision::lore::execution_context;
use lore_revision::repository;
use lore_revision::repository::NameBind;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::no_link_traversal;
use lore_storage::Hash;
use lore_telemetry::InstrumentProvider;
use lore_transport::RepositoryData;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::Span;
use tracing::info;
use tracing::warn;

use super::repository_query::repository_query_name;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::ServerResultExt;
use crate::grpc::check_request_cancelled;
use crate::grpc::extract_authorization_header;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_user_id;
use crate::grpc::get_write_token;
use crate::grpc::hook_error_to_status;
use crate::grpc::hook_user_agent;
use crate::grpc::none_or_status;
use crate::grpc::requested_repository_id;
use crate::grpc::warn_error_to_status;
use crate::hooks::HookContext;
use crate::hooks::HookDispatcher;
use crate::hooks::HookPoint;
use crate::util::setup_execution;

#[tracing::instrument(name = "RepositoryCreate::handle", skip_all, fields(requested_repo_id))]
pub async fn handler(
    request: Request<RepositoryCreateRequest>,
    registry: &RepositoryRegistry,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    hook_dispatcher: &HookDispatcher,
    instrument_provider: &impl InstrumentProvider,
) -> Result<Response<RepositoryCreateResponse>, Status> {
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let user_agent = hook_user_agent(&request, hook_dispatcher, HookPoint::RepositoryCreate);
    let authorization = extract_authorization_header(&request);
    let req = request.into_inner();

    let id = requested_repository_id(&req.id)?;

    let execution = setup_execution(module_path!(), correlation_id.clone(), user_id.clone());

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        id,
        no_link_traversal(),
    ));
    Span::current().record("requested_repo_id", id.to_string());

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let hook_ctx = HookContext::builder()
            .correlation_id(correlation_id)
            .hook_point(HookPoint::RepositoryCreate)
            .repository(id)
            .user(user_id)
            .user_agent(user_agent)
            .build();

        hook_dispatcher
            .dispatch_pre(HookPoint::RepositoryCreate, &hook_ctx)
            .await
            .map_err(hook_error_to_status)?;

        let default_branch_id = req.default_branch_id.into();
        let repository = repository_create(
            repository,
            req.name.as_str(),
            req.description.as_str(),
            default_branch_id,
            req.default_branch_name.as_str(),
            req.creator.as_str(),
            req.created,
            registry,
            authorization,
        )
        .await
        .inspect_err(|err| warn!(error = ?err, "Repository create failed"))?;

        hook_dispatcher.spawn_post(HookPoint::RepositoryCreate, hook_ctx);

        let num_repositories_created = instrument_provider.counter("num_repositories_created");
        num_repositories_created.add(1, &[]);

        Ok(Response::new(RepositoryCreateResponse {
            repository: Some(lore_proto::Repository {
                id: repository.id.into(),
                name: repository.name,
                metadata: repository.metadata.into(),
            }),
        }))
    })
    .await
}

// Reject oversized string fields early to prevent resource exhaustion.
#[lore_macro::test_pub]
fn validate_create_input(
    name: &str,
    description: &str,
    default_branch_name: &str,
    creator: &str,
) -> Result<(), Status> {
    if name.len() > repository::MAX_NAME_LEN {
        return Err(Status::invalid_argument(format!(
            "Repository name exceeds maximum length of {} bytes",
            repository::MAX_NAME_LEN,
        )));
    }
    if description.len() > repository::MAX_DESCRIPTION_LEN {
        return Err(Status::invalid_argument(format!(
            "Repository description exceeds maximum length of {} bytes",
            repository::MAX_DESCRIPTION_LEN,
        )));
    }
    if default_branch_name.len() > repository::MAX_NAME_LEN {
        return Err(Status::invalid_argument(format!(
            "Branch name exceeds maximum length of {} bytes",
            repository::MAX_NAME_LEN,
        )));
    }
    if creator.len() > repository::MAX_NAME_LEN {
        return Err(Status::invalid_argument(format!(
            "Creator exceeds maximum length of {} bytes",
            repository::MAX_NAME_LEN,
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn repository_create(
    repository: Arc<RepositoryContext>,
    name: &str,
    description: &str,
    default_branch_id: Context,
    default_branch_name: &str,
    creator: &str,
    created: u64,
    registry: &RepositoryRegistry,
    authorization: Option<String>,
) -> Result<RepositoryData, Status> {
    validate_create_input(name, description, default_branch_name, creator)?;

    if !repository::is_valid_name(name) {
        return Err(Status::invalid_argument("Invalid repository name"));
    }

    // If the name is an ID, make sure it matches the actual ID as we do not want
    // to alias IDs with mismatching names
    if let Ok(name_id) = Context::from_str(name)
        && !name_id.is_zero()
        && RepositoryId::from(name_id) != repository.id
    {
        return Err(Status::invalid_argument("Invalid repository name"));
    }

    if let Some((metadata, held)) = existing_repository_metadata(repository.clone(), name).await? {
        return Ok(RepositoryData {
            id: repository.id,
            name: metadata.name,
            metadata: held,
        });
    }
    // Name-collision guard: its absent path lets the create below rebind the
    // name, so an unreadable answer must not be read as absence.
    if let Some(data) = none_or_status(
        repository_query_name(
            repository.clone(),
            name,
            None, /* skip authz */
            None, /* token */
        )
        .await,
        |err| err.is_address_not_found() || err.is_repository_not_found(),
    )? {
        return if data.id == repository.id {
            info!(
                "Repository {} already exist with id {}, early out create successful",
                name, data.id
            );
            Ok(data)
        } else {
            Err(Status::already_exists(format!(
                "Repository {} already exist with id {} which does not match {}",
                name, data.id, repository.id
            )))
        };
    }

    check_request_cancelled()?;
    registry.add(authorization, repository.id, name).await?;

    // Set up the repository metadata
    let metadata = RepositoryMetadata {
        name: name.to_string(),
        description: description.to_string(),
        default_branch: default_branch_id,
        default_branch_name: default_branch_name.to_string(),
        creator: if !creator.is_empty() {
            creator.to_string()
        } else {
            execution_context().user_id().await
        },
        created,
    };

    let metadata = repository::metadata_store(repository.clone(), metadata)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!("Failed to serialize repository metadata: {err}"))
        })?;

    let stack = vec![];

    // Create the default branch
    let write_token = get_write_token();
    match branch::create_at_stacked_in_debug(
        repository.clone(),
        &write_token,
        default_branch_id,
        default_branch_name,
        branch::default_category(),
        creator,
        created,
        stack,
        branch::CreateScope::Inherited,
        false,
        false,
    )
    .await
    .filter_slow_down()?
    {
        Ok(_) => {}
        Err(err) if err.is_branch_already_exists() => {}
        Err(err) => {
            let response = warn_error_to_status(&err, |err| {
                Status::internal(format!("Failed to create default branch: {err}"))
            });
            return Err(response);
        }
    }

    let metadata = store_created_metadata(repository.clone(), name, metadata)
        .await?
        .map_or(metadata, |(_, held)| held);

    bind_created_name(repository.clone(), name).await?;

    info!("Created repository {} with ID {}", name, repository.id);

    Ok(RepositoryData {
        id: repository.id,
        name: name.to_string(),
        metadata,
    })
}

/// The metadata of the repository a create stores, with its hash, when it is of `name`, with
/// `name` bound to the repository. A name bound to an id without metadata, or to a repository of
/// another name, is stale: it is removed and the name bound to the repository, as a create binds
/// a free name. Metadata of another name, or a name bound to another repository of that name,
/// answers `ALREADY_EXISTS`, and a pointer or blob that can't be read `INTERNAL`, or
/// `RESOURCE_EXHAUSTED` where the store is overloaded. `None` is a repository without metadata.
///
/// The pointer alone tells whether the id is taken: a blob the store doesn't hold answers as absent,
/// which would let a create of a held id go on.
pub(crate) async fn existing_repository_metadata(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> Result<Option<(RepositoryMetadata, Hash)>, Status> {
    let held = match repository::metadata_hash(repository.clone())
        .await
        .filter_slow_down()?
    {
        Err(err) if err.is_address_not_found() => return Ok(None),
        Ok(held) if held.is_zero() => return Ok(None),
        held => held.warn_map_err(|err| {
            Status::internal(format!(
                "Failed to read the metadata hash of {}: {err}",
                repository.id
            ))
        })?,
    };
    let (metadata, held) = held_metadata_named(repository.clone(), name, held).await?;
    match none_or_status(
        repository_query_name(
            repository.clone(),
            name,
            None, /* skip authz */
            None, /* token */
        )
        .await,
        |err| err.is_address_not_found() || err.is_repository_not_found(),
    )? {
        Some(bound) if bound.id == repository.id => {}
        Some(_) => return Err(name_held_by_other(name, repository.id)),
        None => bind_created_name(repository.clone(), name).await?,
    }
    info!(
        "Repository {} already exist with name {name}, early out create successful",
        repository.id
    );
    Ok(Some((metadata, held)))
}

/// Points the metadata pointer of the repository a create stores at the blob `metadata`, only
/// when the repository has no metadata, and answers `None`. A pointer at another blob is kept: one
/// of a repository named `name` answers that blob's metadata and hash, one of another name answers
/// `ALREADY_EXISTS`, and one that can't be read `INTERNAL`, or `RESOURCE_EXHAUSTED` where the store
/// is overloaded.
pub(crate) async fn store_created_metadata(
    repository: Arc<RepositoryContext>,
    name: &str,
    metadata: Hash,
) -> Result<Option<(RepositoryMetadata, Hash)>, Status> {
    let held = repository::metadata_swap_hash(repository.clone(), Hash::default(), metadata)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!(
                "Failed to store metadata hash for {name}/{}: {err}",
                repository.id
            ))
        })?;
    if held.is_zero() {
        return Ok(None);
    }
    held_metadata_named(repository, name, held).await.map(Some)
}

/// The metadata of the blob `held`, with `held`, when it names the repository `name`. A blob of
/// another name answers `ALREADY_EXISTS`, and a blob that can't be read `INTERNAL`, or
/// `RESOURCE_EXHAUSTED` where the store is overloaded.
async fn held_metadata_named(
    repository: Arc<RepositoryContext>,
    name: &str,
    held: Hash,
) -> Result<(RepositoryMetadata, Hash), Status> {
    let metadata = repository::metadata(repository.clone(), held)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!(
                "Failed to read the metadata of {}: {err}",
                repository.id
            ))
        })?;
    if metadata.name == name {
        Ok((metadata, held))
    } else {
        Err(Status::already_exists(format!(
            "Repository {} already exist with name {} which does not match {name}",
            repository.id, metadata.name
        )))
    }
}

/// Binds `name` to the repository a create stores, as the create's last write. A name that another
/// repository bound since the create checked it answers `ALREADY_EXISTS`, and the mapping is kept.
pub(crate) async fn bind_created_name(
    repository: Arc<RepositoryContext>,
    name: &str,
) -> Result<(), Status> {
    let bind = repository::bind_name_to_id(repository.clone(), name, repository.id)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| {
            Status::internal(format!(
                "Failed to store name to ID lookup for {name} -> {}: {err}",
                repository.id
            ))
        })?;
    match bind {
        NameBind::Bound | NameBind::AlreadyBound => Ok(()),
        NameBind::HeldByOther(_) => Err(name_held_by_other(name, repository.id)),
    }
}

/// The answer to a create of `id` under `name` where another repository holds the name.
fn name_held_by_other(name: &str, id: RepositoryId) -> Status {
    Status::already_exists(format!(
        "Repository name {name} maps to a repository other than {id}"
    ))
}
