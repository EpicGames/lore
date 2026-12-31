// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::repository::v1::RepositoryGetRequest;
use lore_proto::lore::repository::v1::RepositoryGetResponse;
use lore_proto::lore::repository::v1::repository_get_request::Query;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::forwarded_requests::ForwardedRequests;
use tonic::Request;
use tonic::Response;
use tonic::Status;
mod forwarded_request {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use lore_proto::lore::repository::v1::RepositoryCreateRequest;
    use lore_proto::lore::repository::v1::RepositoryCreateResponse;
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::grpc::forwarded_requests::ForwardedRequestResult;
    use lore_server::grpc::forwarded_requests::InternalClientError;
    use lore_server::grpc::forwarded_requests::RpcFlags;
    use lore_server::grpc::forwarded_requests::repository_service::ForwardedRepositoryServiceClient;
    use lore_server::grpc::forwarded_requests::revision_service::ForwardedRevisionServiceClient;
    use lore_server::grpc::repository::v1::repository_get::*;
    use rand::random;

    use super::*;
    use crate::authnz::repository_authorizer::RefusingAuthorizer;
    use crate::store::test_support::test_store_create;

    /// Single-use client that returns a pre-configured result on its one call.
    struct SingleShotClient {
        response: Arc<Mutex<Option<ForwardedRequestResult<RepositoryGetResponse>>>>,
    }

    #[async_trait]
    impl ForwardedRepositoryServiceClient for SingleShotClient {
        async fn repository_create(
            &mut self,
            _request: Request<RepositoryCreateRequest>,
        ) -> ForwardedRequestResult<RepositoryCreateResponse> {
            unreachable!("repository_create should not be called in repository_get tests")
        }

        async fn repository_get(
            &mut self,
            _request: Request<RepositoryGetRequest>,
        ) -> ForwardedRequestResult<RepositoryGetResponse> {
            self.response
                .lock()
                .unwrap()
                .take()
                .expect("repository_get called more than once")
        }
    }

    struct StubForwardedRequests {
        flags: RpcFlags,
        response: Arc<Mutex<Option<ForwardedRequestResult<RepositoryGetResponse>>>>,
    }

    impl StubForwardedRequests {
        fn new(
            repository_get: bool,
            response: ForwardedRequestResult<RepositoryGetResponse>,
        ) -> Arc<Self> {
            Arc::new(Self {
                flags: RpcFlags {
                    repository_get,
                    ..Default::default()
                },
                response: Arc::new(Mutex::new(Some(response))),
            })
        }

        fn forwarding_enabled(
            response: ForwardedRequestResult<RepositoryGetResponse>,
        ) -> Arc<Self> {
            Self::new(true, response)
        }

        fn forwarding_disabled(
            response: ForwardedRequestResult<RepositoryGetResponse>,
        ) -> Arc<Self> {
            Self::new(false, response)
        }
    }

    impl ForwardedRequests for StubForwardedRequests {
        fn rpc_flags(&self) -> &RpcFlags {
            &self.flags
        }

        fn forwarded_revision_service(&self) -> Box<dyn ForwardedRevisionServiceClient> {
            unreachable!("forwarded_revision_service should not be called in repository_get tests")
        }

        fn forwarded_repository_service(&self) -> Box<dyn ForwardedRepositoryServiceClient> {
            Box::new(SingleShotClient {
                response: Arc::clone(&self.response),
            })
        }

        fn forwarded_lock_service(
            &self,
        ) -> Box<dyn lore_server::grpc::forwarded_requests::lock_service::ForwardedLockServiceClient>
        {
            unreachable!("forwarded_lock_service should not be called in repository_get tests")
        }
    }

    fn make_request(name: &str) -> Request<RepositoryGetRequest> {
        Request::new(RepositoryGetRequest {
            query: Some(Query::Name(name.into())),
        })
    }

