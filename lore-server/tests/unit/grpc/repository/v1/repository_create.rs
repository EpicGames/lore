// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod input_length_validation {
    use lore_revision::repository;
    use lore_server::grpc::repository::v1::repository_create::*;

    #[test]
    fn accepts_valid_input() {
        validate_create_input("my-repo", "a description", "main", "alice")
            .expect("valid input should pass");
    }

    #[test]
    fn accepts_name_at_max_length() {
        let name = "a".repeat(repository::MAX_NAME_LEN);
        validate_create_input(&name, "desc", "main", "alice")
            .expect("name at exactly MAX_NAME_LEN should pass");
    }

    #[test]
    fn rejects_oversized_repository_name() {
        let long_name = "a".repeat(repository::MAX_NAME_LEN + 1);
        let err = validate_create_input(&long_name, "desc", "main", "alice")
            .expect_err("should reject oversized name");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message()
                .contains("Repository name exceeds maximum length")
        );
    }

    #[test]
    fn rejects_oversized_description() {
        let long_desc = "a".repeat(repository::MAX_DESCRIPTION_LEN + 1);
        let err = validate_create_input("my-repo", &long_desc, "main", "alice")
            .expect_err("should reject oversized description");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("description exceeds maximum length"));
    }

    #[test]
    fn rejects_oversized_branch_name() {
        let long_branch = "a".repeat(repository::MAX_NAME_LEN + 1);
        let err = validate_create_input("my-repo", "desc", &long_branch, "alice")
            .expect_err("should reject oversized branch name");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("Branch name exceeds maximum length"));
    }

    #[test]
    fn rejects_oversized_creator() {
        let long_creator = "a".repeat(repository::MAX_NAME_LEN + 1);
        let err = validate_create_input("my-repo", "desc", "main", &long_creator)
            .expect_err("should reject oversized creator");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("Creator exceeds maximum length"));
    }
}

mod forwarded_request {
    use std::sync::Arc;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_proto::lore::repository::v1::RepositoryCreateResponse;
    use lore_revision::lore::RepositoryId;
    use lore_server::authnz::repository_registry::RepositoryRegistry;
    use lore_server::grpc::forwarded_requests::CallerContext;
    use lore_server::grpc::forwarded_requests::ForwardedRequestResult;
    use lore_server::grpc::forwarded_requests::ForwardedRequests;
    use lore_server::grpc::forwarded_requests::InternalClientError;
    use lore_server::grpc::forwarded_requests::RpcFlags;
    use lore_server::grpc::forwarded_requests::repository_service::ForwardedRepositoryServiceClient;
    use lore_server::grpc::forwarded_requests::revision_service::ForwardedRevisionServiceClient;
    use lore_server::grpc::repository::v1::repository_create::*;
    use lore_server::hooks::HookDispatcher;
    use rand::random;
    use tonic::Request;
    use tonic::Response;
    use tonic::Status;

    use crate::store::test_support::test_store_create;

    struct TestInstrumentProvider;

