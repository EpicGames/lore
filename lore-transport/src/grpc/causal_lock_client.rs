// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The client of the causal lock service, `lore.lock.v1.CausalLockService`.
use std::pin::Pin;

use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_proto::lore::lock::v1::AcquireRequest;
use lore_proto::lore::lock::v1::AcquireResponse;
use lore_proto::lore::lock::v1::Entry;
use lore_proto::lore::lock::v1::ForceReleaseRequest;
use lore_proto::lore::lock::v1::ForceReleaseResponse;
use lore_proto::lore::lock::v1::Open;
use lore_proto::lore::lock::v1::QueryRequest;
use lore_proto::lore::lock::v1::QueryResponse;
use lore_proto::lore::lock::v1::ReleaseRequest;
use lore_proto::lore::lock::v1::ReleaseResponse;
use lore_proto::lore::lock::v1::RenewRequest;
use lore_proto::lore::lock::v1::RenewResponse;
use lore_proto::lore::lock::v1::StatusRequest;
use lore_proto::lore::lock::v1::StatusResponse;
use lore_proto::lore::lock::v1::acquire_request;
use lore_proto::lore::lock::v1::acquire_response;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::grpc_retry;
use super::handle_error_as;
use super::lock_client::LockService;
use crate::error::CausalLockError;
use crate::error::causal_lock_error;
use crate::error::entry_cap;

/// The most files one request of the causal lock service carries, about 100 KB, far below the 4 MiB
/// a message may take: more files go in several requests, on one stream where the call streams
/// its requests.
pub const REQUEST_FILES: usize = 4_096;

/// How many requests of an acquisition the client queues ahead of the transport. HTTP/2 flow
/// control paces what the transport sends past it.
const ACQUIRE_QUEUE: usize = 64;

/// How an `Acquire` stream of the causal lock service failed.
#[derive(Debug)]
pub enum AcquireFailure {
    /// The server refused at its cap on the entries of one acquisition stream, which it names.
    /// The refusal ends the transaction, which then holds nothing it reserved, and the same
    /// entries meet it again on another stream, so it is never retried as a throttle.
    EntryCap(u32),
    /// Any other failure, mapped as [`causal_lock_error`] maps it.
    Failed(CausalLockError),
}

impl From<CausalLockError> for AcquireFailure {
    fn from(err: CausalLockError) -> Self {
        Self::Failed(err)
    }
}

impl From<crate::error::ProtocolError> for AcquireFailure {
    #[track_caller]
    fn from(err: crate::error::ProtocolError) -> Self {
        Self::Failed(CausalLockError::from(err))
    }
}

impl AcquireFailure {
    /// The failure the remote answered an acquisition with `status`.
    fn of(status: tonic::Status) -> Self {
        match entry_cap(&status) {
            Some(Ok(cap)) => Self::EntryCap(cap),
            Some(Err(err)) => Self::from(err),
            None => Self::Failed(causal_lock_error(status)),
        }
    }

    /// The error the failure fails a call with: a cap's refusal is `Oversized`, naming the cap.
    pub fn into_error(self) -> CausalLockError {
        match self {
            Self::EntryCap(cap) => CausalLockError::from(crate::error::entry_cap_exceeded(cap)),
            Self::Failed(err) => err,
        }
    }
}

/// One `Acquire` stream of the causal lock service: what the client sends on it, and what the
/// server answers. The two halves are apart so that the client can send entries while it reads the
/// results of earlier ones, as it must for the server to go on reading its entries.
pub struct AcquireStream {
    /// The client's half.
    pub requests: AcquireRequests,
    /// The server's half.
    pub responses: AcquireResponses,
}

/// The client's half of an [`AcquireStream`].
pub struct AcquireRequests(Option<mpsc::Sender<AcquireRequest>>);

/// The server's half of an [`AcquireStream`].
pub struct AcquireResponses(
    Pin<Box<dyn Stream<Item = Result<AcquireResponse, tonic::Status>> + Send>>,
);

/// A slot in the client's half of an [`AcquireStream`], which takes one message without waiting.
pub struct AcquirePermit<'a>(mpsc::Permit<'a, AcquireRequest>);

impl AcquirePermit<'_> {
    /// Queues `msg` in the slot.
    pub fn send(self, msg: acquire_request::Msg) {
        self.0.send(AcquireRequest { msg: Some(msg) });
    }
}

