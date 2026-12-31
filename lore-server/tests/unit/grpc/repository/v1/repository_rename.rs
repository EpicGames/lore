// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_proto::lore::notification;
use lore_proto::lore::repository::v1::RepositoryGetRequest;
use lore_proto::lore::repository::v1::RepositoryRenameRequest;
use lore_proto::lore::repository::v1::repository_get_request::Query;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::METADATA_MAX_SIZE;
use lore_revision::metadata::Metadata;
use lore_revision::notification::NotificationSender;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::allow_all_repositories;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::auth::jwt::ResourcePermission;
use lore_server::authnz::global_grants_authorizer::GlobalGrantsAuthorizer;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::RawToken;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::authnz::resource_grants_authorizer::ResourceGrantsAuthorizer;
use lore_server::grpc::repository::v1::repository_get;
use lore_server::grpc::repository::v1::repository_rename::*;
use lore_storage::StoreError;
use rand::random;
use tonic::Code;
use tonic::Request;
use tonic::Status;

use crate::authnz::repository_registry::serve;
use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::FAILED_READS;
use crate::store::test_support::FailingSwapStore;
use crate::store::test_support::RacedNameWriteStore;
use crate::store::test_support::TestInstrumentProvider;
use crate::store::test_support::bind_without_metadata;
use crate::store::test_support::bound_id;
use crate::store::test_support::seed_metadata;
use crate::store::test_support::test_store_create;
use crate::store::test_support::unbound;
use crate::store::test_support::with_blob_fault;
use crate::util::test_support::auth_channel;

const OLD_NAME: &str = "the-repository";
const NEW_NAME: &str = "org/renamed";

type Stores = (
    Arc<dyn lore_storage::ImmutableStore>,
    Arc<dyn lore_storage::MutableStore>,
);

async fn seed_repository(stores: &Stores, id: RepositoryId) {
    let repository = seed_metadata(stores.0.clone(), stores.1.clone(), id, OLD_NAME).await;
    repository::store_name_to_id(repository, OLD_NAME, id)
        .await
        .expect("Failed to store repository name to id mapping");
}

fn context(stores: &Stores, id: RepositoryId) -> Arc<RepositoryContext> {
    Arc::new(RepositoryContext::new_server_context(
        stores.0.clone(),
        stores.1.clone(),
        id,
        allow_all_repositories(),
    ))
}

async fn metadata_hash(stores: &Stores, id: RepositoryId) -> Hash {
    repository::metadata_hash(context(stores, id))
        .await
        .expect("the metadata pointer")
}

async fn metadata(stores: &Stores, id: RepositoryId) -> RepositoryMetadata {
    let hash = metadata_hash(stores, id).await;
    repository::metadata(context(stores, id), hash)
        .await
        .expect("the metadata blob")
}

async fn metadata_blob(stores: &Stores, id: RepositoryId, name: &str, description: &str) -> Hash {
    repository::metadata_store(
        context(stores, id),
        RepositoryMetadata {
            name: name.to_string(),
            description: description.to_string(),
            creator: "alice".to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to store repository metadata")
}

async fn assert_unrenamed(stores: &Stores, id: RepositoryId) {
    assert_eq!(metadata(stores, id).await.name, OLD_NAME);
    assert_eq!(
        bound_id(stores.0.clone(), stores.1.clone(), OLD_NAME).await,
        id
    );
    assert!(unbound(stores.0.clone(), stores.1.clone(), NEW_NAME).await);
}

async fn assert_renamed(stores: &Stores, id: RepositoryId) {
    assert_eq!(metadata(stores, id).await.name, NEW_NAME);
    assert_eq!(
        bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
        id
    );
    assert!(unbound(stores.0.clone(), stores.1.clone(), OLD_NAME).await);
}

fn rename_request(
    id: RepositoryId,
    name: &str,
    token: AuthorizationToken,
) -> Request<RepositoryRenameRequest> {
    let id_bytes: Context = id.into();
    let mut request = Request::new(RepositoryRenameRequest {
        id: id_bytes.into(),
        name: name.to_string(),
    });
    request.extensions_mut().insert(token);
    request
}

fn verified_rename_request(
    id: RepositoryId,
    name: &str,
    token: AuthorizationToken,
) -> Request<RepositoryRenameRequest> {
    let mut request = rename_request(id, name, token);
    request
        .extensions_mut()
        .insert(RawToken("raw.jwt".to_string()));
    request
}

fn allow_all() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(AllowAllRepositoryAuthorizer)
}

fn global_grants() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(GlobalGrantsAuthorizer::new(
        Some("groups".to_string()),
        vec![Action::Read, Action::Write],
    ))
}

