// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_proto::lore::repository::v1::RepositoryDeleteRequest;
use lore_revision::lore::RepositoryId;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryMetadata;
use lore_revision::state::allow_all_repositories;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::auth::jwt::ResourcePermission;
use lore_server::authnz::global_grants_authorizer::GlobalGrantsAuthorizer;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::AuthClientAuthorizer;
use lore_server::authnz::repository_authorizer::RawToken;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::authnz::resource_grants_authorizer::ResourceGrantsAuthorizer;
use lore_server::grpc::repository::v1::repository_delete::*;
use lore_telemetry::InstrumentProvider;
use rand::random;
use tonic::Request;

use crate::store::test_support::test_store_create;
use crate::util::test_support::auth_channel;

struct TestInstrumentProvider;

impl InstrumentProvider for TestInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "test"
    }
}

async fn seed_repository(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    id: RepositoryId,
    creator: &str,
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
            name: "the-repository".to_string(),
            creator: creator.to_string(),
            ..Default::default()
        },
    )
    .await
    .expect("Failed to store repository metadata");
    repository::metadata_store_hash(repository.clone(), metadata_hash)
        .await
        .expect("Failed to store repository metadata hash");
    repository::store_name_to_id(repository, "the-repository", id)
        .await
        .expect("Failed to store repository name to id mapping");
}

fn delete_request(id: RepositoryId, token: AuthorizationToken) -> Request<RepositoryDeleteRequest> {
    let id_bytes: Context = id.into();
    let mut request = Request::new(RepositoryDeleteRequest {
        id: id_bytes.into(),
    });
    request.extensions_mut().insert(token);
    request
}

fn allow_all() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(AllowAllRepositoryAuthorizer)
}

/// A verifier configured with global grants read from `groups`.
fn global_grants() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(GlobalGrantsAuthorizer::new(
        Some("groups".to_string()),
        vec![Action::Read, Action::Write],
    ))
}

/// A Tier 2 verifier reading per-repository grants from `resources`.
fn resource_grants() -> Arc<dyn RepositoryAuthorizer> {
    Arc::new(ResourceGrantsAuthorizer::new(
        "resources".to_string(),
        "resource_id".to_string(),
        None,
        "urc-{id}".to_string(),
        "urc-*".to_string(),
    ))
}

/// A request to delete `repository` by its creator `alice`, whose verified
/// token holds `read` on `granted` only.
fn creator_request(
    repository: RepositoryId,
    granted: RepositoryId,
) -> Request<RepositoryDeleteRequest> {
    let mut request = delete_request(
        repository,
        AuthorizationToken {
            identity: Some("alice".to_string()),
            resources: Some(vec![ResourcePermission {
                resource_id: format!("urc-{granted}"),
                permission: vec!["write".to_string()],
            }]),
            ..Default::default()
        },
    );
    request
        .extensions_mut()
        .insert(RawToken("raw.jwt".to_string()));
    request
}

fn verified_delete_request(
    id: RepositoryId,
    token: AuthorizationToken,
) -> Request<RepositoryDeleteRequest> {
    let mut request = delete_request(id, token);
    request
        .extensions_mut()
        .insert(RawToken("raw.jwt".to_string()));
    request
}

fn non_creator(groups: &[&str]) -> AuthorizationToken {
    AuthorizationToken {
        identity: Some("mallory".to_string()),
        groups: Some(groups.iter().map(ToString::to_string).collect()),
        ..Default::default()
    }
}

/// The creator check compares the recorded creator against the identity the
/// verifier resolved, so an issuer minting `preferred_username` into the
/// `identity` claim lets the same user delete, while the subject minted
/// alongside is not what is compared.
#[tokio::test]
async fn the_creator_check_compares_the_resolved_identity() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let id = random::<RepositoryId>();
        seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

        let by_subject = AuthorizationToken {
            user_id: "f7d3a1c2-0000-0000-0000-000000000000".to_string(),
            preferred_username: Some("alice".to_string()),
            ..Default::default()
        };
        let status = handler(
            verified_delete_request(id, by_subject.clone()),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            immutable_store.clone(),
            mutable_store.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("the subject is not the recorded creator");
        assert_eq!(status.code(), tonic::Code::PermissionDenied);

        let by_username = AuthorizationToken {
            identity: Some("alice".to_string()),
            ..by_subject
        };
        handler(
            verified_delete_request(id, by_username),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            immutable_store,
            mutable_store,
            &TestInstrumentProvider,
        )
        .await
        .expect("the identity claim matches the recorded creator");
    }))
    .await;
}

