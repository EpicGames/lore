// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops a storage open of an instance at its check before it opens the stores, and
//! the tests of the waits of the open that give way at a cancel.
//!
//! A stopped open completes with the cancelled status, `COMPLETE` once then `END`, and delivers no
//! `STORAGE_OPENED`, and the process holds no claim on the instance's stores after it. The stores
//! then open again, and a put, a get and a flush on the handle succeed. The instance's immutable
//! store carries the top-level `pack` directory of a store an earlier release created, which the
//! open upgrades: a stop before the immutable store opens leaves it for the next open, and a stop
//! once it opened leaves it upgraded.

use std::path::Path;

use lore::interface::LoreEventCallback;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::fs::lock::FSLock;
use lore_base::test_util::TempDir;
use lore_error_set::FfiError;
use lore_revision::interface::LoreGlobalArgs;

use super::Queued;
use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::distinct_sites;
use super::globals_with_token;
use super::until;
use super::within_ten_seconds;
use crate::call::test_support::opened_handle_id;
use crate::call::test_support::recording_callback;
use crate::revision_graph::support::close_handle;

/// The arguments of a storage open of the instance at `root`.
fn open_args(root: &Path) -> lore::storage::open::LoreStorageOpenArgs {
    lore::storage::open::LoreStorageOpenArgs {
        repository_path: root.display().to_string().into(),
        ..Default::default()
    }
}

/// The storage open of the instance at `root` with `globals`.
fn open_with(
    root: &Path,
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    lore::storage::open::open(globals, open_args(root), callback)
}

/// [`globals_with_token`], made with `no_block` where `no_block` is set.
fn open_globals(root: &Path, token: u32, no_block: u8) -> LoreGlobalArgs {
    LoreGlobalArgs {
        no_block,
        ..globals_with_token(root, token)
    }
}

/// The directory of the store `store` of the instance at `root`.
fn store_directory(root: &Path, store: &str) -> std::path::PathBuf {
    root.join(".lore").join(store)
}

/// The lock file of the store `store` of the instance at `root`.
fn store_lock_path(root: &Path, store: &str) -> std::path::PathBuf {
    store_directory(root, store).join("lock")
}

/// The top-level `pack` directory of the immutable store of the instance at `root`, which only a
/// store an earlier release created holds, and which an open of the store upgrades away.
fn legacy_pack_directory(root: &Path) -> std::path::PathBuf {
    store_directory(root, "immutable").join("pack")
}

/// An instance at a new directory of `prefix` whose immutable store an earlier release created.
async fn instance_with_a_legacy_store(prefix: &str) -> TempDir {
    let root = TempDir::new(prefix);
    crate::call::new_local_repository(root.path()).await;
    std::fs::create_dir_all(legacy_pack_directory(root.path())).expect("make the pack directory");
    root
}

/// Asserts that the process holds no claim on the store `store` of the instance at `root`: the
/// store's flock can be taken.
async fn assert_store_unclaimed(root: &Path, store: &str) {
    assert!(
        FSLock::try_acquire_exact_path(&store_lock_path(root, store))
            .await
            .expect("looks at the flock")
            .is_some(),
        "no claim on the {store} store"
    );
}

/// Asserts that the process holds no claim on the stores of the instance at `root`.
async fn assert_stores_unclaimed(root: &Path) {
    for store in ["immutable", "mutable"] {
        assert_store_unclaimed(root, store).await;
    }
}

/// The handle `events` report opened.
fn opened(events: &Recorded) -> LoreStore {
    LoreStore {
        handle_id: opened_handle_id(&events.lock().unwrap()).expect("the open reports its handle"),
    }
}

/// Whether `events` report a handle opened.
fn reports_a_handle(events: &Recorded) -> bool {
    opened_handle_id(&events.lock().unwrap()).is_some()
}

/// Opens the stores of the instance at `root` with no token, then a put, a get and a flush on the
/// handle succeed, and the handle is closed.
async fn opens_again(root: &Path, round: usize) {
    let handle = super::open_handle(root).await;
    super::storage::carry_on(root, handle, round).await;
    close_handle(handle).await;
}

/// Asserts what holds for an open cancelled at a stop, recorded in `events`: `COMPLETE` once with
/// the cancelled status and `END` once, and no handle opened.
fn assert_stopped(events: &Recorded) {
    assert_completed_once(events, Cancelled.ffi_code());
    assert!(!reports_a_handle(events), "no handle opened");
}