fn resource_grants() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(ResourceGrantsAuthorizer::new(
        "resources".to_string(),
        "resource_id".to_string(),
        None,
        "urc-{id}".to_string(),
        "urc-*".to_string(),
    ))
}

fn caller(identity: &str, groups: &[&str]) -> AuthorizationToken {
    AuthorizationToken {
        identity: Some(identity.to_string()),
        groups: Some(groups.iter().map(ToString::to_string).collect()),
        ..Default::default()
    }
}

fn local_notifications() -> Arc<dyn NotificationSender> {
    Arc::new(lore_server::notification::local::NotificationSender::default())
}

async fn rename(
    stores: &Stores,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    registry: &RepositoryRegistry,
    id: RepositoryId,
    name: &str,
) -> Result<(), Status> {
    let local_sender = Arc::new(lore_server::notification::local::NotificationSender::default());
    let mut rx = local_sender.register(id);
    let notifications: Arc<dyn NotificationSender> = local_sender;
    let result = handler(
        rename_request(id, name, AuthorizationToken::default()),
        registry,
        &allow_all(),
        &notifications,
        stores.0.clone(),
        mutable_store,
        &TestInstrumentProvider,
    )
    .await
    .map(drop);
    if result.is_ok() {
        rx.try_recv()
            .expect("successful rename publishes a notification");
    }
    assert!(
        rx.try_recv().is_err(),
        "unexpected extra or failed-rename notification"
    );
    result
}

#[tokio::test]
async fn owner_or_admin_renames_a_non_creators_repository() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let notifications = local_notifications();
        for action in ["owner", "admin"] {
            let id = random::<RepositoryId>();
            seed_repository(&stores, id).await;

            handler(
                verified_rename_request(id, NEW_NAME, caller("mallory", &[action])),
                &RepositoryRegistry::Unregistered,
                &global_grants(),
                &notifications,
                stores.0.clone(),
                stores.1.clone(),
                &TestInstrumentProvider,
            )
            .await
            .unwrap_or_else(|err| panic!("{action} permits the rename: {err}"));

            assert_renamed(&stores, id).await;
            let renamed = metadata(&stores, id).await;
            assert_eq!(renamed.creator, "alice", "{action}: other keys are kept");

            repository::unbind_name_to_id(context(&stores, id), NEW_NAME, id)
                .await
                .expect("freeing the name for the next case");
        }
    }))
    .await;
}

#[tokio::test]
async fn the_creator_with_write_may_rename_and_others_may_not() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let notifications = local_notifications();
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let status = handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["write"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("write does not permit a non-creator");
        assert_eq!(status.code(), Code::PermissionDenied);
        assert_unrenamed(&stores, id).await;

        let creator_on = |granted: RepositoryId| {
            verified_rename_request(
                id,
                NEW_NAME,
                AuthorizationToken {
                    identity: Some("alice".to_string()),
                    resources: Some(vec![ResourcePermission {
                        resource_id: format!("urc-{granted}"),
                        permission: vec!["write".to_string()],
                    }]),
                    ..Default::default()
                },
            )
        };
        let status = handler(
            creator_on(random::<RepositoryId>()),
            &RepositoryRegistry::Unregistered,
            &resource_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("a creator who does not reach the repository may not rename");
        assert_eq!(status.code(), Code::NotFound);
        assert_unrenamed(&stores, id).await;

        handler(
            creator_on(id),
            &RepositoryRegistry::Unregistered,
            &resource_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect("the creator with write may rename");
        assert_renamed(&stores, id).await;
    }))
    .await;
}

