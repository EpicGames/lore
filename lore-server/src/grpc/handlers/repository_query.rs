// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::fmt::Display;
use std::str::FromStr;
use std::sync::Arc;

use lore_base::error::RepositoryNotFound;
use lore_base::error::SlowDown;
use lore_base::error::is_absent;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::prelude::*;
use lore_proto::RepositoryQueryRequest;
use lore_proto::RepositoryQueryResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_revision::repository::NameBind;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
use lore_revision::state::no_link_traversal;
use lore_transport::RepositoryData;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::authnz::repository_authorizer::AuthorizationOutcome;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_authorizer::VerifiedToken;
use crate::grpc::extract_correlation_id;
use crate::grpc::found_or;
use crate::grpc::get_user_id;
use crate::grpc::get_verified_token;
use crate::util::setup_execution;

#[tracing::instrument(name = "RepositoryQuery::handle", skip_all)]
pub async fn handler(
    request: Request<RepositoryQueryRequest>,
    authorizer: Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<Response<RepositoryQueryResponse>, Status> {
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let (_, extensions, req) = request.into_parts();

    let Some(query) = req.query else {
        return Err(Status::invalid_argument("Invalid query"));
    };

    let execution = setup_execution(module_path!(), correlation_id, user_id);

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        RepositoryId::default(),
        no_link_traversal(),
    ));

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let token = get_verified_token(&extensions);
        let repository = match query {
            lore_proto::repository_query_request::Query::Id(id) => {
                let id: RepositoryId = Context::from(id).into();
                let looked_up = repository_query_id(
                    repository.clone(),
                    id,
                    Some(authorizer.as_ref()),
                    token.as_ref(),
                )
                .await;
                repository_or_status(looked_up, |err| {
                    warn!("Repository ID {id} not known: {err}");
                    Status::not_found(format!("Repository {id} not found"))
                })?
            }
            lore_proto::repository_query_request::Query::Name(name) => {
                let looked_up = repository_query_name(
                    repository.clone(),
                    name.as_str(),
                    Some(authorizer.as_ref()),
                    token.as_ref(),
                )
                .await;
                repository_or_status(looked_up, |err| {
                    warn!("Repository name {name} not known: {err}");
                    Status::not_found(format!("Repository {name} not found"))
                })?
            }
        };
        Ok(Response::new(RepositoryQueryResponse {
            repository: Some(lore_proto::Repository {
                id: repository.id.into(),
                name: repository.name,
                metadata: repository.metadata.into(),
            }),
        }))
    })
    .await
}

pub async fn repository_query_id(
    repository: Arc<RepositoryContext>,
    id: RepositoryId,
    authorizer: Option<&dyn RepositoryAuthorizer>,
    token: Option<&VerifiedToken<'_>>,
) -> Result<RepositoryData, RepositoryError> {
    if let Some(authorizer) = authorizer {
        check_repository_query_authorization(authorizer, token, id, id).await?;
    }

    let repository = Arc::new(repository.to_server_context(id));
    let metadata_hash = repository::metadata_hash(repository.clone())
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("reading the metadata pointer of repository {id}")
        })?;
    let metadata = repository::metadata(repository.clone(), metadata_hash)
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("reading the metadata of repository {id}")
        })?;

    check_name_binds_id(repository.clone(), &metadata.name, id).await?;

    info!("Repository query ID {id} found {metadata:?}");
    Ok(RepositoryData {
        id,
        name: metadata.name,
        metadata: metadata_hash,
    })
}

pub async fn repository_query_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    authorizer: Option<&dyn RepositoryAuthorizer>,
    token: Option<&VerifiedToken<'_>>,
) -> Result<RepositoryData, RepositoryError> {
    // If the name is a parseable context ID, use the query-by-ID path directly
    if let Ok(id) = RepositoryId::from_str(name) {
        return repository_query_id(repository, id, authorizer, token).await;
    }

    let name_repository = Arc::new(repository.to_server_context(RepositoryId::default()));
    let id = repository::id_from_name(name_repository, name).await?;

    if let Some(authorizer) = authorizer {
        check_repository_query_authorization(authorizer, token, id, name).await?;
    }

    let repository = Arc::new(repository.to_server_context(id));
    let metadata_hash = metadata_hash_or_remove_name(repository.clone(), name, id).await?;
    let metadata = repository::metadata(repository.clone(), metadata_hash)
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("reading the metadata of repository {name}")
        })?;

    // Verify the metadata name matches the queried name — if not, the name -> ID mapping is stale
    if metadata.name != name {
        warn!(
            "Stale name -> ID mapping: {} maps to {} but metadata name is {}, deleting mapping",
            name, id, metadata.name
        );
        remove_stale_name(repository.clone(), name, id).await;
        return Err(RepositoryError::from(RepositoryNotFound {
            repository: name.to_string(),
        }));
    }

    info!("Repository query name {name} found {metadata:?}");
    Ok(RepositoryData {
        id,
        name: metadata.name,
        metadata: metadata_hash,
    })
}