    impl lore_telemetry::InstrumentProvider for TestInstrumentProvider {
        fn namespace(&self) -> &'static str {
            "test"
        }
    }

    /// Single-use client that returns a pre-configured result on its one call.
    struct SingleShotClient {
        response: Arc<Mutex<Option<ForwardedRequestResult<RepositoryCreateResponse>>>>,
        sent_user_agent: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl ForwardedRepositoryServiceClient for SingleShotClient {
        async fn repository_create(
            &mut self,
            request: Request<RepositoryCreateRequest>,
        ) -> ForwardedRequestResult<RepositoryCreateResponse> {
            *self.sent_user_agent.lock().unwrap() = CallerContext::from_forwarded_request(&request)
                .expect("the forwarded request carries the caller")
                .user_agent;
            self.response
                .lock()
                .unwrap()
                .take()
                .expect("repository_create called more than once")
        }

        async fn repository_get(
            &mut self,
            _request: Request<lore_proto::lore::repository::v1::RepositoryGetRequest>,
        ) -> ForwardedRequestResult<lore_proto::lore::repository::v1::RepositoryGetResponse>
        {
            unreachable!("repository_get should not be called in repository_create tests")
        }
    }

    struct StubForwardedRequests {
        flags: RpcFlags,
        response: Arc<Mutex<Option<ForwardedRequestResult<RepositoryCreateResponse>>>>,
        sent_user_agent: Arc<Mutex<Option<String>>>,
    }

    impl StubForwardedRequests {
        fn forwarding_enabled(
            response: ForwardedRequestResult<RepositoryCreateResponse>,
        ) -> Arc<Self> {
            Arc::new(Self {
                flags: RpcFlags {
                    repository_create: true,
                    ..Default::default()
                },
                response: Arc::new(Mutex::new(Some(response))),
                sent_user_agent: Arc::default(),
            })
        }

        fn forwarding_disabled(
            response: ForwardedRequestResult<RepositoryCreateResponse>,
        ) -> Arc<Self> {
            Arc::new(Self {
                flags: RpcFlags {
                    repository_create: false,
                    ..Default::default()
                },
                response: Arc::new(Mutex::new(Some(response))),
                sent_user_agent: Arc::default(),
            })
        }
    }

    impl ForwardedRequests for StubForwardedRequests {
        fn rpc_flags(&self) -> &RpcFlags {
            &self.flags
        }

        fn forwarded_revision_service(&self) -> Box<dyn ForwardedRevisionServiceClient> {
            unreachable!(
                "forwarded_revision_service should not be called in repository_create tests"
            )
        }

        fn forwarded_repository_service(&self) -> Box<dyn ForwardedRepositoryServiceClient> {
            Box::new(SingleShotClient {
                response: Arc::clone(&self.response),
                sent_user_agent: Arc::clone(&self.sent_user_agent),
            })
        }

        fn forwarded_lock_service(
            &self,
        ) -> Box<dyn lore_server::grpc::forwarded_requests::lock_service::ForwardedLockServiceClient>
        {
            unreachable!("forwarded_lock_service should not be called in repository_create tests")
        }
    }

    fn make_request(repository_id: RepositoryId, name: &str) -> Request<RepositoryCreateRequest> {
        let id_bytes: lore_base::types::Context = repository_id.into();
        Request::new(RepositoryCreateRequest {
            id: bytes::Bytes::from(id_bytes),
            name: name.into(),
            description: String::new(),
            default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                uuid::Uuid::now_v7(),
            )),
            default_branch_name: "main".into(),
            creator: Some("alice".into()),
        })
    }

    #[tokio::test]
    async fn delegates_to_remote_and_returns_response() {
        // When the flag is enabled the other server's response is returned directly;
        // repository_create_implementation is NOT called so the local store stays empty.
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let repo_record = lore_proto::lore::model::v1::Repository {
            name: "test-repo".into(),
            ..Default::default()
        };
        let repo_response = Ok(Ok(Response::new(RepositoryCreateResponse {
            repository: Some(repo_record),
        })));
        let forwarded_requests = StubForwardedRequests::forwarding_enabled(repo_response);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let hook_dispatcher = HookDispatcher::empty();

            let response = handler(
                make_request(repository_id, "test-repo"),
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &TestInstrumentProvider,
            )
            .await
            .expect("should succeed");

            let repo = response
                .into_inner()
                .repository
                .expect("response should include Repository");
            assert_eq!(repo.name, "test-repo");
        }))
        .await;
    }

    /// The forwarding server has no hook of its own, yet passes the client's user agent on for the
    /// peer's hooks.
    #[tokio::test]
    async fn forwards_the_client_user_agent() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let forwarded_requests = StubForwardedRequests::forwarding_enabled(Ok(Ok(Response::new(
            RepositoryCreateResponse::default(),
        ))));

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let mut request = make_request(random::<RepositoryId>(), "test-repo");
            request.metadata_mut().insert(
                "user-agent",
                tonic::metadata::MetadataValue::from_static("lore-cli/1.2"),
            );

            handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(Arc::clone(&forwarded_requests) as Arc<dyn ForwardedRequests>),
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("should succeed");

            assert_eq!(
                forwarded_requests
                    .sent_user_agent
                    .lock()
                    .unwrap()
                    .as_deref(),
                Some("lore-cli/1.2")
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn error_status_returned_to_caller() {
        // An error status from the forwarded server is forwarded directly to the original caller.
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let forwarded_request_result = Ok(Err(Status::already_exists("test error forwarded")));
        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(forwarded_request_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let hook_dispatcher = HookDispatcher::empty();

            let err = handler(
                make_request(repository_id, "test-repo"),
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &TestInstrumentProvider,
            )
            .await
            .expect_err("forwarded error should propagate");

            assert_eq!(err.code(), tonic::Code::AlreadyExists);
            assert!(err.message().contains("test error forwarded"));
        }))
        .await;
    }

    #[tokio::test]
    async fn internal_client_error_maps_to_internal_status() {
        // A transport-level failure (InternalClientError) is mapped to Status::internal.
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(Err(InternalClientError::internal("oops")));

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let hook_dispatcher = HookDispatcher::empty();

            let err = handler(
                make_request(repository_id, "test-repo"),
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &TestInstrumentProvider,
            )
            .await
            .expect_err("transport error should become internal status");

            assert_eq!(err.code(), tonic::Code::Internal);
            assert!(err.message().contains("Error making forwarded request"));
        }))
        .await;
    }

    #[tokio::test]
    async fn flag_disabled_falls_through_to_local_execution() {
        // When repository_create is false the local path runs, even if a
        // ForwardedRequests is present. The stub client is not called.
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        // response is irrelevant — client must never be called
        let forwarded_result = Ok(Err(Status::internal("should not be called")));
        let forwarded_requests = StubForwardedRequests::forwarding_disabled(forwarded_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let hook_dispatcher = HookDispatcher::empty();

            let response = handler(
                make_request(repository_id, "my-repo"),
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &TestInstrumentProvider,
            )
            .await
            .expect("local execution should succeed");

            let repo = response
                .into_inner()
                .repository
                .expect("response should include Repository");
            assert_eq!(repo.name, "my-repo");
        }))
        .await;
    }

    /// With `repository_create` off, the local `RepositoryCreate` hook takes the user agent
    /// from the client's `user-agent` header.
    #[tokio::test]
    async fn a_local_hook_sees_the_client_user_agent() {
        let repository_id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        // response is irrelevant — client must never be called
        let forwarded_result = Ok(Err(Status::internal("should not be called")));
        let forwarded_requests = StubForwardedRequests::forwarding_disabled(forwarded_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let (hook_dispatcher, mut contexts) =
                crate::util::hook_recorder::context_recording_dispatcher(&[
                    lore_server::hooks::HookPoint::RepositoryCreate,
                ]);
            let mut request = make_request(repository_id, "my-repo");
            request.metadata_mut().insert(
                "user-agent",
                tonic::metadata::MetadataValue::from_static("lore-cli/1.2"),
            );

            handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &TestInstrumentProvider,
            )
            .await
            .expect("local execution should succeed");

            let ctx = crate::util::hook_recorder::next_context(&mut contexts).await;
            assert_eq!(ctx.user_agent(), Some("lore-cli/1.2"));
        }))
        .await;
    }
}

