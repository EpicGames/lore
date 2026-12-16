// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps and cancels of the storage flush, the repository flush and garbage collection.

use std::sync::Arc;

use lore::interface::LoreEventCallback;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;

use super::Queued;
use super::Swept;
use super::assert_completed_once;
use super::by_file;
use super::carry_on_with;
use super::distinct_sites;
use super::globals_at;
use super::globals_with_token;
use super::instance_with_changes;
use super::open_handle;
use super::sweep;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;
use crate::call::test_support::without_log_lines;

/// The partition the storage flush sweep writes to.
fn partition() -> Partition {
    Partition::from([0x5a; 16])
}

/// Puts a payload `seed` makes distinct, and a mutable value, through the stores of `handle`, so
/// that both have writes to flush, and returns the payload's address and bytes.
async fn write_through(handle: LoreStore, seed: u64) -> (Address, Vec<u8>) {
    let immutable = lore::storage::handle::immutable_for_test(handle).expect("the immutable store");
    let mutable = lore::storage::handle::mutable_for_test(handle).expect("the mutable store");
    let payload = [seed.to_le_bytes().as_slice(), &[0x5a; 1024]].concat();
    let address = Address {
        hash: lore_storage::hash_slice(&payload),
        context: Context::default(),
    };
    immutable
        .put(
            partition(),
            address,
            lore_storage::Fragment {
                flags: 0,
                size_payload: payload.len() as u32,
                size_content: payload.len() as u64,
            },
            Some(bytes::Bytes::copy_from_slice(&payload)),
            false,
        )
        .await
        .expect("the put");
    mutable
        .store(partition(), address.hash, address.hash, KeyType::Untyped)
        .await
        .expect("the mutable write");
    (address, payload)
}

/// Asserts that `written` reads back through the stores of `handle`.
async fn assert_reads_back(handle: LoreStore, written: &[(Address, Vec<u8>)]) {
    let immutable = lore::storage::handle::immutable_for_test(handle).expect("the immutable store");
    let mutable = lore::storage::handle::mutable_for_test(handle).expect("the mutable store");
    for (address, payload) in written {
        let (_fragment, read) = immutable
            .clone()
            .get(partition(), *address)
            .await
            .and_then(lore_storage::store_types::StoreGetData::into_payload)
            .expect("the get");
        assert_eq!(read.as_ref(), payload.as_slice());
        assert_eq!(
            mutable
                .clone()
                .load(partition(), address.hash, KeyType::Untyped)
                .await
                .expect("the mutable read"),
            address.hash
        );
    }
}

/// Each run puts to both stores of a handle of its own, flushes through it with the token the
/// sweep gives, and reads back what every run put, so every stop is followed by a put, a get and
/// a flush. The flush checks before each of its two stores.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_the_storage_flush_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-storage-flush-");
    instance_with_changes(root.path()).await;
    let handle = open_handle(root.path()).await;
    let written = Arc::new(std::sync::Mutex::new(Vec::new()));
    let swept = Swept {
        call: |token: u32, callback: LoreEventCallback| {
            let (root, written) = (root.path().to_path_buf(), written.clone());
            async move {
                let seed = written.lock().unwrap().len() as u64;
                let put = write_through(handle, seed).await;
                written.lock().unwrap().push(put);
                let status = lore::storage::flush::flush(
                    globals_with_token(&root, token),
                    lore::storage::flush::LoreStorageFlushArgs { handle },
                    callback,
                )
                .await;
                let written = written.lock().unwrap().clone();
                assert_reads_back(handle, &written).await;
                status
            }
        },
        events: &[],
        checks: &[("lore/src/storage/flush.rs", 2)],
    };
    sweep(root.path(), swept).await;
    let flushed = lore::storage::flush::flush(
        globals_at(root.path()),
        lore::storage::flush::LoreStorageFlushArgs { handle },
        None,
    )
    .await;
    assert_eq!(flushed, 0, "a last flush");
    crate::revision_graph::support::close_handle(handle).await;
    let reopened = open_handle(root.path()).await;
    let written = written.lock().unwrap().clone();
    assert_reads_back(reopened, &written).await;
    crate::revision_graph::support::close_handle(reopened).await;
}

/// Names caps for the store of the instance at `root` low enough that garbage collection runs
/// each of its passes, eviction to one entry and compaction to one byte, and delays long enough
/// that the library's periodic passes do not run during the test.
fn collect_to_the_least(root: &std::path::Path) {
    let config = root.join(".lore").join("config.toml");
    let text = std::fs::read_to_string(&config).expect("read the config");
    let mut table: toml::Table = text.parse().expect("parse the config");
    table.insert(
        "store".to_string(),
        toml::Value::Table(toml::Table::from_iter([
            ("max_size".to_string(), toml::Value::Integer(1)),
            ("max_capacity".to_string(), toml::Value::Integer(1)),
            ("eviction_delay".to_string(), toml::Value::Integer(86_400)),
            ("compaction_delay".to_string(), toml::Value::Integer(86_400)),
        ])),
    );
    std::fs::write(&config, table.to_string()).expect("write the config");
}

