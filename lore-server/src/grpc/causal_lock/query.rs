// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `Query`: streams the held locks a request selects, through the store's index of held locks.

use std::sync::Arc;

use lore_base::types::Context;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lock::causal::HeldStream;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::Shared;
use super::fields::Caller;
use super::fields::Responder;
use super::fields::ResponseStream;
use super::fields::context_field;
use super::fields::existing_branch_scope;
use super::fields::id_buffer;
use super::fields::repository_context;
use super::fields::responder;
use crate::grpc::check_request_cancelled;
use crate::grpc::lock_service::handle_lock_error;

/// Answers a `Query` with a stream of the held locks it selects, read by a task of its own.
/// Reading takes no permission beyond the repository access every request of the service passes
/// before it reaches the handler, which
/// [`PartitionAccessLayer`](crate::grpc::tower::partition_access::PartitionAccessLayer) checks.
///
/// A request naming a branch reads the branch's scope from its metadata, and fails with
/// `NOT_FOUND` where the branch has none; one that also names another scope selects nothing.
pub(super) async fn handler(
    shared: Arc<Shared>,
    request: Request<lock_v1::QueryRequest>,
) -> Result<Response<ResponseStream<lock_v1::QueryResponse>>, Status> {
    let caller = Caller::of(&request)?;
    let query = request.into_inner();
    let (responder, responses) = responder();
    let Some(filter) = filter(&shared, &caller, query).await? else {
        return Ok(Response::new(responses));
    };
    let locks = shared
        .causal
        .held(caller.repository, filter)
        .await
        .map_err(|error| handle_lock_error(&error))?;
    caller
        .spawn(|_caller| async move {
            let served = list(locks, &responder).await;
            responder.end(served).await;
        })
        .await;
    Ok(Response::new(responses))
}

/// The listing `query` asks for: the locks of its branch, else of its scope, else of the
/// repository, held for its owner where it names one. `None` where its branch is in a scope other
/// than the one it names.
async fn filter(
    shared: &Shared,
    caller: &Caller,
    query: lock_v1::QueryRequest,
) -> Result<Option<HeldFilter>, Status> {
    let scope = (!query.scope_id.is_empty())
        .then(|| context_field(&query.scope_id, "scope_id"))
        .transpose()?;
    let range = if query.branch.is_empty() {
        scope.map_or(HeldRange::Repository, HeldRange::Scope)
    } else {
        let branch = context_field(&query.branch, "branch")?;
        let branch_scope =
            existing_branch_scope(repository_context(shared, caller.repository), branch).await?;
        if scope.is_some_and(|scope| scope != branch_scope) {
            return Ok(None);
        }
        HeldRange::Branch {
            scope: branch_scope,
            branch,
        }
    };
    Ok(Some(HeldFilter {
        range,
        owner: (!query.owner.is_empty()).then_some(query.owner),
    }))
}

/// Sends each confirmed lock of `locks`, one a message, leaving out reservations.
async fn list(
    mut locks: HeldStream,
    responder: &Responder<lock_v1::QueryResponse>,
) -> Result<(), Status> {
    loop {
        check_request_cancelled()?;
        let Some(lock) = locks.next().await else {
            return Ok(());
        };
        let lock = lock.map_err(|error| handle_lock_error(&error))?;
        if !lock.holder.confirmed {
            continue;
        }
        let ids = id_buffer([lock.file, lock.scope, lock.holder.branch].into_iter());
        const ID: usize = size_of::<Context>();
        responder
            .send(lock_v1::QueryResponse {
                file_id: ids.slice(..ID),
                scope_id: ids.slice(ID..2 * ID),
                holder: ids.slice(2 * ID..),
                acquired_at: lock.holder.transaction.millis(),
                expires_at: lock.holder.expires_at,
                holder_owner: lock.holder.owner.to_string(),
            })
            .await?;
    }
}
