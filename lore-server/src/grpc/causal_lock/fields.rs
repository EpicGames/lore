// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What the causal lock service's RPCs other than `Acquire` read from their requests, how they
//! refuse a malformed one, and how they answer through a stream of their own.

use std::pin::Pin;
use std::sync::Arc;

use lore_base::types::Context;
use lore_revision::branch;
use lore_revision::lore::BranchId;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Receiver;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use super::acquire::RESPONSES;
pub(super) use super::acquire::context_field;
use super::acquire::read_status;
use crate::grpc::interpret_streaming_error;

/// Who calls an RPC, in which repository, and the execution its work runs under.
pub(super) struct Caller {
    pub(super) repository: lore_revision::lore::RepositoryId,
    pub(super) user: String,
    execution: Arc<lore_revision::interface::ExecutionContext>,
}

impl Caller {
    /// The caller of `request`.
    pub(super) fn of<T>(request: &tonic::Request<T>) -> Result<Self, Status> {
        let user = crate::grpc::get_user_id(request.extensions());
        Ok(Self {
            repository: crate::grpc::get_repository(request.metadata())?,
            execution: crate::util::setup_execution(
                module_path!(),
                crate::grpc::extract_correlation_id(request).unwrap_or_default(),
                user.clone(),
            ),
            user,
        })
    }

    /// Runs the future `serve` makes of the caller on a task of its own, under the caller's
    /// execution, so that it inherits the request's cancellation.
    pub(super) async fn spawn<F>(self, serve: impl FnOnce(Self) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        lore_base::runtime::LORE_CONTEXT
            .scope(self.execution.clone(), async move {
                lore_base::lore_spawn!(serve(self));
            })
            .await;
    }
}

/// The most file ids an RPC reads, writes and answers at a time, so that what it holds for them
/// stays bounded whatever a request's size.
pub const BATCH: usize = 1_024;

/// The response stream of an RPC of the service other than `Acquire`.
pub type ResponseStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// [`context_field`] of each of `ids`, all checked before any is used.
pub(super) fn check_ids(ids: &[bytes::Bytes], field: &str) -> Result<(), Status> {
    ids.iter()
        .try_for_each(|bytes| context_field(bytes, field).map(drop))
}

/// Replaces `keys` with what `keyed` makes of the entry key of each of `files` in `scope` of
/// `repository`, with the file's id. Each of `files` holds a 16-byte id, as [`check_ids`] checks.
pub(super) fn file_keys<'a, K>(
    keys: &mut Vec<K>,
    repository: lore_revision::lore::RepositoryId,
    scope: ScopeId,
    files: impl IntoIterator<Item = &'a bytes::Bytes>,
    keyed: impl Fn(lore_revision::lock::causal::FileKey) -> K,
) {
    keys.clear();
    keys.extend(files.into_iter().map(|file| {
        let file = Context::from(&file[..]);
        keyed(lore_revision::lock::causal::FileKey {
            key: lore_revision::lock::causal::entry_key(repository, scope, file),
            file,
        })
    }));
}

/// The scope of `branch`, read from its metadata, `None` where the branch has none.
pub(crate) async fn branch_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Option<ScopeId>, Status> {
    branch::scope_of(repository, branch)
        .await
        .map_err(|error| read_status(&error))
}

/// [`branch_scope`], refused with `NOT_FOUND` where the branch has no metadata.
pub(super) async fn existing_branch_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ScopeId, Status> {
    branch_scope(repository, branch)
        .await?
        .ok_or_else(|| Status::not_found(format!("Branch {branch} not found")))
}

/// The id a stream's requests name in a field the stream reads once, `stream`, which the first
/// request sets from `named`, its field `field`.
///
/// Refuses with `INVALID_ARGUMENT` a first request that leaves the field empty, with the reason
/// `ERROR_REASON_MISSING_REQUIRED_FIELD` and the field, a request that holds an id of another
/// length, with `ERROR_REASON_INVALID_FORMAT`, and a later request that names another id, with no
/// reason, as a client bug. A later request leaves the field empty or repeats it.
pub(super) fn stream_id(
    stream: &mut Option<Context>,
    named: &[u8],
    field: &str,
) -> Result<Context, Status> {
    match *stream {
        None => Ok(*stream.insert(context_field(named, field)?)),
        Some(id) if named.is_empty() || context_field(named, field)? == id => Ok(id),
        Some(_) => Err(Status::invalid_argument(format!(
            "A stream reads the one {field} its first request names"
        ))),
    }
}

