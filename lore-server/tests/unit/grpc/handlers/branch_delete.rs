// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::error::SlowDown;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_proto::BranchDeleteRequest;
use lore_revision::branch;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::branch::protect;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::branch_delete::*;
use lore_server::grpc::handlers::branch_push;
use lore_server::grpc::handlers::branch_push::PushHandler;
use lore_server::grpc::handlers::branch_push::PushReport;
use lore_server::hooks::HookDispatcher;
use lore_server::hooks::HookPoint;
use lore_storage::StoreError;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use mockall::predicate::eq;
use opentelemetry::KeyValue;
use rand::random;
use tonic::Request;

use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::FAILED_READS;
use crate::store::test_support::FailingLoadStore;
use crate::store::test_support::seed_metadata;
use crate::store::test_support::server_context;
use crate::store::test_support::test_store_create;
use crate::store::test_support::with_blob_fault;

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

async fn create_test_branch(repository_context: Arc<RepositoryContext>, branch: BranchId) {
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

    // create a revision in main to branch from
    let state = state::State::new();
    state.set_parent_self(Hash::default());
    state.set_revision_number(1);
    let state_hash = state
        .serialize(repository_context.clone(), &write_token)
        .await
        .expect("Failed to serialize state");

    let head = branch_push::push(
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
    .expect("Failed to push head revision")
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
            revision: head,
        }],
        false,
        false,
    )
    .await
    .expect("Could not create test branch");
}

#[tokio::test]
async fn sends_delete_notification_for_deleted_branch() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    let mut notification_sender = MockNotificationSender::new();
    notification_sender
        .expect_branch_deleted()
        .with(eq(repository), eq(branch))
        .return_once(|_, _| ());
    let notification_sender = Arc::new(notification_sender);
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));

        create_test_branch(repository_context.clone(), branch).await;

        let mut request = Request::new(BranchDeleteRequest {
            branch: branch.into(),
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let hook_dispatcher = Arc::new(HookDispatcher::empty());
        handler(
            request,
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store.clone(),
            mutable_store.clone(),
            notification_sender.clone(),
            None,
            &hook_dispatcher,
            &instrument_provider,
        )
        .await
        .expect("Request failed");
    }))
    .await;
}

#[tokio::test]
async fn no_delete_notification_for_branch_not_exists() {
    let repository = random::<RepositoryId>();

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    // no notifications sent, so no expectations required
    let notification_sender = Arc::new(MockNotificationSender::new());
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut request = Request::new(BranchDeleteRequest {
            branch: BranchId::from(uuid::Uuid::now_v7()).into(),
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let hook_dispatcher = Arc::new(HookDispatcher::empty());
        handler(
            request,
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store.clone(),
            mutable_store.clone(),
            notification_sender.clone(),
            None,
            &hook_dispatcher,
            &instrument_provider,
        )
        .await
        .expect("Request failed");
    }))
    .await;
}

#[tokio::test]
async fn no_delete_notification_for_branch_delete_errors() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    // no notifications sent, so no expectations required
    let notification_sender = Arc::new(MockNotificationSender::new());
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));

        create_test_branch(repository_context.clone(), branch).await;
        // protecting the branch will prevent it from deletion
        protect(repository_context.clone(), branch)
            .await
            .expect("should protect");

        let mut request = Request::new(BranchDeleteRequest {
            branch: branch.into(),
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
            None,
            &hook_dispatcher,
            &instrument_provider,
        )
        .await
        .unwrap_err();

        assert_eq!(response.code(), tonic::Code::FailedPrecondition);
    }))
    .await;
}

