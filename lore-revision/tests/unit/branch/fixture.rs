// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::BranchPoint;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_revision::branch::*;
use lore_revision::lore::*;
use lore_revision::metadata::Metadata;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
pub(crate) use lore_revision::test_util::write_not_a_state;
use lore_revision::test_util::write_state_revision;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::test_util::Answered;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;

pub(crate) use crate::race_fixture::null_repository;
use crate::race_fixture::revision;

/// Names bytes that are not metadata, stored in `repository`'s local store, as the metadata of
/// `branch`, so a read of the local copy fails.
pub(crate) async fn store_unreadable_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) {
    let bytes = Bytes::from_static(b"not branch metadata");
    let hash = lore_storage::hash::hash_slice(&bytes);
    repository
        .immutable_store()
        .put(
            repository.id,
            Address::zero_context_hash(hash),
            Fragment {
                flags: 0,
                size_payload: bytes.len() as u32,
                size_content: bytes.len() as u64,
            },
            Some(bytes),
            false,
        )
        .await
        .expect("storing bytes that are not metadata");
    mutable_store_metadata(repository.clone(), branch, hash)
        .await
        .expect("storing the metadata hash");
}

/// Write a revision carrying nothing but its parent and number, which is all
/// the history search reads.
pub(crate) async fn write_revision(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    revision_number: u64,
) -> Hash {
    let token = repository
        .try_write_token()
        .expect("a null context carries a write token");
    let state = State::new();
    state.set_parent_self(parent);
    state.set_revision_number(revision_number);
    state
        .serialize(repository.clone(), token)
        .await
        .expect("serializing the revision state")
}

/// Write a revision on a branch of its own. Without a distinguishing metadata
/// hash it would be addressed as, and so be, the revision the parent's own line
/// holds at that number.
pub(crate) async fn write_branch_revision(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    revision_number: u64,
    distinguisher: u8,
) -> Hash {
    write_state_revision(repository, parent, revision_number, revision(distinguisher)).await
}

/// Write a line of `count` revisions numbered from `first_revision_number`,
/// returning them oldest first.
pub(crate) async fn write_line(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    first_revision_number: u64,
    count: u64,
) -> Vec<Hash> {
    let mut line = Vec::new();
    let mut parent = parent;
    for offset in 0..count {
        parent = write_revision(repository, parent, first_revision_number + offset).await;
        line.push(parent);
    }
    line
}

/// Store the repository's metadata, naming `default_branch` its default branch, and that branch's
/// own, which planning a push reads.
pub(crate) async fn store_repository_metadata(
    repository: &Arc<RepositoryContext>,
    default_branch: BranchId,
) {
    let mut metadata = Metadata::new();
    for (key, value) in [
        (lore_revision::repository::NAME, "pushed"),
        (lore_revision::repository::DESCRIPTION, ""),
        (lore_revision::repository::DEFAULT_BRANCH_NAME, "main"),
        (lore_revision::repository::CREATOR, ""),
    ] {
        metadata
            .set_string(key, value)
            .expect("describing the repository");
    }
    metadata
        .set_context(lore_revision::repository::DEFAULT_BRANCH, default_branch)
        .expect("naming the default branch");
    metadata
        .set_u64(lore_revision::repository::CREATED, 0)
        .expect("dating the repository");
    let metadata = metadata
        .serialize(repository.clone())
        .await
        .expect("writing the repository metadata");
    lore_revision::repository::metadata_store_hash(repository.clone(), metadata)
        .await
        .expect("storing the repository metadata");

    let mut branch_metadata = Metadata::new();
    branch_metadata
        .set_string("name", "main")
        .expect("naming the branch");
    let branch_metadata = branch_metadata
        .serialize(repository.clone())
        .await
        .expect("writing the branch metadata");
    lore_revision::branch::mutable_store_metadata(
        repository.clone(),
        default_branch,
        branch_metadata,
    )
    .await
    .expect("storing the branch metadata");
}

/// A repository on in-memory stores whose mutable store runs `hook` before each load, store,
/// compare-and-swap and list it forwards.
pub(crate) async fn hooked_repository(
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
) -> Arc<RepositoryContext> {
    answering_repository(hook, None).await
}

/// [`hooked_repository`] whose mutable store also runs `answered`, if any, after each load, store
/// and compare-and-swap it forwards that the store answers without an error.
pub(crate) async fn answering_repository(
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
    answered: Option<Answered>,
) -> Arc<RepositoryContext> {
    let stores = null_repository().await;
    Arc::new(RepositoryContext::new_null_context(
        stores.immutable_store(),
        HookedStore::wrap(
            stores
                .try_mutable_store_arc()
                .expect("a null context holds a write token"),
            hook,
            answered,
        ),
        allow_all_repositories(),
    ))
}

/// Stores local metadata of branch `id` of `writer` with `stack` as its stack, recording `scope`
/// where it is set.
pub(crate) async fn store_local_metadata(
    writer: &Arc<RepositoryContext>,
    id: BranchId,
    stack: Vec<BranchPoint>,
    scope: Option<lore_revision::scope::ScopeId>,
) {
    let mut metadata = lore_revision::metadata::Metadata::new();
    metadata_populate(
        &mut metadata,
        id,
        &id.to_string(),
        default_category(),
        "creator",
        1,
        stack,
    )
    .expect("populating the branch's metadata");
    if let Some(scope) = scope {
        metadata
            .set_binary(SCOPE, scope.data())
            .expect("recording the scope");
    }
    let hash = metadata
        .serialize(writer.clone())
        .await
        .expect("storing the branch's metadata");
    mutable_store_metadata(writer.clone(), id, hash)
        .await
        .expect("storing the branch's local metadata hash");
}