/// Sweeps the storage open of an instance, made with `no_block` where `no_block` is set: counts its
/// checks and waits run to its end, then stops it once at each, and after each stop the process
/// holds no claim on the stores, the store an earlier release created is not upgraded yet, and the
/// stores open again.
async fn sweep_open(prefix: &str, no_block: u8) {
    let root = TempDir::new(prefix);
    crate::call::new_local_repository(root.path()).await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = open_with(
        root.path(),
        open_globals(root.path(), token, no_block),
        callback,
    )
    .await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the open succeeds");
    assert_completed_once(&events, 0);
    close_handle(opened(&events)).await;
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        [("lore/src/storage/open.rs".to_string(), 1)].into(),
        "the open checks where it is documented to"
    );

    for (round, location) in distinct_sites(&counted).into_values().enumerate() {
        std::fs::create_dir_all(legacy_pack_directory(root.path())).expect("make the pack dir");
        let sweep = start_sweep_at(&within, location);
        let (events, callback) = recording_callback();
        let status = open_with(
            root.path(),
            open_globals(root.path(), token, no_block),
            callback,
        )
        .await;
        end_sweep(&sweep);
        assert_eq!(sweep.stopped_at(), Some(location), "stopped at its check");
        assert_eq!(status, Cancelled.ffi_code());
        assert_stopped(&events);
        assert_stores_unclaimed(root.path()).await;
        assert!(
            legacy_pack_directory(root.path()).is_dir(),
            "the store is not upgraded yet"
        );
        opens_again(root.path(), round).await;
        assert!(!legacy_pack_directory(root.path()).exists(), "upgraded");
    }
    lore::cancel::destroy(token);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_storage_open_before_it_opens_the_stores() {
    sweep_open("lore-check-sweep-storage-open-", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_storage_open_made_with_no_block_before_it_opens_the_stores() {
    sweep_open("lore-check-sweep-storage-open-no-block-", 1).await;
}

/// Starts a storage open of the instance at `root`, carrying `token`, and answers it with the
/// events it delivers.
fn start_open(root: &Path, token: u32) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(lore::storage::open::open(
        open_globals(root, token, 0),
        open_args(root),
        callback
    ));
    (call, events)
}

/// Takes the lock of the store `store` of the instance at `root` through a lock file of the test's
/// own, as another process takes it.
async fn hold_store_elsewhere(root: &Path, store: &str) -> FSLock {
    FSLock::acquire_exact_path(&store_lock_path(root, store))
        .await
        .expect("takes the store's lock")
}

/// Cancels `open`, which waits in `file` where `queued` found it, and which completes as cancelled,
/// as `events` record.
async fn cancel_waiting_open(
    queued: Queued,
    file: &str,
    open: tokio::task::JoinHandle<i32>,
    events: &Recorded,
) {
    let stopped_in = queued.cancel();
    assert!(stopped_in.ends_with(file), "stopped in {stopped_in}");
    assert_eq!(within_ten_seconds(open).await, Cancelled.ffi_code());
    assert_stopped(events);
}

/// An open queued behind an immutable store another process holds stops at a cancel before the
/// store opens, so the store is not upgraded, and leaves that process's hold and an open with no
/// token started beside it to go on, which upgrades the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_waiting_for_an_immutable_store_another_process_holds_stops_at_a_cancel() {
    let root = instance_with_a_legacy_store("lore-cancel-storage-open-immutable-").await;
    let elsewhere = hold_store_elsewhere(root.path(), "immutable").await;

    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, 2);
    let (cancelled, events) = start_open(root.path(), token);
    queued.waiting().await;
    let (without_token, without_token_events) = start_open(root.path(), 0);
    cancel_waiting_open(
        queued,
        "lore-storage/src/local/store_lock.rs",
        cancelled,
        &events,
    )
    .await;

    assert!(!without_token.is_finished(), "the open with no token waits");
    assert!(legacy_pack_directory(root.path()).is_dir(), "not upgraded");
    drop(elsewhere);
    assert_eq!(within_ten_seconds(without_token).await, 0);
    assert!(!legacy_pack_directory(root.path()).exists(), "upgraded");
    close_handle(opened(&without_token_events)).await;
    opens_again(root.path(), 0).await;
    lore::cancel::destroy(token);
}

