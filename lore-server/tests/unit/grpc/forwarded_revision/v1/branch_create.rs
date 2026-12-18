// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::revision::v1::BranchCreateRequest;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_server::grpc::forwarded_requests::CallerContext;
use lore_server::grpc::forwarded_revision::v1::branch_create::*;
use lore_server::hooks::HookDispatcher;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use opentelemetry::KeyValue;
use rand::random;
use tonic::Request;

use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::test_store_create;

#[derive(Clone)]
struct TestInstrumentProvider {}

impl InstrumentProvider for TestInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "test"
    }
    fn labels(&self) -> &[KeyValue] {
        &[]
    }
}

fn make_forwarded_request(
    repository: RepositoryId,
    branch_id: BranchId,
    name: &str,
) -> Request<BranchCreateRequest> {
    CallerContext {
        repository_id: repository,
        user_id: "alice".into(),
        is_service_account: false,
        correlation_id: String::new(),
        authorization: None,
        user_agent: None,
    }
    .to_forwarded_request(BranchCreateRequest {
        id: branch_id.into(),
        name: name.into(),
        creator: Some("alice".into()),
        category: "default".into(),
        stack: vec![],
        scope: None,
    })
    .expect("CallerContext::to_forwarded_request failed in test")
}

#[tokio::test]
async fn missing_user_id_returns_internal_error() {
    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let notification_sender = Arc::new(MockNotificationSender::new());
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        // No on-behalf-of-user-id set in metadata
        let mut request = Request::new(BranchCreateRequest {
            id: BranchId::from(uuid::Uuid::now_v7()).into(),
            name: "main".into(),
            creator: Some("alice".into()),
            category: "default".into(),
            stack: vec![],
            scope: None,
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let hook_dispatcher = Arc::new(HookDispatcher::empty());
        let err = handler(
            request,
            immutable_store,
            mutable_store,
            notification_sender,
            &hook_dispatcher,
            &instrument_provider,
        )
        .await
        .expect_err("missing user id should fail");

        assert_eq!(err.code(), tonic::Code::Internal);
        assert!(err.message().contains("on-behalf-of-user-id"));
    }))
    .await;
}

// Happy and Unhappy paths that whatever the original `branch_create` implementation
// returns is forwarded on to the forwarded handler
mod base_branch_create_handler {
    use super::*;

    #[tokio::test]
    async fn create_returns_full_branch_record() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            let response = handler(
                make_forwarded_request(repository, branch_id, "main"),
                immutable_store,
                mutable_store,
                notification_sender,
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("Request failed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert_eq!(branch.name, "main");
            assert_eq!(branch.creator, "alice");
            assert_eq!(branch.category, "default");
            assert!(!branch.deleted);
            assert!(branch.created > 0);
            assert!(!branch.id.is_empty());
            assert!(!branch.metadata.is_empty());
        }))
        .await;
    }

    #[tokio::test]
    async fn duplicate_id_returns_already_exists() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            handler(
                make_forwarded_request(repository, branch_id, "main"),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("first create should succeed");

            let err = handler(
                make_forwarded_request(repository, branch_id, "main"),
                immutable_store,
                mutable_store,
                notification_sender,
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("duplicate id should fail");

            assert_eq!(err.code(), tonic::Code::AlreadyExists);
        }))
        .await;
    }
}

/// The peer's hooks see the user agent the original client sent, which the forwarding server
/// passes on, not the forwarding server's own in the request's `user-agent` header.
#[tokio::test]
async fn the_hooks_see_the_original_client_user_agent() {
    use lore_server::hooks::HookPoint;

    use crate::util::hook_recorder::context_recording_dispatcher;
    use crate::util::hook_recorder::next_context;

    let repository = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let mut notification_sender = MockNotificationSender::new();
    notification_sender
        .expect_branch_created()
        .return_once(|_, _| ());
    let notification_sender = Arc::new(notification_sender);

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let (hook_dispatcher, mut contexts) =
            context_recording_dispatcher(&[HookPoint::BranchCreate]);
        let mut request =
            make_forwarded_request(repository, BranchId::from(uuid::Uuid::now_v7()), "main");
        request.metadata_mut().insert(
            "on-behalf-of-user-agent",
            tonic::metadata::MetadataValue::from_static("lore-cli/1.2"),
        );
        request.metadata_mut().insert(
            "user-agent",
            tonic::metadata::MetadataValue::from_static("lore-server/9.9"),
        );

        handler(
            request,
            immutable_store,
            mutable_store,
            notification_sender,
            &hook_dispatcher,
            &TestInstrumentProvider {},
        )
        .await
        .expect("forwarded create should succeed");

        let ctx = next_context(&mut contexts).await;
        assert_eq!(ctx.user_agent(), Some("lore-cli/1.2"));
    }))
    .await;
}