impl AcquireRequests {
    /// A slot for one message, once the queue has room for it, so the message is built only once
    /// it can be queued. Fails as `Disconnected` where the requests are closed or the call has
    /// ended, which the server's half then reports the cause of.
    pub fn reserve(&self) -> impl Future<Output = Result<AcquirePermit<'_>, CausalLockError>> {
        /// The body of [`AcquireRequests::reserve`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn reserve(this: &AcquireRequests) -> Result<AcquirePermit<'_>, CausalLockError> {
            let Some(requests) = &this.0 else {
                return Err(CausalLockError::from(lore_base::error::Disconnected));
            };
            requests
                .reserve()
                .await
                .map(AcquirePermit)
                .map_err(|_closed| CausalLockError::from(lore_base::error::Disconnected))
        }
        reserve(self)
    }

    /// Sends `msg` once the queue has room for it, failing as [`Self::reserve`] does.
    pub async fn send(&self, msg: acquire_request::Msg) -> Result<(), CausalLockError> {
        self.reserve().await?.send(msg);
        Ok(())
    }

    /// Ends the client's half without `Confirm`, which cancels every reservation the transaction
    /// took.
    pub fn close(&mut self) {
        self.0 = None;
    }
}

impl AcquireResponses {
    /// The next message the server sends, `None` once it ends the stream without a failure, or for
    /// a message whose content this client doesn't know.
    #[allow(clippy::should_implement_trait)]
    pub fn next(
        &mut self,
    ) -> impl Future<Output = Result<Option<acquire_response::Msg>, AcquireFailure>> {
        /// The body of [`AcquireResponses::next`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn next(
            this: &mut AcquireResponses,
        ) -> Result<Option<acquire_response::Msg>, AcquireFailure> {
            match this.0.next().await {
                None => Ok(None),
                Some(Ok(response)) => Ok(response.msg),
                Some(Err(status)) => Err(AcquireFailure::of(status)),
            }
        }
        next(self)
    }
}

impl AcquireStream {
    /// The stream over the client's half `requests`, which already holds the `Open`, and the
    /// server's half `responses`.
    fn new(
        requests: mpsc::Sender<AcquireRequest>,
        responses: impl Stream<Item = Result<AcquireResponse, tonic::Status>> + Send + 'static,
    ) -> Self {
        Self {
            requests: AcquireRequests(Some(requests)),
            responses: AcquireResponses(Box::pin(responses)),
        }
    }
}

impl LockService {
    /// Opens an acquisition with `open`. The `Open` is queued before the call is made, as a server
    /// may read it before it answers the call.
    pub async fn acquire(&self, open: Open) -> Result<AcquireStream, AcquireFailure> {
        let (requests, queued) = mpsc::channel(ACQUIRE_QUEUE);
        requests
            .try_send(AcquireRequest {
                msg: Some(acquire_request::Msg::Open(open)),
            })
            .map_err(|_full| CausalLockError::internal("queueing the open of an acquisition"))?;
        let mut client = self.causal.clone();
        let responses = client
            .acquire(ReceiverStream::new(queued))
            .await
            .map_err(AcquireFailure::of)?
            .into_inner();
        Ok(AcquireStream::new(requests, responses))
    }

    /// Renews the leases of the locks `branch` holds on `file_ids` for the caller, in requests of
    /// at most [`REQUEST_FILES`] file ids on one stream, each naming `branch`. The ids share one
    /// buffer. A renewal is safe to repeat whole, so a throttle part way through the answers is
    /// retried as one at the call's start.
    pub async fn renew(
        &self,
        branch: BranchId,
        file_ids: &[Context],
    ) -> Result<Vec<RenewResponse>, CausalLockError> {
        let branch: Bytes = branch.into();
        let mut ids = Vec::with_capacity(size_of_val(file_ids));
        for file in file_ids {
            ids.extend_from_slice(file.as_ref());
        }
        let ids = Bytes::from(ids);
        collect_retrying(file_ids.len(), || {
            let mut client = self.causal.clone();
            let requests = renew_requests(branch.clone(), ids.clone());
            async move { client.renew(requests).await }
        })
        .await
    }

