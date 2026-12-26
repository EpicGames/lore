// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchMetadata;
use lore_proto::BranchListRequest;
use lore_proto::BranchListResponse;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::lore::BranchId;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::no_link_traversal;
use tokio::task::JoinSet;
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::Instrument;
use tracing::debug;
use tracing::info_span;
use tracing::warn;

use crate::grpc::FilterSlowDownExt;
use crate::grpc::ServerResultExt;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_repository;
use crate::grpc::get_user_id;
use crate::util::setup_execution;

#[tracing::instrument(name = "BranchList::handle", skip_all)]
pub async fn handler(
    request: Request<BranchListRequest>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<Response<BranchListResponse>, Status> {
    let repository = get_repository(request.metadata())?;
    let user_id = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let _req = request.into_inner();

    debug!("Handling branch list request for repository");

    let execution = setup_execution(module_path!(), correlation_id, user_id);

    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        repository,
        no_link_traversal(),
    ));
    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        branch_list_handler(repository).await
    })
    .await
}

async fn branch_list_handler(
    repository: Arc<RepositoryContext>,
) -> Result<Response<BranchListResponse>, Status> {
    let branch_list = match branch::list(repository.clone()).await.filter_slow_down()? {
        Ok(branch_list) => branch_list,
        Err(err) if err.is_branch_not_found() => {
            warn!("No branches found for repository: {}", repository.id);
            return Ok(Response::new(BranchListResponse { branches: vec![] }));
        }
        Err(err) => {
            warn!("Failed to retrieve branch list: {err}");
            return Err(Status::internal(err.to_string()));
        }
    };

    // TODO(mjansson): Change this to a streaming response
    let mut branch_meta_tasks = JoinSet::new();
    spawn_metadata_reads(&repository, branch_list, &mut branch_meta_tasks).await?;

    let mut branches: Vec<lore_proto::Branch> = vec![];
    while let Some(task_result) = branch_meta_tasks.join_next().await {
        if let Ok(branch_metadata) = task_result
            .warn_map_err(|err| Status::internal(format!("Failed branch metadata task: {err:?}")))
            && let Ok(metadata) = branch_metadata.filter_slow_down()?
        {
            branches.push(metadata.into());
        }
    }

    // Ensure the default branch is included in the response. If missing,
    // recreate the branch name-to-id mutable key and include its metadata.
    if let Ok(metadata_hash) = repository::metadata_hash(repository.clone())
        .await
        .filter_slow_down()?
        && let Ok(repo_metadata) = repository::metadata(repository.clone(), metadata_hash)
            .await
            .filter_slow_down()?
    {
        let default_branch = repo_metadata.default_branch;
        if !default_branch.is_zero()
            && !branches
                .iter()
                .any(|b| b.id.as_ref() == default_branch.data())
        {
            repair_default_branch_mapping(
                repository.clone(),
                default_branch,
                &repo_metadata.default_branch_name,
            )
            .await;

            if let Ok(metadata) =
                branch::metadata_stacked_in_debug(repository.clone(), default_branch)
                    .await
                    .filter_slow_down()?
                && let Ok(branch_meta) =
                    branch::branch_metadata(repository.clone(), default_branch, &metadata)
                        .await
                        .filter_slow_down()?
            {
                branches.push(branch_meta.into());
            }
        }
    }

    Ok(Response::new(BranchListResponse { branches }))
}

/// Spawns a read of each listed branch's metadata into `tasks`, as the listing reads the branch.
/// It takes the listing's stream, so the handler's later states don't hold it.
///
/// # Errors
///
/// `RESOURCE_EXHAUSTED` where the store asks the caller to back off part way through the
/// listing, and `INTERNAL` for any other failure to list every branch, once the reads spawned
/// before the failure have ended.
async fn spawn_metadata_reads(
    repository: &Arc<RepositoryContext>,
    mut branch_list: impl Stream<Item = Result<BranchId, BranchError>> + Unpin,
    tasks: &mut JoinSet<Result<BranchMetadata, BranchError>>,
) -> Result<(), Status> {
    let listed = loop {
        let branch = match branch_list.next().await {
            None => break Ok(()),
            Some(Ok(branch)) => branch,
            Some(Err(err)) => break Err(err),
        };
        let repository = repository.clone();
        let span = info_span!("retrieve_metadata", %branch);
        lore_spawn!(
            tasks,
            async move {
                let metadata = branch::metadata_stacked_in_debug(repository.clone(), branch)
                    .await
                    .inspect_err(|err| warn!(?err, "Failed to retrieve branch metadata"))?;

                branch::branch_metadata(repository.clone(), branch, &metadata)
                    .await
                    .inspect_err(|err| warn!(?err, "Failed to resolve branch metadata"))
            }
            .instrument(span)
        );
    };
    if listed.is_err() {
        while tasks.join_next().await.is_some() {}
    }
    listed
        .filter_slow_down()?
        .warn_map_err(|err| Status::internal(format!("Failed to list every branch: {err}")))
}

/// Claims `name` for `default_branch`, the default branch the listing found missing, unless another
/// branch holds the name ([`branch::claim_name_unless_held`]), and logs one warning naming the
/// outcome. The repair is best effort, so it answers nothing, and a retryable failure doesn't fail
/// the listing. A name another branch holds stays with it, so each listing warns again.
fn repair_default_branch_mapping(
    repository: Arc<RepositoryContext>,
    default_branch: BranchId,
    name: &str,
) -> impl Future<Output = ()> {
    let claim = branch::claim_name_unless_held(repository, name, default_branch);
    async move {
        match claim.await {
            Ok(true) => warn!(
                %default_branch,
                %name,
                "The default branch is missing from the list. Its name maps to it."
            ),
            Ok(false) => warn!(
                %default_branch,
                %name,
                "The default branch is missing from the list. Another branch holds its name, which stays with that branch."
            ),
            Err(err) => warn!(
                %default_branch,
                %name,
                %err,
                "The default branch is missing from the list. Claiming its name failed."
            ),
        }
    }
}
