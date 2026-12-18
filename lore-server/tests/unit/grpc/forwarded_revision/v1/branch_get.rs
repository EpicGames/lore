// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_proto::lore::revision::v1::BranchGetRequest;
use lore_proto::lore::revision::v1::branch_get_request::Query as BranchGetQuery;
use lore_revision::branch;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::forwarded_requests::CallerContext;
use lore_server::grpc::forwarded_revision::v1::branch_get::*;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::branch_push;
use lore_server::grpc::handlers::branch_push::PushHandler;
use lore_server::grpc::handlers::branch_push::PushReport;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tonic::Request;

use crate::store::test_support::test_store_create;

async fn create_test_branch(repository_context: Arc<RepositoryContext>, branch: BranchId) -> Hash {
    let write_token = get_write_token();
    let main = lore_revision::branch::create(
        repository_context.clone(),
        &write_token,
        BranchId::from(uuid::Uuid::now_v7()),
        branch::DEFAULT_DEFAULT_NAME,
        branch::default_category(),
        "test-creator",
        1,
        vec![],
        false,
        false,
    )
    .await
    .expect("Could not create main branch");

    let state = lore_revision::state::State::new();
    state.set_parent_self(Hash::default());
    state.set_revision_number(1);
    let state_hash = state
        .serialize(repository_context.clone(), &write_token)
        .await
        .expect("Failed to serialize state");

    let latest = branch_push::push(
        repository_context.clone(),
        None,
        main,
        state_hash,
        crate::util::test_support::PUSH_ANY,
        true,
        false,
        DEFAULT_HISTORY_STEP_SIZE,
        lore_server::grpc::server::RevisionListAcceleration::default(),
        &mut PushReport::new(
            PushHandler::Legacy,
            Default::default(),
            branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        ),
    )
    .await
    .expect("Failed to push latest revision")
    .revision;

    lore_revision::branch::create(
        repository_context.clone(),
        &write_token,
        branch,
        "test-name",
        branch::personal_category(),
        "BranchCreator",
        12345,
        vec![BranchPoint {
            branch: main,
            revision: latest,
        }],
        false,
        false,
    )
    .await
    .expect("Could not create test branch");

    latest
}

fn make_forwarded_request(
    repository: RepositoryId,
    query: BranchGetQuery,
) -> Request<BranchGetRequest> {
    CallerContext {
        repository_id: repository,
        user_id: "alice".into(),
        is_service_account: false,
        correlation_id: String::new(),
        authorization: None,
        user_agent: None,
    }
    .to_forwarded_request(BranchGetRequest { query: Some(query) })
    .expect("CallerContext::to_forwarded_request failed in test")
}

#[tokio::test]
async fn missing_user_id_returns_internal_error() {
    let repository = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        // No on-behalf-of-user-id in metadata
        let mut request = Request::new(BranchGetRequest {
            query: Some(BranchGetQuery::Id(branch_id.into())),
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let err = handler(request, immutable_store, mutable_store)
            .await
            .expect_err("missing user id should fail");

        assert_eq!(err.code(), tonic::Code::Internal);
        assert!(err.message().contains("on-behalf-of-user-id"));
    }))
    .await;
}

// Happy and unhappy paths verify that whatever the underlying
// `branch_get_implementation` returns is forwarded on correctly.
mod base_branch_get_handler {
    use super::*;

    #[tokio::test]
    async fn get_by_id_returns_branch_record() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let latest = create_test_branch(repository_context, branch_id).await;

            let response = handler(
                make_forwarded_request(repository, BranchGetQuery::Id(branch_id.into())),
                immutable_store,
                mutable_store,
            )
            .await
            .expect("Request failed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert!(!branch.deleted);
            assert_eq!(branch.name, "test-name");
            assert_eq!(branch.creator, "BranchCreator");
            assert_eq!(branch.latest, bytes::Bytes::from(latest));
        }))
        .await;
    }

    #[tokio::test]
    async fn get_by_name_returns_branch_record() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            create_test_branch(repository_context, branch_id).await;

            let response = handler(
                make_forwarded_request(repository, BranchGetQuery::Name("test-name".into())),
                immutable_store,
                mutable_store,
            )
            .await
            .expect("Request failed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert!(!branch.deleted);
            assert_eq!(branch.name, "test-name");
        }))
        .await;
    }

    #[tokio::test]
    async fn get_unknown_id_returns_not_found() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let err = handler(
                make_forwarded_request(repository, BranchGetQuery::Id(branch_id.into())),
                immutable_store,
                mutable_store,
            )
            .await
            .expect_err("unknown id should fail");
            assert_eq!(err.code(), tonic::Code::NotFound);
        }))
        .await;
    }
}
