// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::types::LockResource;
use lore_revision::lock::LockError;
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

/// `count` resources of one branch, each a path of its own.
fn resources(count: usize) -> Vec<LockResource> {
    let branch = BranchId::from(uuid::Uuid::now_v7());
    (0..count)
        .map(|index| assemble_resource_for_path(format!("File{index}.umap"), branch))
        .collect()
}

/// The paths `store` holds locks on in `repository`, each with its owner, sorted.
async fn held(store: &LocalLockStore, repository: RepositoryId) -> Vec<(String, String)> {
    let mut held: Vec<(String, String)> = store
        .query_locks(LockQuery::Repository(repository))
        .await
        .expect("the held locks can be queried")
        .into_iter()
        .map(|lock| (lock.resource.description, lock.owner))
        .collect();
    held.sort();
    held
}

/// An unlock of three resources of which one has no lock, whichever it is, releases the locks on
/// the other two and answers those two in the order named, for a caller held to its own locks and
/// for one that is not.
#[tokio::test]
async fn an_unlock_releases_the_locks_held_beside_a_resource_without_one() {
    for validate_user in [true, false] {
        for missing in 0..3 {
            let store = LocalLockStore::default();
            let repository = RepositoryId::from(uuid::Uuid::now_v7());
            let named = resources(3);
            let mut locked = named.clone();
            locked.remove(missing);
            store
                .lock_resources("user_A", repository, &locked)
                .await
                .expect("the locks are taken");

            let released = store
                .unlock_resources("user_A", validate_user, repository, &named)
                .await
                .expect("the unlock releases what is held");

            assert_eq!(released, locked, "missing {missing}");
            assert_eq!(held(&store, repository).await, [], "missing {missing}");
        }
    }
}

/// An unlock none of whose resources has a lock, one named alone or several, fails as not found.
#[tokio::test]
async fn an_unlock_of_resources_without_a_lock_is_not_found() {
    for validate_user in [true, false] {
        for count in [1, 3] {
            let store = LocalLockStore::default();
            let repository = RepositoryId::from(uuid::Uuid::now_v7());

            let error = store
                .unlock_resources("user_A", validate_user, repository, &resources(count))
                .await
                .expect_err("no lock is there to release");

            assert!(matches!(error, LockError::LockNotFound(_)), "{error:?}");
        }
    }
}

/// An unlock that names a lock another user holds, wherever it stands beside a lock of the
/// caller's and a resource without one, fails as not owned and releases nothing.
#[tokio::test]
async fn an_unlock_naming_a_lock_of_another_user_releases_nothing() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let store = LocalLockStore::default();
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let [own, others, unlocked]: [LockResource; 3] =
            resources(3).try_into().expect("three resources");
        store
            .lock_resources("user_A", repository, std::slice::from_ref(&own))
            .await
            .expect("the caller takes a lock");
        store
            .lock_resources("user_B", repository, std::slice::from_ref(&others))
            .await
            .expect("another user takes a lock");
        let before = held(&store, repository).await;
        let named = [own, others, unlocked];

        let error = store
            .unlock_resources(
                "user_A",
                true,
                repository,
                &order.map(|index: usize| named[index].clone()),
            )
            .await
            .expect_err("a lock another user holds fails the unlock");

        assert!(
            matches!(error, LockError::LockNotOwned(_)),
            "order {order:?}: {error:?}"
        );
        assert_eq!(held(&store, repository).await, before, "order {order:?}");
    }
}

/// A release of a user's own locks leaves a lock that another user has taken since they were checked
/// as it is, and releases the others.
#[tokio::test]
async fn a_release_of_a_users_locks_leaves_one_another_user_took() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let named = resources(3);
    for (user, resource) in [("user_A", 0), ("user_B", 1), ("user_A", 2)] {
        store
            .lock_resources(user, repository, &named[resource..=resource])
            .await
            .expect("each user takes a lock");
    }

    let released = store.release(repository, named.iter(), Some("user_A"));

    assert_eq!(released, [named[0].clone(), named[2].clone()]);
    assert_eq!(
        held(&store, repository).await,
        [(named[1].description.clone(), "user_B".to_string())]
    );
}

