// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_proto::lore::revision::v1::BranchMetadataSetRequest;
use lore_revision::branch;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::branch::NEVER_ADDED_KEYS;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers::branch_push::PushHandler;
use lore_server::grpc::handlers::branch_push::PushReport;
use lore_server::grpc::revision::v1::branch_metadata_set::*;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tonic::Request;

use crate::store::test_support::put_leaf;
use crate::store::test_support::put_list;
use crate::store::test_support::store_branch_metadata;
use crate::store::test_support::test_store_create;

fn make_request(
    repository: RepositoryId,
    branch: BranchId,
    expected: Hash,
    updated: Hash,
) -> Request<BranchMetadataSetRequest> {
    let mut request = Request::new(BranchMetadataSetRequest {
        id: branch.into(),
        expected: expected.into(),
        updated: updated.into(),
    });
    request.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
    );
    request
}

/// Create a branch and return its current metadata pointer.
async fn create_branch(repository: Arc<RepositoryContext>, branch_id: BranchId) -> Hash {
    let write_token = get_write_token();
    branch::create(
        repository.clone(),
        &write_token,
        branch_id,
        "test-branch",
        branch::default_category(),
        "creator",
        1,
        vec![],
        false,
        false,
    )
    .await
    .expect("Failed to create branch");

    branch::metadata_hash(repository, branch_id)
        .await
        .expect("Failed to load metadata hash")
}

async fn serialize(repository: Arc<RepositoryContext>, metadata: &Metadata) -> Hash {
    metadata
        .serialize(repository)
        .await
        .expect("Failed to serialize metadata")
}

#[tokio::test]
async fn cas_hit_swaps_pointer_and_returns_updated() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        proposed
            .set_string("custom-key", "custom-value")
            .expect("set custom key");
        let updated = serialize(repository.clone(), &proposed).await;

        let response = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("CAS hit should succeed");
        assert_eq!(Hash::from(response.into_inner().metadata), updated);
    }))
    .await;
}

#[tokio::test]
async fn cas_miss_returns_current_pointer_in_band() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        // Build a stale "expected" blob that exists in the store
        // (passes deserialize) but doesn't match the current pointer.
        let mut stale = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        stale.set_string("stale", "value").expect("set stale key");
        let stale_expected = serialize(repository.clone(), &stale).await;
        assert_ne!(stale_expected, current);

        // Build a proposed update derived from `stale` so read-only
        // validation passes between expected and updated.
        let mut proposed = Metadata::deserialize(repository.clone(), stale_expected)
            .await
            .expect("deserialize stale");
        proposed
            .set_string("intent", "value")
            .expect("set intent key");
        let updated = serialize(repository.clone(), &proposed).await;

        let response = handler(
            make_request(repository_id, branch_id, stale_expected, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("CAS miss should still return Ok");
        // In-band miss signal: response.metadata == current (unchanged),
        // not the requested `updated`.
        let returned: Hash = response.into_inner().metadata.into();
        assert_eq!(returned, current);
        assert_ne!(returned, updated);
    }))
    .await;
}

#[tokio::test]
async fn rejects_modification_of_read_only_name() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize");
        proposed
            .set_string(branch::NAME, "renamed")
            .expect("set name");
        let updated = serialize(repository.clone(), &proposed).await;

        let err = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("read-only name modification must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("name"));
    }))
    .await;
}

#[tokio::test]
async fn rejects_modification_of_read_only_category() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize");
        proposed
            .set_string(branch::CATEGORY, "changed")
            .expect("set category");
        let updated = serialize(repository.clone(), &proposed).await;

        let err = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("read-only category modification must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("category"));
    }))
    .await;
}

#[tokio::test]
async fn rejects_removal_of_read_only_creator() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize");
        proposed.remove_key(branch::CREATOR);
        let updated = serialize(repository.clone(), &proposed).await;

        let err = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("removal of read-only creator must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("creator"));
    }))
    .await;
}

/// A swap that adds any of the keys no metadata write may add, to a branch without it, is refused,
/// the scope of a default-scope branch included.
#[tokio::test]
async fn rejects_addition_of_a_never_added_key() {
    for &key in NEVER_ADDED_KEYS {
        let repository_id = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository_id,
                allow_all_repositories(),
            ));
            let current = create_branch(repository.clone(), branch_id).await;

            let mut proposed = Metadata::deserialize(repository.clone(), current)
                .await
                .expect("deserialize");
            set_never_added_key(&mut proposed, key, 1);
            let updated = serialize(repository.clone(), &proposed).await;

            let err = handler(
                make_request(repository_id, branch_id, current, updated),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store.clone(),
            )
            .await
            .expect_err("adding a never-added key must fail");
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{key}");
            assert_eq!(
                branch::metadata_hash(repository, branch_id).await.ok(),
                Some(current),
                "{key}: the metadata stays as it was"
            );
        }))
        .await;
    }
}

