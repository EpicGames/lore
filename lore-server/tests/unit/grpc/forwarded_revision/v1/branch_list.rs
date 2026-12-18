// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::revision::v1::BranchListRequest;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::forwarded_requests::CallerContext;
use lore_server::grpc::forwarded_revision::v1::branch_list::*;
use lore_server::grpc::revision::v1::branch_list::BranchListStream;
use lore_server::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_CONCURRENCY;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;

use crate::grpc::revision::v1::branch_list::unshared_reads;
use crate::store::test_support::test_store_create;

fn make_forwarded_request(repository: RepositoryId) -> Request<BranchListRequest> {
    CallerContext {
        repository_id: repository,
        user_id: "lily".into(),
        is_service_account: false,
        correlation_id: String::new(),
        authorization: None,
        user_agent: None,
    }
    .to_forwarded_request(BranchListRequest {
        creator: None,
        include_deleted: false,
    })
    .expect("CallerContext::to_forwarded_request failed in test")
}

#[tokio::test]
async fn missing_user_id_returns_internal_error() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        // No on-behalf-of-user-id in metadata
        let mut request = Request::new(BranchListRequest {
            creator: None,
            include_deleted: false,
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let err = handler(
            request,
            immutable_store,
            mutable_store,
            DEFAULT_BRANCH_LIST_CONCURRENCY,
            &unshared_reads(),
        )
        .await
        .map(|_| ())
        .expect_err("missing user id should fail");

        assert_eq!(err.code(), tonic::Code::Internal);
        assert!(err.message().contains("on-behalf-of-user-id"));
    }))
    .await;
}

// Happy and unhappy paths verify that whatever the underlying
// `branch_list_implementation` returns is forwarded on correctly.
mod base_branch_list_handler {
    use super::*;
    use crate::grpc::revision::v1::branch_list::create_root_branch;
    use crate::grpc::revision::v1::branch_list::shared_reads;

    async fn collect(response: Response<BranchListStream>) -> Vec<String> {
        response
            .into_inner()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|r| r.expect("stream item ok"))
            .map(|item| item.branch.unwrap().name)
            .collect()
    }

    #[tokio::test]
    async fn list_returns_branches() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            create_root_branch(&repository_context, "main", "lily").await;
            create_root_branch(&repository_context, "feature", "james").await;

            let response = handler(
                make_forwarded_request(repository),
                immutable_store,
                mutable_store,
                DEFAULT_BRANCH_LIST_CONCURRENCY,
                &unshared_reads(),
            )
            .await
            .expect("Request failed");

            let names = collect(response).await;
            assert_eq!(names.len(), 2);
            assert!(names.contains(&"main".to_string()));
            assert!(names.contains(&"feature".to_string()));
        }))
        .await;
    }

    /// A forwarded call and a direct call on the server that executes them share one read.
    #[tokio::test]
    async fn forwarded_and_direct_calls_share_one_read() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            create_root_branch(&repository_context, "main", "lily").await;
            let recording = crate::store::test_support::RecordingReadStore::new(mutable_store);
            let reads = shared_reads(std::time::Duration::from_secs(3600));

            let forwarded = handler(
                make_forwarded_request(repository),
                immutable_store.clone(),
                recording.clone(),
                DEFAULT_BRANCH_LIST_CONCURRENCY,
                &reads,
            )
            .await
            .expect("Request failed");
            assert_eq!(collect(forwarded).await, ["main"]);
            let mut direct_request = Request::new(BranchListRequest {
                creator: None,
                include_deleted: false,
            });
            direct_request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
            );
            let direct = lore_server::grpc::revision::v1::branch_list::handler(
                direct_request,
                immutable_store,
                recording.clone(),
                &None, /* no forwarded requests */
                DEFAULT_BRANCH_LIST_CONCURRENCY,
                &reads,
            )
            .await
            .expect("Request failed");
            assert_eq!(collect(direct).await, ["main"]);

            assert_eq!(
                recording.take_listed().len(),
                3,
                "one read of each key type"
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn empty_repository_yields_empty_stream() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let response = handler(
                make_forwarded_request(repository),
                immutable_store,
                mutable_store,
                DEFAULT_BRANCH_LIST_CONCURRENCY,
                &unshared_reads(),
            )
            .await
            .expect("Request failed");

            let names = collect(response).await;
            assert!(names.is_empty());
        }))
        .await;
    }
}
