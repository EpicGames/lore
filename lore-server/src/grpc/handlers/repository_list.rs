// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::RepositoryListRequest;
use lore_proto::RepositoryListResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::lore::execution_context;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
use lore_revision::state::no_link_traversal;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::Instrument;
use tracing::debug;

use crate::authnz::repository_authorizer::VerifiedTokenOwned;
use crate::authnz::repository_catalog::RepositoryCatalog;
use crate::grpc::ServerResultExt;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_user_id;
use crate::grpc::get_verified_token;
use crate::grpc::listed_record;
use crate::util::setup_execution;

/// Lists the repositories the configured [`RepositoryCatalog`] lists for the caller. One whose
/// metadata doesn't exist or is damaged is left out ([`listed_record`]), and metadata that fails to
/// read fails the listing.
#[tracing::instrument(name = "RepositoryList::handle", skip_all)]
pub async fn handler(
    request: Request<RepositoryListRequest>,
    repository_catalog: Arc<dyn RepositoryCatalog>,
    catalog_budget: Duration,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<Response<RepositoryListResponse>, Status> {
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let token = get_verified_token(request.extensions()).map(|token| token.owned());
    let _req = request.into_inner();

    let execution = setup_execution(module_path!(), correlation_id, user_id);

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        Context::default().into(),
        no_link_traversal(),
    ));

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let token = token.as_ref().map(VerifiedTokenOwned::as_token);
        let visible = repository_catalog
            .list_all(token.as_ref(), catalog_budget)
            .await?;

        // TODO(mjansson): Change this to a streaming response
        let mut authorized_repositories = JoinSet::new();
        for id in visible {
            let repository = Arc::new(repository.to_server_context(id));
            lore_spawn!(
                authorized_repositories,
                lore_base::task_local::scope(&LORE_CONTEXT, execution_context(), async move {
                    (id, repository::metadata_hash(repository).await)
                })
                .in_current_span(),
            );
        }

        debug!(
            "Repository list found {} entries",
            authorized_repositories.len()
        );

        let mut repositories: Vec<lore_proto::Repository> = vec![];
        let failure = loop {
            let Some(read) = authorized_repositories.join_next().await else {
                break None;
            };
            let (id, metadata_hash) = match listed_pointer(read) {
                Ok(Some(pointer)) => pointer,
                Ok(None) => continue,
                Err(status) => break Some(status),
            };
            let repository = Arc::new(repository.to_server_context(id));
            let metadata = repository::metadata(repository, metadata_hash).await;
            match listed_record(metadata, "repository", id) {
                Ok(metadata) => {
                    repositories.extend(metadata.map(|metadata| lore_proto::Repository {
                        id: Context::from(id).into(),
                        name: metadata.name,
                        metadata: metadata_hash.into(),
                    }));
                }
                Err(status) => break Some(status),
            }
        };
        if let Some(status) = failure {
            while authorized_repositories.join_next().await.is_some() {}
            return Err(status);
        }

        debug!("Repository list with {} entries", repositories.len());

        Ok(Response::new(RepositoryListResponse { repositories }))
    })
    .await
}

/// The repository and the hash of its metadata a task of the listing answered as `read`, or `None`
/// where the listing leaves the repository out ([`listed_record`]).
fn listed_pointer(
    read: Result<(RepositoryId, Result<Hash, RepositoryError>), JoinError>,
) -> Result<Option<(RepositoryId, Hash)>, Status> {
    let (id, metadata_hash) = read.warn_map_err(|err| {
        Status::internal(format!("Failed repository metadata task: {err:?}"))
    })?;
    Ok(listed_record(metadata_hash, "repository", id)?.map(|metadata_hash| (id, metadata_hash)))
}
