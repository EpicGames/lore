// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_revision::lock::LockQuery;
use lore_revision::lock::LockStore;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_server::lock::store::*;

#[tokio::test]
async fn locking_a_resource_held_by_another_owner_states_the_reason() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::default();
    let resource = assemble_resource_for_path("Map.umap", BranchId::default());

    store
        .lock_resources("user_A", repository, std::slice::from_ref(&resource))
        .await
        .expect("the first owner acquires the lock");

    let error = store
        .lock_resources("user_B", repository, &[resource])
        .await
        .expect_err("a second owner is refused");

    assert_eq!(error.to_string(), "resource already locked");
}

#[tokio::test]
async fn a_refused_batch_keeps_none_of_the_locks_it_took() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::default();
    let branch = BranchId::default();
    let contended = assemble_resource_for_path("Contended.umap", branch);
    let free = assemble_resource_for_path("Free.umap", branch);

    store
        .lock_resources("user_A", repository, std::slice::from_ref(&contended))
        .await
        .expect("the first owner acquires the contended lock");

    store
        .lock_resources("user_B", repository, &[free.clone(), contended])
        .await
        .expect_err("the batch is refused");

    let held = store
        .query_locks(LockQuery::Repository(repository))
        .await
        .expect("the held locks can be queried");

    assert_eq!(held.len(), 1, "the refused batch left a lock behind");
    assert_eq!(held[0].owner, "user_A");

    let by_path = LockQuery::HashRepository(free.hash, repository);
    assert!(
        store
            .query_locks(by_path.clone())
            .await
            .expect("the path's locks can be queried")
            .is_empty(),
        "the refused batch left its lock in the query by path hash"
    );
    store
        .lock_resources("user_C", repository, std::slice::from_ref(&free))
        .await
        .expect("the path locks again");
    let found = store
        .query_locks(by_path)
        .await
        .expect("the path's locks can be queried");
    assert_eq!(found.len(), 1, "the path's lock is listed once");
    assert_eq!(found[0].owner, "user_C");
}

#[tokio::test]
async fn a_query_by_path_hash_finds_the_path_s_locks_on_every_branch_of_the_repository() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let other_repository = RepositoryId::from(uuid::Uuid::now_v7());
    let branches = [
        BranchId::from(uuid::Uuid::now_v7()),
        BranchId::from(uuid::Uuid::now_v7()),
    ];
    for branch in branches {
        store
            .lock_resources(
                "user_A",
                repository,
                &[assemble_resource_for_path("Map.umap", branch)],
            )
            .await
            .expect("the path locks on each branch");
    }
    store
        .lock_resources(
            "user_A",
            repository,
            &[assemble_resource_for_path("Other.umap", branches[0])],
        )
        .await
        .expect("another path locks");
    store
        .lock_resources(
            "user_A",
            other_repository,
            &[assemble_resource_for_path("Map.umap", branches[0])],
        )
        .await
        .expect("the path locks in another repository");

    let hash = assemble_resource_for_path("Map.umap", branches[0]).hash;
    let mut found: Vec<BranchId> = store
        .query_locks(LockQuery::HashRepository(hash, repository))
        .await
        .expect("the query answers")
        .into_iter()
        .map(|lock| lock.resource.branch)
        .collect();
    found.sort();
    let mut expected = branches.to_vec();
    expected.sort();
    assert_eq!(found, expected);

    store
        .unlock_resources(
            "user_A",
            true,
            repository,
            &[assemble_resource_for_path("Map.umap", branches[0])],
        )
        .await
        .expect("the path unlocks on one branch");
    let found: Vec<BranchId> = store
        .query_locks(LockQuery::HashRepository(hash, repository))
        .await
        .expect("the query answers")
        .into_iter()
        .map(|lock| lock.resource.branch)
        .collect();
    assert_eq!(found, [branches[1]], "an unlocked path leaves the query");
}

#[tokio::test]
async fn a_repository_holds_a_lock_from_its_first_lock_until_its_last_goes() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let branch = BranchId::from(uuid::Uuid::now_v7());
    let first = assemble_resource_for_path("First.umap", branch);
    let second = assemble_resource_for_path("Second.umap", branch);
    assert!(
        !store
            .holds_any(repository)
            .await
            .expect("the store answers")
    );

    store
        .lock_resources("user_A", repository, &[first.clone(), second.clone()])
        .await
        .expect("both paths lock");
    store
        .lock_resources("user_B", repository, std::slice::from_ref(&first))
        .await
        .expect_err("a refused batch changes nothing");
    store
        .unlock_resources("user_A", true, repository, &[first])
        .await
        .expect("one path unlocks");
    assert!(
        store
            .holds_any(repository)
            .await
            .expect("the store answers")
    );

    store
        .unlock_resources("user_A", true, repository, &[second])
        .await
        .expect("the other path unlocks");
    assert!(
        !store
            .holds_any(repository)
            .await
            .expect("the store answers")
    );
}