/// Fails with [`RepositoryNotFound`] where `name`, the name in the metadata of `id`, maps to
/// another repository, and with the read's error where the mapping can't be read. A missing mapping
/// is bound to `id` first ([`repair_missing_name`]).
pub(crate) async fn check_name_binds_id(
    repository: Arc<RepositoryContext>,
    name: &str,
    id: RepositoryId,
) -> Result<(), RepositoryError> {
    let name_repository = Arc::new(repository.to_server_context(RepositoryId::default()));
    let resolved_id = match repository::id_from_name(name_repository, name).await {
        Ok(resolved_id) => Some(resolved_id),
        Err(err) if is_absent(&err) => None,
        Err(err) => return Err(err),
    };
    // Not an arm of the match above, which would hold the read's error across the repair's await.
    let holder = match resolved_id {
        Some(resolved_id) => (resolved_id != id).then_some(resolved_id),
        None => repair_missing_name(repository, name, id).await,
    };
    match holder {
        Some(holder) => {
            warn!(
                "Repository {id} name {name} maps to different repository {holder}, returning not found"
            );
            Err(RepositoryError::from(RepositoryNotFound {
                repository: id.to_string(),
            }))
        }
        None => Ok(()),
    }
}

/// Binds `name` to `id` while the name is unbound, and answers the other repository that holds
/// the name, if one does. A write that fails, `SlowDown` included, is logged and answers `None`, so
/// the caller goes on, and a later lookup repairs the name.
async fn repair_missing_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    id: RepositoryId,
) -> Option<RepositoryId> {
    match repository::bind_name_to_id(repository, name, id).await {
        Ok(NameBind::HeldByOther(holder)) => Some(holder),
        Ok(NameBind::Bound) => {
            info!("Repaired missing name -> ID mapping: {name} -> {id}");
            None
        }
        Ok(NameBind::AlreadyBound) => None,
        Err(err) => {
            warn!("Failed to repair name -> ID mapping: {err}");
            None
        }
    }
}

/// The metadata hash of `id`, which `name` maps to. Where `id` has no metadata, the mapping is
/// removed while it maps to `id` ([`remove_stale_name`]), and the read's error is answered.
pub(crate) async fn metadata_hash_or_remove_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    id: RepositoryId,
) -> Result<Hash, RepositoryError> {
    let result = repository::metadata_hash(repository.clone()).await;
    if let Err(err) = &result
        && err.is_address_not_found()
    {
        warn!(
            "Stale name -> ID mapping: {name} maps to {id}, which has no metadata, deleting mapping"
        );
        remove_stale_name(repository, name, id).await;
    }
    result.forward_with::<RepositoryError, _>(|| {
        format!("reading the metadata pointer of repository {name}")
    })
}

/// Removes the mapping of `name` while it maps to `id`. A mapping to another ID, or none, is kept. A
/// write that fails is logged.
pub(crate) async fn remove_stale_name(
    repository: Arc<RepositoryContext>,
    name: &str,
    id: RepositoryId,
) {
    let _ = repository::unbind_name_to_id(repository, name, id)
        .await
        .inspect_err(|err| warn!("Failed to delete stale name -> ID mapping: {err}"));
}

/// The repository-query lookup check, on the configured authorizer, for the
/// partition the caller named as `repository`.
///
/// A denial is `RepositoryNotFound` rather than `permission_denied`,
/// deliberately: answering the two cases apart would let an unauthorized
/// caller distinguish a partition that exists from one that does not. A check
/// that failed with `RESOURCE_EXHAUSTED` is `SlowDown`, which
/// [`repository_or_status`] answers so the client retries. Any other failed
/// check is `Internal`, which it answers as `INTERNAL`. A lookup by name reaches this
/// check only for a name that exists, so while checks fail, a caller can tell
/// an existing name from a missing one.
pub(crate) async fn check_repository_query_authorization(
    authorizer: &dyn RepositoryAuthorizer,
    token: Option<&VerifiedToken<'_>>,
    repository_id: RepositoryId,
    repository: impl Display,
) -> Result<(), RepositoryError> {
    let Err(status) = authorizer
        .check_repository_lookup(token, repository_id)
        .await
    else {
        return Ok(());
    };
    match AuthorizationOutcome::of(&status) {
        AuthorizationOutcome::Denied => {
            debug!(%repository_id, "User authorization failed: {status}");
            Err(RepositoryNotFound {
                repository: repository.to_string(),
            }
            .into())
        }
        AuthorizationOutcome::Retryable => Err(SlowDown.into()),
        AuthorizationOutcome::Failed => Err(RepositoryError::internal_with_context(
            status,
            "checking repository authorization",
        )),
    }
}

/// What a repository lookup that asks the authorizer found, or the status it
/// answers: `not_found` where the repository doesn't exist or the caller may
/// not know of it, `RESOURCE_EXHAUSTED` for a throttled read or check,
/// `CANCELLED` for a cancelled read, and `INTERNAL` for every other failure, such
/// as an authorization check that could not be made or a store fault. Unlike
/// [`crate::grpc::found_or_status`], it gives the caller no cause with
/// `INTERNAL`, which can be the authorization service's answer about a
/// repository the caller may not know of; the log names it.
pub(crate) fn repository_or_status<T>(
    looked_up: Result<T, RepositoryError>,
    not_found: impl FnOnce(&RepositoryError) -> Status,
) -> Result<T, Status> {
    found_or(looked_up, not_found, |_err| {
        Status::internal("Repository lookup failed")
    })
}
