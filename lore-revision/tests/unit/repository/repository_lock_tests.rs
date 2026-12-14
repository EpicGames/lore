// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
// Fixtures plant Lore directories and shared stores directly, outside any repository command.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::repository::*;
use lore_storage::ImmutableStore;
use lore_storage::local::immutable_store::ImmutableStoreCreateOptions;

use crate::fs::filesystem_provider::setup_test_execution;

/// **A caller that joins a cached repository lock keeps its own store claims.**
///
/// The holder in the cache owns whichever claims its *creator* supplied, on
/// whichever store objects that command was using. Handing back a cached holder
/// while dropping this caller's claims would leave it holding the repository flock
/// with nothing of its own underneath — the arrangement the containment exists to
/// rule out, arrived at through the cache rather than through a missing argument.
#[tokio::test]
async fn joining_a_cached_repository_lock_returns_the_callers_claims() {
    let dir = lore_base::test_util::TempDir::new("lore-repo-lock-cache-");
    let dot_path = dir.path().join(".lore");
    std::fs::create_dir_all(&dot_path).expect("dot path");

    let store = lore_storage::local::immutable_store::LocalImmutableStore::new(
        Some(dir.path().to_path_buf()),
        lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
    )
    .await
    .expect("store");

    let claim = |store: Arc<lore_storage::local::immutable_store::LocalImmutableStore>| async move {
        let guard = store
            .hold_for_command()
            .await
            .expect("claim")
            .expect("a disk-backed store claims something");
        lore_storage::local::store_lock::StoreHold::new(vec![guard])
    };

    let (created, left_over) = get_or_create_repository_lock(
        dot_path.clone(),
        claim(store.clone()).await,
        true,
        LockSharing::Shared,
    )
    .await
    .expect("creates");
    assert!(
        left_over.is_empty(),
        "the creator's claims went into the holder, so nothing comes back"
    );

    let (joined, kept) = get_or_create_repository_lock(
        dot_path.clone(),
        claim(store.clone()).await,
        true,
        LockSharing::Shared,
    )
    .await
    .expect("joins");
    assert!(
        Arc::ptr_eq(&created, &joined),
        "the second caller must join the cached holder, not make another"
    );
    assert_eq!(
        kept.len(),
        1,
        "and must get its own claims back rather than have them dropped"
    );
}

/// **Another spelling of a repository joins the lock held for it.** A second holder for
/// one directory takes a second flock on it, which excludes the first inside this very
/// process — so the second command would wait for the first to finish.
#[cfg(unix)]
#[tokio::test]
async fn another_spelling_of_a_repository_joins_its_lock() {
    let dir = lore_base::test_util::TempDir::new("lore-repo-lock-spelling-");
    let dot_path = dir.path().join("repo").join(".lore");
    std::fs::create_dir_all(&dot_path).expect("dot path");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(dir.path().join("repo"), &link).expect("links");

    let (first, _) = get_or_create_repository_lock(
        dot_path,
        lore_storage::local::store_lock::StoreHold::default(),
        true,
        LockSharing::Shared,
    )
    .await
    .expect("creates");
    let (second, _) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        get_or_create_repository_lock(
            link.join(".lore"),
            lore_storage::local::store_lock::StoreHold::default(),
            true,
            LockSharing::Shared,
        ),
    )
    .await
    .expect("does not wait on the flock the first spelling took")
    .expect("joins");
    assert!(Arc::ptr_eq(&first, &second), "one directory, one holder");
}