/// A swap that changes the value of any of the keys no metadata write may add, or removes one, is
/// refused, and the metadata stays as it was.
#[tokio::test]
async fn rejects_change_or_removal_of_a_never_added_key() {
    for &key in NEVER_ADDED_KEYS {
        for removed in [false, true] {
            let repository_id = random::<RepositoryId>();
            let branch_id = BranchId::from(uuid::Uuid::now_v7());
            let (immutable_store, mutable_store, execution) =
                test_store_create().await.expect("Failed to create stores");

            Box::pin(LORE_CONTEXT.scope(execution, async move {
                let repository = Arc::new(RepositoryContext::new_server_context(
                    immutable_store.clone(),
                    mutable_store.clone(),
                    repository_id,
                    allow_all_repositories(),
                ));
                let created = create_branch(repository.clone(), branch_id).await;
                let mut stamped = Metadata::deserialize(repository.clone(), created)
                    .await
                    .expect("deserialize");
                set_never_added_key(&mut stamped, key, 1);
                let current = serialize(repository.clone(), &stamped).await;
                branch::mutable_store_metadata(repository.clone(), branch_id, current)
                    .await
                    .expect("store the stamped metadata");

                let mut proposed = stamped;
                if removed {
                    proposed.remove_key(key);
                } else {
                    set_never_added_key(&mut proposed, key, 2);
                }
                let updated = serialize(repository.clone(), &proposed).await;

                let err = handler(
                    make_request(repository_id, branch_id, current, updated),
                    &crate::util::test_support::allow_all_authorizer(),
                    immutable_store,
                    mutable_store.clone(),
                )
                .await
                .expect_err("changing a never-added key must fail");
                assert_eq!(err.code(), tonic::Code::InvalidArgument, "{key} {removed}");
                assert_eq!(
                    branch::metadata_hash(repository, branch_id).await.ok(),
                    Some(current),
                    "{key} {removed}: the metadata stays as it was"
                );
            }))
            .await;
        }
    }
}

/// Sets never-added key `key` in `metadata` to a value of its type that `seed` picks.
fn set_never_added_key(metadata: &mut Metadata, key: &str, seed: u64) {
    if key == branch::SCOPE {
        let mut scope = [0u8; 16];
        scope[..8].copy_from_slice(&seed.to_le_bytes());
        metadata.set_binary(key, &scope).expect("set the key");
    } else if key == branch::RESTORING || key == branch::RELEASED {
        metadata
            .set_string(key, &format!("name-{seed}"))
            .expect("set the key");
    } else {
        metadata.set_u64(key, seed).expect("set the key");
    }
}

#[tokio::test]
async fn allows_protect_modification() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize");
        proposed
            .set_bool(branch::PROTECT, true)
            .expect("set protect");
        let updated = serialize(repository.clone(), &proposed).await;

        let response = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("protect toggle must succeed");
        assert_eq!(Hash::from(response.into_inner().metadata), updated);
    }))
    .await;
}

#[tokio::test]
async fn rejects_unknown_branch_with_not_found() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let err = handler(
            make_request(repository_id, branch_id, Hash::default(), Hash::default()),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("unknown branch must fail");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }))
    .await;
}

#[tokio::test]
async fn cas_succeeds_on_deleted_branch() {
    let repository_id = random::<RepositoryId>();
    let main_id = BranchId::from(uuid::Uuid::now_v7());
    let child_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let write_token = get_write_token();

        // main acts as a real parent so the child branch can carry a
        // non-empty stack and be deletable. Push one revision on
        // main first since `branch::create` rejects zero-revision
        // parents that aren't the repository's default.
        branch::create(
            repository.clone(),
            &write_token,
            main_id,
            "main",
            branch::default_category(),
            "creator",
            1,
            vec![],
            false,
            false,
        )
        .await
        .expect("create main");
        let state = lore_revision::state::State::new();
        state.set_parent_self(Hash::default());
        state.set_revision_number(1);
        let state_hash = state
            .serialize(repository.clone(), &write_token)
            .await
            .expect("serialize state");
        let main_latest = lore_server::grpc::handlers::branch_push::push(
            repository.clone(),
            None,
            main_id,
            state_hash,
            crate::util::test_support::PUSH_ANY,
            true,
            false,
            lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE,
            lore_server::grpc::server::RevisionListAcceleration::default(),
            &mut PushReport::new(
                PushHandler::Legacy,
                Default::default(),
                lore_server::grpc::handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
            ),
        )
        .await
        .expect("seed main")
        .revision;

        branch::create(
            repository.clone(),
            &write_token,
            child_id,
            "feature",
            branch::personal_category(),
            "creator",
            1,
            vec![lore_base::types::BranchPoint {
                branch: main_id,
                revision: main_latest,
            }],
            false,
            false,
        )
        .await
        .expect("create child");
        branch::delete(repository.clone(), child_id)
            .await
            .expect("delete child");
        let current = branch::metadata_hash(repository.clone(), child_id)
            .await
            .expect("child metadata");

        // Delete keeps the metadata, with its archive time recorded;
        // CAS must still succeed against it.
        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        proposed
            .set_string("custom-key", "value")
            .expect("set custom");
        let updated = serialize(repository.clone(), &proposed).await;

        let response = handler(
            make_request(repository_id, child_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("CAS on deleted branch must succeed");
        assert_eq!(Hash::from(response.into_inner().metadata), updated);
    }))
    .await;
}

