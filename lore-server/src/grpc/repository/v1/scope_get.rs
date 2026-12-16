// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::StreamExt;
use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::ScopeGetRequest;
use lore_proto::lore::repository::v1::ScopeGetResponse;
use lore_proto::lore::repository::v1::scope_get_request::Query;
use lore_revision::lore::RepositoryId;
use lore_revision::scope;
use lore_revision::scope::Scope;
use lore_revision::scope::ScopeId;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::scope::build_scope;
use super::scope::requested_scope_id;
use super::scope::scope_context;
use super::scope::scope_status;
use crate::authnz::repository_authorizer::Action;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::check_request_cancelled;
use crate::grpc::forwarded_requests::CallerContext;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::require_action;
use crate::lock::causal::CausalStore;

/// The number of entry keys [`live_latest_count`] counts between two checks of the request's
/// cancellation.
#[lore_macro::test_pub]
const COUNT_BATCH: u64 = 256;

/// `lore.repository.v1.RepositoryService.ScopeGet` handler.
///
/// Answers a scope of the repository the request metadata names, by id, archived or not, or by
/// the name of a live scope, regardless of case. The default scope's id and the name `default`
/// answer the default scope with no read of the mutable store. Needs read access.
///
/// Where the request asks for it and the server has a causal lock store, the response carries the
/// live latest count of the scope ([`live_latest_count`]). Otherwise the causal lock store isn't
/// read.
#[tracing::instrument(name = "ScopeGet::v1::handle", skip_all)]
pub async fn handler(
    request: Request<ScopeGetRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    causal_lock_store: Option<&CausalStore>,
) -> Result<Response<ScopeGetResponse>, Status> {
    require_action(authorizer, &request, Action::Read).await?;
    let caller = CallerContext::from_original_request(&request)?;
    let ScopeGetRequest {
        query,
        live_latest_count: count_requested,
    } = request.into_inner();
    let query = query.ok_or_else(|| Status::invalid_argument("Missing scope id or name"))?;
    let causal_lock_store = causal_lock_store.filter(|_| count_requested);
    let (repository, execution) =
        scope_context(&caller, immutable_store, mutable_store, module_path!());

    LORE_CONTEXT
        .scope(execution, async move {
            let scope = match query {
                Query::Id(id) => {
                    let id = requested_scope_id(&id)?;
                    scope::get(repository.clone(), id)
                        .await
                        .map_err(scope_status)?
                        .ok_or_else(|| Status::not_found(format!("Scope {id} not found")))?
                }
                Query::Name(name) => scope::get_by_name(repository.clone(), &name)
                    .await
                    .map_err(scope_status)?
                    .ok_or_else(|| Status::not_found(format!("Scope {name} not found")))?,
            };
            respond(scope, causal_lock_store, repository.id).await
        })
        .await
}

/// The response to a get of `scope` of `repository`, with the live latest count
/// [`live_latest_count`] reads from `causal_lock_store` where there is one.
async fn respond(
    scope: Scope,
    causal_lock_store: Option<&CausalStore>,
    repository: RepositoryId,
) -> Result<Response<ScopeGetResponse>, Status> {
    let live_latest_count = match causal_lock_store {
        Some(store) => Some(live_latest_count(store, repository, scope.id).await?),
        None => None,
    };
    Ok(Response::new(ScopeGetResponse {
        scope: Some(build_scope(scope)),
        live_latest_count,
    }))
}

/// How many entry keys `store`'s scope index lists for `scope` of `repository`: latest entries,
/// tombstones and pending marks. The keys are counted as they stream, and none is kept. Fails with
/// `CANCELLED` where the request is cancelled before its first key or its next [`COUNT_BATCH`]
/// keys, and as [`handle_lock_error`] answers where the store fails.
async fn live_latest_count(
    store: &CausalStore,
    repository: RepositoryId,
    scope: ScopeId,
) -> Result<u64, Status> {
    let mut keys = store
        .scope_entries(repository, scope)
        .await
        .map_err(handle_lock_error)?;
    let mut count = 0u64;
    loop {
        if count.is_multiple_of(COUNT_BATCH) {
            check_request_cancelled()?;
        }
        let Some(key) = keys.next().await else {
            return Ok(count);
        };
        key.map_err(handle_lock_error)?;
        count += 1;
    }
}