#[tokio::test]
async fn an_invalid_name_or_id_is_refused() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let other_id = random::<RepositoryId>().to_string();
        let zero_id = RepositoryId::default().to_string();
        let too_long = "a".repeat(repository::MAX_NAME_LEN + 1);
        for name in [
            "",
            "org/",
            "org/../other",
            ".hidden",
            "with space",
            &other_id,
            &zero_id,
            &too_long,
        ] {
            let status = rename(
                &stores,
                stores.1.clone(),
                &RepositoryRegistry::Unregistered,
                id,
                name,
            )
            .await
            .expect_err("the name is invalid");
            assert_eq!(status.code(), Code::InvalidArgument, "{name:?}");
        }
        assert_eq!(metadata(&stores, id).await.name, OLD_NAME);

        let status = rename(
            &stores,
            stores.1.clone(),
            &RepositoryRegistry::Unregistered,
            RepositoryId::default(),
            NEW_NAME,
        )
        .await
        .expect_err("the zero ID is refused");
        assert_eq!(status.code(), Code::InvalidArgument);
    }))
    .await;
}

#[tokio::test]
async fn a_missing_repository_is_not_found() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let deleted = random::<RepositoryId>();
        seed_repository(&stores, deleted).await;
        repository::metadata_store_hash(context(&stores, deleted), Hash::default())
            .await
            .expect("deleting the metadata pointer");

        for id in [random::<RepositoryId>(), deleted] {
            let status = rename(
                &stores,
                stores.1.clone(),
                &RepositoryRegistry::Unregistered,
                id,
                NEW_NAME,
            )
            .await
            .expect_err("the repository does not exist");
            assert_eq!(status.code(), Code::NotFound);
        }
        assert!(unbound(stores.0.clone(), stores.1.clone(), NEW_NAME).await);
    }))
    .await;
}

#[tokio::test]
async fn a_name_held_by_another_repository_is_refused() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let holder = random::<RepositoryId>();
        let holder_context =
            seed_metadata(stores.0.clone(), stores.1.clone(), holder, NEW_NAME).await;
        repository::store_name_to_id(holder_context, NEW_NAME, holder)
            .await
            .expect("binding the holder's name");

        let (registry, stub) = serve(None).await;
        let status = rename(&stores, stores.1.clone(), &registry, id, NEW_NAME)
            .await
            .expect_err("the name is held");
        assert_eq!(status.code(), Code::AlreadyExists);
        assert!(
            stub.renames.lock().unwrap().is_empty(),
            "refused before the registry"
        );
        assert_eq!(metadata(&stores, id).await.name, OLD_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            holder
        );

        let stale = "org/stale";
        let elsewhere = random::<RepositoryId>();
        seed_metadata(
            stores.0.clone(),
            stores.1.clone(),
            elsewhere,
            "org/elsewhere",
        )
        .await;
        bind_without_metadata(stores.0.clone(), stores.1.clone(), stale, elsewhere).await;
        rename(
            &stores,
            stores.1.clone(),
            &RepositoryRegistry::Unregistered,
            id,
            stale,
        )
        .await
        .expect("a stale mapping does not hold the name");
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), stale).await,
            id
        );

        let orphaned = "org/orphaned";
        bind_without_metadata(stores.0.clone(), stores.1.clone(), orphaned, random()).await;
        rename(
            &stores,
            stores.1.clone(),
            &RepositoryRegistry::Unregistered,
            id,
            orphaned,
        )
        .await
        .expect("a mapping to a repository with no metadata does not hold the name");
        assert_eq!(metadata(&stores, id).await.name, orphaned);
    }))
    .await;
}

#[tokio::test]
async fn a_name_taken_during_the_rename_aborts_it() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        let other = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let status = rename(
            &stores,
            RacedNameWriteStore::binding(stores.1.clone(), other),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the name was taken");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(metadata(&stores, id).await.name, OLD_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), OLD_NAME).await,
            id
        );
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            other
        );
    }))
    .await;
}