#[tokio::test]
async fn rejects_garbage_updated_hash() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        // Random hash that almost certainly doesn't deserialize to
        // a valid metadata blob.
        let garbage = Hash::from(random::<[u8; 32]>());

        let err = handler(
            make_request(repository_id, branch_id, current, garbage),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("garbage updated hash must fail to deserialize");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }))
    .await;
}

#[tokio::test]
async fn rejects_garbage_expected_hash() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        // Build a real proposed blob so deserialization of `updated` succeeds.
        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        proposed.set_string("k", "v").expect("set custom");
        let updated = serialize(repository.clone(), &proposed).await;

        // Random hash that almost certainly doesn't deserialize to a valid metadata.
        let garbage = Hash::from(random::<[u8; 32]>());

        let err = handler(
            make_request(repository_id, branch_id, garbage, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("garbage expected hash must fail to deserialize");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }))
    .await;
}

#[tokio::test]
async fn rejects_dangling_address_reference() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;

        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        let dangling = lore_storage::Address::zero_context_hash(Hash::from(random::<[u8; 32]>()));
        proposed
            .set_address("payload", dangling)
            .expect("set address");
        let updated = serialize(repository.clone(), &proposed).await;

        let err = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect_err("dangling address reference must fail");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }))
    .await;
}

/// Sets the binary value `payload` to the content `store_value` stores, on a new branch of a new
/// repository, and returns the outcome and the metadata the set proposed.
async fn set_binary_value<F, Fut>(store_value: F) -> (Result<Hash, tonic::Status>, Hash)
where
    F: FnOnce(Arc<RepositoryContext>) -> Fut + Send + 'static,
    Fut: Future<Output = lore_storage::Address> + Send,
{
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let current = create_branch(repository.clone(), branch_id).await;
        let value = store_value(repository.clone()).await;
        let mut proposed = Metadata::deserialize(repository.clone(), current)
            .await
            .expect("deserialize current");
        proposed.set_address("payload", value).expect("set address");
        let updated = serialize(repository.clone(), &proposed).await;

        let outcome = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .map(|response| Hash::from(response.into_inner().metadata));
        (outcome, updated)
    }))
    .await
}

/// A binary value stored as a fragment list naming a leaf the store lacks names no content and is
/// refused.
#[tokio::test]
async fn refuses_a_binary_value_whose_list_names_a_missing_leaf() {
    let (outcome, _) = set_binary_value(|repository| async move {
        let held = put_leaf(&repository, 1, true).await;
        let lacking = put_leaf(&repository, 2, false).await;
        put_list(&repository, &[(held, 0), (lacking, 100)], 200).await
    })
    .await;
    assert_eq!(
        outcome.expect_err("a leaf is missing").code(),
        tonic::Code::NotFound
    );
}

/// A binary value stored as a list of fragment lists is accepted where every list and leaf is
/// stored, and refused where a leaf of a sublist is missing.
#[tokio::test]
async fn checks_each_list_of_a_nested_binary_value() {
    async fn nested(
        repository: Arc<RepositoryContext>,
        last_stored: bool,
    ) -> lore_storage::Address {
        let first = put_list(
            &repository,
            &[
                (put_leaf(&repository, 1, true).await, 0),
                (put_leaf(&repository, 2, true).await, 100),
            ],
            200,
        )
        .await;
        let second = put_list(
            &repository,
            &[
                (put_leaf(&repository, 3, true).await, 200),
                (put_leaf(&repository, 4, last_stored).await, 300),
            ],
            200,
        )
        .await;
        put_list(&repository, &[(first.hash, 0), (second.hash, 200)], 400).await
    }

    let (outcome, updated) =
        set_binary_value(|repository| async move { nested(repository, true).await }).await;
    assert_eq!(outcome.expect("every fragment is stored"), updated);

    let (outcome, _) =
        set_binary_value(|repository| async move { nested(repository, false).await }).await;
    assert_eq!(
        outcome.expect_err("a leaf of a sublist is missing").code(),
        tonic::Code::NotFound
    );
}