    /// Writes the metadata blob, its pointer and the name → id mapping so a
    /// local lookup of `name` resolves.
    async fn seed_repository(
        immutable_store: Arc<dyn lore_storage::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::MutableStore>,
        id: RepositoryId,
        name: &str,
    ) {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store,
            mutable_store,
            id,
            allow_all_repositories(),
        ));
        let metadata_hash = repository::metadata_store(
            repository.clone(),
            RepositoryMetadata {
                name: name.to_string(),
                creator: "alice".into(),
                ..Default::default()
            },
        )
        .await
        .expect("Failed to store repository metadata");
        repository::metadata_store_hash(repository.clone(), metadata_hash)
            .await
            .expect("Failed to store repository metadata hash");
        repository::store_name_to_id(repository, name, id)
            .await
            .expect("Failed to store repository name to id mapping");
    }

    #[tokio::test]
    async fn delegates_to_remote_and_returns_response() {
        // When the flag is enabled the other server's response is returned directly;
        // repository_get_implementation is NOT called so the local store is not read.
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let repo_record = lore_proto::lore::model::v1::Repository {
            name: "test-repo".into(),
            ..Default::default()
        };
        let repo_response = Ok(Ok(Response::new(RepositoryGetResponse {
            repository: Some(repo_record),
        })));
        let forwarded_requests = StubForwardedRequests::forwarding_enabled(repo_response);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let response = handler(
                make_request("test-repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
            )
            .await
            .expect("should succeed");

            let repository = response
                .into_inner()
                .repository
                .expect("response should include Repository");
            assert_eq!(repository.name, "test-repo");
        }))
        .await;
    }

    #[tokio::test]
    async fn error_status_returned_to_caller() {
        // An error status from the forwarded server is forwarded directly to the original caller.
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let forwarded_request_result = Ok(Err(Status::not_found("test error forwarded")));
        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(forwarded_request_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let err = handler(
                make_request("test-repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
            )
            .await
            .expect_err("forwarded error should propagate");

            assert_eq!(err.code(), tonic::Code::NotFound);
            assert!(err.message().contains("test error forwarded"));
        }))
        .await;
    }

    #[tokio::test]
    async fn internal_client_error_maps_to_internal_status() {
        // A transport-level failure (InternalClientError) is mapped to Status::internal.
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(Err(InternalClientError::internal("oops")));

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let err = handler(
                make_request("test-repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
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
        // When repository_get is false the local path runs, even if a
        // ForwardedRequests is present. The stub client is not called.
        let id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        // response is irrelevant — client must never be called
        let forwarded_result = Ok(Err(Status::internal("should not be called")));
        let forwarded_requests = StubForwardedRequests::forwarding_disabled(forwarded_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            seed_repository(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "my-repo",
            )
            .await;

            let response = handler(
                make_request("my-repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store,
                mutable_store,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
            )
            .await
            .expect("local execution should succeed");

            let repository = response
                .into_inner()
                .repository
                .expect("response should include Repository");
            assert_eq!(repository.name, "my-repo");
            assert_eq!(repository.id, bytes::Bytes::from(id));
        }))
        .await;
    }

    /// The status a local get of an existing repository answers when every
    /// authorization check ends in `refusal`.
    async fn get_existing_refused_with(refusal: Status) -> Status {
        let id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            seed_repository(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "my-repo",
            )
            .await;

            handler(
                make_request("my-repo"),
                Arc::new(RefusingAuthorizer(refusal)),
                immutable_store,
                mutable_store,
                &None,
            )
            .await
            .expect_err("a refused get must fail")
        }))
        .await
    }

    /// Denial answers `RepositoryNotFound`, not `permission_denied`: a
    /// distinct status would let an unauthorized caller distinguish a
    /// partition that exists from one that does not.
    #[tokio::test]
    async fn denied_get_answers_not_found_for_an_existing_repository() {
        for denial in [
            Status::permission_denied("denied"),
            Status::unauthenticated("token refused"),
        ] {
            let err = get_existing_refused_with(denial).await;
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
        }
    }

    /// A check that could not be made answers its failure rather than telling
    /// the client the repository does not exist: `RESOURCE_EXHAUSTED`, which
    /// the client retries, for an auth service that is down or rate limiting,
    /// and `INTERNAL` otherwise, which doesn't repeat what the auth service
    /// said of the repository.
    #[tokio::test]
    async fn failed_authorization_check_answers_its_failure() {
        for (failure, code) in [
            (
                Status::resource_exhausted("auth service rate limited"),
                tonic::Code::ResourceExhausted,
            ),
            (
                Status::internal("said of the repository"),
                tonic::Code::Internal,
            ),
        ] {
            let err = get_existing_refused_with(failure).await;
            assert_eq!(err.code(), code, "{err:?}");
            assert!(!err.message().contains("said of the repository"));
        }
    }
}

/// The repairs a lookup makes to the name mapping keep a mapping another repository wrote since
/// the lookup read it.
mod name_repairs {
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::grpc::repository::v1::repository_get::*;
    use rand::random;