mod zero_repository_id {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository;
    use lore_revision::repository::RepositoryContext;
    use lore_server::authnz::repository_registry::RepositoryRegistry;
    use lore_server::grpc::repository::v1::repository_create::*;
    use lore_server::hooks::HookDispatcher;
    use tonic::Request;

    use crate::store::test_support::test_store_create;

    struct TestInstrumentProvider;

    impl lore_telemetry::InstrumentProvider for TestInstrumentProvider {
        fn namespace(&self) -> &'static str {
            "test"
        }
    }

    /// The all-zero id names the namespace-root partition: the create is
    /// refused and no repository metadata is stored there.
    #[tokio::test]
    async fn is_refused_and_stores_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::from_static(&[0u8; 16]),
                name: "claimed-name".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the zero id must be refused");
            assert_eq!(status.code(), tonic::Code::InvalidArgument);

            let namespace_root = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                RepositoryId::default(),
                lore_revision::state::allow_all_repositories(),
            ));
            let err = repository::metadata_hash(namespace_root)
                .await
                .expect_err("no repository metadata may be stored");
            assert!(err.is_address_not_found(), "unexpected error: {err:?}");
        }))
        .await;
    }
}

mod cancelled_request {
    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::runtime::Cancellation;
    use lore_server::authnz::repository_registry::RepositoryRegistry;
    use lore_server::grpc::repository::v1::repository_create::*;
    use lore_server::hooks::HookDispatcher;
    use lore_server::util::core_hop::with_request_cancellation;
    use rand::random;
    use tonic::Request;