/// **Another spelling of a store directory reaches the same stores.** Two objects on one
/// directory keep separate in-memory state over one flock, so neither learns of the
/// other's writes while that flock stays held.
#[cfg(unix)]
#[tokio::test]
async fn another_spelling_of_a_store_directory_reaches_the_same_stores() {
    let dir = lore_base::test_util::TempDir::new("lore-store-cache-spelling-");
    let real = dir.path().join("real");
    std::fs::create_dir_all(&real).expect("store root");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("links");

    let immutable =
        create_immutable_store_at_path(real.clone(), ImmutableStoreCreateOptions::none(), false)
            .await
            .expect("creates")
            .0;
    let again =
        create_immutable_store_at_path(link.clone(), ImmutableStoreCreateOptions::none(), false)
            .await
            .expect("reaches it")
            .0;
    assert!(
        Arc::ptr_eq(&immutable, &again),
        "one directory, one immutable store"
    );

    let mutable = create_mutable_store_at_path(real, immutable.clone())
        .await
        .expect("creates")
        .0;
    let again = create_mutable_store_at_path(link, immutable)
        .await
        .expect("reaches it")
        .0;
    assert!(
        Arc::ptr_eq(&mutable, &again),
        "one directory, one mutable store"
    );
}

/// Whether `future`, a caller of the lock of the Lore directory at `dot_path`, waits at the gate
/// once polled: it is pending, and counted by `waiting`, the gate's count of the callers of its
/// kind waiting there, which drops the caller once it is admitted.
async fn waits_at_gate(
    future: std::pin::Pin<&mut impl std::future::Future>,
    dot_path: &std::path::Path,
    waiting: fn(&std::path::Path) -> usize,
) -> bool {
    futures::poll!(future).is_pending() && waiting(dot_path) == 1
}

/// The lock of the Lore directory at `dot_path`, as a command that shares it takes it.
fn shared(
    dot_path: &std::path::Path,
) -> impl std::future::Future<
    Output = Result<
        (
            Arc<RepositoryLock>,
            lore_storage::local::store_lock::StoreHold,
        ),
        RepositoryError,
    >,
> {
    get_or_create_repository_lock(
        dot_path.to_path_buf(),
        lore_storage::local::store_lock::StoreHold::default(),
        true,
        LockSharing::Shared,
    )
}

/// The lock of the Lore directory at `dot_path`, as a command that holds it alone takes it.
fn exclusive(
    dot_path: &std::path::Path,
) -> impl std::future::Future<
    Output = Result<
        (
            Arc<RepositoryLock>,
            lore_storage::local::store_lock::StoreHold,
        ),
        RepositoryError,
    >,
> {
    get_or_create_repository_lock(
        dot_path.to_path_buf(),
        lore_storage::local::store_lock::StoreHold::default(),
        true,
        LockSharing::Exclusive,
    )
}

/// A Lore directory of its own for a lock test, under `root`.
fn lock_directory(root: &lore_base::test_util::TempDir) -> std::path::PathBuf {
    let dot_path = root.path().join(".lore");
    std::fs::create_dir_all(&dot_path).expect("dot path");
    dot_path
}

/// **An exclusive holder shares with no other command of its process.** It waits for the
/// shared holder to be released, and a command that comes while it is held waits for it, rather
/// than joining it as commands join a shared holder.
#[tokio::test]
async fn an_exclusive_repository_lock_waits_for_and_keeps_out_shared_holders() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = lore_base::test_util::TempDir::new("lore-repo-lock-exclusive-");
            let dot_path = lock_directory(&dir);

            let (first, _) = shared(&dot_path).await.expect("creates");
            let mut alone = std::pin::pin!(exclusive(&dot_path));
            assert!(
                waits_at_gate(alone.as_mut(), &dot_path, exclusive_callers_waiting).await,
                "the exclusive holder must wait while a shared one is held"
            );

            drop(first);
            let (alone, _) = tokio::time::timeout(std::time::Duration::from_secs(5), alone)
                .await
                .expect("is admitted once the shared holder is released")
                .expect("creates");

            let mut later = std::pin::pin!(shared(&dot_path));
            assert!(
                waits_at_gate(later.as_mut(), &dot_path, shared_callers_waiting).await,
                "a shared holder must wait while the exclusive one is held"
            );

            drop(alone);
            tokio::time::timeout(std::time::Duration::from_secs(5), later)
                .await
                .expect("is admitted once the exclusive holder is released")
                .expect("creates");
        })
        .await;
}