/// How many compaction steps `events` report ending, after checking that each step they report
/// beginning they report ending, before the next begins.
fn ended_steps(events: &[LoreEvent]) -> usize {
    let events = without_log_lines(events);
    let reported = &events[..events.len().saturating_sub(2)];
    assert_eq!(reported.len() % 2, 0, "each step begun ends");
    for pair in reported.chunks(2) {
        assert!(
            matches!(pair[0], LoreEvent::CompactionBegin(_))
                && matches!(pair[1], LoreEvent::CompactionEnd(_)),
            "a step's begin, then its end"
        );
    }
    reported.len() / 2
}

/// The steps of a compaction pass over the 256 groups of a store, eight groups at a time.
const COMPACTION_STEPS: usize = 256 / 8;

/// Garbage collection checks before the eviction permit, after it and before each group, and in
/// each compaction step before its permit and after it, and in each group as it sizes its one
/// bucket and after the group's eviction.
const GC_CHECKS: usize = 2 + 256 + COMPACTION_STEPS * 2 + 256 * 2;

/// Runs garbage collection on the instance at `root`, carrying `token`, and answers its status
/// and the compaction steps it reports ending.
async fn collect(root: &std::path::Path, token: u32) -> (i32, usize) {
    let (events, callback) = recording_callback();
    let status = lore::repository::gc(
        globals_with_token(root, token),
        lore::repository::LoreRepositoryGcArgs {},
        callback,
    )
    .await;
    assert_completed_once(&events, status);
    let steps = ended_steps(&events.lock().unwrap());
    (status, steps)
}

/// Eviction takes nothing from the instance of [`instance_with_changes`], as every payload is
/// held locally alone, so it reports nothing, and each step of compaction reports its begin and
/// its end. The sweep counts the checks of a collection run to its end, then stops one at each
/// site they lie at. Each stopped collection completes as cancelled, with each step it began
/// ended, and the collection after it, with no token, takes the steps the stopped one did not
/// finish and succeeds. The calls of [`carry_on_with`] then succeed, committing with `no_gc`, so
/// that nothing collects in the background and the next collection starts where the last one
/// left the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_garbage_collection_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-gc-");
    instance_with_changes(root.path()).await;
    collect_to_the_least(root.path());
    assert_eq!(collect(root.path(), 0).await, (0, COMPACTION_STEPS));

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let counted = lore_revision::test_util::open_connected(collect(root.path(), token)).await;
    end_sweep(&counting);
    assert_eq!(counted, (0, COMPACTION_STEPS));
    let sites = counting.sites();
    assert_eq!(
        by_file(&sites),
        [(
            "lore-storage/src/local/immutable_store.rs".to_string(),
            GC_CHECKS
        )]
        .into(),
        "garbage collection checks where it is documented to"
    );

    let mut handle = open_handle(root.path()).await;
    for (round, (site, location)) in distinct_sites(&sites).into_iter().enumerate() {
        let sweep = start_sweep_at(&within, location);
        let (status, ended) = collect(root.path(), token).await;
        end_sweep(&sweep);
        assert_eq!(
            sweep.stopped_at().map(ToString::to_string).as_ref(),
            Some(&site)
        );
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
        let (status, later) = collect(root.path(), 0).await;
        assert_eq!(status, 0, "the collection after a stop at {site}");
        assert!(
            (COMPACTION_STEPS..=COMPACTION_STEPS + 1).contains(&(ended + later)),
            "stopped at {site} after {ended} steps, the later collection takes {later}"
        );
        handle = carry_on_with(
            root.path(),
            LoreGlobalArgs {
                no_gc: 1,
                ..globals_at(root.path())
            },
            handle,
            &format!("after a stopped collection {round}"),
        )
        .await;
    }
    crate::revision_graph::support::close_handle(handle).await;
    lore::cancel::destroy(token);
}

/// Garbage collection queued behind a write command of the same process stops at a cancel, and
/// leaves that command to go on; once it ends, the same collection runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn garbage_collection_queued_behind_a_write_command_stops_at_a_cancel() {
    let root = TempDir::new("lore-cancel-gc-queued-");
    instance_with_changes(root.path()).await;
    let (started, holding) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let holder = {
        let (globals, release) = (globals_at(root.path()), release.clone());
        lore_base::lore_spawn!(lore::call::repository_call_write(
            globals,
            None,
            (),
            "holder",
            async move |_repository, _token, ()| {
                let _ = started.send(());
                release.notified().await;
                Ok::<(), lore_revision::repository::RepositoryError>(())
            },
        ))
    };
    holding.await.expect("the command holds the instance");

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (events, callback) = recording_callback();
    let cancelled = lore_base::lore_spawn!(lore::repository::gc(
        globals_with_token(root.path(), token),
        lore::repository::LoreRepositoryGcArgs {},
        callback,
    ));
    queued.waiting().await;
    assert!(queued.cancel().ends_with("lore/src/call.rs"));
    assert_eq!(within_ten_seconds(cancelled).await, Cancelled.ffi_code());
    assert_completed_once(&events, Cancelled.ffi_code());
    assert!(!holder.is_finished(), "the write command goes on");

    release.notify_one();
    assert_eq!(holder.await.expect("joins"), 0, "the write command");
    let collected = lore::repository::gc(
        globals_with_token(root.path(), token),
        lore::repository::LoreRepositoryGcArgs {},
        None,
    )
    .await;
    assert_eq!(collected, 0, "the same collection");
    lore::cancel::destroy(token);
}
