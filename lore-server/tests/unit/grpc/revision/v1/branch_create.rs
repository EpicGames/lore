// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod input_length_validation {
    use lore_revision::branch;
    use lore_revision::repository;
    use lore_server::grpc::revision::v1::branch_create::*;

    #[test]
    fn accepts_valid_input() {
        validate_create_input("my-branch", "feature", "alice").expect("valid input should pass");
    }

    #[test]
    fn accepts_name_at_max_length() {
        let name = "a".repeat(branch::MAX_NAME_LEN);
        validate_create_input(&name, "feature", "alice")
            .expect("name at exactly MAX_NAME_LEN should pass");
    }

    #[test]
    fn rejects_oversized_branch_name() {
        let long_name = "a".repeat(branch::MAX_NAME_LEN + 1);
        let err = validate_create_input(&long_name, "feature", "alice")
            .expect_err("should reject oversized name");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("Branch name exceeds maximum length"));
    }

    #[test]
    fn rejects_oversized_category() {
        let long_cat = "a".repeat(branch::MAX_NAME_LEN + 1);
        let err = validate_create_input("my-branch", &long_cat, "alice")
            .expect_err("should reject oversized category");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message()
                .contains("Branch category exceeds maximum length")
        );
    }

    #[test]
    fn rejects_oversized_creator() {
        let long_creator = "a".repeat(repository::MAX_NAME_LEN + 1);
        let err = validate_create_input("my-branch", "feature", &long_creator)
            .expect_err("should reject oversized creator");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("Creator exceeds maximum length"));
    }
}

use std::sync::Arc;

use lore_base::error::SlowDown;
use lore_base::runtime::LORE_CONTEXT;
use lore_proto::lore::revision::v1::BranchCreateRequest;
use lore_proto::lore::revision::v1::BranchCreateResponse;
use lore_revision::branch;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_revision::util;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::grpc::revision::v1::branch_create::*;
use lore_server::hooks::HookDispatcher;
use lore_server::hooks::HookPoint;
use lore_storage::StoreError;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use mockall::predicate::eq;
use opentelemetry::KeyValue;
use rand::random;
use tonic::Request;

use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::FAILED_READS;
use crate::store::test_support::FailingLoadStore;
use crate::store::test_support::server_context;
use crate::store::test_support::test_store_create;
use crate::store::test_support::with_blob_fault;
use crate::util::hook_recorder::Seen;
use crate::util::hook_recorder::recording_dispatcher;
use crate::util::test_support::create_test_branch;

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

mod direct_handling {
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

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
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
            let response = handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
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
    async fn create_stamps_created_in_milliseconds() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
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
            let before = util::time::timestamp();
            let response = handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("Request failed");
            let after = util::time::timestamp();

