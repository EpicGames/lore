// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_proto::lore::repository::v1::RepositoryMetadataSetRequest;
use lore_revision::metadata::Metadata;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use tonic::Request;
use tonic::Status;
mod auth_guard {
    use lore_base::types::RepositoryId;
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::grpc::repository::v1::repository_metadata_set::*;
    use tonic::Code;

    use super::*;
    use crate::store::test_support::put_leaf;
    use crate::store::test_support::put_list;
    use crate::store::test_support::test_store_create;

    /// Denies every request.
    struct DenyAllRepositoryAuthorizer;

    #[async_trait::async_trait]
    impl RepositoryAuthorizer for DenyAllRepositoryAuthorizer {
        async fn check_repository_access(
            &self,
            _token: Option<&lore_server::authnz::repository_authorizer::VerifiedToken<'_>>,
            _repository_id: RepositoryId,
            _action: Action,
        ) -> Result<(), Status> {
            Err(Status::permission_denied("denied"))
        }
    }

    /// Permits, recording the action the handler asked.
    #[derive(Default)]
    struct RecordingPermitAuthorizer {
        asked: std::sync::Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl RepositoryAuthorizer for RecordingPermitAuthorizer {
        async fn check_repository_access(
            &self,
            _token: Option<&lore_server::authnz::repository_authorizer::VerifiedToken<'_>>,
            _repository_id: RepositoryId,
            action: Action,
        ) -> Result<(), Status> {
            self.asked.lock().unwrap().replace(action.to_string());
            Ok(())
        }
    }

    const REPOSITORY_ID: [u8; 16] = [1u8; 16];

    /// Writes a valid metadata blob to the immutable store and returns its
    /// hash. `metadata_set` can then use that hash as `updated`.
    async fn seed_metadata_blob(
        immutable: Arc<dyn lore_storage::ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
    ) -> lore_base::types::Hash {
        let repo_ctx = Arc::new(RepositoryContext::new_server_context(
            immutable,
            mutable,
            Context::from(REPOSITORY_ID).into(),
            allow_all_repositories(),
        ));
        let mut metadata = Metadata::new();
        metadata
            .set_string(lore_revision::repository::DESCRIPTION, "test")
            .unwrap();
        metadata.serialize(repo_ctx).await.unwrap()
    }

    #[tokio::test]
    async fn no_auth_configured_allows_operation() {
        let (immutable, mutable, execution) = test_store_create().await.unwrap();
        LORE_CONTEXT
            .scope(execution, async move {
                let hash = seed_metadata_blob(immutable.clone(), mutable.clone()).await;
                let request = Request::new(RepositoryMetadataSetRequest {
                    id: REPOSITORY_ID.to_vec().into(),
                    expected: vec![0u8; 32].into(),
                    updated: hash.into(),
                });
                handler(
                    request,
                    Arc::new(AllowAllRepositoryAuthorizer),
                    immutable,
                    mutable,
                )
                .await
                .unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn auth_configured_no_access_returns_permission_denied() {
        let (immutable, mutable, _) = test_store_create().await.unwrap();
        let request = Request::new(RepositoryMetadataSetRequest {
            id: REPOSITORY_ID.to_vec().into(),
            expected: vec![0u8; 32].into(),
            updated: vec![1u8; 32].into(),
        });
        let err = handler(
            request,
            Arc::new(DenyAllRepositoryAuthorizer),
            immutable,
            mutable,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(err.message(), "Unauthorized");
    }

    #[tokio::test]
    async fn auth_configured_with_access_allows_operation() {
        let (immutable, mutable, execution) = test_store_create().await.unwrap();
        LORE_CONTEXT
            .scope(execution, async move {
                let hash = seed_metadata_blob(immutable.clone(), mutable.clone()).await;
                let authorizer = Arc::new(RecordingPermitAuthorizer::default());
                let request = Request::new(RepositoryMetadataSetRequest {
                    id: REPOSITORY_ID.to_vec().into(),
                    expected: vec![0u8; 32].into(),
                    updated: hash.into(),
                });
                handler(request, authorizer.clone(), immutable, mutable)
                    .await
                    .unwrap();
                assert_eq!(authorizer.asked.lock().unwrap().as_deref(), Some("write"));
            })
            .await;
    }

    /// A binary value whose fragment list names a leaf the store lacks is refused as `NOT_FOUND`,
    /// and accepted once the leaf is stored.
    #[tokio::test]
    async fn checks_each_leaf_of_a_binary_value() {
        let (immutable, mutable, execution) = test_store_create().await.unwrap();
        LORE_CONTEXT
            .scope(execution, async move {
                let repository = Arc::new(RepositoryContext::new_server_context(
                    immutable.clone(),
                    mutable.clone(),
                    Context::from(REPOSITORY_ID).into(),
                    allow_all_repositories(),
                ));
                let held = put_leaf(&repository, 1, true).await;
                let lacking = put_leaf(&repository, 2, false).await;
                let value = put_list(&repository, &[(held, 0), (lacking, 100)], 200).await;
                let mut metadata = Metadata::new();
                metadata.set_address("payload", value).unwrap();
                let hash = metadata.serialize(repository.clone()).await.unwrap();
                let set = || {
                    handler(
                        Request::new(RepositoryMetadataSetRequest {
                            id: REPOSITORY_ID.to_vec().into(),
                            expected: vec![0u8; 32].into(),
                            updated: hash.into(),
                        }),
                        Arc::new(AllowAllRepositoryAuthorizer),
                        immutable.clone(),
                        mutable.clone(),
                    )
                };
                assert_eq!(
                    set().await.expect_err("a leaf is missing").code(),
                    Code::NotFound
                );
                put_leaf(&repository, 2, true).await;
                set().await.expect("every fragment is stored");
            })
            .await;
    }
}