/// Runs `step` over and over on a task of its own, until the set it is spawned in drops.
fn keep_doing<Fut: Future<Output = ()> + Send>(
    tasks: &mut tokio::task::JoinSet<()>,
    mut step: impl FnMut() -> Fut + Send + 'static,
) {
    lore_base::lore_spawn!(tasks, async move {
        loop {
            step().await;
            tokio::task::yield_now().await;
        }
    });
}

/// How many of `rounds` times `user` finds the lock on `resource` gone where they release it, each
/// time after they took it.
async fn locks_lost(
    store: &LocalLockStore,
    repository: RepositoryId,
    (user, resource): (&str, &LockResource),
    rounds: usize,
) -> usize {
    let resource = std::slice::from_ref(resource);
    let (mut taken, mut lost) = (0, 0);
    while taken < rounds {
        if store
            .lock_resources(user, repository, resource)
            .await
            .is_ok()
        {
            taken += 1;
            let released = store
                .unlock_resources(user, true, repository, resource)
                .await;
            lost += usize::from(released.is_err());
        }
    }
    lost
}

/// An unlock never releases a lock another user takes while it runs: one user unlocks a resource in
/// a loop, beside another who takes and releases its lock and finds it held each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unlock_releases_no_lock_another_user_takes_while_it_runs() {
    let store = Arc::new(LocalLockStore::default());
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let named = resources(1);
    let mut tasks = tokio::task::JoinSet::new();
    keep_doing(&mut tasks, {
        let (store, named) = (store.clone(), named.clone());
        move || {
            let (store, named) = (store.clone(), named.clone());
            async move {
                let _ = store
                    .unlock_resources("user_A", true, repository, &named)
                    .await;
            }
        }
    });

    let lost = locks_lost(&store, repository, ("user_B", &named[0]), 20_000).await;

    assert_eq!(lost, 0, "locks gone before their holder released them");
}

/// A refused acquisition gives back the locks it took, and no other user's, where the same user
/// releases one of them meanwhile and another user takes it: one user acquires a batch whose last
/// lock is taken, in a loop, and unlocks its first in another, beside a second user who takes and
/// releases that first lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_refused_acquisition_gives_back_its_own_locks_alone() {
    let store = Arc::new(LocalLockStore::default());
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let named = resources(100);
    let (first, last) = (named[0].clone(), named[99].clone());
    store
        .lock_resources("user_C", repository, std::slice::from_ref(&last))
        .await
        .expect("the last lock is taken");
    let mut tasks = tokio::task::JoinSet::new();
    keep_doing(&mut tasks, {
        let (store, named) = (store.clone(), named.clone());
        move || {
            let (store, named) = (store.clone(), named.clone());
            async move {
                store
                    .lock_resources("user_A", repository, &named)
                    .await
                    .expect_err("another user holds the last lock");
            }
        }
    });
    keep_doing(&mut tasks, {
        let (store, first) = (store.clone(), first.clone());
        move || {
            let (store, first) = (store.clone(), first.clone());
            async move {
                let _ = store
                    .unlock_resources("user_A", true, repository, &[first])
                    .await;
            }
        }
    });

    let lost = locks_lost(&store, repository, ("user_B", &first), 20_000).await;
    tasks.shutdown().await;

    assert_eq!(lost, 0, "locks gone before their holder released them");
    assert_eq!(
        held(&store, repository).await,
        [(last.description, "user_C".to_string())]
    );
}

/// An unlock by a caller not held to its own locks releases another user's.
#[tokio::test]
async fn an_unlock_that_checks_no_owner_releases_a_lock_of_another_user() {
    let store = LocalLockStore::default();
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let named = resources(2);
    store
        .lock_resources("user_A", repository, &named[..1])
        .await
        .expect("the caller takes a lock");
    store
        .lock_resources("user_B", repository, &named[1..])
        .await
        .expect("another user takes a lock");

    let released = store
        .unlock_resources("user_A", false, repository, &named)
        .await
        .expect("the unlock checks no owner");

    assert_eq!(released, named);
    assert_eq!(held(&store, repository).await, []);
}