            let created = response
                .into_inner()
                .branch
                .expect("response should include Branch")
                .created;
            assert!(
                (before..=after).contains(&created),
                "created {created} outside [{before}, {after}], expected epoch milliseconds"
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn empty_name_returns_invalid_argument() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
                name: String::new(),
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
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("empty name should fail");
            assert_eq!(err.code(), tonic::Code::InvalidArgument);
        }))
        .await;
    }

    #[tokio::test]
    async fn unset_creator_falls_back_to_jwt_identity() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
                name: "main".into(),
                creator: None,
                category: "default".into(),
                stack: vec![],
                scope: None,
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
            );
            request.extensions_mut().insert(AuthorizationToken {
                user_id: "jwt-user".into(),
                ..AuthorizationToken::default()
            });

            let hook_dispatcher = Arc::new(HookDispatcher::empty());
            let response = handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("Request failed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert_eq!(branch.creator, "jwt-user");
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

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let make_request = || {
                let mut request = Request::new(BranchCreateRequest {
                    id: branch_id.into(),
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
                request
            };

            let hook_dispatcher = Arc::new(HookDispatcher::empty());
            handler(
                make_request(),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("first create should succeed");

            let err = handler(
                make_request(),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("duplicate id should fail");
            assert_eq!(err.code(), tonic::Code::AlreadyExists);
        }))
        .await;
    }

    /// A create that restores an archived branch, dropped while the restore reads the branch's
    /// metadata, as one whose deadline passes or whose client leaves is, still restores it,
    /// notifies of it and spawns its post hooks: the restore runs on in a task of its own, which
    /// notifies after the name maps to the branch.
    #[tokio::test]
    async fn a_dropped_create_restores_the_branch() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let (notify, mut notified) = tokio::sync::mpsc::unbounded_channel();
        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .with(eq(repository), eq(branch_id))
            .times(1)
            .returning(move |_, _| {
                notify
                    .send(())
                    .expect("the test waits for the notification");
            });
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            crate::util::test_support::create_test_branch(repository_context.clone(), branch_id)
                .await;
            branch::delete(repository_context.clone(), branch_id)
                .await
                .expect("the branch is archived");
            let gated = crate::util::test_support::gate_metadata_loads(
                mutable_store.clone(),
                repository,
                branch_id,
                0,
            );
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
                name: "test-name".into(),
                creator: Some("alice".into()),
                category: "default".into(),
                stack: vec![],
                scope: None,
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
            );

            let (hook_dispatcher, mut post_hooks) =
                crate::util::hook_recorder::post_recording_dispatcher(&[HookPoint::BranchCreate]);
            let authorizer = crate::util::test_support::allow_all_authorizer();
            crate::util::test_support::drop_at_gated_load(
                handler(
                    request,
                    &authorizer,
                    immutable_store.clone(),
                    gated.clone(),
                    notification_sender.clone(),
                    &None, /* no forwarded requests */
                    &hook_dispatcher,
                    &instrument_provider,
                ),
                &gated,
            )
            .await;

            crate::util::test_support::wait_for_message(
                &mut notified,
                (),
                "the dropped create notifies of the restored branch",
            )
            .await;
            crate::util::test_support::wait_for_message(
                &mut post_hooks,
                HookPoint::BranchCreate,
                "the dropped create spawns its post hooks",
            )
            .await;
            assert_eq!(
                branch::load_name_to_id_local(repository_context, "test-name")
                    .await
                    .ok(),
                Some(branch_id),
                "the dropped create restores the branch"
            );
        }))
        .await;
    }

    /// A create whose read of the branch's metadata fails in the store fails as `INTERNAL`, a
    /// server fault, rather than as the caller's invalid argument.
    #[tokio::test]
    async fn a_store_failure_fails_the_create_as_internal() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let (metadata_key, _key_type) = branch::mutable_key(
                lore_revision::repository::SALT_LORE,
                branch::METADATA,
                repository,
                branch_id,
            );
            let failing = FailingLoadStore::for_key(
                mutable_store.clone(),
                metadata_key,
                StoreError::internal("injected metadata failure"),
            );
            let mut request = Request::new(BranchCreateRequest {
                id: branch_id.into(),
                name: "test-name".into(),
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
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                failing,
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("the metadata read fails");

            assert_eq!(err.code(), tonic::Code::Internal, "got {err:?}");
        }))
        .await;
    }

    /// A create off a personal branch whose metadata fails to read answers the failure and creates
    /// no branch, as whether the parent is personal isn't known. It names the default scope, so
    /// nothing before that check reads the parent.
    ///
    /// The clock is paused, so a throttled read's back-off passes at once.
    #[tokio::test(start_paused = true)]
    async fn a_create_whose_parent_fails_to_read_creates_no_branch() {
        for (fault, code) in FAILED_READS {
            let repository = random::<RepositoryId>();
            let parent = BranchId::from(uuid::Uuid::now_v7());
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            Box::pin(LORE_CONTEXT.scope(execution, async move {
                let context =
                    server_context(immutable_store.clone(), mutable_store.clone(), repository);
                let revision = create_test_branch(context.clone(), parent).await;
                let metadata = branch::metadata_hash(context.clone(), parent)
                    .await
                    .expect("the parent has metadata");
                let mut request = create_request(repository, "off-a-personal-branch");
                request.get_mut().stack = vec![lore_proto::lore::model::v1::BranchPoint {
                    branch_id: parent.into(),
                    revision_signature: revision.into(),
                }];
                let scope = lore_revision::scope::default_scope_id(repository);
                request.get_mut().scope = Some(scope.into());

                let status = handler(
                    request,
                    &crate::util::test_support::allow_all_authorizer(),
                    with_blob_fault(&immutable_store, repository, metadata, fault).await,
                    mutable_store,
                    Arc::new(MockNotificationSender::new()),
                    &None, /* no forwarded requests */
                    &Arc::new(HookDispatcher::empty()),
                    &TestInstrumentProvider {},
                )
                .await
                .expect_err("the parent can't be read");

                assert_eq!(status.code(), code, "{fault:?}: {status:?}");
                let created = branch::load_name_to_id_local(context, "off-a-personal-branch").await;
                assert!(
                    created.as_ref().is_err_and(|err| err.is_branch_not_found()),
                    "{fault:?}: {created:?}"
                );
            }))
            .await;
        }
    }

    /// A create whose read of the branch it created is throttled answers `INTERNAL`, never the
    /// retryable `RESOURCE_EXHAUSTED`: a repeat could only find the branch there.
    ///
    /// The clock is paused, so the throttled read's back-off passes at once.
    #[tokio::test(start_paused = true)]
    async fn a_throttled_read_after_the_create_is_not_retryable() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let context =
                server_context(immutable_store.clone(), mutable_store.clone(), repository);
            let throttled = HookedImmutableStore::wrap(immutable_store, |call, _, _| {
                if call == ImmutableCall::Get {
                    return Err(StoreError::from(SlowDown));
                }
                Ok(())
            });

            let status = handler(
                create_request(repository, "created"),
                &crate::util::test_support::allow_all_authorizer(),
                throttled,
                mutable_store,
                Arc::new(notification_sender),
                &None, /* no forwarded requests */
                &Arc::new(HookDispatcher::empty()),
                &TestInstrumentProvider {},
            )
            .await
            .expect_err("the read of the created branch is throttled");

            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
            branch::load_name_to_id_local(context, "created")
                .await
                .expect("the branch is created");
        }))
        .await;
    }

    /// A create with a live branch's id and another name, whose read of the mapping of the branch's
    /// own name is throttled, answers the retryable `RESOURCE_EXHAUSTED` and renames nothing.
    #[tokio::test]
    async fn a_throttled_read_of_the_old_name_renames_nothing() {
        let repository = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            crate::util::test_support::create_test_branch(repository_context.clone(), branch_id)
                .await;
            let mapping_key = crate::util::test_support::test_branch_mapping_key();
            let mut request = create_request(repository, "renamed");
            request.get_mut().id = branch_id.into();

            let err = handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                FailingLoadStore::for_key(mutable_store, mapping_key, StoreError::from(SlowDown)),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &Arc::new(HookDispatcher::empty()),
                &instrument_provider,
            )
            .await
            .expect_err("the read of the old name is throttled");

            assert_eq!(err.code(), tonic::Code::ResourceExhausted, "got {err:?}");
            for (name, held) in [("test-name", Some(branch_id)), ("renamed", None)] {
                assert_eq!(
                    branch::load_name_to_id_local(repository_context.clone(), name)
                        .await
                        .ok(),
                    held,
                    "{name}"
                );
            }
        }))
        .await;
    }

    fn create_request(repository: RepositoryId, name: &str) -> Request<BranchCreateRequest> {
        let mut request = Request::new(BranchCreateRequest {
            id: BranchId::from(uuid::Uuid::now_v7()).into(),
            name: name.into(),
            creator: Some("alice".into()),
            category: "default".into(),
            stack: vec![],
            scope: None,
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );
        request
    }

    #[tokio::test]
    async fn pre_hook_sees_branch_name_and_service_account() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut request = create_request(repository, "release/1.0");
            request.extensions_mut().insert(AuthorizationToken {
                user_id: "ci-bot".into(),
                is_service_account: Some(true),
                ..AuthorizationToken::default()
            });

            let (hook_dispatcher, seen) = recording_dispatcher(false);
            handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("create should succeed");

            assert_eq!(
                *seen.lock(),
                vec![Seen {
                    branch_name: Some("release/1.0".into()),
                    is_service_account: Some("true".into()),
                }]
            );
        }))
        .await;
    }

    #[tokio::test]
    async fn rejected_create_creates_nothing() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let (hook_dispatcher, _seen) = recording_dispatcher(true);
            let err = handler(
                create_request(repository, "main"),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("a rejected create should fail");

            assert_eq!(err.code(), tonic::Code::PermissionDenied);
            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            assert!(
                branch::load_name_to_id_local(repository_context, "main")
                    .await
                    .is_err(),
                "a rejected create must not map the name",
            );
        }))
        .await;
    }

    /// A cancelled create answers CANCELLED before it writes the branch or notifies of it.
    #[tokio::test]
    async fn a_cancelled_create_writes_no_branch() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        // No expectation is set, so a notification fails the test.
        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let cancellation = lore_revision::runtime::Cancellation::new();
            cancellation.cancel();
            let hook_dispatcher = Arc::new(HookDispatcher::empty());
            let err = lore_server::util::core_hop::with_request_cancellation(
                cancellation,
                handler(
                    create_request(repository, "main"),
                    &crate::util::test_support::allow_all_authorizer(),
                    immutable_store.clone(),
                    mutable_store.clone(),
                    notification_sender.clone(),
                    &None, /* no forwarded requests */
                    &hook_dispatcher,
                    &instrument_provider,
                ),
            )
            .await
            .expect_err("a cancelled create stops before it writes the branch");
            assert_eq!(err.code(), tonic::Code::Cancelled, "{err:?}");

            let repository_context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository,
                allow_all_repositories(),
            ));
            let err = branch::load_name_to_id_local(repository_context, "main")
                .await
                .expect_err("a cancelled create maps no name");
            assert!(err.is_branch_not_found(), "unexpected error: {err:?}");
        }))
        .await;
    }

    #[tokio::test]
    async fn oversized_name_is_rejected_before_pre_hooks() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
            let (hook_dispatcher, seen) = recording_dispatcher(false);
            let name = "x".repeat(branch::MAX_NAME_LEN + 1);
            let err = handler(
                create_request(repository, &name),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                &None, /* no forwarded requests */
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect_err("an oversized name should fail");

            assert_eq!(err.code(), tonic::Code::InvalidArgument);
            assert!(seen.lock().is_empty());
        }))
        .await;
    }
}

