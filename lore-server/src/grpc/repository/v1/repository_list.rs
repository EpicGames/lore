// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::RepositoryListRequest;
use lore_proto::lore::repository::v1::RepositoryListResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::CancellationCheck;
use lore_revision::state::no_link_traversal;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::Instrument;
use tracing::debug;
use tracing::warn;

use super::record::build_repository;
use crate::authnz::repository_authorizer::VerifiedTokenOwned;
use crate::authnz::repository_catalog::RepositoryCatalog;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_user_id;
use crate::grpc::get_verified_token;
use crate::grpc::is_code_considered_server_error;
use crate::grpc::listed_record;
use crate::util::setup_execution;

type ListStream =
    Pin<Box<dyn Stream<Item = Result<RepositoryListResponse, Status>> + Send + 'static>>;

/// `lore.repository.v1.RepositoryService.RepositoryList` handler.
///
/// Streams `Repository` records for the repositories the configured
/// [`RepositoryCatalog`] lists for the caller.
///
/// `RepositoryListRequest.creator`, when set, filters the stream to
/// repositories whose `creator` exactly matches.
///
/// The response streams, so the RPC runs under no request timeout;
/// `catalog_budget` bounds the catalog walk that precedes the stream.
#[tracing::instrument(name = "RepositoryList::v1::handle", skip_all)]
pub async fn handler(
    request: Request<RepositoryListRequest>,
    repository_catalog: Arc<dyn RepositoryCatalog>,
    catalog_budget: Duration,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<Response<ListStream>, Status> {
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let token = get_verified_token(request.extensions()).map(|token| token.owned());
    let req = request.into_inner();
    let creator_filter = req.creator;

    let execution = setup_execution(module_path!(), correlation_id, user_id);

    let candidate_ids = lore_base::task_local::scope(&LORE_CONTEXT, execution.clone(), async {
        let token = token.as_ref().map(VerifiedTokenOwned::as_token);
        repository_catalog
            .list_all(token.as_ref(), catalog_budget)
            .await
    })
    .await?;

    debug!(count = candidate_ids.len(), "Repository list candidates");

    let (tx, rx) = mpsc::channel::<Result<RepositoryListResponse, Status>>(16);

    lore_spawn!(
        lore_base::task_local::scope(
            &LORE_CONTEXT,
            execution,
            stream_repositories(
                candidate_ids,
                immutable_store,
                mutable_store,
                creator_filter,
                tx,
            ),
        )
        .in_current_span(),
    );

    let recv_stream = ReceiverStream::from(rx);
    Ok(Response::new(Box::pin(recv_stream) as ListStream))
}

/// Sends the records of `ids` to `tx`, each loaded by a task of its own ([`send_repository`]). Once
/// every load has ended, logs one warning for those that failed. A cancelled request, or a receiver
/// that is gone, stops it from starting more, and the loads it started finish.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn stream_repositories(
    ids: Vec<RepositoryId>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    creator_filter: Option<String>,
    tx: mpsc::Sender<Result<RepositoryListResponse, Status>>,
) -> impl Future<Output = ()> {
    async move {
        let mut tasks: JoinSet<Option<Status>> = JoinSet::new();
        {
            // Scoped to the loop, so the task doesn't hold it while the loads finish.
            let cancellation = CancellationCheck::current();
            for id in ids {
                if cancellation.check().is_err() || tx.is_closed() {
                    break;
                }
                lore_spawn!(
                    tasks,
                    send_repository(
                        immutable_store.clone(),
                        mutable_store.clone(),
                        id,
                        creator_filter.clone(),
                        tx.clone(),
                    )
                    .in_current_span(),
                );
            }
        }
        let mut failed = 0_u32;
        let mut first = None;
        while let Some(done) = tasks.join_next().await {
            if let Ok(Some(status)) = done {
                failed += 1;
                first.get_or_insert(status);
            }
        }
        if let Some(status) = first {
            warn!(failed, response = ?status, "Repository list failed");
        }
    }
}

/// Sends to `tx` what [`load_and_filter_repository`] answers for the repository `id`, or nothing
/// where the listing leaves it out. Answers the status of a load that failed where the server is at
/// fault ([`is_code_considered_server_error`]), for the listing to log.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn send_repository(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    id: RepositoryId,
    creator_filter: Option<String>,
    tx: mpsc::Sender<Result<RepositoryListResponse, Status>>,
) -> impl Future<Output = Option<Status>> {
    async move {
        let item = load_and_filter_repository(immutable_store, mutable_store, id, creator_filter)
            .await
            .transpose()?;
        let permit = tx.reserve().await;
        let failure = item
            .as_ref()
            .err()
            .filter(|status| is_code_considered_server_error(&status.code()))
            .cloned();
        match permit {
            Ok(permit) => permit.send(item),
            Err(_closed) => debug!("Repository list receiver dropped"),
        }
        failure
    }
}

/// Build one repository record. A repository whose metadata doesn't exist or is damaged is left out
/// with `None` ([`listed_record`]), since a partially-written repository should not fail the whole
/// listing. Metadata that fails to read answers its status, which ends the stream, so the client is
/// not handed a listing with repositories silently missing from it.
async fn load_and_filter_repository(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    id: RepositoryId,
    creator_filter: Option<String>,
) -> Result<Option<RepositoryListResponse>, Status> {
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        id,
        no_link_traversal(),
    ));

    let hash = repository::metadata_hash(repository.clone()).await;
    let Some(metadata_hash) = listed_record(hash, "repository", id)? else {
        return Ok(None);
    };
    let metadata = repository::metadata(repository, metadata_hash).await;
    let Some(metadata) = listed_record(metadata, "repository", id)? else {
        return Ok(None);
    };

    if let Some(filter) = creator_filter.as_ref()
        && metadata.creator.as_str() != filter.as_str()
    {
        return Ok(None);
    }

    Ok(Some(RepositoryListResponse {
        repository: Some(build_repository(id, &metadata, metadata_hash)),
    }))
}