/// With either registry the handler authorizes the delete from the token
/// before asking the registry: a non-creator without `owner` or `admin` is
/// refused locally, and one with `owner` goes on to the registry, where a
/// failed remove leaves the repository in place. Nothing listens at the
/// registry's address.
#[tokio::test]
async fn a_registry_is_asked_only_after_the_token_check() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        for (name, registry) in [
            (
                "AuthService",
                RepositoryRegistry::AuthService(auth_channel("http://127.0.0.1:1")),
            ),
            (
                "UserService",
                RepositoryRegistry::UserService(auth_channel("http://127.0.0.1:1")),
            ),
        ] {
            let id = random::<RepositoryId>();
            seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

            let status = handler(
                verified_delete_request(id, non_creator(&["write"])),
                &registry,
                &global_grants(),
                immutable_store.clone(),
                mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("write does not permit the delete");
            assert_eq!(
                status.code(),
                tonic::Code::PermissionDenied,
                "{name}: refused before asking the registry"
            );

            let status = handler(
                verified_delete_request(id, non_creator(&["owner"])),
                &registry,
                &global_grants(),
                immutable_store.clone(),
                mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the unreachable registry fails the delete");
            assert_ne!(
                status.code(),
                tonic::Code::PermissionDenied,
                "{name}: owner passes the local check and reaches the registry"
            );

            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                id,
                allow_all_repositories(),
            ));
            assert_eq!(
                repository::id_from_name(repository, "the-repository")
                    .await
                    .expect("the name mapping survives a failed delete"),
                id
            );
        }
    }))
    .await;
}

/// With no verifier there is no identity to compare — every caller is
/// `<unknown>`, the recorded creator is whatever the client sent — so the
/// `write` allow-all grants decides alone.
#[tokio::test]
async fn without_a_verifier_write_alone_permits_the_delete() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let id = random::<RepositoryId>();
        seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

        handler(
            delete_request(id, non_creator(&[])),
            &RepositoryRegistry::Unregistered,
            &allow_all(),
            immutable_store,
            mutable_store,
            &TestInstrumentProvider,
        )
        .await
        .expect("allow-all grants write");
    }))
    .await;
}

#[tokio::test]
async fn owner_or_admin_lets_a_non_creator_delete() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        for action in ["owner", "admin"] {
            let id = random::<RepositoryId>();
            seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

            handler(
                verified_delete_request(id, non_creator(&[action])),
                &RepositoryRegistry::Unregistered,
                &global_grants(),
                immutable_store.clone(),
                mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .unwrap_or_else(|err| panic!("{action} permits the delete: {err}"));
        }
    }))
    .await;
}

/// `is_service_account` no longer waives the creator check.
#[tokio::test]
async fn a_non_creator_without_owner_or_admin_is_refused() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let id = random::<RepositoryId>();
        seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;
        let token = AuthorizationToken {
            is_service_account: Some(true),
            ..non_creator(&["write"])
        };

        let status = handler(
            verified_delete_request(id, token),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            immutable_store,
            mutable_store,
            &TestInstrumentProvider,
        )
        .await
        .expect_err("write does not permit the delete");
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
    }))
    .await;
}

#[tokio::test]
async fn the_creator_may_delete_without_owner_or_admin() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let id = random::<RepositoryId>();
        seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;
        let token = AuthorizationToken {
            identity: Some("alice".to_string()),
            ..non_creator(&[])
        };

        handler(
            verified_delete_request(id, token),
            &RepositoryRegistry::Unregistered,
            &global_grants(),
            immutable_store,
            mutable_store,
            &TestInstrumentProvider,
        )
        .await
        .expect("the creator may delete");
    }))
    .await;
}

/// The creator may delete only while they hold `write` on the repository:
/// on Tier 2 a creator whose token grants another repository only is
/// answered as for a missing repository, and `write` on this one restores
/// the creator's right.
#[tokio::test]
async fn the_creator_must_reach_the_repository_to_delete() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let id = random::<RepositoryId>();
        seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

        let status = handler(
            creator_request(id, random::<RepositoryId>()),
            &RepositoryRegistry::Unregistered,
            &resource_grants(),
            immutable_store.clone(),
            mutable_store.clone(),
            &TestInstrumentProvider,
        )
        .await
        .expect_err("a creator with no grant on the repository may not delete");
        assert_eq!(status.code(), tonic::Code::NotFound);

        handler(
            creator_request(id, id),
            &RepositoryRegistry::Unregistered,
            &resource_grants(),
            immutable_store,
            mutable_store,
            &TestInstrumentProvider,
        )
        .await
        .expect("a creator who reaches the repository may delete");
    }))
    .await;
}