/// Commands that keep a shared holder alive by overlapping do not keep a caller waiting to hold
/// the lock alone out for good: once it waits, the shared holder admits no more commands, and
/// the next one waits behind it.
#[tokio::test]
async fn a_waiting_exclusive_caller_is_not_starved_by_overlapping_shared_holders() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = lore_base::test_util::TempDir::new("lore-repo-lock-starve-");
            let dot_path = lock_directory(&dir);

            let (first, _) = shared(&dot_path).await.expect("creates");
            let mut alone = std::pin::pin!(exclusive(&dot_path));
            assert!(
                waits_at_gate(alone.as_mut(), &dot_path, exclusive_callers_waiting).await,
                "the exclusive caller waits"
            );

            // A command that would overlap the first and keep the holder alive.
            let mut second = std::pin::pin!(shared(&dot_path));
            assert!(
                waits_at_gate(second.as_mut(), &dot_path, shared_callers_waiting).await,
                "a shared command that comes while the exclusive caller waits joins no holder"
            );

            drop(first);
            let (alone, _) = tokio::time::timeout(std::time::Duration::from_secs(5), alone)
                .await
                .expect("is admitted once the holder it waited for is released")
                .expect("creates");
            assert!(
                waits_at_gate(second.as_mut(), &dot_path, shared_callers_waiting).await,
                "the shared command waits for the exclusive holder"
            );

            drop(alone);
            tokio::time::timeout(std::time::Duration::from_secs(5), second)
                .await
                .expect("is admitted once the exclusive holder is released")
                .expect("creates");
        })
        .await;
}

/// A caller that gives up waiting to hold the lock alone, as a command dropped while it waits
/// does, is no longer counted as waiting: shared commands that came while it waited join the
/// holder it waited for, and later ones join it at once.
#[tokio::test]
async fn an_exclusive_caller_dropped_while_it_waits_lets_shared_callers_join() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let dir = lore_base::test_util::TempDir::new("lore-repo-lock-cancel-");
            let dot_path = lock_directory(&dir);

            let (first, _) = shared(&dot_path).await.expect("creates");
            let mut alone = Box::pin(exclusive(&dot_path));
            assert!(
                waits_at_gate(alone.as_mut(), &dot_path, exclusive_callers_waiting).await,
                "the exclusive caller waits"
            );
            assert_eq!(exclusive_callers_waiting(&dot_path), 1);
            let mut queued = std::pin::pin!(shared(&dot_path));
            assert!(
                waits_at_gate(queued.as_mut(), &dot_path, shared_callers_waiting).await,
                "a shared caller that comes meanwhile queues behind the exclusive one"
            );

            drop(alone);

            assert_eq!(exclusive_callers_waiting(&dot_path), 0);
            let (joined, _) = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
                .await
                .expect("the queued caller is admitted once the exclusive one gives up")
                .expect("joins");
            assert!(
                Arc::ptr_eq(&first, &joined),
                "the queued caller joins the holder alive"
            );
            let (later, _) = futures::FutureExt::now_or_never(shared(&dot_path))
                .expect("a later caller does not wait")
                .expect("joins");
            assert!(
                Arc::ptr_eq(&first, &later),
                "a later caller joins it at once"
            );
        })
        .await;
}

/// The remote the instances planted for the immutable store's hold name.
const HOLD_REMOTE: &str = "lore://example.invalid/repository";

/// Plants the Lore directory of an instance at `root`, with a repository ID and the config
/// `config`.
fn plant_instance(root: &std::path::Path, config: &str) {
    let dot = root.join(DOT_LORE);
    std::fs::create_dir_all(&dot).expect("make the Lore directory");
    std::fs::write(dot.join(ID), [7u8; 16]).expect("write the repository ID");
    std::fs::write(dot.join(CONFIG), config).expect("write the config");
}