/// Cancels an open queued behind another open of the store `store` in this process, which waits
/// for a hold another process has on that store, then lets go of the hold. The other open, whose
/// events are returned with its instance, goes on and succeeds.
async fn cancel_an_open_waiting_for_another_open(prefix: &str, store: &str) -> (TempDir, Recorded) {
    let root = instance_with_a_legacy_store(prefix).await;
    let elsewhere = hold_store_elsewhere(root.path(), store).await;
    let lock =
        lore_storage::local::store_lock::StoreLock::new(store_directory(root.path(), store), false)
            .expect("the store's lock");
    let (first, first_events) = start_open(root.path(), 0);
    assert!(until(|| lock.gate_is_taken()).await, "the first open waits");

    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, 2);
    let (cancelled, events) = start_open(root.path(), token);
    queued.waiting().await;
    cancel_waiting_open(
        queued,
        "lore-revision/src/repository.rs",
        cancelled,
        &events,
    )
    .await;

    assert!(!first.is_finished(), "the first open waits");
    drop(elsewhere);
    assert_eq!(within_ten_seconds(first).await, 0);
    lore::cancel::destroy(token);
    (root, first_events)
}

/// An open queued behind another open of the same immutable store in this process stops at a
/// cancel, and leaves that open to go on once the other process lets go of the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_waiting_for_another_open_of_its_immutable_store_stops_at_a_cancel() {
    let (root, first_events) = cancel_an_open_waiting_for_another_open(
        "lore-cancel-storage-open-immutable-init-",
        "immutable",
    )
    .await;
    assert!(!legacy_pack_directory(root.path()).exists(), "upgraded");
    close_handle(opened(&first_events)).await;
    opens_again(root.path(), 0).await;
}

/// An open queued behind a mutable store another process holds stops at a cancel once the
/// immutable store opened, which leaves that store upgraded and unclaimed, and the stores open
/// again once the other process lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_waiting_for_a_mutable_store_another_process_holds_stops_at_a_cancel() {
    let root = instance_with_a_legacy_store("lore-cancel-storage-open-mutable-").await;
    let elsewhere = hold_store_elsewhere(root.path(), "mutable").await;

    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, 2);
    let (cancelled, events) = start_open(root.path(), token);
    queued.waiting().await;
    cancel_waiting_open(
        queued,
        "lore-storage/src/local/store_lock.rs",
        cancelled,
        &events,
    )
    .await;

    assert!(!legacy_pack_directory(root.path()).exists(), "upgraded");
    assert_store_unclaimed(root.path(), "immutable").await;
    drop(elsewhere);
    assert_stores_unclaimed(root.path()).await;
    opens_again(root.path(), 0).await;
    lore::cancel::destroy(token);
}

/// An open queued behind another open of the same mutable store in this process stops at a cancel,
/// and leaves that open to go on once the other process lets go of the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_waiting_for_another_open_of_its_mutable_store_stops_at_a_cancel() {
    let (root, first_events) = cancel_an_open_waiting_for_another_open(
        "lore-cancel-storage-open-mutable-init-",
        "mutable",
    )
    .await;
    close_handle(opened(&first_events)).await;
    assert_stores_unclaimed(root.path()).await;
    opens_again(root.path(), 0).await;
}

/// An open whose stores the process keeps from an earlier handle, without its claims, queued behind
/// an immutable store another process holds, stops at a cancel as it claims them, and the stores
/// open again once the other process lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_waiting_to_claim_stores_the_process_keeps_stops_at_a_cancel() {
    let root = TempDir::new("lore-cancel-storage-open-claim-");
    crate::call::new_local_repository(root.path()).await;
    let handle = super::open_handle(root.path()).await;
    let kept = (
        lore::storage::handle::immutable_for_test(handle).expect("the immutable store"),
        lore::storage::handle::mutable_for_test(handle).expect("the mutable store"),
    );
    close_handle(handle).await;
    let elsewhere = hold_store_elsewhere(root.path(), "immutable").await;

    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, 2);
    let (cancelled, events) = start_open(root.path(), token);
    queued.waiting().await;
    cancel_waiting_open(
        queued,
        "lore-storage/src/local/store_lock.rs",
        cancelled,
        &events,
    )
    .await;

    drop(elsewhere);
    assert_stores_unclaimed(root.path()).await;
    opens_again(root.path(), 0).await;
    drop(kept);
    lore::cancel::destroy(token);
}

/// An open of stores in memory has no check or wait, so once it starts it runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storage_open_in_memory_has_no_check() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = lore::storage::open::open(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        lore::storage::open::LoreStorageOpenArgs {
            in_memory: 1,
            ..Default::default()
        },
        callback,
    )
    .await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the open succeeds");
    assert_completed_once(&events, 0);
    assert!(counting.sites().is_empty(), "no check or wait");
    lore::storage::handle::unregister(opened(&events));
    lore::cancel::destroy(token);
}