    use crate::store::test_support::test_store_create;

    struct TestInstrumentProvider;

    impl lore_telemetry::InstrumentProvider for TestInstrumentProvider {
        fn namespace(&self) -> &'static str {
            "test"
        }
    }

    /// A cancelled create answers CANCELLED before it registers the name or stores the
    /// repository's metadata.
    #[tokio::test]
    async fn answers_cancelled_and_stores_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "cancelled-create".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                ..Default::default()
            });
            let cancellation = Cancellation::new();
            cancellation.cancel();
            let status = with_request_cancellation(
                cancellation,
                handler(
                    request,
                    &RepositoryRegistry::Unregistered,
                    immutable_store.clone(),
                    mutable_store.clone(),
                    &None,
                    &HookDispatcher::empty(),
                    &TestInstrumentProvider,
                ),
            )
            .await
            .expect_err("a cancelled create stops before it stores anything");
            assert_eq!(status.code(), tonic::Code::Cancelled, "{status:?}");

            let context = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                id,
                lore_revision::state::allow_all_repositories(),
            ));
            let err = repository::metadata_hash(context)
                .await
                .expect_err("no repository metadata is stored");
            assert!(err.is_address_not_found(), "unexpected error: {err:?}");
        }))
        .await;
    }
}

mod name_race {
    use lore_base::runtime::LORE_CONTEXT;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_revision::lore::RepositoryId;
    use lore_server::authnz::repository_registry::RepositoryRegistry;
    use lore_server::grpc::repository::v1::repository_create::*;
    use lore_server::hooks::HookDispatcher;
    use rand::random;
    use tonic::Request;

    use crate::store::test_support::RacedNameWriteStore;
    use crate::store::test_support::TestInstrumentProvider;
    use crate::store::test_support::bind_without_metadata;
    use crate::store::test_support::bound_id;
    use crate::store::test_support::test_store_create;

    /// Another repository binds the name after the create checked it. The create answers
    /// `ALREADY_EXISTS` and keeps that binding.
    #[tokio::test]
    async fn a_create_keeps_a_name_another_repository_bound_since_its_check() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                RacedNameWriteStore::binding(mutable_store.clone(), other),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("another repository holds the name");
            assert_eq!(status.code(), tonic::Code::AlreadyExists, "{status:?}");

            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                other
            );
        }))
        .await;
    }

    /// The name maps to a repository that has no metadata, as a delete that raced a lookup by ID
    /// can leave it. A create of the name takes it.
    #[tokio::test]
    async fn a_create_takes_a_name_bound_to_a_repository_without_metadata() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let deleted = random::<RepositoryId>();

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            bind_without_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                "the-repository",
                deleted,
            )
            .await;
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                ..Default::default()
            });
            handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the create takes the name");
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }
}