#[tokio::test]
async fn a_concurrent_rename_aborts_it() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let elsewhere = metadata_blob(&stores, id, "org/elsewhere", "").await;

        let status = rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [elsewhere]),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the repository was renamed meanwhile");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(metadata(&stores, id).await.name, "org/elsewhere");
        assert!(unbound(stores.0.clone(), stores.1.clone(), NEW_NAME).await);
    }))
    .await;
}

#[tokio::test]
async fn a_concurrent_description_change_survives_the_rename() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let described = metadata_blob(&stores, id, OLD_NAME, "described meanwhile").await;

        rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [described]),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect("the rename succeeds");
        assert_renamed(&stores, id).await;
        assert_eq!(
            metadata(&stores, id).await.description,
            "described meanwhile"
        );
    }))
    .await;
}

#[tokio::test]
async fn a_registry_refusal_changes_nothing() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let (refusing, stub) = serve(Some(Status::permission_denied("answered by the test"))).await;
        let cases = [
            ("UserService", refusing, Code::PermissionDenied),
            (
                "AuthService",
                RepositoryRegistry::AuthService(auth_channel("http://127.0.0.1:1")),
                Code::Unimplemented,
            ),
        ];
        for (name, registry, expected) in cases {
            let id = random::<RepositoryId>();
            seed_repository(&stores, id).await;
            let notifications = local_notifications();

            let mut request = verified_rename_request(id, NEW_NAME, caller("mallory", &["write"]));
            let status = handler(
                request,
                &registry,
                &global_grants(),
                &notifications,
                stores.0.clone(),
                stores.1.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the local check refuses write");
            assert_eq!(status.code(), Code::PermissionDenied, "{name}");

            request = verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"]));
            request
                .metadata_mut()
                .insert("authorization", "Bearer caller".parse().unwrap());
            let status = handler(
                request,
                &registry,
                &global_grants(),
                &notifications,
                stores.0.clone(),
                stores.1.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the registry refuses");
            assert_eq!(status.code(), expected, "{name}");
            assert_unrenamed(&stores, id).await;
        }

        let renames = stub.renames.lock().unwrap();
        let [(asked, authorization)] = renames.as_slice() else {
            panic!("one RepositoryRename, got {}", renames.len());
        };
        assert_eq!(asked.name, NEW_NAME);
        assert_eq!(authorization.as_deref(), Some("Bearer caller"));
    }))
    .await;
}

#[tokio::test]
async fn the_old_name_is_not_found_once_the_metadata_is_renamed() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        rename(
            &stores,
            FailingSwapStore::after(
                stores.1.clone(),
                KeyType::RepositoryId,
                1,
                StoreError::internal("refusing the unbind"),
            ),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect("a failed unbind of the old name does not fail the rename");
        assert_eq!(metadata(&stores, id).await.name, NEW_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), OLD_NAME).await,
            id
        );

        let status = repository_get::handler(
            Request::new(RepositoryGetRequest {
                query: Some(Query::Name(OLD_NAME.to_string())),
            }),
            allow_all(),
            stores.0.clone(),
            stores.1.clone(),
            &None,
        )
        .await
        .expect_err("the old name no longer names the repository");
        assert_eq!(status.code(), Code::NotFound);
    }))
    .await;
}

#[tokio::test]
async fn a_repeat_completes_a_rename_that_failed_after_the_registry() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let (registry, stub) = serve(None).await;
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        rename(
            &stores,
            FailingSwapStore::after(
                stores.1.clone(),
                KeyType::RepositoryMetadata,
                0,
                StoreError::internal("refusing the metadata write"),
            ),
            &registry,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the metadata write fails");
        assert_eq!(metadata(&stores, id).await.name, OLD_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            id
        );

        rename(&stores, stores.1.clone(), &registry, id, NEW_NAME)
            .await
            .expect("the repeat completes the rename");
        assert_renamed(&stores, id).await;
        assert_eq!(stub.renames.lock().unwrap().len(), 2);
    }))
    .await;
}