#[tokio::test]
async fn a_cancelled_request_leaves_the_branch_and_sends_no_notification() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    // No expectation is set, so a notification fails the test.
    let notification_sender = Arc::new(MockNotificationSender::new());
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            lore_revision::state::allow_all_repositories(),
        ));

        create_test_branch(repository_context.clone(), branch).await;

        let mut request = Request::new(BranchDeleteRequest {
            branch: branch.into(),
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let cancellation = lore_revision::runtime::Cancellation::new();
        cancellation.cancel();
        let hook_dispatcher = Arc::new(HookDispatcher::empty());
        let status = lore_server::util::core_hop::with_request_cancellation(
            cancellation,
            handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                mutable_store.clone(),
                notification_sender.clone(),
                None,
                &hook_dispatcher,
                &instrument_provider,
            ),
        )
        .await
        .expect_err("a cancelled request stops before it deletes");
        assert_eq!(status.code(), tonic::Code::Cancelled, "{status:?}");

        branch::metadata(repository_context.clone(), branch)
            .await
            .expect("the branch is still there");
    }))
    .await;
}

/// A delete whose read of the branch's metadata key or of the name's mapping fails answers the
/// retryable `RESOURCE_EXHAUSTED` where the store sheds the read and `INTERNAL` otherwise, not that it
/// deleted the branch, which stays live, and sends no notification.
#[tokio::test]
async fn a_failed_read_of_the_metadata_or_the_name_mapping_deletes_nothing() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    // No expectation is set, so a notification fails the test.
    let notification_sender = Arc::new(MockNotificationSender::new());
    let instrument_provider = TestInstrumentProvider {};

    Box::pin(LORE_CONTEXT.scope(execution.clone(), async move {
        let repository_context = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository,
            allow_all_repositories(),
        ));
        create_test_branch(repository_context.clone(), branch).await;
        let mapping_key = crate::util::test_support::test_branch_mapping_key();
        let (metadata_key, _) = branch::mutable_key(
            repository_context.salt(),
            branch::METADATA,
            repository,
            branch,
        );

        for (key, error, code) in [mapping_key, metadata_key].into_iter().flat_map(|key| {
            [
                (
                    key,
                    StoreError::from(SlowDown),
                    tonic::Code::ResourceExhausted,
                ),
                (
                    key,
                    StoreError::internal("injected read failure"),
                    tonic::Code::Internal,
                ),
            ]
        }) {
            let mut request = Request::new(BranchDeleteRequest {
                branch: branch.into(),
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
            );
            let status = handler(
                request,
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store.clone(),
                FailingLoadStore::for_key(mutable_store.clone(), key, error),
                notification_sender.clone(),
                None,
                &Arc::new(HookDispatcher::empty()),
                &instrument_provider,
            )
            .await
            .expect_err("a delete that can't read the branch fails");

            assert_eq!(status.code(), code, "{status:?}");
        }
        assert_eq!(
            branch::load_name_to_id_local(repository_context, "test-name")
                .await
                .ok(),
            Some(branch),
            "the branch keeps its name"
        );
    }))
    .await;
}

/// A delete that settles a restore stopped after its claim, dropped while it reads the branch's
/// metadata, as one whose deadline passes or whose client leaves is, still settles it, notifies of
/// the deleted branch and spawns its post hooks: the delete runs on in a task of its own, which
/// notifies after the restore's name maps to nothing.
#[tokio::test]
async fn a_dropped_delete_settles_a_stopped_restore() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let (notify, mut notified) = tokio::sync::mpsc::unbounded_channel();
    let mut notification_sender = MockNotificationSender::new();
    notification_sender
        .expect_branch_deleted()
        .with(eq(repository), eq(branch))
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
        create_test_branch(repository_context.clone(), branch).await;
        branch::delete(repository_context.clone(), branch)
            .await
            .expect("the branch is archived");
        crate::util::test_support::stop_restore_after_claim(
            &repository_context,
            branch,
            "stopped-name",
        )
        .await;
        let gated = crate::util::test_support::gate_metadata_loads(
            mutable_store.clone(),
            repository,
            branch,
            0,
        );
        let mut request = Request::new(BranchDeleteRequest {
            branch: branch.into(),
        });
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
        );

        let (hook_dispatcher, mut post_hooks) =
            crate::util::hook_recorder::post_recording_dispatcher(&[HookPoint::BranchDelete]);
        let authorizer = crate::util::test_support::allow_all_authorizer();
        crate::util::test_support::drop_at_gated_load(
            handler(
                request,
                &authorizer,
                immutable_store.clone(),
                gated.clone(),
                notification_sender.clone(),
                None,
                &hook_dispatcher,
                &instrument_provider,
            ),
            &gated,
        )
        .await;

        crate::util::test_support::wait_for_message(
            &mut notified,
            (),
            "the dropped delete notifies of the deleted branch",
        )
        .await;
        crate::util::test_support::wait_for_message(
            &mut post_hooks,
            HookPoint::BranchDelete,
            "the dropped delete spawns its post hooks",
        )
        .await;
        assert_eq!(
            branch::load_name_to_id_local(repository_context, "stopped-name")
                .await
                .ok(),
            None,
            "the dropped delete settles the stopped restore"
        );
    }))
    .await;
}