/// On the auth-service tier an access token's grants are its `resources`
/// claim. Deleting a repository the claim does not name is answered exactly as
/// deleting a missing one, so the token cannot tell which ids exist.
#[tokio::test]
async fn a_repository_the_token_cannot_look_up_is_answered_as_missing() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let authorizer: Arc<dyn RepositoryAuthorizer> = Arc::new(AuthClientAuthorizer::new(
            crate::util::test_support::auth_channel("https://auth.invalid"),
        ));
        let existing = random::<RepositoryId>();
        let missing = random::<RepositoryId>();
        let granted = random::<RepositoryId>();
        seed_repository(
            immutable_store.clone(),
            mutable_store.clone(),
            existing,
            "alice",
        )
        .await;

        let mut answers = Vec::new();
        for id in [existing, missing] {
            let status = handler(
                creator_request(id, granted),
                &RepositoryRegistry::Unregistered,
                &authorizer,
                immutable_store.clone(),
                mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the token names neither repository");
            assert_eq!(status.code(), tonic::Code::NotFound);
            answers.push(status.message().replace(&id.to_string(), "<id>"));
        }
        assert_eq!(answers[0], answers[1]);
    }))
    .await;
}

mod zero_repository_id {
    use super::*;

    /// The all-zero id names the namespace-root partition: the delete is
    /// refused and whatever is stored there stays in place.
    #[tokio::test]
    async fn is_refused_and_deletes_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let namespace_root = RepositoryId::default();
            seed_repository(
                immutable_store.clone(),
                mutable_store.clone(),
                namespace_root,
                "alice",
            )
            .await;

            let status = handler(
                delete_request(namespace_root, AuthorizationToken::default()),
                &RepositoryRegistry::Unregistered,
                &allow_all(),
                immutable_store.clone(),
                mutable_store.clone(),
                &TestInstrumentProvider,
            )
            .await
            .expect_err("the zero id must be refused");
            assert_eq!(status.code(), tonic::Code::InvalidArgument);

            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                namespace_root,
                allow_all_repositories(),
            ));
            repository::metadata_hash(repository)
                .await
                .expect("the stored metadata must survive");
        }))
        .await;
    }
}

mod cancelled_request {
    use lore_revision::runtime::Cancellation;
    use lore_server::util::core_hop::with_request_cancellation;

    use super::*;

    /// A cancelled delete answers CANCELLED before it tears down any of the repository.
    #[tokio::test]
    async fn answers_cancelled_and_deletes_nothing() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let id = random::<RepositoryId>();
            seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

            let cancellation = Cancellation::new();
            cancellation.cancel();
            let status = with_request_cancellation(
                cancellation,
                handler(
                    delete_request(id, AuthorizationToken::default()),
                    &RepositoryRegistry::Unregistered,
                    &allow_all(),
                    immutable_store.clone(),
                    mutable_store.clone(),
                    &TestInstrumentProvider,
                ),
            )
            .await
            .expect_err("a cancelled delete stops before it deletes");
            assert_eq!(status.code(), tonic::Code::Cancelled, "{status:?}");

            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store,
                mutable_store,
                id,
                allow_all_repositories(),
            ));
            repository::metadata_hash(repository.clone())
                .await
                .expect("the stored metadata survives");
            let mapped = repository::id_from_name(repository, "the-repository")
                .await
                .expect("the name still maps to the repository");
            assert_eq!(mapped, id);
        }))
        .await;
    }
}

mod name_race {
    use super::*;
    use crate::store::test_support::RacedNameWriteStore;
    use crate::store::test_support::bound_id;

    /// Another repository binds the deleted repository's name after the delete read it. The delete
    /// keeps that binding.
    #[tokio::test]
    async fn a_delete_keeps_a_name_another_repository_bound_since() {
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let id = random::<RepositoryId>();
            let other = random::<RepositoryId>();
            seed_repository(immutable_store.clone(), mutable_store.clone(), id, "alice").await;

            handler(
                delete_request(id, non_creator(&[])),
                &RepositoryRegistry::Unregistered,
                &allow_all(),
                immutable_store.clone(),
                RacedNameWriteStore::binding(mutable_store.clone(), other),
                &TestInstrumentProvider,
            )
            .await
            .expect("the delete succeeds");

            assert_eq!(
                bound_id(immutable_store, mutable_store, "the-repository").await,
                other
            );
        }))
        .await;
    }
}