#[tokio::test]
async fn a_rename_to_the_held_name_repairs_the_index() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let (registry, stub) = serve(None).await;
        let id = random::<RepositoryId>();
        seed_metadata(stores.0.clone(), stores.1.clone(), id, NEW_NAME).await;
        let before = metadata_hash(&stores, id).await;

        rename(&stores, stores.1.clone(), &registry, id, NEW_NAME)
            .await
            .expect("renaming to the held name succeeds");
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            id
        );
        assert_eq!(metadata_hash(&stores, id).await, before);
        assert_eq!(stub.renames.lock().unwrap().len(), 1);
    }))
    .await;
}

#[tokio::test]
async fn a_rename_to_the_held_name_overtaken_by_another_write_fails() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        for (renamed_elsewhere, bound_before) in [(true, false), (false, false), (true, true)] {
            let id = random::<RepositoryId>();
            seed_metadata(stores.0.clone(), stores.1.clone(), id, NEW_NAME).await;
            if bound_before {
                bind_without_metadata(stores.0.clone(), stores.1.clone(), NEW_NAME, id).await;
            }
            let (overtaking, code) = if renamed_elsewhere {
                let elsewhere = metadata_blob(&stores, id, "org/elsewhere", "").await;
                (elsewhere, Code::Aborted)
            } else {
                (Hash::default(), Code::NotFound)
            };
            let racing = repository::metadata_store_hash(context(&stores, id), overtaking);

            let status = rename(
                &stores,
                RacedNameWriteStore::racing_name_bind(stores.1.clone(), async move {
                    racing.await.expect("the overtaking write");
                }),
                &RepositoryRegistry::Unregistered,
                id,
                NEW_NAME,
            )
            .await
            .expect_err("the metadata changed after the load");
            assert_eq!(status.code(), code);
            if renamed_elsewhere {
                assert_eq!(metadata_hash(&stores, id).await, overtaking);
            }
            if bound_before {
                assert_eq!(
                    bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
                    id
                );
            } else {
                assert!(unbound(stores.0.clone(), stores.1.clone(), NEW_NAME).await);
            }
        }
    }))
    .await;
}

#[tokio::test]
async fn a_repository_whose_name_maps_to_another_is_renamed_by_its_id() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_metadata(stores.0.clone(), stores.1.clone(), id, OLD_NAME).await;
        let holder = random::<RepositoryId>();
        seed_repository(&stores, holder).await;

        rename(
            &stores,
            stores.1.clone(),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect("the repository is renamed by its ID");
        assert_eq!(metadata(&stores, id).await.name, NEW_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            id
        );
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), OLD_NAME).await,
            holder
        );
    }))
    .await;
}

#[tokio::test]
async fn a_delete_during_the_rename_answers_not_found() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let status = rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [Hash::default()]),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the repository was deleted meanwhile");
        assert_eq!(status.code(), Code::NotFound);
        assert!(unbound(stores.0.clone(), stores.1.clone(), NEW_NAME).await);
    }))
    .await;
}

#[tokio::test]
async fn a_concurrent_rename_to_the_same_name_succeeds() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let renamed = metadata_blob(&stores, id, NEW_NAME, "changed concurrently").await;

        let local_sender =
            Arc::new(lore_server::notification::local::NotificationSender::default());
        let mut rx = local_sender.register(id);
        let notifications: Arc<dyn NotificationSender> = local_sender;

        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [renamed]),
            &TestInstrumentProvider,
        )
        .await
        .expect("the other rename made the same change");
        assert_renamed(&stores, id).await;

        let event = rx.try_recv().expect("rename publishes an event");
        assert_eq!(
            event.event,
            Some(notification::event::Event::RepositoryRenamed(
                notification::RepositoryRenamed {
                    name: NEW_NAME.to_string(),
                    previous_name: String::new(),
                    user_id: "mallory".to_string(),
                }
            ))
        );
        assert!(rx.try_recv().is_err(), "exactly one event");
    }))
    .await;
}

#[tokio::test]
async fn metadata_that_keeps_changing_aborts_the_rename() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let mut changes = Vec::new();
        for change in 0..METADATA_SWAP_ATTEMPTS {
            changes.push(metadata_blob(&stores, id, OLD_NAME, &format!("change {change}")).await);
        }
        let last = *changes.last().expect("a change");

        let status = rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), changes),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the metadata never settles");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(metadata_hash(&stores, id).await, last);
        assert_unrenamed(&stores, id).await;
    }))
    .await;
}