    use super::*;
    use crate::store::test_support::RacedNameWriteStore;
    use crate::store::test_support::bind_without_metadata;
    use crate::store::test_support::bound_id;
    use crate::store::test_support::seed_metadata;
    use crate::store::test_support::test_store_create;
    use crate::store::test_support::unbound;

    fn get_by_id(id: RepositoryId) -> Request<RepositoryGetRequest> {
        Request::new(RepositoryGetRequest {
            query: Some(Query::Id(bytes::Bytes::copy_from_slice(id.data()))),
        })
    }

    fn get_by_name(name: &str) -> Request<RepositoryGetRequest> {
        Request::new(RepositoryGetRequest {
            query: Some(Query::Name(name.into())),
        })
    }

    /// Another repository binds the name in the metadata before the lookup by ID writes the
    /// missing mapping. The lookup keeps that binding and answers `NOT_FOUND`.
    #[tokio::test]
    async fn a_lookup_by_id_keeps_a_name_another_repository_bound_since() {
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            seed_metadata(immutable_store.clone(), mutable_store.clone(), id, "repo").await;
            let err = handler(
                get_by_id(id),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                RacedNameWriteStore::binding(mutable_store.clone(), other),
                &None,
            )
            .await
            .expect_err("the name maps to another repository");
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
            assert_eq!(
                bound_id(immutable_store, mutable_store, "repo").await,
                other
            );
        }))
        .await;
    }

    /// Another repository binds the name before the lookup by name removes the mapping it found
    /// stale. The lookup keeps that binding.
    #[tokio::test]
    async fn a_lookup_by_name_keeps_a_mapping_that_changed_since() {
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "renamed",
            )
            .await;
            repository::store_name_to_id(repository.clone(), "repo", id)
                .await
                .expect("Failed to store the stale mapping");
            let err = handler(
                get_by_name("repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                RacedNameWriteStore::binding(mutable_store.clone(), other),
                &None,
            )
            .await
            .expect_err("the mapping is stale");
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
            assert_eq!(
                bound_id(immutable_store, mutable_store, "repo").await,
                other
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn a_lookup_by_id_binds_a_missing_name() {
        let id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            seed_metadata(immutable_store.clone(), mutable_store.clone(), id, "repo").await;
            handler(
                get_by_id(id),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
            )
            .await
            .expect("the lookup by ID resolves");
            assert_eq!(bound_id(immutable_store, mutable_store, "repo").await, id);
        }))
        .await;
    }

    #[tokio::test]
    async fn a_lookup_by_name_removes_a_stale_mapping() {
        let id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = seed_metadata(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                "renamed",
            )
            .await;
            repository::store_name_to_id(repository, "repo", id)
                .await
                .expect("Failed to store the stale mapping");
            let err = handler(
                get_by_name("repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
            )
            .await
            .expect_err("the mapping is stale");
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
            assert!(unbound(immutable_store, mutable_store, "repo").await);
        }))
        .await;
    }

    /// A lookup by name finds the name mapped to a repository that has no metadata, as a delete
    /// that raced a lookup by ID can leave it. The lookup removes the mapping.
    #[tokio::test]
    async fn a_lookup_by_name_removes_a_mapping_to_a_repository_without_metadata() {
        let id = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            bind_without_metadata(immutable_store.clone(), mutable_store.clone(), "repo", id).await;
            let err = handler(
                get_by_name("repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                mutable_store.clone(),
                &None,
            )
            .await
            .expect_err("the repository has no metadata");
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
            assert!(unbound(immutable_store, mutable_store, "repo").await);
        }))
        .await;
    }

    /// A lookup by name finds the name mapped to a repository that has no metadata, and another
    /// repository binds the name before the lookup removes the mapping. The lookup keeps that
    /// binding.
    #[tokio::test]
    async fn a_lookup_by_name_keeps_a_mapping_to_a_repository_without_metadata_that_changed_since()
    {
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            bind_without_metadata(immutable_store.clone(), mutable_store.clone(), "repo", id).await;
            let err = handler(
                get_by_name("repo"),
                Arc::new(AllowAllRepositoryAuthorizer),
                immutable_store.clone(),
                RacedNameWriteStore::binding(mutable_store.clone(), other),
                &None,
            )
            .await
            .expect_err("the repository has no metadata");
            assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
            assert_eq!(
                bound_id(immutable_store, mutable_store, "repo").await,
                other
            );
        }))
        .await;
    }
}