mod existing_metadata {
    use lore_base::runtime::LORE_CONTEXT;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_revision::lore::RepositoryId;
    use lore_revision::repository;
    use lore_revision::repository::RepositoryMetadata;
    use lore_server::authnz::repository_registry::RepositoryRegistry;
    use lore_server::grpc::repository::v1::repository_create::*;
    use lore_server::hooks::HookDispatcher;
    use rand::random;
    use tonic::Request;

    use crate::store::test_support::RacedNameWriteStore;
    use crate::store::test_support::TestInstrumentProvider;
    use crate::store::test_support::bind_without_metadata;
    use crate::store::test_support::bound_id;
    use crate::store::test_support::branch_absent;
    use crate::store::test_support::failing_metadata_reads;
    use crate::store::test_support::seed_metadata;
    use crate::store::test_support::server_context;
    use crate::store::test_support::test_store_create;
    use crate::store::test_support::unbound;

    /// The metadata pointer of the repository holding the id can't be read. A create of the id
    /// under another name answers `INTERNAL` before it writes anything.
    #[tokio::test]
    async fn a_create_whose_metadata_read_fails_writes_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            let stored = repository::metadata_hash(existing.clone())
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "another-name".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                failing_metadata_reads(mutable_store.clone(), id),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the metadata pointer can't be read");
            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");