mod forwarded_request {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use lore_server::grpc::forwarded_requests::CallerContext;
    use lore_server::grpc::forwarded_requests::ForwardedRequestResult;
    use lore_server::grpc::forwarded_requests::ForwardedRequests;
    use lore_server::grpc::forwarded_requests::InternalClientError;
    use lore_server::grpc::forwarded_requests::RpcFlags;
    use lore_server::grpc::forwarded_requests::revision_service::ForwardedRevisionServiceClient;
    use tonic::Response;
    use tonic::Status;

    use super::*;

    /// Single-use client that returns a pre-configured result on its one call.
    struct SingleShotClient {
        response: Arc<Mutex<Option<ForwardedRequestResult<BranchCreateResponse>>>>,
        sent_user_agent: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl ForwardedRevisionServiceClient for SingleShotClient {
        async fn branch_create(
            &mut self,
            request: Request<BranchCreateRequest>,
        ) -> ForwardedRequestResult<BranchCreateResponse> {
            *self.sent_user_agent.lock().unwrap() = CallerContext::from_forwarded_request(&request)
                .expect("the forwarded request carries the caller")
                .user_agent;
            self.response
                .lock()
                .unwrap()
                .take()
                .expect("branch_create called more than once")
        }

        async fn branch_delete(
            &mut self,
            _request: Request<lore_proto::lore::revision::v1::BranchDeleteRequest>,
        ) -> ForwardedRequestResult<lore_proto::lore::revision::v1::BranchDeleteResponse> {
            unreachable!("branch_delete should not be called in branch_create tests")
        }

        async fn branch_get(
            &mut self,
            _request: Request<lore_proto::lore::revision::v1::BranchGetRequest>,
        ) -> ForwardedRequestResult<lore_proto::lore::revision::v1::BranchGetResponse> {
            unreachable!("branch_get should not be called in branch_create tests")
        }

        async fn branch_list(
            &mut self,
            _request: Request<lore_proto::lore::revision::v1::BranchListRequest>,
        ) -> ForwardedRequestResult<lore_server::grpc::revision::v1::branch_list::BranchListStream>
        {
            unreachable!("branch_list should not be called in branch_create tests")
        }
    }