/// Takes the lock of the store directory `store` through a lock file of its own, as another
/// process takes it, or `None` where anything holds it.
async fn take_elsewhere(store: &std::path::Path) -> Option<lore_base::fs::lock::FSLock> {
    lore_base::fs::lock::FSLock::try_acquire_exact_path(&store.join("lock"))
        .await
        .expect("looks at the flock")
}

/// **Holding the immutable store in a directory holds its lock** until the hold is dropped, and
/// answers busy while another process holds that store.
#[tokio::test]
async fn holding_the_immutable_store_holds_its_lock_until_dropped() {
    let root = lore_base::test_util::TempDir::new("lore-hold-store-");
    let store = root.path().join("immutable");
    std::fs::create_dir(&store).expect("make the store");

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let ImmutableStoreHold::Held(hold) = try_hold_immutable_store(root.path()).await else {
                panic!("the store is held");
            };
            assert!(
                take_elsewhere(&store).await.is_none(),
                "the hold keeps the store's flock"
            );
            drop(hold);

            let other = take_elsewhere(&store)
                .await
                .expect("the flock goes with the hold");
            assert!(
                matches!(
                    try_hold_immutable_store(root.path()).await,
                    ImmutableStoreHold::Busy
                ),
                "a store another process holds is busy"
            );
            drop(other);
        })
        .await;
}

/// **Holding the immutable store in a directory that holds none holds nothing**, and makes no
/// store directory, which the open then makes as it would without the hold.
#[tokio::test]
async fn holding_a_missing_immutable_store_holds_nothing() {
    let root = lore_base::test_util::TempDir::new("lore-hold-missing-store-");

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert!(matches!(
                try_hold_immutable_store(root.path()).await,
                ImmutableStoreHold::Nothing
            ));
        })
        .await;
    assert!(
        !root.path().join("immutable").exists(),
        "no store directory is made"
    );
}

/// **An open prepared up to its stores holds none of their locks**, and names the immutable store
/// in the instance's Lore directory, which a hold on it then keeps.
#[tokio::test]
async fn a_prepared_open_holds_no_lock_and_names_the_instances_own_store() {
    let root = lore_base::test_util::TempDir::new("lore-prepared-own-store-");
    plant_instance(root.path(), "");
    let store = root.path().join(DOT_LORE).join("immutable");
    std::fs::create_dir(&store).expect("make the store");

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let prepared = prepare_open(root.path(), RepositoryAccess::ReadOnly, None)
                .await
                .expect("prepares the open");
            let other = take_elsewhere(&store).await;
            assert!(
                other.is_some(),
                "the prepared open leaves the store's flock to another process"
            );
            drop(other);

            let directory = prepared
                .immutable_store_directory()
                .expect("the stores are on disk");
            let ImmutableStoreHold::Held(hold) = try_hold_immutable_store(directory).await else {
                panic!("the instance's own store is held");
            };
            assert!(
                take_elsewhere(&store).await.is_none(),
                "the hold keeps the store the open opens"
            );
            drop(hold);
        })
        .await;
}

