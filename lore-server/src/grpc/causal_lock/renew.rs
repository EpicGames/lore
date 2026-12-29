// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Renew` stream: renews the leases of the locks a branch holds for the caller.

use std::sync::Arc;

use lore_base::types::Hash;
use lore_proto::lore::lock::v1 as lock_v1;
use tokio_stream::Stream;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::Shared;
use super::fields::BATCH;
use super::fields::Caller;
use super::fields::Responder;
use super::fields::ResponseStream;
use super::fields::StreamBranch;
use super::fields::check_ids;
use super::fields::file_keys;
use super::fields::next_request;
use super::fields::repository_context;
use super::fields::responder;
use crate::authnz::repository_authorizer::Action;
use crate::grpc::check_request_cancelled;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::require_action;
use crate::grpc::until_request_cancelled;

/// Opens a `Renew` stream for a caller with `Write`, served by a task of its own.
pub(super) async fn handler<S>(
    shared: Arc<Shared>,
    request: Request<S>,
) -> Result<Response<ResponseStream<lock_v1::RenewResponse>>, Status>
where
    S: Stream<Item = Result<lock_v1::RenewRequest, Status>> + Send + 'static,
{
    require_action(&shared.authorizer, &request, Action::Write).await?;
    let caller = Caller::of(&request)?;
    let requests = request.into_inner();
    let (responder, responses) = responder();
    caller
        .spawn(|caller| async move {
            let served = renew_all(&shared, &caller, requests, &responder).await;
            responder.end(served).await;
        })
        .await;
    Ok(Response::new(responses))
}

/// Renews, for the caller, each lock the stream's requests name, [`BATCH`] keys a store call, and
/// answers each file with the lock's new expiry, or `0` where the branch doesn't hold the lock
/// for the caller: a lock another user holds on the branch is left as it is. Counts the locks
/// renewed in `lock.renewed`.
///
/// A stream renews on one branch, which its first request names ([`StreamBranch`]).
async fn renew_all<S>(
    shared: &Shared,
    caller: &Caller,
    requests: S,
    responder: &Responder<lock_v1::RenewResponse>,
) -> Result<(), Status>
where
    S: Stream<Item = Result<lock_v1::RenewRequest, Status>>,
{
    let repository = repository_context(shared, caller.repository);
    let mut requests = Box::pin(until_request_cancelled(requests));
    let mut stream = StreamBranch::default();
    let mut keys: Vec<Hash> = Vec::new();
    loop {
        let Some(request) = next_request(&mut requests).await? else {
            return Ok(());
        };
        let branch = stream.branch(&request.branch)?;
        check_ids(&request.file_ids, "file_ids")?;
        if request.file_ids.is_empty() {
            continue;
        }
        let scope = stream.scope(&repository, branch).await?;
        for files in request.file_ids.chunks(BATCH) {
            check_request_cancelled()?;
            file_keys(&mut keys, caller.repository, scope, files, |entry| {
                entry.key
            });
            let renewed = shared
                .causal
                .renew(branch, Some(&caller.user), &keys)
                .await
                .map_err(|error| handle_lock_error(&error))?;
            let count = renewed.iter().flatten().count();
            if count > 0 {
                shared.renewed.add(
                    count as u64,
                    &[opentelemetry::KeyValue::new("source", "renew")],
                );
            }
            for (file, expires_at) in files.iter().zip(renewed) {
                responder
                    .send(lock_v1::RenewResponse {
                        file_id: file.clone(),
                        expires_at: expires_at.unwrap_or_default(),
                    })
                    .await?;
            }
        }
    }
}