            assert_eq!(
                repository::metadata_hash(existing)
                    .await
                    .expect("the metadata pointer reads"),
                stored
            );
            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert!(unbound(immutable_store, mutable_store, "another-name").await);
        }))
        .await;
    }

    /// Another create of the repository, with another creation time, stores its metadata after the
    /// create checked the id. The create keeps that metadata, binds the name and answers it.
    #[tokio::test]
    async fn a_create_racing_another_create_of_the_repository_answers_its_metadata() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = server_context(immutable_store.clone(), mutable_store.clone(), id);
            let held = repository::metadata_store(
                repository.clone(),
                RepositoryMetadata {
                    name: "the-repository".into(),
                    default_branch,
                    default_branch_name: "main".into(),
                    creator: "alice".into(),
                    created: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("the racing metadata stores");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "main".into(),
                creator: Some("bob".into()),
                ..Default::default()
            });
            let created = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                RacedNameWriteStore::pointing_metadata_at(mutable_store.clone(), [held]),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the other create made the same repository")
            .into_inner()
            .repository
            .expect("the response names the repository");
            assert_eq!(created.creator, "alice");
            assert_eq!(created.created, 1);
            assert_eq!(created.metadata, bytes::Bytes::from(held));

            assert_eq!(
                repository::metadata_hash(repository)
                    .await
                    .expect("the metadata pointer reads"),
                held
            );
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }

    /// Another create stores a metadata pointer at a blob that can't be read after the create
    /// checked the id. The create answers `INTERNAL`, keeps the pointer and binds no name.
    #[tokio::test]
    async fn a_create_racing_a_pointer_at_an_unreadable_blob_fails() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let missing = lore_storage::Hash::from_context(random::<RepositoryId>().into());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                RacedNameWriteStore::pointing_metadata_at(mutable_store.clone(), [missing]),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the stored metadata can't be read");
            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");

            let repository = server_context(immutable_store.clone(), mutable_store.clone(), id);
            assert_eq!(
                repository::metadata_hash(repository)
                    .await
                    .expect("the metadata pointer reads"),
                missing
            );
            assert!(unbound(immutable_store, mutable_store, "the-repository").await);
        }))
        .await;
    }

    /// The name in a repository's metadata maps to another repository. A create of its id under
    /// another name answers `ALREADY_EXISTS` before it writes anything.
    #[tokio::test]
    async fn a_create_of_its_id_under_another_name_whose_name_maps_elsewhere_creates_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            bind_without_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                "the-repository",
                other,
            )
            .await;
            let stored = repository::metadata_hash(existing.clone())
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "another-name".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the id belongs to an existing repository");
            assert_eq!(status.code(), tonic::Code::AlreadyExists, "{status:?}");

            assert_eq!(
                repository::metadata_hash(existing)
                    .await
                    .expect("the metadata pointer reads"),
                stored
            );
            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert!(unbound(immutable_store, mutable_store, "another-name").await);
        }))
        .await;
    }

    /// Another create of the id under another name stores its metadata after the create checked
    /// the id. The create answers `ALREADY_EXISTS`, keeps that metadata and binds no name.
    #[tokio::test]
    async fn a_create_racing_a_create_of_the_id_under_another_name_keeps_its_metadata() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = server_context(immutable_store.clone(), mutable_store.clone(), id);
            let held = repository::metadata_store(
                repository.clone(),
                RepositoryMetadata {
                    name: "the-repository".into(),
                    default_branch_name: "main".into(),
                    creator: "alice".into(),
                    created: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("the racing metadata stores");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "another-name".into(),
                default_branch_id: bytes::Bytes::from(lore_base::types::Context::from(
                    uuid::Uuid::now_v7(),
                )),
                default_branch_name: "main".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                RacedNameWriteStore::pointing_metadata_at(mutable_store.clone(), [held]),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the other create holds the id");
            assert_eq!(status.code(), tonic::Code::AlreadyExists, "{status:?}");

            assert_eq!(
                repository::metadata_hash(repository)
                    .await
                    .expect("the metadata pointer reads"),
                held
            );
            assert!(unbound(immutable_store, mutable_store, "another-name").await);
        }))
        .await;
    }

    /// The name of an existing repository has no mapping. A create of its id under its own name
    /// binds the name and answers its metadata without creating the requested default branch.
    #[tokio::test]
    async fn a_create_of_an_existing_repository_under_its_name_binds_the_name() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            let stored = repository::metadata_hash(existing)
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("bob".into()),
                ..Default::default()
            });
            let created = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the repository exists under the name")
            .into_inner()
            .repository
            .expect("the response names the repository");
            assert_eq!(created.creator, "alice");
            assert_eq!(created.metadata, bytes::Bytes::from(stored));

            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }

    /// The metadata pointer of the repository holding the id points at a blob that can't be read.
    /// A create of the id under another name answers `INTERNAL` before it writes anything.
    #[tokio::test]
    async fn a_create_of_an_id_whose_metadata_cannot_be_read_writes_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let missing = lore_storage::Hash::from_context(random::<RepositoryId>().into());
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = server_context(immutable_store.clone(), mutable_store.clone(), id);
            repository::metadata_store_hash(repository.clone(), missing)
                .await
                .expect("the metadata pointer stores");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "another-name".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the metadata can't be read");
            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");

            assert_eq!(
                repository::metadata_hash(repository)
                    .await
                    .expect("the metadata pointer reads"),
                missing
            );
            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert!(unbound(immutable_store, mutable_store, "another-name").await);
        }))
        .await;
    }

    /// The name in a repository's metadata maps to another repository that has metadata. A create
    /// of its id under that name answers `ALREADY_EXISTS` before it writes anything, and the name
    /// keeps its mapping.
    #[tokio::test]
    async fn a_create_under_its_name_bound_to_another_repository_creates_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            let holder = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                other,
                "the-repository",
            )
            .await;
            repository::bind_name_to_id(holder, "the-repository", other)
                .await
                .expect("the name binds to the other repository");
            let stored = repository::metadata_hash(existing.clone())
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            });
            let status = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("another repository holds the name");
            assert_eq!(status.code(), tonic::Code::AlreadyExists, "{status:?}");

            assert_eq!(
                repository::metadata_hash(existing)
                    .await
                    .expect("the metadata pointer reads"),
                stored
            );
            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                other
            );
        }))
        .await;
    }

    /// The name in a repository's metadata maps to an id without metadata, a stale mapping. A
    /// create of the repository's id under that name takes the name and answers its metadata
    /// without creating the requested default branch.
    #[tokio::test]
    async fn a_create_under_its_name_bound_to_an_id_without_metadata_takes_the_name() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let stale = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            bind_without_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                "the-repository",
                stale,
            )
            .await;
            let stored = repository::metadata_hash(existing)
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("bob".into()),
                ..Default::default()
            });
            let created = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the stale mapping is taken")
            .into_inner()
            .repository
            .expect("the response names the repository");
            assert_eq!(created.metadata, bytes::Bytes::from(stored));

            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }

    /// A create of an existing repository's id under its own name, which maps to the repository,
    /// answers its metadata without creating the requested default branch.
    #[tokio::test]
    async fn a_create_repeating_an_existing_repository_answers_its_metadata() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            repository::bind_name_to_id(existing.clone(), "the-repository", id)
                .await
                .expect("the name binds");
            let stored = repository::metadata_hash(existing)
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("bob".into()),
                ..Default::default()
            });
            let created = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the repository exists under the name")
            .into_inner()
            .repository
            .expect("the response names the repository");
            assert_eq!(created.metadata, bytes::Bytes::from(stored));

            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }

    /// The name in a repository's metadata maps to a repository whose metadata has another name,
    /// a stale mapping. A create of the repository's id under that name takes the name and answers
    /// its metadata.
    #[tokio::test]
    async fn a_create_under_its_name_bound_to_a_repository_of_another_name_takes_the_name() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let default_branch = lore_base::types::Context::from(uuid::Uuid::now_v7());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let existing = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "the-repository",
            )
            .await;
            seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                other,
                "elsewhere",
            )
            .await;
            bind_without_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                "the-repository",
                other,
            )
            .await;
            let stored = repository::metadata_hash(existing)
                .await
                .expect("the metadata pointer reads");
            let request = Request::new(RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(id.data()),
                name: "the-repository".into(),
                default_branch_id: bytes::Bytes::from(default_branch),
                default_branch_name: "unrelated".into(),
                creator: Some("bob".into()),
                ..Default::default()
            });
            let created = handler(
                request,
                &RepositoryRegistry::Unregistered,
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
                &HookDispatcher::empty(),
                &TestInstrumentProvider,
            )
            .await
            .expect("the stale mapping is taken")
            .into_inner()
            .repository
            .expect("the response names the repository");
            assert_eq!(created.metadata, bytes::Bytes::from(stored));

            assert!(branch_absent(mutable_store.clone(), id, default_branch).await);
            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                id
            );
        }))
        .await;
    }
}

/// A create under a name another repository holds, whose metadata fails to read.
#[tokio::test(start_paused = true)]
async fn a_create_whose_read_of_the_names_holder_fails_writes_nothing() {
    use lore_server::grpc::repository::v1::repository_create::handler;

    use crate::grpc::repository::failed_reads::Create;
    use crate::grpc::repository::failed_reads::check_create_of_a_held_name;

    check_create_of_a_held_name(|create| async move {
        handler(
            tonic::Request::new(lore_proto::lore::repository::v1::RepositoryCreateRequest {
                id: bytes::Bytes::copy_from_slice(create.id.data()),
                name: Create::NAME.into(),
                default_branch_id: bytes::Bytes::from(create.default_branch),
                default_branch_name: "main".into(),
                creator: Some("mallory".into()),
                ..Default::default()
            }),
            &lore_server::authnz::repository_registry::RepositoryRegistry::Unregistered,
            create.immutable_store,
            create.mutable_store,
            &None,
            &lore_server::hooks::HookDispatcher::empty(),
            &crate::store::test_support::TestInstrumentProvider,
        )
        .await
        .map(drop)
    })
    .await;
}
