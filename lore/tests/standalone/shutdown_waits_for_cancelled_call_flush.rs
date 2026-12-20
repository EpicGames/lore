// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Shutdown waiting for the flush that ends a cancelled call. In a process of its own because it shuts
//! the library down, arms the process-wide [`lore_revision::repository::POST_COMMAND_FLUSH`] and
//! sets the process-wide background flush of the stores it opens, none of which another test can
//! share a process with.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use lore::storage::close::LoreStorageCloseArgs;
use lore::storage::handle::LoreStore;
use lore::storage::open::LoreStorageOpenArgs;
use lore::storage::put::LoreStoragePutArgs;
use lore::storage::put::LoreStoragePutItem;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep_with;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_revision::event::LoreBytes;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::POST_COMMAND_FLUSH;

/// The partition the test puts its fragments in.
fn partition() -> Partition {
    Partition::from([0x3c; 16])
}

/// How many fragments the test puts.
const FRAGMENTS: usize = 8;

/// The globals of a call on the instance at `root`, carrying `token`.
fn globals(root: &std::path::Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        offline: 1,
        cancel_token: token,
        ..LoreGlobalArgs::default()
    }
}

/// The events a call delivers, and the callback that records them.
fn recording() -> (Arc<Mutex<Vec<LoreEvent>>>, LoreEventCallback) {
    let events: Arc<Mutex<Vec<LoreEvent>>> = Arc::default();
    let sink = events.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        sink.lock().unwrap().push(event.clone());
    }));
    (events, callback)
}

/// Creates an instance at `root`.
async fn create_instance(root: &std::path::Path) {
    lore_base::runtime::LORE_CONTEXT
        .scope(
            lore::call::setup_execution(LoreGlobalArgs::default(), None),
            async {
                let token = lore_revision::repository::RepositoryWriteToken::acquire(root).await;
                lore_revision::repository::create_local(
                    root,
                    &token,
                    lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
                    Context::from(uuid::Uuid::now_v7()),
                    lore_revision::branch::DEFAULT_DEFAULT_NAME.to_string(),
                    lore_revision::repository::RepositoryConfig::default(),
                    false,
                )
                .await
                .expect("create an instance");
            },
        )
        .await;
}

/// Names caps for the store of the instance at `root` low enough that garbage collection starts
/// its eviction pass, whose first check is the one the test cancels at, and delays long enough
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

/// A storage handle on the stores of the instance at `root`, through `lore_storage_open`.
async fn open_handle(root: &std::path::Path) -> LoreStore {
    let (events, callback) = recording();
    let status = lore::storage::open::open(
        globals(root, 0),
        LoreStorageOpenArgs {
            repository_path: root.display().to_string().into(),
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "the open");
    let handle_id = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StorageOpened(data) => Some(data.handle_id),
            _ => None,
        })
        .expect("the open reports its handle");
    LoreStore { handle_id }
}

/// Puts each of `contents` through `lore_storage_put` on `handle`, and returns their addresses in
/// order.
async fn put(root: &std::path::Path, handle: LoreStore, contents: &[Vec<u8>]) -> Vec<Address> {
    let items = (0u64..)
        .zip(contents)
        .map(|(id, content)| LoreStoragePutItem {
            id,
            partition: partition(),
            context: Context::default(),
            data: LoreBytes {
                ptr: content.as_ptr().cast(),
                len: content.len(),
            },
            remote_write: 0,
            local_cache: 0,
            remote_query: 0,
            fixed_size_chunk: 0,
        })
        .collect();
    let (events, callback) = recording();
    let status = lore::storage::put::put(
        globals(root, 0),
        LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "the put");
    let events = events.lock().unwrap();
    (0..contents.len() as u64)
        .map(|id| {
            events
                .iter()
                .find_map(|event| match event {
                    LoreEvent::StoragePutItemComplete(data) if data.id == id => Some(data.address),
                    _ => None,
                })
                .expect("the put reports each item")
        })
        .collect()
}

/// Runs garbage collection on the instance at `root` with a token that is cancelled at the
/// collection's first check, and returns the status it completes with.
async fn gc_cancelled_at_its_first_check(root: &std::path::Path) -> i32 {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep_with(&within, 1, move |_| lore::cancel::cancel(token));
    let status = lore::repository::gc(
        globals(root, token),
        lore::repository::LoreRepositoryGcArgs {},
        None,
    )
    .await;
    end_sweep(&sweep);
    assert!(
        sweep
            .stopped_at()
            .expect("the collection checks")
            .file()
            .replace('\\', "/")
            .ends_with("lore-storage/src/local/immutable_store.rs"),
        "the collection stops once the instance is open"
    );
    lore::cancel::destroy(token);
    status
}

/// Points the library at `sandbox` for its global config and credentials, with no service, before
/// any runtime exists.
fn isolate_in(sandbox: &TempDir) {
    // Safety: no runtime exists yet, and the process's one test is the only reader of the
    // environment.
    unsafe {
        std::env::set_var("LORE_USE_SERVICE", "0");
        std::env::remove_var("LORE_SERVICE_EXECUTABLE");
        std::env::set_var("LORE_GLOBAL_PATH", sandbox.path());
        std::env::set_var("LORE_AUTH_PATH", sandbox.path());
    }
}