    /// Releases the locks `branch` holds on those files of `entries`, which names each file once,
    /// that `own`, the file ids of the answers this call has had, doesn't name, in requests of at most [`REQUEST_FILES`]
    /// entries on one stream, each naming `branch`, as one stream releases for one branch, and adds
    /// each answer to `answered` as it arrives, under one lock of `answered` an answer: the call
    /// takes `own`'s ids out once and puts them back as it ends, keeping its answers' file ids
    /// beside them with no lock. The server answers an entry once it has released it, so
    /// an answer is final: a failure part way fails the call and leaves in `answered` what arrived
    /// before it, and an attempt after a throttle, or a call made again after a reconnect, sends
    /// only the entries still unanswered. Answers another call adds to `answered` count for none.
    pub async fn release(
        &self,
        branch: BranchId,
        entries: &[Entry],
        answered: &std::sync::Mutex<Vec<ReleaseResponse>>,
        own: &std::sync::Mutex<Vec<Bytes>>,
    ) -> Result<(), CausalLockError> {
        let branch: Bytes = branch.into();
        let mut ids = std::mem::take(&mut *lock_answers(own));
        let drained = drain_retrying(
            &mut ids,
            |ids| {
                let requests = release_requests(&branch, entries, ids);
                (!requests.is_empty()).then(|| {
                    let mut client = self.causal.clone();
                    async move { client.release(futures::stream::iter(requests)).await }
                })
            },
            |ids, answer| {
                ids.push(answer.file_id.clone());
                lock_answers(answered).push(answer);
            },
        )
        .await;
        *lock_answers(own) = ids;
        drained
    }

    /// The lock on each file `files` names, one answer for each. A read, so a throttle part way
    /// through the answers is retried as one at the call's start.
    pub async fn causal_status(
        &self,
        files: &[StatusRequest],
    ) -> Result<Vec<StatusResponse>, CausalLockError> {
        let expected = files.iter().map(|request| request.file_ids.len()).sum();
        collect_retrying(expected, || {
            let mut client = self.causal.clone();
            let requests = futures::stream::iter(files.to_vec());
            async move { client.status(requests).await }
        })
        .await
    }

    /// The locks `request` selects. A read, so a throttle part way through the answers is retried
    /// as one at the call's start.
    pub async fn causal_query(
        &self,
        request: &QueryRequest,
    ) -> Result<Vec<QueryResponse>, CausalLockError> {
        collect_retrying(0, || {
            let mut client = self.causal.clone();
            let request = request.clone();
            async move { client.query(request).await }
        })
        .await
    }

    /// Releases the locks on `file_ids` in the scope `request` names, held on `request.branch` and
    /// for `request.owner` where they aren't empty, or every lock of `request.owner` where
    /// `file_ids` is empty, and adds the id of each file whose lock it released to `released` as
    /// each batch the server sends arrives. `request.file_ids` isn't read, so a caller sends a part
    /// of it without copying the rest. A failure part way fails the call, and leaves in `released`
    /// the files of the batches that arrived before it. A throttle part way is retried, and the
    /// caller makes the call again after a reconnect with the same `own`, which collects the file
    /// ids of the call's own answers. An answer is final: an attempt after one sends only the ids
    /// of `file_ids` that `own` holds no answer for, and none where every one has its answer, so a
    /// lock taken since on a file already released stays held, and ids another call adds to
    /// `released` count for none. An attempt that follows no answer sends every id, and every
    /// attempt of a release of an owner's locks repeats the request whole, the server selecting the
    /// locks. Each attempt builds its request once, the only copy of the ids it makes; one that
    /// follows answers also builds a set of the ids answered ([`unanswered`]). Each batch takes one
    /// lock of `released`; the call takes `own`'s ids out once, under one lock, and puts them back
    /// as it ends.
    pub fn force_release<'a>(
        &'a self,
        request: &'a ForceReleaseRequest,
        file_ids: &'a [Bytes],
        released: &'a std::sync::Mutex<Vec<Bytes>>,
        own: &'a std::sync::Mutex<Vec<Bytes>>,
    ) -> impl Future<Output = Result<(), CausalLockError>> + Send + 'a {
        let by_files = !file_ids.is_empty();
        async move {
            let mut ids = std::mem::take(&mut *lock_answers(own));
            let drained = drain_retrying(
                &mut ids,
                move |ids: &Vec<Bytes>| {
                    let file_ids = if ids.is_empty() {
                        file_ids.to_vec()
                    } else {
                        unanswered(file_ids, |id| id, ids)
                    };
                    if by_files && file_ids.is_empty() {
                        return None;
                    }
                    let mut client = self.causal.clone();
                    Some(async move {
                        client
                            .force_release(ForceReleaseRequest {
                                scope_id: request.scope_id.clone(),
                                file_ids,
                                owner: request.owner.clone(),
                                branch: request.branch.clone(),
                            })
                            .await
                    })
                },
                move |ids: &mut Vec<Bytes>, batch: ForceReleaseResponse| {
                    if by_files {
                        ids.extend(batch.file_ids.iter().cloned());
                    }
                    lock_answers(released).extend(batch.file_ids);
                },
            )
            .await;
            *lock_answers(own) = ids;
            drained
        }
    }
}