/// The branch a `Renew` or `Release` stream names, which its first request sets
/// ([`stream_id`]), and the branch's scope, read from its metadata once.
#[derive(Default)]
pub(super) struct StreamBranch {
    branch: Option<BranchId>,
    scope: Option<ScopeId>,
}

impl StreamBranch {
    /// The stream's branch, as [`stream_id`] reads it from a request's `branch`.
    pub(super) fn branch(&mut self, named: &[u8]) -> Result<BranchId, Status> {
        stream_id(&mut self.branch, named, "branch")
    }

    /// The scope of `branch`, the stream's, read as [`existing_branch_scope`] reads it the first
    /// time it is asked.
    pub(super) async fn scope(
        &mut self,
        repository: &Arc<RepositoryContext>,
        branch: BranchId,
    ) -> Result<ScopeId, Status> {
        if let Some(scope) = self.scope {
            return Ok(scope);
        }
        let scope = existing_branch_scope(repository.clone(), branch).await?;
        Ok(*self.scope.insert(scope))
    }
}

/// The 16-byte ids `ids`, one after another, in one buffer: the response fields of each id are
/// slices of it, so that they allocate once together. The buffer is sized by the lower bound of
/// `ids`'s size hint, which is its length for an iterator that knows it.
pub(super) fn id_buffer(ids: impl Iterator<Item = Context>) -> bytes::Bytes {
    let mut buffer = bytes::BytesMut::with_capacity(ids.size_hint().0 * size_of::<Context>());
    for id in ids {
        buffer.extend_from_slice(id.data());
    }
    buffer.freeze()
}

/// `first` and the 16-byte ids `ids`, as response fields that share one buffer ([`id_buffer`]):
/// the field of `first`, and those of `ids`.
pub(super) fn shared_ids(
    first: Context,
    ids: impl ExactSizeIterator<Item = Context>,
) -> (bytes::Bytes, Vec<bytes::Bytes>) {
    let buffer = id_buffer(std::iter::once(first).chain(ids));
    let rest = &buffer[size_of::<Context>()..];
    let ids = rest
        .as_chunks::<{ size_of::<Context>() }>()
        .0
        .iter()
        .map(|id| buffer.slice_ref(id))
        .collect();
    (buffer.slice(..size_of::<Context>()), ids)
}

/// The next request of a client's stream, `None` once the client closed its side.
pub(super) async fn next_request<T>(
    requests: &mut (impl Stream<Item = Result<T, Status>> + Unpin),
) -> Result<Option<T>, Status> {
    requests
        .next()
        .await
        .transpose()
        .map_err(interpret_streaming_error)
}

/// The sending side of one RPC's response stream.
pub(super) struct Responder<T> {
    tx: mpsc::Sender<Result<T, Status>>,
}

/// A [`Responder`] and the response stream it sends to.
pub(super) fn responder<T: Send + 'static>() -> (Responder<T>, ResponseStream<T>) {
    let (tx, rx): (_, Receiver<Result<T, Status>>) = mpsc::channel(RESPONSES);
    (Responder { tx }, Box::pin(ReceiverStream::new(rx)))
}

impl<T> Responder<T> {
    /// Sends `message` once the stream has room. Fails as cancelled where the client left.
    pub(super) async fn send(&self, message: T) -> Result<(), Status> {
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_closed| Status::cancelled("The client left"))?;
        permit.send(Ok(message));
        Ok(())
    }

    /// Ends the stream with `served`'s failure, where it failed.
    pub(super) async fn end(self, served: Result<(), Status>) {
        if let Err(status) = served
            && let Ok(permit) = self.tx.reserve().await
        {
            permit.send(Err(status));
        }
    }
}

/// The server's view of `repository` that the RPCs read branches and revisions through.
pub(super) fn repository_context(
    shared: &super::Shared,
    repository: lore_revision::lore::RepositoryId,
) -> Arc<RepositoryContext> {
    Arc::new(RepositoryContext::new_server_context(
        shared.immutable_store.clone(),
        shared.mutable_store.clone(),
        repository,
        lore_revision::state::allow_all_repositories(),
    ))
}