/// The answer to a delete of the live branch `branch` of `repository`, read through
/// `immutable_store` and `mutable_store`. A notification fails the test.
async fn delete_unnotified(
    repository: RepositoryId,
    branch: BranchId,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Result<(), tonic::Status> {
    let mut request = Request::new(BranchDeleteRequest {
        branch: branch.into(),
    });
    request.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
    );
    handler(
        request,
        &crate::util::test_support::allow_all_authorizer(),
        immutable_store,
        mutable_store,
        Arc::new(MockNotificationSender::new()),
        None,
        &Arc::new(HookDispatcher::empty()),
        &TestInstrumentProvider {},
    )
    .await
    .map(drop)
}

/// A delete of a live branch whose metadata, or whose repository's, fails to read answers the
/// failure rather than a deleted branch, and the branch stays live.
///
/// The clock is paused, so a throttled read's back-off passes at once.
#[tokio::test(start_paused = true)]
async fn a_delete_whose_metadata_read_fails_answers_the_failure_and_keeps_the_branch() {
    for of_the_repository in [false, true] {
        for (fault, code) in FAILED_READS {
            let repository = random::<RepositoryId>();
            let branch = BranchId::from(uuid::Uuid::now_v7());
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            Box::pin(LORE_CONTEXT.scope(execution, async move {
                let context = seed_metadata(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    repository,
                    "the-repository",
                )
                .await;
                create_test_branch(context.clone(), branch).await;
                let blob = if of_the_repository {
                    lore_revision::repository::metadata_hash(context.clone())
                        .await
                        .expect("the repository has metadata")
                } else {
                    branch::metadata_hash(context.clone(), branch)
                        .await
                        .expect("the branch has metadata")
                };
                let faulty = with_blob_fault(&immutable_store, repository, blob, fault).await;

                let deleted = delete_unnotified(repository, branch, faulty, mutable_store).await;

                assert_eq!(
                    deleted.map_err(|status| status.code()),
                    Err(code),
                    "of the repository {of_the_repository}, {fault:?}"
                );
                assert_eq!(
                    branch::load_name_to_id_local(context, "test-name")
                        .await
                        .ok(),
                    Some(branch),
                    "of the repository {of_the_repository}, {fault:?}"
                );
            }))
            .await;
        }
    }
}

/// A delete of a live branch whose metadata key fails to load answers the failure, and the branch
/// stays live.
#[tokio::test]
async fn a_delete_whose_metadata_key_fails_to_load_answers_the_failure() {
    let repository = random::<RepositoryId>();
    let branch = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let context = server_context(immutable_store.clone(), mutable_store.clone(), repository);
        create_test_branch(context.clone(), branch).await;
        let (key, _) = branch::mutable_key(
            lore_revision::repository::SALT_LORE,
            branch::METADATA,
            repository,
            branch,
        );
        let failing = FailingLoadStore::for_key(
            mutable_store,
            key,
            lore_storage::StoreError::internal("a load the test fails"),
        );

        let deleted = delete_unnotified(repository, branch, immutable_store, failing).await;

        assert_eq!(
            deleted.map_err(|status| status.code()),
            Err(tonic::Code::Internal)
        );
        assert_eq!(
            branch::load_name_to_id_local(context, "test-name")
                .await
                .ok(),
            Some(branch)
        );
    }))
    .await;
}
