// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::ScopeRenameRequest;
use lore_proto::lore::repository::v1::ScopeRenameResponse;
use lore_revision::notification::NotificationSender;
use lore_revision::scope;
use lore_revision::scope::ScopeVerb;
use opentelemetry::metrics::Counter;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::scope::administer;
use super::scope::requested_scope_id;
use super::scope::scope_context;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::forwarded_requests::CallerContext;

/// `lore.repository.v1.RepositoryService.ScopeRename` handler.
///
/// Renames the live scope of the repository the request metadata names, as
/// `lore_revision::scope::rename` does: the name mapping and the name in the scope's metadata both
/// change. An archived scope is refused. Needs repository administration, or to be the scope's
/// creator, and refuses the default scope ([`administer`]).
#[tracing::instrument(name = "ScopeRename::v1::handle", skip_all)]
pub async fn handler(
    request: Request<ScopeRenameRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    notification_sender: Arc<dyn NotificationSender>,
    lifecycle: &Counter<u64>,
) -> Result<Response<ScopeRenameResponse>, Status> {
    let caller = CallerContext::from_original_request(&request)?;
    let (_, extensions, req) = request.into_parts();
    let id = requested_scope_id(&req.id)?;
    let name = req.name;
    let (repository, execution) =
        scope_context(&caller, immutable_store, mutable_store, module_path!());

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let scope = administer(
            authorizer,
            &extensions,
            repository.clone(),
            id,
            &caller.user_id,
            ScopeVerb::Rename,
            lifecycle.clone(),
            notification_sender,
            move || async move { scope::rename_stacked_in_debug(repository, id, &name).await },
        )
        .await?;
        Ok(Response::new(ScopeRenameResponse { scope: Some(scope) }))
    })
    .await
}