    struct StubForwardedRequests {
        flags: RpcFlags,
        response: Arc<Mutex<Option<ForwardedRequestResult<BranchCreateResponse>>>>,
        sent_user_agent: Arc<Mutex<Option<String>>>,
    }

    impl StubForwardedRequests {
        fn forwarding_enabled(response: ForwardedRequestResult<BranchCreateResponse>) -> Arc<Self> {
            Arc::new(Self {
                flags: RpcFlags {
                    revision_branch_create: true,
                    ..Default::default()
                },
                response: Arc::new(Mutex::new(Some(response))),
                sent_user_agent: Arc::default(),
            })
        }

        fn forwarding_disabled(
            response: ForwardedRequestResult<BranchCreateResponse>,
        ) -> Arc<Self> {
            Arc::new(Self {
                flags: RpcFlags {
                    revision_branch_create: false,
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
            Box::new(SingleShotClient {
                response: Arc::clone(&self.response),
                sent_user_agent: Arc::clone(&self.sent_user_agent),
            })
        }

        fn forwarded_repository_service(
            &self,
        ) -> Box<dyn lore_server::grpc::forwarded_requests::repository_service::ForwardedRepositoryServiceClient>
{
            unreachable!("forwarded_repository_service should not be called in branch_create tests")
        }

        fn forwarded_lock_service(
            &self,
        ) -> Box<dyn lore_server::grpc::forwarded_requests::lock_service::ForwardedLockServiceClient>
        {
            unreachable!("forwarded_lock_service should not be called in branch_create tests")
        }
    }

    fn make_request(repository: RepositoryId, branch_id: BranchId) -> Request<BranchCreateRequest> {
        let mut request = Request::new(BranchCreateRequest {
            id: branch_id.into(),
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
        request
    }

    #[tokio::test]
    async fn delegates_to_remote_and_returns_response() {
        // When the flag is enabled the other server's response is returned directly;
        // branch_create_implementation is NOT called so the local store stays empty.
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let notification_sender = Arc::new(MockNotificationSender::new()); // no branch_created expected
        let instrument_provider = TestInstrumentProvider {};

        let branch_request = lore_proto::lore::model::v1::Branch {
            name: "main".into(),
            creator: "alice".into(),
            category: "default".into(),
            ..Default::default()
        };
        let branch_response = Ok(Ok(Response::new(BranchCreateResponse {
            branch: Some(branch_request),
        })));
        let forwarded_requests = StubForwardedRequests::forwarding_enabled(branch_response);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            let response = handler(
                make_request(repository, branch_id),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                notification_sender,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("should succeed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert_eq!(branch.name, "main");
            assert_eq!(branch.creator, "alice");
        }))
        .await;
    }

    /// The forwarding server has no hook of its own, yet passes the client's user agent on for the
    /// peer's hooks.
    #[tokio::test]
    async fn forwards_the_client_user_agent() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let forwarded_requests = StubForwardedRequests::forwarding_enabled(Ok(Ok(Response::new(
            BranchCreateResponse::default(),
        ))));

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let mut request = make_request(repository, BranchId::from(uuid::Uuid::now_v7()));
            request.metadata_mut().insert(
                "user-agent",
                tonic::metadata::MetadataValue::from_static("lore-cli/1.2"),
            );

            handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                Arc::new(MockNotificationSender::new()),
                &Some(Arc::clone(&forwarded_requests) as Arc<dyn ForwardedRequests>),
                &Arc::new(HookDispatcher::empty()),
                &TestInstrumentProvider {},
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
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        let forwarded_request_result = Ok(Err(Status::already_exists("test error forwarded")));
        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(forwarded_request_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            let err = handler(
                make_request(repository, branch_id),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                notification_sender,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &instrument_provider,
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
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let notification_sender = Arc::new(MockNotificationSender::new());
        let instrument_provider = TestInstrumentProvider {};

        let forwarded_requests =
            StubForwardedRequests::forwarding_enabled(Err(InternalClientError::internal("oops")));

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            let err = handler(
                make_request(repository, branch_id),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                notification_sender,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &instrument_provider,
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
        // When revision_branch_create is false the local path runs, even if a
        // ForwardedRequests is present. The stub client is not called.
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        // response is irrelevant — client must never be called
        let forwarded_result = Ok(Err(Status::internal("should not be called")));
        let forwarded_requests = StubForwardedRequests::forwarding_disabled(forwarded_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let hook_dispatcher = Arc::new(HookDispatcher::empty());

            let response = handler(
                make_request(repository, branch_id),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                notification_sender,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("local execution should succeed");

            let branch = response
                .into_inner()
                .branch
                .expect("response should include Branch");
            assert_eq!(branch.name, "main");
        }))
        .await;
    }

    /// With `revision_branch_create` off, the local `BranchCreate` hook takes the user agent
    /// from the client's `user-agent` header.
    #[tokio::test]
    async fn a_local_hook_sees_the_client_user_agent() {
        let repository = random::<RepositoryId>();
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");
        let mut notification_sender = MockNotificationSender::new();
        notification_sender
            .expect_branch_created()
            .return_once(|_, _| ());
        let notification_sender = Arc::new(notification_sender);
        let instrument_provider = TestInstrumentProvider {};

        // response is irrelevant — client must never be called
        let forwarded_result = Ok(Err(Status::internal("should not be called")));
        let forwarded_requests = StubForwardedRequests::forwarding_disabled(forwarded_result);

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let (hook_dispatcher, mut contexts) =
                crate::util::hook_recorder::context_recording_dispatcher(&[
                    lore_server::hooks::HookPoint::BranchCreate,
                ]);
            let mut request = make_request(repository, branch_id);
            request.metadata_mut().insert(
                "user-agent",
                tonic::metadata::MetadataValue::from_static("lore-cli/1.2"),
            );

            handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
                notification_sender,
                &Some(forwarded_requests as Arc<dyn ForwardedRequests>),
                &hook_dispatcher,
                &instrument_provider,
            )
            .await
            .expect("local execution should succeed");

            let ctx = crate::util::hook_recorder::next_context(&mut contexts).await;
            assert_eq!(ctx.user_agent(), Some("lore-cli/1.2"));
        }))
        .await;
    }
}