#[tokio::test]
async fn a_lost_swap_keeps_a_mapping_it_did_not_bind() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        bind_without_metadata(stores.0.clone(), stores.1.clone(), NEW_NAME, id).await;
        let elsewhere = metadata_blob(&stores, id, "org/elsewhere", "").await;

        let status = rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [elsewhere]),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the repository was renamed meanwhile");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            id
        );
    }))
    .await;
}

#[tokio::test]
async fn a_repeat_the_registry_refuses_keeps_the_bound_name() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        rename(
            &stores,
            FailingSwapStore::after(
                stores.1.clone(),
                KeyType::RepositoryMetadata,
                0,
                StoreError::internal("refusing the metadata write"),
            ),
            &RepositoryRegistry::Unregistered,
            id,
            NEW_NAME,
        )
        .await
        .expect_err("the metadata write fails");

        let (refusing, _stub) =
            serve(Some(Status::permission_denied("answered by the test"))).await;
        let status = rename(&stores, stores.1.clone(), &refusing, id, NEW_NAME)
            .await
            .expect_err("the registry refuses the repeat");
        assert_eq!(status.code(), Code::PermissionDenied);
        assert_eq!(metadata(&stores, id).await.name, OLD_NAME);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
            id
        );
    }))
    .await;
}

#[tokio::test]
async fn a_rename_to_its_own_id_succeeds() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let own_id = id.to_string();

        rename(
            &stores,
            stores.1.clone(),
            &RepositoryRegistry::Unregistered,
            id,
            &own_id,
        )
        .await
        .expect("a repository may take its own ID as its name");
        assert_eq!(metadata(&stores, id).await.name, own_id);
        assert_eq!(
            bound_id(stores.0.clone(), stores.1.clone(), &own_id).await,
            id
        );
    }))
    .await;
}

async fn padded_to_the_limit(stores: &Stores, id: RepositoryId) -> Hash {
    let seeded = Metadata::deserialize(context(stores, id), metadata_hash(stores, id).await)
        .await
        .expect("the seeded metadata");
    let padded_with = |padding: usize| {
        let mut padded = seeded.clone();
        padded
            .set_string("padding", &"x".repeat(padding))
            .expect("padding the metadata");
        padded
    };
    let (mut fits, mut overfills) = (0, METADATA_MAX_SIZE);
    while overfills - fits > 1 {
        let padding = fits.midpoint(overfills);
        if padded_with(padding).check_size().is_ok() {
            fits = padding;
        } else {
            overfills = padding;
        }
    }
    padded_with(fits)
        .serialize(context(stores, id))
        .await
        .expect("storing the padded metadata")
}

#[tokio::test]
async fn metadata_that_grows_too_large_during_the_rename_aborts_it() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let padded = padded_to_the_limit(&stores, id).await;
        let longer_name = format!("{OLD_NAME}-renamed");

        let status = rename(
            &stores,
            RacedNameWriteStore::pointing_metadata_at(stores.1.clone(), [padded]),
            &RepositoryRegistry::Unregistered,
            id,
            &longer_name,
        )
        .await
        .expect_err("the renamed metadata no longer fits");
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(metadata_hash(&stores, id).await, padded);
        assert!(unbound(stores.0.clone(), stores.1.clone(), &longer_name).await);
    }))
    .await;
}

#[tokio::test]
async fn a_name_that_overfills_the_metadata_is_refused() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;
        let padded_hash = padded_to_the_limit(&stores, id).await;
        repository::metadata_store_hash(context(&stores, id), padded_hash)
            .await
            .expect("pointing at the padded metadata");

        let (registry, stub) = serve(None).await;
        let longer_name = format!("{OLD_NAME}-renamed");
        let status = rename(&stores, stores.1.clone(), &registry, id, &longer_name)
            .await
            .expect_err("the renamed metadata is too large");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(
            stub.renames.lock().unwrap().is_empty(),
            "refused before the registry"
        );
        assert_eq!(metadata_hash(&stores, id).await, padded_hash);
        assert!(unbound(stores.0.clone(), stores.1.clone(), &longer_name).await);

        rename(&stores, stores.1.clone(), &registry, id, NEW_NAME)
            .await
            .expect("a shorter name fits");
        assert_eq!(metadata(&stores, id).await.name, NEW_NAME);
    }))
    .await;
}

