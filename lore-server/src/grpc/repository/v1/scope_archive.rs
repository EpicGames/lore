// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::TryFutureExt;
use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::ScopeArchiveRequest;
use lore_proto::lore::repository::v1::ScopeArchiveResponse;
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

/// `lore.repository.v1.RepositoryService.ScopeArchive` handler.
///
/// Archives the scope of the repository the request metadata names, as
/// `lore_revision::scope::archive` does: the scope's name mapping is removed, and its record stays.
/// An archived scope answers itself. Needs repository administration, or to be the scope's creator,
/// and refuses the default scope ([`administer`]).
#[tracing::instrument(name = "ScopeArchive::v1::handle", skip_all)]
pub async fn handler(
    request: Request<ScopeArchiveRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    notification_sender: Arc<dyn NotificationSender>,
    lifecycle: &Counter<u64>,
) -> Result<Response<ScopeArchiveResponse>, Status> {
    let caller = CallerContext::from_original_request(&request)?;
    let (_, extensions, req) = request.into_parts();
    let id = requested_scope_id(&req.id)?;
    let (repository, execution) =
        scope_context(&caller, immutable_store, mutable_store, module_path!());

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let scope = administer(
            authorizer,
            &extensions,
            repository.clone(),
            id,
            &caller.user_id,
            ScopeVerb::Archive,
            lifecycle.clone(),
            notification_sender,
            move || {
                scope::archive_stacked_in_debug(repository, id)
                    .map_ok(|archived| archived.map(|archived| archived.scope))
            },
        )
        .await?;
        Ok(Response::new(ScopeArchiveResponse { scope: Some(scope) }))
    })
    .await
}