/// A binary value stored as a list of holes and a leaf, declaring more content than the server
/// could hold, is accepted without its content being read.
#[tokio::test]
async fn accepts_a_binary_value_of_holes_declaring_a_huge_size() {
    let (outcome, updated) = set_binary_value(|repository| async move {
        let leaf = put_leaf(&repository, 1, true).await;
        put_list(
            &repository,
            &[
                (Hash::default(), 0),
                (leaf, 1 << 61),
                (Hash::default(), (1 << 61) + 100),
            ],
            1 << 62,
        )
        .await
    })
    .await;
    assert_eq!(outcome.expect("a list of holes is accepted"), updated);
}

/// A binary value written as content of several fragments is accepted.
#[tokio::test]
async fn accepts_a_fragmented_binary_value() {
    let (outcome, updated) = set_binary_value(|repository| async move {
        let content: Vec<u8> = (0..4u32 << 20)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let flags = lore_revision::immutable::write_options_from_repository(repository.clone());
        lore_revision::immutable::write(
            repository,
            lore_storage::Context::default(),
            bytes::Bytes::from(content),
            flags,
        )
        .await
        .expect("write the binary value")
    })
    .await;
    assert_eq!(outcome.expect("a fragmented value is accepted"), updated);
}

/// A binary value the current metadata already holds is not checked again, so a set of another
/// key is accepted though that value names content the store lacks.
#[tokio::test]
async fn leaves_a_binary_value_the_metadata_holds_unchecked() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let created = create_branch(repository.clone(), branch_id).await;
        let mut held = Metadata::deserialize(repository.clone(), created)
            .await
            .expect("deserialize current");
        let dangling = lore_storage::Address::zero_context_hash(Hash::from(random::<[u8; 32]>()));
        held.set_address("payload", dangling).expect("set address");
        let current = store_branch_metadata(&repository, branch_id, created, &held).await;
        let mut proposed = held.clone();
        proposed.set_string("k", "v").expect("set custom");
        let updated = serialize(repository.clone(), &proposed).await;

        let response = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("a value the metadata holds is not checked");
        assert_eq!(Hash::from(response.into_inner().metadata), updated);
    }))
    .await;
}

#[tokio::test]
async fn rejects_zero_branch_id() {
    let repository_id = random::<RepositoryId>();
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");

    let err = handler(
        make_request(
            repository_id,
            BranchId::default(),
            Hash::default(),
            Hash::default(),
        ),
        &crate::util::test_support::allow_all_authorizer(),
        immutable_store,
        mutable_store,
    )
    .await
    .expect_err("zero branch id must fail");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn rejects_missing_repository_id() {
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");

    let request = Request::new(BranchMetadataSetRequest {
        id: branch_id.into(),
        expected: Hash::default().into(),
        updated: Hash::default().into(),
    });
    let err = handler(
        request,
        &crate::util::test_support::allow_all_authorizer(),
        immutable_store,
        mutable_store,
    )
    .await
    .expect_err("missing repository must fail");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

/// A write whose metadata holds a key twice, a read-only one or another, under a known type tag
/// or one no build knows, is refused as an invalid argument and leaves the metadata pointer as it
/// was.
#[tokio::test]
async fn rejects_a_key_held_twice() {
    let string = lore_revision::metadata::MetadataType::String as u32;
    for (key, tag) in [
        (branch::NAME, string),
        ("custom-key", string),
        ("custom-key", 99),
    ] {
        let repository_id = random::<RepositoryId>();
        let branch_id = BranchId::from(uuid::Uuid::now_v7());
        let (immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        Box::pin(LORE_CONTEXT.scope(execution, async move {
            let repository = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                mutable_store.clone(),
                repository_id,
                allow_all_repositories(),
            ));
            let current = create_branch(repository.clone(), branch_id).await;

            let mut twice = Metadata::deserialize(repository.clone(), current)
                .await
                .expect("deserialize current");
            twice
                .set_string("custom-key", "custom-value")
                .expect("set custom key");
            twice.append_raw_entry(key.as_bytes(), b"planted", tag);
            let updated = serialize(repository.clone(), &twice).await;

            let refused = handler(
                make_request(repository_id, branch_id, current, updated),
                &crate::util::test_support::allow_all_authorizer(),
                immutable_store,
                mutable_store,
            )
            .await;
            assert_eq!(
                refused.map(drop).map_err(|status| status.code()),
                Err(tonic::Code::InvalidArgument),
                "`{key}` held twice under tag {tag}"
            );
            assert_eq!(
                branch::metadata_hash(repository, branch_id)
                    .await
                    .expect("Failed to load metadata hash"),
                current,
                "a refused write changes nothing"
            );
        }))
        .await;
    }
}

/// Stored metadata that holds a custom key twice, stored without the handler's checks, takes a
/// write that clears the key.
#[tokio::test]
async fn a_stored_key_held_twice_is_cleared() {
    let repository_id = random::<RepositoryId>();
    let branch_id = BranchId::from(uuid::Uuid::now_v7());
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable_store.clone(),
            mutable_store.clone(),
            repository_id,
            allow_all_repositories(),
        ));
        let created = create_branch(repository.clone(), branch_id).await;

        let cleared = Metadata::deserialize(repository.clone(), created)
            .await
            .expect("deserialize current");
        let mut twice = cleared.clone();
        twice
            .set_string("custom-key", "custom-value")
            .expect("set custom key");
        twice.append_raw_entry(
            b"custom-key",
            b"planted",
            lore_revision::metadata::MetadataType::String as u32,
        );
        let current = store_branch_metadata(&repository, branch_id, created, &twice).await;
        let updated = serialize(repository.clone(), &cleared).await;

        let response = handler(
            make_request(repository_id, branch_id, current, updated),
            &crate::util::test_support::allow_all_authorizer(),
            immutable_store,
            mutable_store,
        )
        .await
        .expect("a write clearing the key is taken");
        assert_eq!(Hash::from(response.into_inner().metadata), updated);
    }))
    .await;
}

