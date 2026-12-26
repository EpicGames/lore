// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::BranchProtectRequest;
use lore_proto::BranchProtectResponse;
use lore_revision::branch;
use lore_revision::lore::BranchId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::no_link_traversal;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::info;
use tracing::warn;

use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_repository;
use crate::grpc::get_user_id;
use crate::grpc::require_branch_protection_administration;
use crate::util::setup_execution;

#[tracing::instrument(name = "BranchProtect::handle", skip_all)]
pub async fn handler(
    request: Request<BranchProtectRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<Response<BranchProtectResponse>, Status> {
    let repository_id = get_repository(request.metadata())?;
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let extensions = request.extensions().clone();
    let req = request.into_inner();
    let branch = BranchId::from(req.branch);

    info!("Handling branch protect in repository {repository_id}: branch {branch}");

    let execution = setup_execution(module_path!(), correlation_id, user_id.clone());

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        repository_id,
        no_link_traversal(),
    ));

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
            require_branch_protection_administration(
                authorizer,
                &extensions,
                repository.clone(),
                &user_id,
            )
            .await?;
            match branch::protect_stacked_in_debug(repository, branch).await.filter_slow_down()? {
                Ok(_) => {
                    info!("Branch protected in repository {repository_id}: branch {branch}");
                    Ok(Response::new(BranchProtectResponse {}))
                }
                Err(err) if err.is_branch_not_found() => {
                    info!("Failed to protect non-existent branch in repository {repository_id}: branch {branch}");
                    Err(Status::not_found(err.to_string()))
                }
                Err(err) => {
                    warn!("Failed to protect branch {branch} in repository {repository_id}: {err}");
                    Err(Status::internal(err.to_string()))
                }
            }
        })
        .await
}