/// **An open of an instance over a shared store, prepared up to its stores, names the shared
/// store's immutable store**, and nothing in the instance's own Lore directory.
#[tokio::test]
async fn a_prepared_open_names_the_shared_store_the_config_names() {
    use lore_revision::shared_store::SHARED_STORE_CONFIG;
    use lore_revision::shared_store::SHARED_STORE_DIR;
    use lore_revision::shared_store::shared_store_subdir_for_remote;

    let root = lore_base::test_util::TempDir::new("lore-prepared-shared-instance-");
    let base = lore_base::test_util::TempDir::new("lore-prepared-shared-stores-");
    let shared = base
        .path()
        .join(shared_store_subdir_for_remote(HOLD_REMOTE))
        .join(SHARED_STORE_DIR);
    std::fs::create_dir_all(shared.join("immutable")).expect("make the shared store");
    std::fs::write(
        shared.join(SHARED_STORE_CONFIG),
        format!("remote_url = \"{HOLD_REMOTE}\"\n"),
    )
    .expect("write the shared store's config");
    plant_instance(
        root.path(),
        &format!(
            "remote_url = \"{HOLD_REMOTE}\"\n[shared_store_to_use]\nuse_shared_store = true\n\
             shared_store_path = {:?}\n",
            base.path()
        ),
    );
    let offline = crate::fs::filesystem_provider::test_execution_with(
        lore_revision::interface::LoreGlobalArgs {
            offline: 1,
            ..Default::default()
        },
    );

    LORE_CONTEXT
        .scope(offline, async {
            let prepared = prepare_open(root.path(), RepositoryAccess::ReadOnly, None)
                .await
                .expect("prepares the open");
            let directory = prepared
                .immutable_store_directory()
                .expect("the stores are on disk");
            let ImmutableStoreHold::Held(hold) = try_hold_immutable_store(directory).await else {
                panic!("the shared store is held");
            };
            assert!(
                take_elsewhere(&shared.join("immutable")).await.is_none(),
                "the hold keeps the shared store's flock"
            );
            assert!(
                !root.path().join(DOT_LORE).join("immutable").exists(),
                "and nothing of a store in the instance's Lore directory"
            );
            drop(hold);
        })
        .await;
}

/// Runs `work` as a call that its own cancellation cancels, with a sweep that cancels it at its
/// first check or wait that waits, and answers its output, bounded by ten seconds, with where the
/// sweep counted a check or wait.
pub(crate) fn cancelled_at_its_first_wait<F: std::future::Future>(
    work: F,
) -> impl std::future::Future<Output = (F::Output, Vec<&'static std::panic::Location<'static>>)> {
    cancelled_at_its_first_wait_with(lore_revision::interface::LoreGlobalArgs::default(), work)
}

/// [`cancelled_at_its_first_wait`] for a call made with `globals`.
pub(crate) async fn cancelled_at_its_first_wait_with<F: std::future::Future>(
    globals: lore_revision::interface::LoreGlobalArgs,
    work: F,
) -> (F::Output, Vec<&'static std::panic::Location<'static>>) {
    use lore_base::cancellation::test_util;

    let cancellation = lore_revision::runtime::Cancellation::new();
    let sweep = test_util::start_sweep(&cancellation, 1);
    let execution = lore_revision::interface::ExecutionContext::new_client_with_user_id(
        globals,
        lore_revision::relay::EventDispatcher::no_dispatch(),
        "test-user".to_string(),
    )
    .with_cancellation(cancellation);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        LORE_CONTEXT.scope(Arc::new(execution), work),
    )
    .await
    .expect("the cancel ends the wait");
    test_util::end_sweep(&sweep);
    (output, sweep.sites())
}

/// Whether `opened` failed as cancelled at a wait in `repository.rs`, the only check or wait in
/// `sites`.
fn cancelled_at_one_wait<T>(
    opened: &Result<T, RepositoryError>,
    sites: &[&'static std::panic::Location<'static>],
) -> bool {
    matches!(opened, Err(RepositoryError::Cancelled(_)))
        && matches!(sites, [site] if site.file().ends_with("repository.rs"))
}

