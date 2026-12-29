// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Release` stream: releases, without concluding, the locks a branch holds for the caller.
//!
//! Each entry is answered once the store call that releases it returns, so an answered entry is
//! final, and a failure can follow entries already answered. The server doesn't conclude: it
//! ignores `ReleaseRequest.conclude` and each entry's `node_id`, and answers every entry with
//! `concluded` false and `latest` empty.

use std::sync::Arc;

use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::Released;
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
use super::fields::context_field;
use super::fields::file_keys;
use super::fields::next_request;
use super::fields::repository_context;
use super::fields::responder;
use super::unlocked::UnlockNaming;
use super::unlocked::notify_unlocked;
use crate::authnz::repository_authorizer::Action;
use crate::grpc::check_request_cancelled;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::require_action;
use crate::grpc::until_request_cancelled;
use crate::util::core_hop::outliving_request;

/// Opens a `Release` stream for a caller with `Write`, served by a task of its own.
pub(super) async fn handler<S>(
    shared: Arc<Shared>,
    request: Request<S>,
) -> Result<Response<ResponseStream<lock_v1::ReleaseResponse>>, Status>
where
    S: Stream<Item = Result<lock_v1::ReleaseRequest, Status>> + Send + 'static,
{
    require_action(&shared.authorizer, &request, Action::Write).await?;
    let caller = Caller::of(&request)?;
    let requests = request.into_inner();
    let (responder, responses) = responder();
    caller
        .spawn(|caller| async move {
            let served = release_all(&shared, &caller, requests, &responder).await;
            responder.end(served).await;
        })
        .await;
    Ok(Response::new(responses))
}

/// Releases, for the caller, each lock the stream's requests name, [`BATCH`] entries a store call,
/// and answers each entry of a batch once its call returns, as [`answer_released`] or
/// [`answer_decided`] does. Sends `resource_unlocked` for the locks each call released before it
/// answers them, also where the client left or the call failed, from what the store's release
/// reports it released, so a client that stops reading its answers delays no announcement. Reads
/// the branch's latest revision for each call's notifications, and that revision's state only where
/// the stream doesn't keep it, as [`notify_unlocked`] does.
///
/// A stream releases on one branch, which its first request names ([`StreamBranch`]).
async fn release_all<S>(
    shared: &Shared,
    caller: &Caller,
    requests: S,
    responder: &Responder<lock_v1::ReleaseResponse>,
) -> Result<(), Status>
where
    S: Stream<Item = Result<lock_v1::ReleaseRequest, Status>>,
{
    let repository = repository_context(shared, caller.repository);
    let mut requests = Box::pin(until_request_cancelled(requests));
    let mut stream = StreamBranch::default();
    let mut naming =
        UnlockNaming::new(shared.immutable_store.clone(), shared.mutable_store.clone());
    let mut keys = Vec::new();
    let mut released = Released::default();
    loop {
        let Some(request) = next_request(&mut requests).await? else {
            return Ok(());
        };
        let branch = stream.branch(&request.branch)?;
        for entry in &request.entries {
            context_field(&entry.file_id, "entries.file_id")?;
        }
        if request.entries.is_empty() {
            continue;
        }
        let scope = stream.scope(&repository, branch).await?;
        for entries in request.entries.chunks(BATCH) {
            check_request_cancelled()?;
            file_keys(
                &mut keys,
                caller.repository,
                scope,
                entries.iter().map(|entry| &entry.file_id),
                |entry| (branch, entry),
            );
            let outcome = shared
                .causal
                .release(Some(&caller.user), &keys, &mut released)
                .await;
            outliving_request(notify_unlocked(
                &*shared.notification,
                &mut naming,
                &mut released.released,
            ))
            .await;
            let answered = if outcome.is_ok() && released.refused.is_empty() {
                answer_released(responder, entries).await
            } else {
                answer_decided(responder, entries, &keys, &mut released).await
            };
            released.released.clear();
            released.refused.clear();
            outcome.map_err(|error| handle_lock_error(&error))?;
            answered?;
        }
    }
}

/// Marks the first record of `key` in `records`, sorted by `key_of`, that `taken`, a flag per
/// record, doesn't mark yet, and answers whether there was one: one binary search, then a scan of
/// the records of `key`.
fn take_first<T, K: Ord>(
    records: &[T],
    taken: &mut [bool],
    key: &K,
    key_of: impl Fn(&T) -> &K,
) -> bool {
    let start = records.partition_point(|record| key_of(record) < key);
    records[start..]
        .iter()
        .zip(&mut taken[start..])
        .take_while(|(record, _)| key_of(record) == key)
        .any(|(_, taken)| !std::mem::replace(taken, true))
}

/// Answers each of `entries` released, as a store call that released every key without refusing
/// one reports them.
async fn answer_released(
    responder: &Responder<lock_v1::ReleaseResponse>,
    entries: &[lock_v1::Entry],
) -> Result<(), Status> {
    for entry in entries {
        responder
            .send(lock_v1::ReleaseResponse {
                file_id: entry.file_id.clone(),
                released: true,
                ..Default::default()
            })
            .await?;
    }
    Ok(())
}

/// Answers each of `entries` that the store's release decided, as `released` reports it: released
/// where the release released the entry's lock, and not released where it refused the entry's key,
/// which `keys` holds, beside the branch, in the order of `entries`. A file named more than once is
/// answered released at as many of its occurrences, in order, as the release released it, and not
/// released at as many of the others as the release refused, which found no lock. An entry of a
/// failed release whose key was neither released nor refused stays unanswered, so that every
/// answer is final. Sorts `released` to look entries up, and keeps a flag per release and per
/// refusal, so that each answers one entry ([`take_first`]): one binary search per entry and a
/// scan of its file's releases, and one more and a scan of its key's refusals where none is left.
async fn answer_decided(
    responder: &Responder<lock_v1::ReleaseResponse>,
    entries: &[lock_v1::Entry],
    keys: &[(BranchId, FileKey)],
    released: &mut Released,
) -> Result<(), Status> {
    released.refused.sort_unstable();
    released.released.sort_unstable_by_key(|lock| lock.file);
    let mut answered = vec![false; released.released.len()];
    let mut refusals = vec![false; released.refused.len()];
    for (entry, key) in entries.iter().zip(keys) {
        let freed = take_first(
            &released.released,
            &mut answered,
            &Context::from(&entry.file_id[..]),
            |lock| &lock.file,
        );
        if !freed
            && !take_first(&released.refused, &mut refusals, &key.1.key, |refusal| {
                refusal
            })
        {
            continue;
        }
        responder
            .send(lock_v1::ReleaseResponse {
                file_id: entry.file_id.clone(),
                released: freed,
                ..Default::default()
            })
            .await?;
    }
    Ok(())
}