/// A binary value whose content the store lacks, holds without its payload or whose fragment list
/// is malformed is not found, and a store failing to describe, load or ask for a fragment of the
/// value is an internal error.
#[tokio::test]
async fn a_binary_value_check_answers_by_error_kind() {
    use std::sync::Mutex;

    use lore_server::grpc::validate_binary_blobs;
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;

    let repository_id = random::<RepositoryId>();
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let failing = Arc::new(Mutex::new(None));
    let fails = failing.clone();
    let store = HookedImmutableStore::wrap(immutable_store, move |call, _, _| {
        if *fails.lock().unwrap() == Some(call) {
            return Err(lore_storage::StoreError::internal(
                "the store is unavailable",
            ));
        }
        Ok(())
    });

    Box::pin(LORE_CONTEXT.scope(execution, async move {
        let repository = Arc::new(RepositoryContext::new_server_context(
            store,
            mutable_store,
            repository_id,
            allow_all_repositories(),
        ));
        let leaf = put_leaf(&repository, 1, true).await;
        let other = put_leaf(&repository, 2, true).await;
        let lacking = put_leaf(&repository, 3, false).await;
        let held = put_list(&repository, &[(leaf, 0), (other, 100)], 200).await;
        let missing = put_list(&repository, &[(leaf, 0), (lacking, 100)], 200).await;
        let malformed = put_list(&repository, &[(leaf, 100), (other, 0)], 200).await;
        let check = |value| {
            let repository = repository.clone();
            async move {
                let mut proposed = Metadata::new();
                proposed.set_address("payload", value).expect("set address");
                validate_binary_blobs(&repository, &Metadata::new(), &proposed).await
            }
        };

        check(held).await.expect("every fragment is stored");
        let code = |outcome: Result<(), tonic::Status>| outcome.expect_err("refused").code();
        assert_eq!(code(check(missing).await), tonic::Code::NotFound);
        assert_eq!(code(check(malformed).await), tonic::Code::NotFound);
        let gone = lore_storage::Address::zero_context_hash(put_leaf(&repository, 4, false).await);
        repository
            .immutable_store()
            .put(
                repository.id,
                gone,
                lore_storage::Fragment {
                    flags: 0,
                    size_payload: 100,
                    size_content: 100,
                },
                None,
                false,
            )
            .await
            .expect("describe a leaf without its payload");
        assert_eq!(code(check(gone).await), tonic::Code::NotFound);
        for call in [
            ImmutableCall::GetMetadata,
            ImmutableCall::Get,
            ImmutableCall::Query,
        ] {
            *failing.lock().unwrap() = Some(call);
            assert_eq!(code(check(held).await), tonic::Code::Internal, "{call:?}");
        }
    }))
    .await;
}
