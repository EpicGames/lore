// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Status` stream: reports the lock on each file a request names, held or reserved.

use std::sync::Arc;

use lore_base::types::Context;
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
use super::fields::check_ids;
use super::fields::file_keys;
use super::fields::id_buffer;
use super::fields::next_request;
use super::fields::responder;
use super::fields::stream_id;
use crate::grpc::check_request_cancelled;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::until_request_cancelled;

/// Opens a `Status` stream, served by a task of its own. Reading takes no permission beyond the
/// repository access every request of the service passes before it reaches the handler, which
/// `PartitionAccessLayer` checks.
pub(super) async fn handler<S>(
    shared: Arc<Shared>,
    request: Request<S>,
) -> Result<Response<ResponseStream<lock_v1::StatusResponse>>, Status>
where
    S: Stream<Item = Result<lock_v1::StatusRequest, Status>> + Send + 'static,
{
    let caller = Caller::of(&request)?;
    let requests = request.into_inner();
    let (responder, responses) = responder();
    caller
        .spawn(|caller| async move {
            let served = report_all(&shared, &caller, requests, &responder).await;
            responder.end(served).await;
        })
        .await;
    Ok(Response::new(responses))
}

/// Reads the lock on each file the stream's requests name, [`BATCH`] keys a store call, and
/// answers each file with its holder, when the lock came to it and expires, and whether it is
/// confirmed. A file without a lock is answered with its id alone. The holders of a batch share one
/// buffer.
///
/// A stream reads one scope, which its first request names: [`stream_id`] refuses a first request
/// without one, and a later request naming another.
async fn report_all<S>(
    shared: &Shared,
    caller: &Caller,
    requests: S,
    responder: &Responder<lock_v1::StatusResponse>,
) -> Result<(), Status>
where
    S: Stream<Item = Result<lock_v1::StatusRequest, Status>>,
{
    let mut requests = Box::pin(until_request_cancelled(requests));
    let mut keys: Vec<Hash> = Vec::new();
    let mut scope = None;
    loop {
        let Some(request) = next_request(&mut requests).await? else {
            return Ok(());
        };
        let scope = stream_id(&mut scope, &request.scope_id, "scope_id")?;
        check_ids(&request.file_ids, "file_ids")?;
        for files in request.file_ids.chunks(BATCH) {
            check_request_cancelled()?;
            file_keys(&mut keys, caller.repository, scope, files, |entry| {
                entry.key
            });
            let holders = shared
                .causal
                .holders(&keys)
                .await
                .map_err(|error| handle_lock_error(&error))?;
            let buffer = id_buffer(holders.iter().map(|holder| {
                holder
                    .as_ref()
                    .map_or_else(Context::default, |holder| holder.branch)
            }));
            let branches = buffer.as_chunks::<{ size_of::<Context>() }>().0;
            for ((file, holder), branch) in files.iter().zip(holders).zip(branches) {
                let response = match holder {
                    Some(holder) => lock_v1::StatusResponse {
                        file_id: file.clone(),
                        holder: buffer.slice_ref(branch),
                        acquired_at: holder.transaction.millis(),
                        confirmed: holder.confirmed,
                        holder_owner: holder.owner.to_string(),
                        expires_at: holder.expires_at,
                    },
                    None => lock_v1::StatusResponse {
                        file_id: file.clone(),
                        ..Default::default()
                    },
                };
                responder.send(response).await?;
            }
        }
    }
}
