// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::error::is_absent;
use lore_base::runtime::LORE_CONTEXT;
use lore_proto::BranchDeleteRequest;
use lore_proto::BranchDeleteResponse;
use lore_revision::branch::BranchError;
use lore_revision::lore::BranchId;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::no_link_traversal;
use lore_telemetry::InstrumentProvider;
use lore_telemetry::tracing::fields::BRANCH_ID;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::authnz::repository_authorizer::Action;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::BranchWriteFollowUp;
use crate::grpc::FilterSlowDownExt;
use crate::grpc::causal_lock::archive::refuse_while_locked;
use crate::grpc::check_request_cancelled;
use crate::grpc::delete_branch_detached;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_repository;
use crate::grpc::get_user_id;
use crate::grpc::hook_error_to_status;
use crate::grpc::hook_user_agent;
use crate::grpc::require_action;
use crate::hooks::HookContext;
use crate::hooks::HookDispatcher;
use crate::hooks::HookPoint;
use crate::lock::causal::CausalStore;
use crate::util::setup_execution;

/// Archives the branch. One that is archived already, or that the repository has no record of,
/// answers OK, and one whose metadata the store doesn't hold answers `NOT_FOUND`.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(name = "BranchDelete::handle", skip_all)]
pub async fn handler(
    request: Request<BranchDeleteRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    notification_sender: Arc<dyn NotificationSender>,
    causal: Option<&CausalStore>,
    hook_dispatcher: &Arc<HookDispatcher>,
    instrument_provider: &(impl InstrumentProvider + Clone + Send + 'static),
) -> Result<Response<BranchDeleteResponse>, Status> {
    require_action(authorizer, &request, Action::Write).await?;
    let repository_id = get_repository(request.metadata())?;
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let user_agent = hook_user_agent(&request, hook_dispatcher, HookPoint::BranchDelete);
    let req = request.into_inner();
    let branch = BranchId::from(req.branch);

    debug!({BRANCH_ID} = %branch, "Handling branch delete");

    let execution = setup_execution(module_path!(), correlation_id.clone(), user_id.clone());

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        repository_id,
        no_link_traversal(),
    ));
    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let hook_ctx = HookContext::builder()
            .correlation_id(correlation_id)
            .hook_point(HookPoint::BranchDelete)
            .repository(repository_id)
            .user(user_id)
            .user_agent(user_agent)
            .branch(branch)
            .build();

        refuse_while_locked(causal, repository.clone(), branch, None, refused).await?;
        hook_dispatcher
            .dispatch_pre(HookPoint::BranchDelete, &hook_ctx)
            .await
            .map_err(hook_error_to_status)?;

        check_request_cancelled()?;
        match delete_branch_detached(
            repository,
            branch,
            BranchWriteFollowUp {
                notification_sender,
                hook_dispatcher: hook_dispatcher.clone(),
                hook_context: hook_ctx,
                instrument_provider: instrument_provider.clone(),
            },
        )
        .await?
        .filter_slow_down()?
        {
            Ok(()) => {
                debug!({BRANCH_ID} = %branch, "Branch deleted");
                Ok(Response::new(BranchDeleteResponse {}))
            }
            Err(err) if err.is_branch_not_found() => {
                info!({BRANCH_ID} = %branch, "Failed to delete branch - does not exist");
                Ok(Response::new(BranchDeleteResponse {}))
            }
            Err(err) if is_absent(&err) => {
                info!({BRANCH_ID} = %branch, ?err, "Failed to delete branch - its metadata does not exist");
                Err(Status::not_found(format!("Branch {branch} not found")))
            }
            Err(err) => Err(refused(branch, err)),
        }
    })
    .await
}

/// The status a delete of `branch` answers where its archive fails with `err`, other than for a
/// branch that doesn't exist.
fn refused(branch: BranchId, err: BranchError) -> Status {
    if err.is_delete_protected() {
        info!({BRANCH_ID} = %branch, "Failed to delete branch - DeleteProtected");
        return Status::failed_precondition("Branch is delete protected");
    }
    warn!({BRANCH_ID} = %branch, error = ?err, "Failed to delete branch");
    Status::internal(err.to_string())
}