#[tokio::test]
async fn a_rename_publishes_one_event_and_a_repeat_clears_previous_name() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let local_sender =
            Arc::new(lore_server::notification::local::NotificationSender::default());
        let mut rx = local_sender.register(id);
        let notifications: Arc<dyn NotificationSender> = local_sender;

        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect("the rename succeeds");

        let event = rx.try_recv().expect("rename publishes an event");
        assert_eq!(Context::from(event.repository), Context::from(id));
        assert_eq!(
            event.event,
            Some(notification::event::Event::RepositoryRenamed(
                notification::RepositoryRenamed {
                    name: NEW_NAME.to_string(),
                    previous_name: OLD_NAME.to_string(),
                    user_id: "mallory".to_string(),
                }
            ))
        );
        assert!(rx.try_recv().is_err(), "exactly one event");

        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect("repeating the rename succeeds");

        let repeat = rx.try_recv().expect("repeat publishes again");
        assert_eq!(Context::from(repeat.repository), Context::from(id));
        assert_eq!(
            repeat.event,
            Some(notification::event::Event::RepositoryRenamed(
                notification::RepositoryRenamed {
                    name: NEW_NAME.to_string(),
                    previous_name: String::new(),
                    user_id: "mallory".to_string(),
                }
            ))
        );
        assert!(rx.try_recv().is_err(), "exactly one event on repeat");
    }))
    .await;
}

#[tokio::test]
async fn a_failed_rename_publishes_nothing() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let stores = (immutable_store, mutable_store);
        let id = random::<RepositoryId>();
        seed_repository(&stores, id).await;

        let mut mock = MockNotificationSender::new();
        mock.expect_repository_renamed().times(0);
        let notifications: Arc<dyn NotificationSender> = Arc::new(mock);

        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["write"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("non-creator write is refused");

        let (refusing, _stub) = serve(Some(Status::permission_denied("refused"))).await;
        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"])),
            &refusing,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            stores.1.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("registry refuses");

        handler(
            verified_rename_request(id, NEW_NAME, caller("mallory", &["owner"])),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            &notifications,
            stores.0.clone(),
            FailingSwapStore::after(
                stores.1.clone(),
                KeyType::RepositoryMetadata,
                0,
                StoreError::internal("refusing metadata write"),
            ),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("metadata write fails");
    }))
    .await;
}

/// A rename to a name another repository holds, where that repository's metadata fails to read,
/// answers the failure before it asks the registry, and renames nothing.
///
/// The clock is paused, so a throttled read's back-off passes at once.
#[tokio::test(start_paused = true)]
async fn a_rename_whose_read_of_the_names_holder_fails_asks_no_registry() {
    for (fault, code) in FAILED_READS {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let stores = (immutable_store, mutable_store);
            let (registry, stub) = serve(None).await;
            let id = random::<RepositoryId>();
            seed_repository(&stores, id).await;
            let holder = random::<RepositoryId>();
            let held = seed_metadata(stores.0.clone(), stores.1.clone(), holder, NEW_NAME).await;
            repository::store_name_to_id(held, NEW_NAME, holder)
                .await
                .expect("the holder's name is mapped");
            let blob = metadata_hash(&stores, holder).await;
            let faulty = with_blob_fault(&stores.0, holder, blob, fault).await;

            let status = rename(
                &(faulty, stores.1.clone()),
                stores.1.clone(),
                &registry,
                id,
                NEW_NAME,
            )
            .await
            .expect_err("the name's holder can't be read");

            assert_eq!(status.code(), code, "{fault:?}: {status:?}");
            assert!(stub.renames.lock().unwrap().is_empty(), "{fault:?}");
            assert_eq!(metadata(&stores, id).await.name, OLD_NAME);
            assert_eq!(
                bound_id(stores.0.clone(), stores.1.clone(), NEW_NAME).await,
                holder
            );
        }))
        .await;
    }
}