/// **A cancel stops a shared caller waiting for another caller to take the repository flock**, and
/// the lock is then taken as before.
#[tokio::test]
async fn a_cancel_stops_a_caller_waiting_for_another_to_take_the_repository_flock() {
    let root = lore_base::test_util::TempDir::new("lore-repo-lock-cancel-init-");
    let dot_path = lock_directory(&root);
    let elsewhere = lore_base::fs::lock::FSLock::acquire_directory_lock(&dot_path)
        .await
        .expect("another process takes the repository flock");
    let mut taking = std::pin::pin!(shared(&dot_path));
    assert!(futures::poll!(taking.as_mut()).is_pending());

    let (opened, sites) = cancelled_at_its_first_wait(shared(&dot_path)).await;
    assert!(cancelled_at_one_wait(&opened, &sites), "{sites:?}");

    drop(elsewhere);
    let (held, _) = taking.await.expect("takes the lock");
    let (joined, _) = shared(&dot_path).await.expect("joins the lock");
    assert!(Arc::ptr_eq(&held, &joined));
}

/// **A cancel stops a shared caller waiting for the repository flock** another process holds, and
/// the lock is then taken as before.
#[tokio::test]
async fn a_cancel_stops_a_caller_waiting_for_the_repository_flock() {
    let root = lore_base::test_util::TempDir::new("lore-repo-lock-cancel-flock-");
    let dot_path = lock_directory(&root);
    let elsewhere = lore_base::fs::lock::FSLock::acquire_directory_lock(&dot_path)
        .await
        .expect("another process takes the repository flock");

    let (opened, sites) = cancelled_at_its_first_wait(shared(&dot_path)).await;
    assert!(cancelled_at_one_wait(&opened, &sites), "{sites:?}");

    drop(elsewhere);
    shared(&dot_path).await.expect("takes the lock");
}

/// **A cancel stops an open of the immutable store waiting for another open of it**, which waits
/// for the store's flock another process holds, and the store then opens as before.
#[tokio::test]
async fn a_cancel_stops_an_open_waiting_for_another_open_of_the_immutable_store() {
    let root = lore_base::test_util::TempDir::new("lore-store-open-cancel-immutable-");
    let store = root.path().join("immutable");
    std::fs::create_dir_all(&store).expect("store directory");
    let elsewhere = take_elsewhere(&store)
        .await
        .expect("takes the store's flock");
    let open = || {
        create_immutable_store_at_path(
            root.path().to_path_buf(),
            ImmutableStoreCreateOptions::none(),
            false,
        )
    };
    let mut opening = std::pin::pin!(open());
    assert!(futures::poll!(opening.as_mut()).is_pending());

    let (opened, sites) = cancelled_at_its_first_wait(open()).await;
    assert!(cancelled_at_one_wait(&opened, &sites), "{sites:?}");

    drop(elsewhere);
    let (first, _) = opening.await.expect("opens");
    let (again, _) = open().await.expect("opens");
    assert!(Arc::ptr_eq(&first, &again));
}

/// **A cancel stops an open of the mutable store waiting for another open of it**, which waits for
/// the store's flock another process holds, and the store then opens as before.
#[tokio::test]
async fn a_cancel_stops_an_open_waiting_for_another_open_of_the_mutable_store() {
    let root = lore_base::test_util::TempDir::new("lore-store-open-cancel-mutable-");
    let (immutable, opening) = create_immutable_store_at_path(
        root.path().to_path_buf(),
        ImmutableStoreCreateOptions::none(),
        false,
    )
    .await
    .expect("opens the immutable store");
    drop(opening);
    let store = root.path().join("mutable");
    std::fs::create_dir_all(&store).expect("store directory");
    let elsewhere = take_elsewhere(&store)
        .await
        .expect("takes the store's flock");
    let open = || create_mutable_store_at_path(root.path().to_path_buf(), immutable.clone());
    let mut opening = std::pin::pin!(open());
    assert!(futures::poll!(opening.as_mut()).is_pending());

    let (opened, sites) = cancelled_at_its_first_wait(open()).await;
    assert!(cancelled_at_one_wait(&opened, &sites), "{sites:?}");

    drop(elsewhere);
    let (first, _) = opening.await.expect("opens");
    let (again, _) = open().await.expect("opens");
    assert!(Arc::ptr_eq(&first, &again));
}