/// The contents of the fragments the test puts.
fn fragments() -> Vec<Vec<u8>> {
    (0..FRAGMENTS)
        .map(|index| format!("fragment {index} written before the cancel").into_bytes())
        .collect()
}

/// The runtime the test makes its calls on, as a caller's own.
fn caller_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

/// Closes `handle` through `lore_storage_close` with `skip_flush`, so no flush of its own writes
/// the store's index.
async fn close_skipping_flush(root: &std::path::Path, handle: LoreStore) {
    let closed = lore::storage::close::close(
        globals(root, 0),
        LoreStorageCloseArgs {
            handle,
            skip_flush: 1,
        },
        None,
    )
    .await;
    assert_eq!(closed, 0, "the close");
}

/// Reads each of `addresses` back through a new store object over the store directory of the
/// instance at `root`, and checks it holds the matching one of `contents`.
async fn assert_reads_back(root: &std::path::Path, addresses: &[Address], contents: &[Vec<u8>]) {
    let store = lore::storage::store::disk_backed_for_tests(
        "lore-cancelled-call-flush-read-back",
        &root.join(".lore"),
    )
    .await;
    for (address, content) in addresses.iter().zip(contents) {
        let (_fragment, read) = store
            .immutable
            .clone()
            .get(partition(), *address)
            .await
            .and_then(lore_storage::store_types::StoreGetData::into_payload)
            .expect("the fragment reads back from disk");
        assert_eq!(read.as_ref(), content.as_slice());
    }
}

/// How long shutdown must go on waiting while the flush is held. Shutdown without the wait
/// returns well within it.
const HELD_FOR: Duration = Duration::from_secs(2);

/// How long after a put the store's own delayed flush writes its index, which would read the
/// fragments back without the end-of-command flush. Set, with background flushes turned on, for
/// every store the instance's calls open, and long enough that the held flush is released well
/// within it on a machine under load.
const STORE_FLUSH_DELAY_SECONDS: NonZeroU64 = NonZeroU64::new(3600).unwrap();

/// Shutdown waits for the flush a cancelled collection starts as its call ends, and what was put
/// before the collection reads back from disk afterwards.
///
/// The flush is held at its start, before it writes anything, until shutdown has begun and has
/// gone on for [`HELD_FOR`] without returning. Shutdown is the one `lore_shutdown` runs, on a
/// thread outside any runtime as a C caller's is. The handle the fragments were put on is closed
/// with `skip_flush`, and the flush is released before the store's own delayed flush is due,
/// [`STORE_FLUSH_DELAY_SECONDS`] after the put, so only the held flush writes the store's index.
/// The store is read back through a new store object over the instance's store directory.
#[test]
fn shutdown_waits_for_the_flush_a_cancelled_collection_starts() {
    lore_base::own_process!();
    let sandbox = TempDir::new("lore-shutdown-waits-for-flush-sandbox-");
    isolate_in(&sandbox);
    lore_revision::store::immutable::set_background_flush_delay(STORE_FLUSH_DELAY_SECONDS);
    let root = TempDir::new("lore-shutdown-waits-for-flush-");
    let contents = fragments();
    let runtime = caller_runtime();
    let (addresses, put_at, held) = runtime.block_on(async {
        create_instance(root.path()).await;
        collect_to_the_least(root.path());
        let handle = open_handle(root.path()).await;
        let addresses = put(root.path(), handle, &contents).await;
        let put_at = Instant::now();
        let held = POST_COMMAND_FLUSH.arm_while_held();
        assert_eq!(
            gc_cancelled_at_its_first_check(root.path()).await,
            Cancelled.ffi_code()
        );
        tokio::time::timeout(Duration::from_secs(30), POST_COMMAND_FLUSH.reached())
            .await
            .expect("the flush is held within 30 s");
        close_skipping_flush(root.path(), handle).await;
        (addresses, put_at, held)
    });

    let shutdown = std::thread::spawn(lore::shutdown);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !lore_base::runtime::runtime_shutdown_started() {
        assert!(Instant::now() < deadline, "shutdown starts within 30 s");
        std::thread::sleep(Duration::from_millis(10));
    }
    let held_until = Instant::now() + HELD_FOR;
    while Instant::now() < held_until {
        assert!(
            !shutdown.is_finished(),
            "shutdown returned while the flush was held"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        put_at.elapsed() < Duration::from_secs(STORE_FLUSH_DELAY_SECONDS.get()),
        "the flush is released before the store's own delayed flush could write its index"
    );
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !shutdown.is_finished() {
        assert!(
            Instant::now() < deadline,
            "shutdown returns within 60 s of the flush's release"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let shut_down = shutdown.join().expect("shutdown returns");
    assert_eq!(shut_down, lore::ShutdownOutcome::Ended);

    runtime.block_on(assert_reads_back(root.path(), &addresses, &contents));
}