/// Passes `sink` each message the remote answers the call `call` makes with, as it arrives, and
/// makes the call again on the client's ladder while the remote throttles it, at its start or part
/// way through its answers. It ends once `call` makes no call. `state`, which `sink` updates as the
/// answers arrive and `call` reads to build each attempt, is the call's alone and takes no lock.
async fn drain_retrying<S, T, Fut>(
    state: &mut S,
    mut call: impl FnMut(&S) -> Option<Fut>,
    mut sink: impl FnMut(&mut S, T),
) -> Result<(), CausalLockError>
where
    Fut: Future<Output = Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>>,
{
    let mut retry = grpc_retry();
    loop {
        let Some(attempt) = call(state) else {
            return Ok(());
        };
        match drain(attempt.await, |message| sink(state, message)).await {
            Ok(()) => return Ok(()),
            Err(status) => handle_error_as(&mut retry, status, causal_lock_error).await?,
        }
    }
}

/// Every message `call` answers with, about `expected` of them, made again on the client's ladder
/// while the remote throttles it, at its start or part way through its answers, for a call safe to
/// repeat whole.
async fn collect_retrying<T, F, Fut>(
    expected: usize,
    mut call: F,
) -> Result<Vec<T>, CausalLockError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>>,
{
    let mut retry = grpc_retry();
    loop {
        let mut answers = Vec::with_capacity(expected);
        match drain(call().await, |answer| answers.push(answer)).await {
            Ok(()) => return Ok(answers),
            Err(status) => handle_error_as(&mut retry, status, causal_lock_error).await?,
        }
    }
}

/// The requests that renew for `branch` the file ids in `ids`, 16 bytes each, at most
/// [`REQUEST_FILES`] a request, each built as the stream reaches it, its ids slices of `ids`.
fn renew_requests(branch: Bytes, ids: Bytes) -> impl Stream<Item = RenewRequest> + Send + 'static {
    let request_bytes = REQUEST_FILES * size_of::<Context>();
    futures::stream::iter((0..ids.len().div_ceil(request_bytes)).map(move |at| {
        let chunk = ids.slice(at * request_bytes..ids.len().min((at + 1) * request_bytes));
        RenewRequest {
            branch: branch.clone(),
            file_ids: (0..chunk.len() / size_of::<Context>())
                .map(|id| chunk.slice(id * size_of::<Context>()..(id + 1) * size_of::<Context>()))
                .collect(),
        }
    }))
}

/// Passes each message the server answers `call` with to `sink`, until the server ends the
/// stream, and fails with the status that failed the call or ended the stream.
async fn drain<T>(
    call: Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>,
    mut sink: impl FnMut(T),
) -> Result<(), tonic::Status> {
    let mut responses = call?.into_inner();
    while let Some(message) = responses.message().await? {
        sink(message);
    }
    Ok(())
}

/// The answers a caller collects in `answers`, locked.
pub(super) fn lock_answers<T>(answers: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    answers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The items of `items` whose file id, as `id` reads it, `answered` doesn't hold: one set of the
/// ids answered and one vector of the rest, whose ids share their buffers with `items`.
fn unanswered<T: Clone>(items: &[T], id: impl Fn(&T) -> &Bytes, answered: &[Bytes]) -> Vec<T> {
    let answered: std::collections::HashSet<&Bytes> = answered.iter().collect();
    items
        .iter()
        .filter(|item| !answered.contains(id(item)))
        .cloned()
        .collect()
}

/// The requests that release for `branch` the entries of `entries`, each file once, that
/// `answered` names no file id for, at most [`REQUEST_FILES`] entries each ([`unanswered`]).
fn release_requests(branch: &Bytes, entries: &[Entry], answered: &[Bytes]) -> Vec<ReleaseRequest> {
    let mut pending = unanswered(entries, |entry| &entry.file_id, answered).into_iter();
    let mut requests = Vec::with_capacity(pending.len().div_ceil(REQUEST_FILES));
    while pending.len() > 0 {
        requests.push(ReleaseRequest {
            branch: branch.clone(),
            entries: pending.by_ref().take(REQUEST_FILES).collect(),
            conclude: false,
        });
    }
    requests
}
