// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops each storage batch call before each of its items, and each file item larger
//! than one fragment before each of its fragments.
//!
//! A batch call checks before it spawns each item and again as each item's task first runs, and a
//! file item larger than one fragment checks before each fragment it stores or fetches and again
//! once the fragment has its budget, so the sweep stops the call at each count of its checks.
//! Stopped there, the call reports each item with its own result or as cancelled, one terminal
//! event each, then `COMPLETE` with the cancelled status and `END`. After each stop a put, a get
//! and a flush on the same handle succeed.

use std::path::Path;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore::storage::handle::LoreStore;
use lore::storage::store::in_memory_for_tests;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_revision::event::LoreBytes;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;

use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::globals_with_token;
use super::open_handle;
use super::until;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;
use crate::storage::get_file::LEAF;

/// The bytes of the partition every batch of these tests reads and writes.
const PARTITION_BYTES: [u8; 16] = [0x5a; 16];

/// The items of every swept batch, numbered from 1.
const ITEMS: u64 = 3;

/// The content of each item a put batch stores, by item.
const CONTENTS: [&[u8]; ITEMS as usize] = [
    b"the content of the first item of a swept batch",
    b"the content of the second item of a swept batch",
    b"the content of the third item of a swept batch",
];

/// The id and error code of an item's terminal event, `None` for any other event.
fn item_terminal(event: &LoreEvent) -> Option<(u64, i32)> {
    let (id, error) = match event {
        LoreEvent::StoragePutItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageGetItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageGetMetadataItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageCopyItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageUploadItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageObliterateItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageMutableStoreItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageMutableCompareAndSwapItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageMutableLoadItemComplete(data) => (data.id, &data.error),
        LoreEvent::StorageMutableListItemComplete(data) => (data.id, &data.error),
        _ => return None,
    };
    Some((id, error.error_code))
}

/// Asserts that `event`, where it is the terminal event of an obliterate item reported cancelled,
/// reports the item's local leg failed and its remote leg skipped where its call did not start it,
/// and its local leg obliterated and its remote leg not where a cancel stopped its remote leg.
fn assert_cancelled_obliterate_legs(event: &LoreEvent) {
    if let LoreEvent::StorageObliterateItemComplete(data) = event
        && data.error.error_code == Cancelled.ffi_code()
    {
        let legs = (
            data.local_success,
            data.local_skipped,
            data.remote_success,
            data.remote_skipped,
        );
        assert!(
            legs == (0, 0, 0, 1) || legs == (1, 0, 0, 0),
            "a cancelled obliterate item reports itself unstarted or stopped on the remote: {legs:?}"
        );
    }
}

/// The id and code of each item's terminal event in `events`, by id, asserting that each item has
/// one, that every one comes before `COMPLETE`, and that each cancelled obliterate item reports its
/// legs as [`assert_cancelled_obliterate_legs`] checks.
fn item_codes(events: &Recorded) -> Vec<(u64, i32)> {
    let events = events.lock().unwrap();
    let complete = events
        .iter()
        .position(|event| matches!(event, LoreEvent::Complete(_)))
        .expect("the call completes");
    assert!(
        events[complete..]
            .iter()
            .all(|event| item_terminal(event).is_none()),
        "every item is reported before COMPLETE"
    );
    events.iter().for_each(assert_cancelled_obliterate_legs);
    let mut terminals: Vec<(u64, i32)> = events.iter().filter_map(item_terminal).collect();
    terminals.sort_unstable();
    let ids: Vec<u64> = terminals.iter().map(|(id, _)| *id).collect();
    assert_eq!(
        ids,
        (1..=ITEMS).collect::<Vec<_>>(),
        "one terminal event for each item"
    );
    terminals
}

/// A batch call on a storage handle, carrying the token it is given, and each file it checks in
/// with how many times it does so run to its end.
struct SweptBatch<Call> {
    call: Call,
    checks: Vec<(&'static str, usize)>,
}

/// The checks of a batch of the fan-out's spawned items in the op's file `op`: one before each item
/// is spawned there, and one as each item's task first runs.
fn spawned_checks(op: &'static str) -> Vec<(&'static str, usize)> {
    vec![
        (op, ITEMS as usize),
        ("lore/src/storage/mod.rs", ITEMS as usize),
    ]
}

/// Sweeps `swept`, a batch of [`ITEMS`] items that each succeed: counts its checks, then stops it
/// at each of them in turn and checks what it reports, and after each stop carries on as
/// [`carry_on`] does on `handle`. Stopped at its first check, before it spawns an item, the call
/// starts none; stopped at a later one, it starts those whose task had passed its check, which on a
/// runtime of several threads may be any of them, and reports every other one cancelled.
async fn sweep_batch<Call, Fut>(root: &Path, handle: LoreStore, swept: SweptBatch<Call>)
where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let (events, callback) = recording_callback();
    assert_eq!((swept.call)(0, callback).await, 0, "the call succeeds");
    assert_completed_once(&events, 0);
    assert!(item_codes(&events).iter().all(|(_, code)| *code == 0));

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    assert_eq!((swept.call)(token, callback).await, 0);
    end_sweep(&counting);
    assert_completed_once(&events, 0);
    assert_eq!(
        by_file(&counting.sites()),
        swept
            .checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to"
    );

    lore::cancel::destroy(token);
    let checks: usize = swept.checks.iter().map(|(_, count)| count).sum();
    stop_at_each_check(
        checks,
        |_, token, callback| (swept.call)(token, callback),
        |stop, codes| async move {
            assert!(
                codes
                    .iter()
                    .all(|(_, code)| *code == 0 || *code == Cancelled.ffi_code()),
                "an item reports its own result or the cancel, stopped at check {stop}: {codes:?}"
            );
            assert!(
                codes.iter().any(|(_, code)| *code == Cancelled.ffi_code()),
                "an item is reported cancelled, stopped at check {stop}"
            );
            if stop == 1 {
                assert!(
                    codes.iter().all(|(_, code)| *code == Cancelled.ffi_code()),
                    "stopped before its first item, the call starts none"
                );
            }
            carry_on(root, handle, stop).await;
        },
    )
    .await;
}

/// `content` as a buffer an item lends the library.
fn lent(content: &'static [u8]) -> LoreBytes {
    LoreBytes {
        ptr: content.as_ptr().cast(),
        len: content.len(),
    }
}

/// The put item `id` of `content` in the partition of `PARTITION_BYTES`.
fn put_item(id: u64, content: &'static [u8]) -> lore::storage::put::LoreStoragePutItem {
    lore::storage::put::LoreStoragePutItem {
        id,
        partition: Partition::from(PARTITION_BYTES),
        context: Context::default(),
        data: lent(content),
        remote_write: 0,
        local_cache: 0,
        remote_query: 0,
        fixed_size_chunk: 0,
    }
}

/// The put of `items` on `handle`, carrying `token`.
fn put(
    root: &Path,
    handle: LoreStore,
    items: Vec<lore::storage::put::LoreStoragePutItem>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    lore::storage::put::put(
        globals_with_token(root, token),
        lore::storage::put::LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
}

/// Stores each of `contents` on `handle` and returns their addresses, in order.
async fn stored(root: &Path, handle: LoreStore, contents: &[&'static [u8]]) -> Vec<Address> {
    let items = (1..)
        .zip(contents)
        .map(|(id, content)| put_item(id, content))
        .collect();
    let (events, callback) = recording_callback();
    assert_eq!(put(root, handle, items, 0, callback).await, 0, "the put");
    (1..=contents.len() as u64)
        .map(|id| put_item_address(&events, id))
        .collect()
}

/// The address the put recorded in `events` reports stored for item `id`.
fn put_item_address(events: &Recorded, id: u64) -> Address {
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StoragePutItemComplete(data)
                if data.id == id && data.error.error_code == 0 =>
            {
                Some(data.address)
            }
            _ => None,
        })
        .expect("the put reports the item stored")
}

/// The calls the process makes on `handle` after the stop at check `stop`, each of which succeeds:
/// a put of content new to the handle, a get of it into a buffer, and a flush.
pub(super) async fn carry_on(root: &Path, handle: LoreStore, stop: usize) {
    let content: &'static [u8] = format!("stored after the stop at check {stop}")
        .into_bytes()
        .leak();
    let address = stored(root, handle, &[content]).await[0];
    let mut read = vec![0u8; content.len()];
    let (events, callback) = recording_callback();
    let got = lore::storage::get::get(
        globals_with_token(root, 0),
        lore::storage::get::LoreStorageGetArgs {
            handle,
            items: LoreArray::from_vec(vec![lore::storage::get::LoreStorageGetItem {
                id: 1,
                partition: Partition::from(PARTITION_BYTES),
                address,
                data_out: lore_revision::event::LoreBytesMut {
                    ptr: read.as_mut_ptr().cast(),
                    len: read.len(),
                },
                ..Default::default()
            }]),
        },
        callback,
    )
    .await;
    assert_eq!(got, 0, "the get");
    assert_completed_once(&events, 0);
    assert_eq!(read, content, "the get reads what the put stored");
    let flushed = lore::storage::flush::flush(
        globals_with_token(root, 0),
        lore::storage::flush::LoreStorageFlushArgs { handle },
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush");
}

/// An instance at a new directory of `prefix`, with a storage handle open on it.
async fn handle_on_an_instance(prefix: &str) -> (TempDir, LoreStore) {
    let root = TempDir::new(prefix);
    crate::call::new_local_repository(root.path()).await;
    let handle = open_handle(root.path()).await;
    (root, handle)
}

/// The keys of each item of a batch that names keys, by item.
fn keys() -> Vec<Hash> {
    (1..=ITEMS)
        .map(|id| lore_storage::hash_slice(format!("the key of item {id}").as_bytes()))
        .collect()
}

/// A file under `root` for item `id` of a batch, by its path.
fn item_path(root: &Path, id: u64) -> LoreString {
    LoreString::from_str(&root.join(format!("item-{id}.bin")).display().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_before_each_of_its_items() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-").await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..).zip(CONTENTS).map(|(id, c)| put_item(id, c)).collect();
            put(root.path(), handle, items, token, callback)
        },
        checks: spawned_checks("lore/src/storage/put.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_resolved_before_each_of_its_items() {
    use lore::storage::put_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-resolved-").await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(CONTENTS.iter().zip(keys()))
                .map(|(id, (content, key))| LoreStoragePutResolvedItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    context: Context::default(),
                    data: lent(content),
                    remote_write: 0,
                    local_cache: 0,
                    remote_query: 0,
                    fixed_size_chunk: 0,
                })
                .collect();
            put_resolved(
                globals_with_token(root.path(), token),
                LoreStoragePutResolvedArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/put_resolved.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// The fragments of each file of a swept file batch.
const FRAGMENTS: usize = 3;

/// The content of [`FRAGMENTS`] fragments of [`LEAF`] bytes made from `seed`, each fragment filled
/// with a byte of its own.
fn fragmented_content(seed: u64) -> Vec<u8> {
    (0..FRAGMENTS)
        .flat_map(|index| std::iter::repeat_n((seed as usize * FRAGMENTS + index) as u8, LEAF))
        .collect()
}

/// Writes the file of each item under `root`: the first item's of one fragment, from [`CONTENTS`],
/// and each other item's of the [`fragmented_content`] of its id.
fn write_item_files(root: &Path) {
    std::fs::write(item_path(root, 1).as_str(), CONTENTS[0]).expect("write an item's file");
    for id in 2..=ITEMS {
        std::fs::write(item_path(root, id).as_str(), fragmented_content(id))
            .expect("write an item's file");
    }
}

/// The checks of a batch of the fan-out's spawned items in the op's file `op`, and two in
/// `fragment_loop` for each fragment of each file of [`write_item_files`] larger than one fragment:
/// one before the fragment is taken, and one once it has its budget.
fn fragment_checks(op: &'static str, fragment_loop: &'static str) -> Vec<(&'static str, usize)> {
    let mut checks = spawned_checks(op);
    checks.push((fragment_loop, 2 * (ITEMS as usize - 1) * FRAGMENTS));
    checks
}

/// The file of the loop that stores the fragments of a file.
const STORE_LOOP: &str = "lore-storage/src/fragment_engine.rs";

/// The file of the loops that fetch the fragments a file is written from.
const FETCH_LOOP: &str = "lore-storage/src/defragment.rs";

/// Stores the file of each item under `files` on `handle`, chunked to [`LEAF`] bytes, under the key
/// of its item, from [`keys`], and returns the addresses, by item.
async fn stored_files_under_keys(root: &Path, handle: LoreStore, files: &Path) -> Vec<Address> {
    use lore::storage::put_file_resolved::*;
    let items = (1..)
        .zip(keys())
        .map(|(id, key)| file_under(id, &item_path(files, id), key))
        .collect();
    let (events, callback) = recording_callback();
    let stored = put_file_resolved(
        globals_with_token(root, 0),
        LoreStoragePutFileResolvedArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    assert_eq!(stored, 0, "the put of the files under keys");
    (1..=ITEMS)
        .map(|id| put_item_address(&events, id))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_file_before_each_of_its_items_and_fragments() {
    use lore::storage::put_file::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-items-");
    write_item_files(files.path());
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..=ITEMS)
                .map(|id| file_item(id, &item_path(files.path(), id)))
                .collect();
            put_file(
                globals_with_token(root.path(), token),
                LoreStoragePutFileArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: fragment_checks("lore/src/storage/put_file.rs", STORE_LOOP),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_file_resolved_before_each_of_its_items_and_fragments() {
    use lore::storage::put_file_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-res-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-res-items-");
    write_item_files(files.path());
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| file_under(id, &item_path(files.path(), id), key))
                .collect();
            put_file_resolved(
                globals_with_token(root.path(), token),
                LoreStoragePutFileResolvedArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: fragment_checks("lore/src/storage/put_file_resolved.rs", STORE_LOOP),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_before_each_of_its_items() {
    use lore::storage::get::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageGetItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: *address,
                    ..Default::default()
                })
                .collect();
            get(
                globals_with_token(root.path(), token),
                LoreStorageGetArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/get.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// Stores each of [`CONTENTS`] on `handle` under the key of its item, from [`keys`].
async fn stored_under_keys(root: &Path, handle: LoreStore) {
    use lore::storage::put_resolved::*;
    let items = (1..)
        .zip(CONTENTS.iter().zip(keys()))
        .map(|(id, (content, key))| LoreStoragePutResolvedItem {
            id,
            partition: Partition::from(PARTITION_BYTES),
            key,
            context: Context::default(),
            data: lent(content),
            remote_write: 0,
            local_cache: 0,
            remote_query: 0,
            fixed_size_chunk: 0,
        })
        .collect();
    let stored = put_resolved(
        globals_with_token(root, 0),
        LoreStoragePutResolvedArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        None,
    )
    .await;
    assert_eq!(stored, 0, "the put under keys");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_resolved_before_each_of_its_items() {
    use lore::storage::get_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-resolved-").await;
    stored_under_keys(root.path(), handle).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStorageGetResolvedItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    ..Default::default()
                })
                .collect();
            get_resolved(
                globals_with_token(root.path(), token),
                LoreStorageGetResolvedArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/get_resolved.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_file_before_each_of_its_items_and_fragments() {
    use lore::storage::get_file::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-file-").await;
    let sources = TempDir::new("lore-check-sweep-storage-get-file-sources-");
    write_item_files(sources.path());
    let addresses = stored_files_under_keys(root.path(), handle, sources.path()).await;
    let files = TempDir::new("lore-check-sweep-storage-get-file-items-");
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageGetFileItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: *address,
                    path: item_path(files.path(), id),
                    ..Default::default()
                })
                .collect();
            get_file(
                globals_with_token(root.path(), token),
                LoreStorageGetFileArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: fragment_checks("lore/src/storage/get_file.rs", FETCH_LOOP),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_file_resolved_before_each_of_its_items_and_fragments() {
    use lore::storage::get_file_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-file-res-").await;
    let sources = TempDir::new("lore-check-sweep-storage-get-file-res-sources-");
    write_item_files(sources.path());
    stored_files_under_keys(root.path(), handle, sources.path()).await;
    let files = TempDir::new("lore-check-sweep-storage-get-file-res-items-");
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStorageGetFileResolvedItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    path: item_path(files.path(), id),
                    ..Default::default()
                })
                .collect();
            get_file_resolved(
                globals_with_token(root.path(), token),
                LoreStorageGetFileResolvedArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: fragment_checks("lore/src/storage/get_file_resolved.rs", FETCH_LOOP),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_metadata_before_each_of_its_items() {
    use lore::storage::get_metadata::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-metadata-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageGetMetadataItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: *address,
                })
                .collect();
            get_metadata(
                globals_with_token(root.path(), token),
                LoreStorageGetMetadataArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: vec![("lore/src/storage/get_metadata.rs", ITEMS as usize)],
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_copy_before_each_of_its_items() {
    use lore::storage::copy::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-copy-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageCopyItem {
                    id,
                    source_partition: Partition::from(PARTITION_BYTES),
                    target_partition: Partition::from([0x5b; 16]),
                    source_address: *address,
                    target_context: Context::default(),
                })
                .collect();
            copy(
                globals_with_token(root.path(), token),
                LoreStorageCopyArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/copy.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// Each upload item names the empty content, which is durable without a request to the remote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_upload_before_each_of_its_items() {
    use lore::storage::upload::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-upload-").await;
    let uploading = open_handle_on_remote(root.path(), UNREACHED_REMOTE).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..=ITEMS)
                .map(|id| LoreStorageUploadItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: Address::default(),
                })
                .collect();
            upload(
                LoreGlobalArgs {
                    offline: 0,
                    ..globals_with_token(root.path(), token)
                },
                LoreStorageUploadArgs {
                    handle: uploading,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/upload.rs"),
    };
    sweep_batch(root.path(), uploading, swept).await;
    crate::revision_graph::support::close_handle(uploading).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// The obliterate under `globals` on `handle` of an item for each of `addresses`, numbered from 1.
fn obliterate_addresses(
    globals: LoreGlobalArgs,
    handle: LoreStore,
    addresses: &[Address],
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    use lore::storage::obliterate::*;
    let items = (1..)
        .zip(addresses)
        .map(|(id, address)| LoreStorageObliterateItem {
            id,
            partition: Partition::from(PARTITION_BYTES),
            address: *address,
        })
        .collect();
    obliterate(
        globals,
        LoreStorageObliterateArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
}

/// The globals of a call at `root` that reaches the remote, carrying `token`.
fn online_globals(root: &Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 0,
        ..globals_with_token(root, token)
    }
}

/// An address obliterated already is obliterated again with success, so every run succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_obliterate_before_each_of_its_items() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-obliterate-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            obliterate_addresses(
                globals_with_token(root.path(), token),
                handle,
                &addresses,
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/obliterate.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// The value item `id` of a mutable batch stores under its key.
fn value_of(id: u64) -> Hash {
    lore_storage::hash_slice(format!("the value of item {id}").as_bytes())
}

/// The mutable store of each item's key and value on `handle`, carrying `token`.
fn mutable_store(
    root: &Path,
    handle: LoreStore,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    use lore::storage::mutable_store::*;
    let items = (1..)
        .zip(keys())
        .map(|(id, key)| LoreStorageMutableStoreItem {
            id,
            partition: Partition::from(PARTITION_BYTES),
            key,
            value: value_of(id),
            key_type: KeyType::Untyped,
        })
        .collect();
    lore::storage::mutable_store::mutable_store(
        globals_with_token(root, token),
        LoreStorageMutableStoreArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_mutable_store_before_each_of_its_items() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-mutable-store-").await;
    let swept = SweptBatch {
        call: |token, callback| mutable_store(root.path(), handle, token, callback),
        checks: spawned_checks("lore/src/storage/mutable_store.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// Each item swaps its key's value for the same value, so every run succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_mutable_compare_and_swap_before_each_of_its_items() {
    use lore::storage::mutable_compare_and_swap::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-mutable-cas-").await;
    assert_eq!(mutable_store(root.path(), handle, 0, None).await, 0);
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStorageMutableCompareAndSwapItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    expected: value_of(id),
                    value: value_of(id),
                    key_type: KeyType::Untyped,
                })
                .collect();
            mutable_compare_and_swap(
                globals_with_token(root.path(), token),
                LoreStorageMutableCompareAndSwapArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/mutable_compare_and_swap.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_mutable_load_before_each_of_its_items() {
    use lore::storage::mutable_load::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-mutable-load-").await;
    assert_eq!(mutable_store(root.path(), handle, 0, None).await, 0);
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStorageMutableLoadItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    key_type: KeyType::Untyped,
                })
                .collect();
            mutable_load(
                globals_with_token(root.path(), token),
                LoreStorageMutableLoadArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/mutable_load.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_mutable_list_before_each_of_its_items() {
    use lore::storage::mutable_list::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-mutable-list-").await;
    assert_eq!(mutable_store(root.path(), handle, 0, None).await, 0);
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..=ITEMS)
                .map(|id| LoreStorageMutableListItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key_type: KeyType::Untyped,
                })
                .collect();
            mutable_list(
                globals_with_token(root.path(), token),
                LoreStorageMutableListArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        checks: spawned_checks("lore/src/storage/mutable_list.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// A batch of one checks before its item too: stopped there, it reports the item as cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_of_one_item_stopped_before_it_reports_it_cancelled() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-one-").await;
    let reported = stopped_before_its_only_item(|token, callback| {
        put(
            root.path(),
            handle,
            vec![put_item(1, CONTENTS[0])],
            token,
            callback,
        )
    })
    .await;
    assert_eq!(reported, [(1, Cancelled.ffi_code())]);
    carry_on(root.path(), handle, 1).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// Runs `call`, a batch of one item, carrying a token, stopped at its first check, and returns each
/// item's id and code once the call has completed cancelled.
async fn stopped_before_its_only_item<Call, Fut>(call: Call) -> Vec<(u64, i32)>
where
    Call: FnOnce(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    stopped_at_check(1, call).await.0
}

/// Runs `call`, carrying a token, stopped at its `stop`th check, and returns each item's id and
/// code, and the check it stopped at, once the call has completed cancelled. The check is named by
/// its file and its place among the sites of that file the call checked at, in the order the call
/// first reached them, from 0: [`LOOP_HEAD`] or [`AFTER_BUDGET`] in a fragment loop.
async fn stopped_at_check<Call, Fut>(stop: usize, call: Call) -> (Vec<(u64, i32)>, (String, usize))
where
    Call: FnOnce(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, stop);
    let (events, callback) = recording_callback();
    let status = call(token, callback).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    let stopped_at = sweep.stopped_at().expect("the call stops at the check");
    let codes = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(item_terminal)
        .collect();
    let mut sites_in_file = Vec::new();
    for site in sweep.sites() {
        if site.file() == stopped_at.file() && !sites_in_file.contains(&site) {
            sites_in_file.push(site);
        }
    }
    let place = sites_in_file
        .iter()
        .position(|site| *site == stopped_at)
        .expect("the sweep counts the check it stops at");
    (codes, (stopped_at.file().replace('\\', "/"), place))
}

/// The place of a fragment loop's check before it takes each fragment, among the loop's checks.
const LOOP_HEAD: usize = 0;

/// The place of a fragment loop's check once a fragment has its budget, among the loop's checks.
const AFTER_BUDGET: usize = 1;

/// A handle on a new in-memory store, opened on the library's runtime for a test that calls the C
/// API.
fn in_memory_handle_for_the_c_api(identity: &str) -> LoreStore {
    lore::runtime()
        .block_on(crate::call::test_support::registered_store(identity))
        .1
}

/// The arguments of a put of every one of [`CONTENTS`] on `handle`.
fn put_args(handle: LoreStore) -> lore::storage::put::LoreStoragePutArgs {
    lore::storage::put::LoreStoragePutArgs {
        handle,
        items: LoreArray::from_vec((1..).zip(CONTENTS).map(|(id, c)| put_item(id, c)).collect()),
    }
}

/// The put parks at its check before its first item, where the test cancels its token from its own
/// thread.
#[test]
fn a_put_cancelled_from_another_thread_while_it_runs_completes_as_cancelled() {
    let handle = in_memory_handle_for_the_c_api("lore-check-sweep-storage-put-c");
    let token = lore::interface::lore_cancel_token_create();
    let within = lore::cancel::find(token).expect("the token exists");
    let (reports, reported) = std::sync::mpsc::channel::<Option<i32>>();
    let (resume, resumed) = std::sync::mpsc::channel::<()>();
    let resumed = std::sync::Mutex::new(resumed);
    let at_check = reports.clone();
    let parked = lore_base::cancellation::test_util::start_sweep_with(&within, 1, move |_| {
        at_check.send(None).expect("the test waits");
        resumed.lock().unwrap().recv().expect("the test resumes");
    });
    let globals = LoreGlobalArgs {
        cancel_token: token,
        ..LoreGlobalArgs::default()
    };
    let call = std::thread::spawn(move || {
        let status = lore::interface::lore_storage_put(
            &globals,
            &put_args(handle),
            lore_revision::interface::LoreEventCallbackConfig {
                user_context: 0,
                func: None,
            },
        );
        reports.send(Some(status)).expect("the test waits");
    });
    let first = reported.recv().expect("the call reports");
    end_sweep(&parked);
    assert_eq!(first, None, "the call reaches its check");
    lore::interface::lore_cancel(token);
    resume.send(()).expect("the call waits");
    let status = reported.recv().expect("the call returns");
    call.join().expect("the call's thread ends");
    lore::interface::lore_cancel_token_destroy(token);
    lore::storage::handle::unregister(handle);
    assert_eq!(status, Some(Cancelled.ffi_code()));
}

/// The token [`cancel_at_the_item`] cancels.
static CANCELLED_AT_THE_ITEM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "C" fn cancel_at_the_item(event: &LoreEvent, _user_context: u64) {
    if matches!(event, LoreEvent::StoragePutItemComplete(_)) {
        lore::interface::lore_cancel(
            CANCELLED_AT_THE_ITEM.load(std::sync::atomic::Ordering::Acquire),
        );
    }
}

/// A put of one item checks only before it, so a cancel from the callback that receives the item's
/// terminal event arrives once the work is done, and the call reports its own status.
#[test]
fn a_cancel_after_a_put_started_its_every_item_leaves_its_own_status() {
    let handle = in_memory_handle_for_the_c_api("lore-check-sweep-storage-put-done");
    let token = lore::interface::lore_cancel_token_create();
    CANCELLED_AT_THE_ITEM.store(token, std::sync::atomic::Ordering::Release);
    let status = lore::interface::lore_storage_put(
        &LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        &lore::storage::put::LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(vec![put_item(1, CONTENTS[0])]),
        },
        lore_revision::interface::LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_at_the_item),
        },
    );
    assert!(
        lore::cancel::find(token).is_some_and(|cancellation| cancellation.is_cancelled()),
        "the token is cancelled"
    );
    lore::interface::lore_cancel_token_destroy(token);
    lore::storage::handle::unregister(handle);
    assert_eq!(status, 0);
}

/// What a call refused before it starts sends, by the `user_context` of its callback: the status
/// of each `COMPLETE`, or `None` for an item event or a stats event.
static REFUSED_SENT: std::sync::Mutex<Vec<(u64, Option<i32>)>> = std::sync::Mutex::new(Vec::new());

unsafe extern "C" fn record_refused(event: &LoreEvent, user_context: u64) {
    let sent = match event {
        LoreEvent::Complete(data) => Some(data.status),
        LoreEvent::StorageGetHeader(_)
        | LoreEvent::StorageGetData(_)
        | LoreEvent::StoragePutStats(_) => None,
        _ if item_terminal(event).is_some() => None,
        _ => return,
    };
    REFUSED_SENT.lock().unwrap().push((user_context, sent));
}

/// Runs `call`, a batch call of [`ITEMS`] items through its C entry point, with a token cancelled
/// before it starts and a callback of `user_context`, and asserts that it completes once as
/// cancelled and reports no item.
fn refused_before_it_starts(
    user_context: u64,
    call: impl FnOnce(&LoreGlobalArgs, lore_revision::interface::LoreEventCallbackConfig) -> i32,
) {
    let token = lore::interface::lore_cancel_token_create();
    lore::interface::lore_cancel(token);
    let status = call(
        &LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        lore_revision::interface::LoreEventCallbackConfig {
            user_context,
            func: Some(record_refused),
        },
    );
    lore::interface::lore_cancel_token_destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    let sent: Vec<Option<i32>> = REFUSED_SENT
        .lock()
        .unwrap()
        .iter()
        .filter(|(context, _)| *context == user_context)
        .map(|(_, sent)| *sent)
        .collect();
    assert_eq!(
        sent,
        [Some(Cancelled.ffi_code())],
        "the call completes once as cancelled and reports no item"
    );
}

#[test]
fn a_put_whose_token_is_cancelled_before_it_starts_reports_no_item() {
    let handle = in_memory_handle_for_the_c_api("lore-check-sweep-storage-put-refused");
    refused_before_it_starts(1, |globals, callback| {
        lore::interface::lore_storage_put(globals, &put_args(handle), callback)
    });
    lore::storage::handle::unregister(handle);
}

/// What a [`ThrottlingAdmin`] has answered: how many obliterates, and the addresses it has asked to
/// slow down since it was last reset.
#[derive(Default)]
struct Throttled {
    answered: std::sync::atomic::AtomicUsize,
    addresses: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Throttled {
    /// How many obliterates the server has answered.
    fn answered(&self) -> usize {
        self.answered.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Makes the server ask the next obliterate of each address to slow down again.
    fn reset(&self) {
        self.addresses.lock().unwrap().clear();
    }
}

/// An admin server that answers the first obliterate of each address since its last reset with
/// `RESOURCE_EXHAUSTED` and every later one with success.
struct ThrottlingAdmin {
    throttled: std::sync::Arc<Throttled>,
}

#[tonic::async_trait]
impl lore_proto::AdminService for ThrottlingAdmin {
    async fn server_info(
        &self,
        _: tonic::Request<lore_proto::rpc::ServerInfoRequest>,
    ) -> Result<tonic::Response<lore_proto::rpc::ServerInfoResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not served"))
    }

    async fn obliterate(
        &self,
        request: tonic::Request<lore_proto::ObliterateRequest>,
    ) -> Result<tonic::Response<lore_proto::ObliterateResponse>, tonic::Status> {
        self.throttled
            .answered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let address = format!("{:?}", request.get_ref().address);
        if self.throttled.addresses.lock().unwrap().insert(address) {
            return Err(tonic::Status::resource_exhausted("slow down"));
        }
        Ok(tonic::Response::new(lore_proto::ObliterateResponse {}))
    }
}

/// A remote whose server advertises no authentication and serves only the storage, the admin and
/// the repository service it is given, refusing the others as disconnected.
#[derive(Default)]
pub(super) struct Serving {
    pub(super) storage: Option<std::sync::Arc<dyn lore_transport::Storage>>,
    pub(super) admin: Option<std::sync::Arc<dyn lore_transport::Admin>>,
    pub(super) repository: Option<std::sync::Arc<dyn lore_transport::Repository>>,
}

#[async_trait::async_trait]
impl lore_transport::Protocol for Serving {
    async fn storage(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
        _: &lore_transport::auth::AuthEndpoint,
        _: &str,
        _: Partition,
        _: usize,
        _: &std::sync::Arc<lore_transport::SuppliedCredentials>,
        _: lore_transport::quic::client::CongestionAlgorithm,
    ) -> Result<std::sync::Arc<dyn lore_transport::Storage>, lore_transport::ProtocolError> {
        self.storage
            .clone()
            .ok_or_else(|| lore_base::error::Disconnected.into())
    }

    async fn revision(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
        _: &lore_transport::auth::AuthEndpoint,
        _: &str,
        _: lore_base::types::RepositoryId,
        _: &std::sync::Arc<lore_transport::SuppliedCredentials>,
    ) -> Result<std::sync::Arc<dyn lore_transport::Revision>, lore_transport::ProtocolError> {
        Err(lore_base::error::Disconnected.into())
    }

    async fn repository(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
        _: &lore_transport::auth::AuthEndpoint,
        _: &str,
        _: &std::sync::Arc<lore_transport::SuppliedCredentials>,
    ) -> Result<std::sync::Arc<dyn lore_transport::Repository>, lore_transport::ProtocolError> {
        self.repository
            .clone()
            .ok_or_else(|| lore_base::error::Disconnected.into())
    }

    async fn admin(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
        _: &lore_transport::auth::AuthEndpoint,
        _: &str,
        _: lore_base::types::RepositoryId,
        _: &std::sync::Arc<lore_transport::SuppliedCredentials>,
    ) -> Result<std::sync::Arc<dyn lore_transport::Admin>, lore_transport::ProtocolError> {
        self.admin
            .clone()
            .ok_or_else(|| lore_base::error::Disconnected.into())
    }

    async fn lock(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
        _: &lore_transport::auth::AuthEndpoint,
        _: &str,
        _: lore_base::types::RepositoryId,
        _: &std::sync::Arc<lore_transport::SuppliedCredentials>,
    ) -> Result<std::sync::Arc<dyn lore_transport::Lock>, lore_transport::ProtocolError> {
        Err(lore_base::error::Disconnected.into())
    }

    async fn environment(
        &self,
        _: std::sync::Weak<lore_transport::Connection>,
        _: &str,
    ) -> Result<std::sync::Arc<dyn lore_transport::Environment>, lore_transport::ProtocolError>
    {
        Ok(std::sync::Arc::new(
            lore_transport::test_util::held_protocol::Unauthenticated,
        ))
    }
}

/// The URL of a remote serving a [`ThrottlingAdmin`] on a loopback listener for the rest of the
/// test, under a scheme of its own, and what the server has answered.
async fn throttling_admin_remote() -> (String, std::sync::Arc<Throttled>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let throttled = std::sync::Arc::new(Throttled::default());
    let server = lore_proto::AdminServiceServer::new(ThrottlingAdmin {
        throttled: throttled.clone(),
    });
    lore_base::lore_spawn!(
        tonic::transport::Server::builder()
            .add_service(server)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
    );
    let connection =
        lore_transport::grpc::connect(std::sync::Weak::new(), &format!("http://{address}"), false)
            .await
            .expect("connect to the admin server");
    let admin = lore_transport::grpc::admin_client(
        connection,
        &lore_transport::auth::AuthEndpoint::none(),
        "",
        Default::default(),
        &std::sync::Arc::new(lore_transport::SuppliedCredentials::default()),
    )
    .await
    .expect("the admin client");
    let scheme =
        lore_transport::test_util::held_protocol::register_scheme(std::sync::Arc::new(Serving {
            admin: Some(admin),
            ..Serving::default()
        }));
    (format!("{scheme}://remote.invalid"), throttled)
}

/// An instance at a new directory of `prefix`, with a storage handle open on it and on a remote
/// serving a [`ThrottlingAdmin`], and what the server has answered.
async fn handle_on_a_throttling_remote(
    prefix: &str,
) -> (TempDir, LoreStore, std::sync::Arc<Throttled>) {
    let root = TempDir::new(prefix);
    crate::call::new_local_repository(root.path()).await;
    let (url, throttled) = throttling_admin_remote().await;
    let handle = open_handle_on_remote(root.path(), &url).await;
    (root, handle, throttled)
}

/// The code, `local_success` and `remote_success` of the obliterate item `events` report.
fn obliterate_legs(events: &Recorded) -> (i32, u8, u8) {
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StorageObliterateItemComplete(data) => Some((
                data.error.error_code,
                data.local_success,
                data.remote_success,
            )),
            _ => None,
        })
        .expect("the item is reported")
}

/// The number of entries with a context that the obliterate module adds to the trace of the item's
/// completion.
fn obliterate_trace_contexts(events: &Recorded) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StorageObliterateItemComplete(data) => Some(
                data.error
                    .trace_locations
                    .as_slice()
                    .iter()
                    .filter(|location| {
                        location.file.as_str().replace('\\', "/")
                            == "lore/src/storage/obliterate.rs"
                            && !location.context.as_str().is_empty()
                    })
                    .count(),
            ),
            _ => None,
        })
        .expect("the item is reported")
}

/// An address no store holds, which an obliterate on the remote obliterates there.
fn remote_address() -> Address {
    Address {
        hash: lore_storage::hash_slice(b"obliterated on the remote"),
        context: Context::default(),
    }
}

/// Runs `call` with a new token, stopped at its second check or wait, after the one before its
/// item, and returns its status and events, asserting that the stop is in the gRPC client's wait
/// to send the request again after the remote asked it to slow down.
async fn stopped_in_the_wait_to_send_again<Fut: Future<Output = i32>>(
    call: impl FnOnce(u32, LoreEventCallback) -> Fut,
) -> (i32, Recorded) {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 2);
    let (events, callback) = recording_callback();
    let status = call(token, callback).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert!(
        sweep
            .stopped_at()
            .is_some_and(|site| site.file().replace('\\', "/") == "lore-transport/src/grpc/mod.rs"),
        "the cancel lands while the item waits to send its obliterate again"
    );
    (status, events)
}

/// Stopped while the remote asked it to slow down, an obliterate item reports itself cancelled with
/// its local leg obliterated and its remote leg not, and sends no request again. The handle stays
/// usable: a put, a get and a flush succeed, and a later obliterate of the address succeeds on the
/// remote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_obliterate_item_waiting_to_send_again_to_the_remote_reports_the_cancel() {
    let (root, handle, throttled) =
        handle_on_a_throttling_remote("lore-check-sweep-storage-obliterate-remote-").await;

    let (status, events) = stopped_in_the_wait_to_send_again(|token, callback| {
        obliterate_addresses(
            online_globals(root.path(), token),
            handle,
            &[remote_address()],
            callback,
        )
    })
    .await;

    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        obliterate_legs(&events),
        (Cancelled.ffi_code(), 1, 0),
        "the item reports the cancel of its remote leg"
    );
    assert_eq!(
        obliterate_trace_contexts(&events),
        0,
        "the cancel carries no local failure"
    );
    assert_eq!(throttled.answered(), 1, "the item sends no request again");
    carry_on(root.path(), handle, 2).await;
    let (events, callback) = recording_callback();
    let status = obliterate_addresses(
        online_globals(root.path(), 0),
        handle,
        &[remote_address()],
        callback,
    )
    .await;
    assert_eq!(status, 0, "a later obliterate");
    assert_eq!(obliterate_legs(&events), (0, 1, 1));
    assert_eq!(throttled.answered(), 2);
    crate::revision_graph::support::close_handle(handle).await;
}

/// An obliterate item whose local leg fails while a cancel stops its remote leg reports the cancel,
/// with the local failure on its trace, and its call completes cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_obliterate_item_whose_local_leg_fails_reports_the_cancel_of_its_remote_leg() {
    use lore_storage::test_util::HookedImmutableStore;
    use lore_storage::test_util::ImmutableCall;
    let (root, handle, throttled) =
        handle_on_a_throttling_remote("lore-check-sweep-storage-obliterate-failing-").await;
    let store = lore::storage::handle::lookup(handle).expect("the handle is open");
    let failing = HookedImmutableStore::wrap(store.immutable.clone(), |call, _, _| {
        if call == ImmutableCall::Obliterate {
            return Err(lore_storage::StoreError::internal(
                "the test fails the local obliterate",
            ));
        }
        Ok(())
    });
    let failing = lore::storage::handle::register(std::sync::Arc::new(
        crate::revision_graph::support::with_stores(&store, failing, store.mutable.clone()),
    ));

    let (status, events) = stopped_in_the_wait_to_send_again(|token, callback| {
        obliterate_addresses(
            online_globals(root.path(), token),
            failing,
            &[remote_address()],
            callback,
        )
    })
    .await;

    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        obliterate_legs(&events),
        (Cancelled.ffi_code(), 0, 0),
        "the item reports the cancel of its remote leg over the failure of its local leg"
    );
    assert_eq!(
        obliterate_trace_contexts(&events),
        1,
        "the cancel carries the failure of the local leg on its trace"
    );
    assert_eq!(throttled.answered(), 1);
    lore::storage::handle::unregister(failing);
    crate::revision_graph::support::close_handle(handle).await;
}

/// The sweep of an obliterate on a handle with a remote that asks the first obliterate of each
/// address to slow down: each item checks before it is spawned and as its task first runs, and
/// waits to send its request again. Stopped at each, the call reports every item once, those it
/// did not start or stopped in that wait cancelled, and the handle stays usable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_obliterate_on_a_remote_before_each_item_and_in_each_wait_to_send_again()
{
    let (root, handle, throttled) =
        handle_on_a_throttling_remote("lore-check-sweep-storage-obliterate-sweep-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            throttled.reset();
            obliterate_addresses(
                online_globals(root.path(), token),
                handle,
                &addresses,
                callback,
            )
        },
        checks: [
            spawned_checks("lore/src/storage/obliterate.rs"),
            vec![("lore-transport/src/grpc/mod.rs", ITEMS as usize)],
        ]
        .concat(),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// A cancel that reaches a batch once it has spawned every item, before their tasks run, starts
/// none of them. On a runtime of one thread the tasks run only once the call waits for them, so the
/// call's fourth check, after the three before each item is spawned, is the first item's task's.
#[tokio::test(flavor = "current_thread")]
async fn a_put_whose_items_were_all_spawned_starts_none_at_a_cancel_before_they_run() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-spawned-").await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, ITEMS as usize + 1);
    let (events, callback) = recording_callback();
    let items = (1..).zip(CONTENTS).map(|(id, c)| put_item(id, c)).collect();
    let status = put(root.path(), handle, items, token, callback).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert!(
        sweep
            .stopped_at()
            .is_some_and(|site| site.file().replace('\\', "/") == "lore/src/storage/mod.rs"),
        "the cancel lands at an item's task"
    );
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        item_codes(&events)
            .iter()
            .all(|(_, code)| *code == Cancelled.ffi_code()),
        "no item starts"
    );
    carry_on(root.path(), handle, 0).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// A put stopped before its first item counts each item it did not start as failed in its
/// `STORAGE_PUT_STATS`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_stopped_before_its_items_counts_them_failed_in_its_stats() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-stats-").await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = lore::storage::put::put(
        LoreGlobalArgs {
            stats: 1,
            ..globals_with_token(root.path(), token)
        },
        lore::storage::put::LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(
                (1..).zip(CONTENTS).map(|(id, c)| put_item(id, c)).collect(),
            ),
        },
        callback,
    )
    .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    let stats = events.lock().unwrap().iter().find_map(|event| match event {
        LoreEvent::StoragePutStats(data) => Some((data.items, data.items_failed)),
        _ => None,
    });
    assert_eq!(stats, Some((ITEMS, ITEMS)));
    crate::revision_graph::support::close_handle(handle).await;
}

/// A copy on a handle with a remote has the remote authorize each source partition other than its
/// target before its items, and stops at a cancel before the first, then starting no item.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_stopped_before_it_authorizes_a_source_partition_starts_no_item() {
    use lore::storage::copy::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-copy-remote-").await;
    let copying = open_handle_on_remote(root.path(), UNREACHED_REMOTE).await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let items = (1..=ITEMS)
        .map(|id| LoreStorageCopyItem {
            id,
            source_partition: Partition::from([0x60 + id as u8; 16]),
            target_partition: Partition::from(PARTITION_BYTES),
            source_address: Address {
                hash: lore_storage::hash_slice(format!("copied item {id}").as_bytes()),
                context: Context::default(),
            },
            target_context: Context::default(),
        })
        .collect();
    let status = copy(
        LoreGlobalArgs {
            offline: 0,
            ..globals_with_token(root.path(), token)
        },
        LoreStorageCopyArgs {
            handle: copying,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(
        sweep
            .stopped_at()
            .map(|site| site.file().replace('\\', "/")),
        Some("lore/src/storage/copy.rs".to_string())
    );
    assert_eq!(
        sweep.sites().len(),
        2,
        "the call checks before its first authorization, and once more before its first item"
    );
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        item_codes(&events)
            .iter()
            .all(|(_, code)| *code == Cancelled.ffi_code()),
        "no item starts"
    );
    crate::revision_graph::support::close_handle(copying).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// Runs `call` once stopped at each of its `checks` checks in turn, carrying a token, and after
/// each stop calls `verify` with the stop and each item's id and code, by id, once the call has
/// completed cancelled with one terminal event for each item.
async fn stop_at_each_check<Call, CallFut, Verify, VerifyFut>(
    checks: usize,
    call: Call,
    verify: Verify,
) where
    Call: Fn(usize, u32, LoreEventCallback) -> CallFut,
    CallFut: Future<Output = i32>,
    Verify: Fn(usize, Vec<(u64, i32)>) -> VerifyFut,
    VerifyFut: Future<Output = ()>,
{
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    for stop in 1..=checks {
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = call(stop, token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        verify(stop, item_codes(&events)).await;
    }
    lore::cancel::destroy(token);
}

/// The code of a get of `address` on `handle`.
async fn get_code(root: &Path, handle: LoreStore, address: Address) -> i32 {
    let (events, callback) = recording_callback();
    lore::storage::get::get(
        globals_with_token(root, 0),
        lore::storage::get::LoreStorageGetArgs {
            handle,
            items: LoreArray::from_vec(vec![lore::storage::get::LoreStorageGetItem {
                id: 1,
                partition: Partition::from(PARTITION_BYTES),
                address,
                ..Default::default()
            }]),
        },
        callback,
    )
    .await;
    let codes: Vec<(u64, i32)> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(item_terminal)
        .collect();
    assert_eq!(codes.len(), 1, "the get reports its item");
    codes[0].1
}

/// The content item `id` of a put stopped at check `stop` stores, new to that stop.
fn content_at(stop: usize, id: u64) -> &'static [u8] {
    format!("put item {id} at the stop at check {stop}")
        .into_bytes()
        .leak()
}

/// After each stop of a put, the content of each item it started is stored, and that of each item
/// it did not start is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_stopped_at_each_check_stores_only_the_items_it_started() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-stores-").await;
    stop_at_each_check(
        2 * ITEMS as usize,
        |stop, token, callback| {
            let items = (1..=ITEMS)
                .map(|id| put_item(id, content_at(stop, id)))
                .collect();
            put(root.path(), handle, items, token, callback)
        },
        |stop, codes| {
            let root = root.path();
            async move {
                for (id, code) in codes {
                    let address = Address {
                        hash: lore_storage::hash_slice(content_at(stop, id)),
                        context: Context::default(),
                    };
                    let expected = if code == 0 {
                        0
                    } else {
                        lore_base::error::AddressNotFound::FFI_CODE
                    };
                    assert_eq!(
                        get_code(root, handle, address).await,
                        expected,
                        "item {id} reported {code} at the stop at check {stop}"
                    );
                }
            }
        },
    )
    .await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// After each stop of a `get_file`, each item it started has written its file, and the path of
/// each item it did not start is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_file_stopped_at_each_check_writes_only_the_files_of_the_items_it_started() {
    use lore::storage::get_file::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-file-stores-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let files = TempDir::new("lore-check-sweep-storage-get-file-stores-items-");
    let path = |stop: usize, id: u64| files.path().join(format!("stop-{stop}-item-{id}.bin"));
    stop_at_each_check(
        2 * ITEMS as usize,
        |stop, token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageGetFileItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: *address,
                    path: LoreString::from_str(&path(stop, id).display().to_string()),
                    ..Default::default()
                })
                .collect();
            get_file(
                globals_with_token(root.path(), token),
                LoreStorageGetFileArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        |stop, codes| {
            let path = &path;
            async move {
                for (id, code) in codes {
                    let written = std::fs::read(path(stop, id)).ok();
                    if code == 0 {
                        assert_eq!(written.as_deref(), Some(CONTENTS[id as usize - 1]));
                    } else {
                        assert_eq!(
                            written, None,
                            "item {id} is not started, its path untouched"
                        );
                    }
                }
            }
        },
    )
    .await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// The value each key of [`keys`] holds on `handle`, by item.
async fn loaded_values(root: &Path, handle: LoreStore) -> Vec<Hash> {
    use lore::storage::mutable_load::*;
    let (events, callback) = recording_callback();
    let items = (1..)
        .zip(keys())
        .map(|(id, key)| LoreStorageMutableLoadItem {
            id,
            partition: Partition::from(PARTITION_BYTES),
            key,
            key_type: KeyType::Untyped,
        })
        .collect();
    let loaded = mutable_load(
        globals_with_token(root, 0),
        LoreStorageMutableLoadArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    assert_eq!(loaded, 0, "the load");
    let events = events.lock().unwrap();
    (1..=ITEMS)
        .map(|id| {
            events
                .iter()
                .find_map(|event| match event {
                    LoreEvent::StorageMutableLoadItemComplete(data) if data.id == id => {
                        Some(data.value)
                    }
                    _ => None,
                })
                .expect("the load reports each key")
        })
        .collect()
}

/// The value item `id` of a mutable store stopped at check `stop` writes, new to that stop.
fn value_at(stop: usize, id: u64) -> Hash {
    lore_storage::hash_slice(
        format!("the value of item {id} at the stop at check {stop}").as_bytes(),
    )
}

/// After each stop of a mutable store, each key of an item it started holds the item's value, and
/// each key of an item it did not start keeps the value it held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mutable_store_stopped_at_each_check_writes_only_the_keys_of_the_items_it_started() {
    use lore::storage::mutable_store::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-mutable-stores-").await;
    assert_eq!(self::mutable_store(root.path(), handle, 0, None).await, 0);
    let held = std::sync::Mutex::new(loaded_values(root.path(), handle).await);
    stop_at_each_check(
        2 * ITEMS as usize,
        |stop, token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStorageMutableStoreItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    value: value_at(stop, id),
                    key_type: KeyType::Untyped,
                })
                .collect();
            lore::storage::mutable_store::mutable_store(
                globals_with_token(root.path(), token),
                LoreStorageMutableStoreArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
                callback,
            )
        },
        |stop, codes| {
            let (root, held) = (root.path(), &held);
            async move {
                let loaded = loaded_values(root, handle).await;
                let mut held = held.lock().unwrap();
                for (id, code) in codes {
                    let index = id as usize - 1;
                    if code == 0 {
                        held[index] = value_at(stop, id);
                    }
                    assert_eq!(loaded[index], held[index], "item {id} reported {code}");
                }
            }
        },
    )
    .await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// A copy of one item checks before it, inline: stopped there, it reports the item cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_copy_of_one_item_stopped_before_it_reports_it_cancelled() {
    use lore::storage::copy::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-copy-one-").await;
    let addresses = stored(root.path(), handle, &CONTENTS[..1]).await;
    let reported = stopped_before_its_only_item(|token, callback| {
        copy(
            globals_with_token(root.path(), token),
            LoreStorageCopyArgs {
                handle,
                items: LoreArray::from_vec(vec![LoreStorageCopyItem {
                    id: 1,
                    source_partition: Partition::from(PARTITION_BYTES),
                    target_partition: Partition::from([0x5b; 16]),
                    source_address: addresses[0],
                    target_context: Context::default(),
                }]),
            },
            callback,
        )
    })
    .await;
    assert_eq!(reported, [(1, Cancelled.ffi_code())]);
    crate::revision_graph::support::close_handle(handle).await;
}

/// A `get_metadata` of one item checks before it, inline: stopped there, it reports the item
/// cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_metadata_of_one_item_stopped_before_it_reports_it_cancelled() {
    use lore::storage::get_metadata::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-metadata-one-").await;
    let addresses = stored(root.path(), handle, &CONTENTS[..1]).await;
    let reported = stopped_before_its_only_item(|token, callback| {
        get_metadata(
            globals_with_token(root.path(), token),
            LoreStorageGetMetadataArgs {
                handle,
                items: LoreArray::from_vec(vec![LoreStorageGetMetadataItem {
                    id: 1,
                    partition: Partition::from(PARTITION_BYTES),
                    address: addresses[0],
                }]),
            },
            callback,
        )
    })
    .await;
    assert_eq!(reported, [(1, Cancelled.ffi_code())]);
    crate::revision_graph::support::close_handle(handle).await;
}

/// A `get_metadata` whose items miss the local store looks each up on the remote in a task of its
/// own, which checks as it first runs: stopped at the first such check, after the three before the
/// items' local probes, the call looks up none of them on the remote. On a runtime of one thread
/// the lookups run only once the call waits for them, and the probes of an in-memory store do not
/// wait.
#[tokio::test(flavor = "current_thread")]
async fn a_get_metadata_stopped_before_its_remote_lookups_run_reports_them_cancelled() {
    use lore::storage::get_metadata::*;
    let root = TempDir::new("lore-check-sweep-storage-metadata-remote-");
    let looking_up = lore::storage::handle::register(std::sync::Arc::new(
        crate::storage::in_memory_store(
            Some(std::sync::Arc::new(
                lore_revision::protocol::RemoteEndpoint::new("lore://remote.invalid:1", None),
            )),
            lore::storage::store::BoundFlags::default(),
        )
        .await,
    ));
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, ITEMS as usize + 1);
    let (events, callback) = recording_callback();
    let items = (1..=ITEMS)
        .map(|id| LoreStorageGetMetadataItem {
            id,
            partition: Partition::from(PARTITION_BYTES),
            address: Address {
                hash: lore_storage::hash_slice(format!("never stored {id}").as_bytes()),
                context: Context::default(),
            },
        })
        .collect();
    let status = get_metadata(
        LoreGlobalArgs {
            offline: 0,
            ..globals_with_token(root.path(), token)
        },
        LoreStorageGetMetadataArgs {
            handle: looking_up,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(
        sweep
            .stopped_at()
            .map(|site| site.file().replace('\\', "/")),
        Some("lore/src/storage/mod.rs".to_string()),
        "the cancel lands at a remote lookup's task"
    );
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        item_codes(&events)
            .iter()
            .all(|(_, code)| *code == Cancelled.ffi_code()),
        "no lookup runs"
    );
    lore::storage::handle::unregister(looking_up);
}

/// A storage peer over a [`MemoryPeer`](lore_transport::test_util::MemoryPeer) that holds the
/// first put it receives until the test lets it go, where `holding` is set, and says when it holds
/// it. It keeps each key mapping it is sent, by key and content hash, in the order sent.
struct HoldingFirstPut {
    peer: std::sync::Arc<lore_transport::test_util::MemoryPeer>,
    holding: std::sync::atomic::AtomicBool,
    held: tokio::sync::Notify,
    released: tokio::sync::Semaphore,
    mappings: std::sync::Mutex<Vec<(Hash, Hash)>>,
}

impl HoldingFirstPut {
    /// A peer over a new memory peer that holds no put.
    fn new() -> Self {
        Self {
            peer: lore_transport::test_util::MemoryPeer::new(),
            holding: std::sync::atomic::AtomicBool::new(false),
            held: tokio::sync::Notify::new(),
            released: tokio::sync::Semaphore::new(0),
            mappings: std::sync::Mutex::default(),
        }
    }

    /// The key mappings sent so far.
    fn mappings(&self) -> Vec<(Hash, Hash)> {
        self.mappings.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl lore_transport::Storage for HoldingFirstPut {
    async fn session_start(
        &self,
        partition: Partition,
        correlation_id: &str,
    ) -> Result<u32, lore_transport::ProtocolError> {
        self.peer.session_start(partition, correlation_id).await
    }

    async fn session_stop(&self, session_id: u32) -> Result<(), lore_transport::ProtocolError> {
        self.peer.session_stop(session_id).await
    }

    async fn get(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<(lore_base::types::Fragment, bytes::Bytes), lore_transport::ProtocolError> {
        self.peer.get(session_id, address).await
    }

    async fn get_metadata(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<lore_base::types::Fragment, lore_transport::ProtocolError> {
        self.peer.get_metadata(session_id, address).await
    }

    async fn put(
        &self,
        session_id: u32,
        address: Address,
        fragment: lore_base::types::Fragment,
        payload: Option<bytes::Bytes>,
    ) -> Result<(), lore_transport::ProtocolError> {
        if self
            .holding
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.held.notify_one();
            let _released = self.released.acquire().await.expect("the gate stays open");
        }
        self.peer.put(session_id, address, fragment, payload).await
    }

    async fn put_resolved(
        &self,
        session_id: u32,
        key: &Hash,
        address: Address,
        fragment: lore_base::types::Fragment,
        payload: Option<bytes::Bytes>,
    ) -> Result<(), lore_transport::ProtocolError> {
        self.peer
            .put(session_id, address, fragment, payload)
            .await?;
        self.mappings.lock().unwrap().push((*key, address.hash));
        Ok(())
    }

    async fn mutable_store(
        &self,
        _session_id: u32,
        key: Hash,
        value: Hash,
        _key_type: KeyType,
    ) -> Result<(), lore_transport::ProtocolError> {
        self.mappings.lock().unwrap().push((key, value));
        Ok(())
    }

    async fn query(
        &self,
        session_id: u32,
        addresses: &[Address],
    ) -> Result<bytes::Bytes, lore_transport::ProtocolError> {
        self.peer.query(session_id, addresses).await
    }

    async fn verify(
        &self,
        session_id: u32,
        address: &Address,
        heal: bool,
    ) -> Result<lore_base::types::VerifyResult, lore_transport::ProtocolError> {
        self.peer.verify(session_id, address, heal).await
    }

    async fn copy(
        &self,
        session_id: u32,
        source_partition: Partition,
        source_address: Address,
        target_context: Context,
    ) -> Result<(), lore_transport::ProtocolError> {
        self.peer
            .copy(session_id, source_partition, source_address, target_context)
            .await
    }
}

/// The put of one item of `content` to the remote of `handle`, carrying `token`, spawned on this
/// thread's runtime.
fn spawn_remote_put(
    root: &Path,
    handle: LoreStore,
    content: &'static [u8],
    token: u32,
) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let (events, callback) = recording_callback();
    let call = lore::storage::put::put(
        LoreGlobalArgs {
            offline: 0,
            ..globals_with_token(root, token)
        },
        lore::storage::put::LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(vec![lore::storage::put::LoreStoragePutItem {
                remote_write: 1,
                ..put_item(1, content)
            }]),
        },
        callback,
    );
    (lore_base::lore_spawn!(call), events)
}

/// The code and remote placement of the one item `events` report a put of.
fn put_placement(events: &Recorded) -> (i32, u8) {
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StoragePutItemComplete(data) => {
                Some((data.error.error_code, data.stored_remote))
            }
            _ => None,
        })
        .expect("the put reports its item")
}

/// Two puts of one content to a remote share one write: the first, cancelled while the remote
/// holds its upload, leads it, and the second, with no token, waits on it before the remote lets
/// the upload go. Then the cancelled put's started item has run to its end and stored the content,
/// and the other put reports it stored on the remote too, the remote having taken one upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_sharing_a_write_with_a_cancelled_put_succeeds() {
    let root = TempDir::new("lore-check-sweep-storage-shared-write-");
    crate::call::new_local_repository(root.path()).await;
    let peer = std::sync::Arc::new(HoldingFirstPut {
        holding: std::sync::atomic::AtomicBool::new(true),
        ..HoldingFirstPut::new()
    });
    let scheme =
        lore_transport::test_util::held_protocol::register_scheme(std::sync::Arc::new(Serving {
            storage: Some(peer.clone()),
            ..Serving::default()
        }));
    let handle = open_handle_on_remote(root.path(), &format!("{scheme}://remote.invalid")).await;
    let content: &'static [u8] = b"content two puts write to the remote at once";

    let token = lore::cancel::create();
    let (cancelled, cancelled_events) = spawn_remote_put(root.path(), handle, content, token);
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.held.notified())
        .await
        .expect("the remote holds the first upload");
    lore::cancel::cancel(token);
    let address = Address {
        hash: lore_storage::hash_slice(content),
        context: Context::default(),
    };
    lore_storage::test_util::count_write_followers_of(address);
    let (following, following_events) = spawn_remote_put(root.path(), handle, content, 0);
    let joined = until(|| lore_storage::test_util::write_followers(address) > 0).await;
    assert!(joined, "the second put waits on the write in flight");
    peer.released.add_permits(1);

    assert_eq!(
        within_ten_seconds(cancelled).await,
        0,
        "the cancelled put started its item"
    );
    assert_eq!(put_placement(&cancelled_events), (0, 1));
    assert_eq!(
        within_ten_seconds(following).await,
        0,
        "the put with no token succeeds"
    );
    assert_eq!(put_placement(&following_events), (0, 1));
    assert_eq!(peer.peer.puts(), 1, "the two puts share one upload");
    lore::cancel::destroy(token);
    crate::revision_graph::support::close_handle(handle).await;
}

/// The URL of a remote a handle names and never reaches.
const UNREACHED_REMOTE: &str = "lore://remote.invalid:1";

/// Opens a storage handle on the instance at `root` whose remote is at `url`.
pub(super) async fn open_handle_on_remote(root: &Path, url: &str) -> LoreStore {
    let (events, callback) = recording_callback();
    let status = lore::storage::open::open(
        LoreGlobalArgs {
            offline: 0,
            ..super::globals_at(root)
        },
        lore::storage::open::LoreStorageOpenArgs {
            repository_path: root.display().to_string().into(),
            remote_config: lore::storage::open::LoreStorageRemoteConfig {
                remote_url: LoreString::from_str(url),
            },
            has_remote_config: 1,
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "open a storage handle on the remote");
    LoreStore {
        handle_id: crate::call::test_support::opened_handle_id(&events.lock().unwrap())
            .expect("the open reports its handle"),
    }
}

/// The get of one item of `address` on the remote of `handle`, carrying `token`, spawned on this
/// thread's runtime.
fn spawn_remote_get(
    root: &Path,
    handle: LoreStore,
    address: Address,
    token: u32,
) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let (events, callback) = recording_callback();
    let call = lore::storage::get::get(
        LoreGlobalArgs {
            offline: 0,
            ..globals_with_token(root, token)
        },
        lore::storage::get::LoreStorageGetArgs {
            handle,
            items: LoreArray::from_vec(vec![lore::storage::get::LoreStorageGetItem {
                id: 1,
                partition: Partition::from(PARTITION_BYTES),
                address,
                ..Default::default()
            }]),
        },
        callback,
    );
    (lore_base::lore_spawn!(call), events)
}

/// The code of the one item `events` report a get of, and the bytes it delivered.
fn got(events: &Recorded) -> (i32, Vec<u8>) {
    let events = events.lock().unwrap();
    let data = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::StorageGetData(data) => Some(
                // SAFETY: the event keeps its bytes alive while it is recorded.
                unsafe { std::slice::from_raw_parts(data.bytes.ptr.cast::<u8>(), data.bytes.len) }
                    .to_vec(),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .concat();
    let code = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::StorageGetItemComplete(data) => Some(data.error.error_code),
            _ => None,
        })
        .expect("the get reports its item");
    (code, data)
}

/// Two gets of one fragment the local store lacks share one fetch from the remote: the first,
/// cancelled while the fetch is held, leads it, and the second, with no token, joins it. Once the
/// fetch is let go both deliver the content. On a runtime of one thread the remote fetches this
/// thread serves are held and counted.
#[tokio::test(flavor = "current_thread")]
async fn a_get_sharing_a_fetch_with_a_cancelled_get_succeeds() {
    let root = TempDir::new("lore-check-sweep-storage-shared-read-");
    crate::call::new_local_repository(root.path()).await;
    let handle = open_handle_on_remote(root.path(), UNREACHED_REMOTE).await;
    let content = b"content two gets fetch from the remote at once";
    let address = Address {
        hash: lore_storage::hash_slice(content),
        context: Context::default(),
    };
    lore_storage::test_util::serve_remote(
        address,
        lore_base::types::Fragment {
            flags: 0,
            size_payload: content.len() as u32,
            size_content: content.len() as u64,
        },
        bytes::Bytes::from_static(content),
    );
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    lore_storage::test_util::hold_remote_fetches(gate.clone());

    let token = lore::cancel::create();
    let (cancelled, cancelled_events) = spawn_remote_get(root.path(), handle, address, token);
    let led = until(|| lore_storage::test_util::counts().0 == 1).await;
    assert!(led, "the get with a token leads the fetch");
    let (following, following_events) = spawn_remote_get(root.path(), handle, address, 0);
    let followed = until(|| lore_storage::test_util::followers() > 0).await;
    assert!(followed, "the second get joins the fetch");
    lore::cancel::cancel(token);
    gate.notify_waiters();

    assert_eq!(
        within_ten_seconds(cancelled).await,
        0,
        "the cancelled get started its item"
    );
    assert_eq!(got(&cancelled_events), (0, content.to_vec()));
    assert_eq!(
        within_ten_seconds(following).await,
        0,
        "the get with no token succeeds"
    );
    assert_eq!(got(&following_events), (0, content.to_vec()));
    lore::cancel::destroy(token);
    crate::revision_graph::support::close_handle(handle).await;
}

/// The code of a `get_metadata` of `address` on `handle`.
async fn metadata_code(root: &Path, handle: LoreStore, address: Address) -> i32 {
    use lore::storage::get_metadata::*;
    let (events, callback) = recording_callback();
    get_metadata(
        globals_with_token(root, 0),
        LoreStorageGetMetadataArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStorageGetMetadataItem {
                id: 1,
                partition: Partition::from(PARTITION_BYTES),
                address,
            }]),
        },
        callback,
    )
    .await;
    let codes: Vec<(u64, i32)> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(item_terminal)
        .collect();
    assert_eq!(codes.len(), 1, "the lookup reports its item");
    codes[0].1
}

/// The put of the file at `path` on `handle`, chunked to [`LEAF`] bytes, carrying `token`.
fn put_one_file(
    root: &Path,
    handle: LoreStore,
    path: &LoreString,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    use lore::storage::put_file::*;
    put_file(
        globals_with_token(root, token),
        LoreStoragePutFileArgs {
            handle,
            items: LoreArray::from_vec(vec![file_item(1, path)]),
        },
        callback,
    )
}

/// A put of a file of several fragments stopped before its second fragment reports its item
/// cancelled and stores no address. The fragment it stored stays, the ones it did not reach are
/// not stored, and a later put of the file stores its address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_file_stopped_between_its_fragments_stores_no_address() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-between-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-between-items-");
    let content = fragmented_content(ITEMS + 1);
    let path = item_path(files.path(), 1);
    std::fs::write(path.as_str(), &content).expect("write the file");
    let (elsewhere, elsewhere_handle) =
        handle_on_an_instance("lore-check-sweep-storage-put-file-between-elsewhere-").await;
    let (events, callback) = recording_callback();
    assert_eq!(
        put_one_file(elsewhere.path(), elsewhere_handle, &path, 0, callback).await,
        0
    );
    let address = put_item_address(&events, 1);
    crate::revision_graph::support::close_handle(elsewhere_handle).await;

    let (codes, stopped_at) = stopped_at_check(4, |token, callback| {
        put_one_file(root.path(), handle, &path, token, callback)
    })
    .await;
    assert_eq!(
        stopped_at,
        (STORE_LOOP.into(), LOOP_HEAD),
        "stopped before the second fragment"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    assert_eq!(
        metadata_code(root.path(), handle, address).await,
        lore_base::error::AddressNotFound::FFI_CODE,
        "the stopped put stores no address"
    );
    assert_eq!(
        get_code(root.path(), handle, fragment_address(&content, 0)).await,
        0
    );
    assert_eq!(
        get_code(
            root.path(),
            handle,
            fragment_address(&content, FRAGMENTS - 1)
        )
        .await,
        lore_base::error::AddressNotFound::FFI_CODE
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        put_one_file(root.path(), handle, &path, 0, callback).await,
        0
    );
    assert_eq!(put_item_address(&events, 1), address);
    assert_eq!(metadata_code(root.path(), handle, address).await, 0);
    carry_on(root.path(), handle, 4).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// The temporary file of a get into `target`, and its resume record.
fn temporary_files(target: &Path) -> [std::path::PathBuf; 2] {
    let named = |suffix: &str| {
        let mut path = target.as_os_str().to_os_string();
        path.push(suffix);
        std::path::PathBuf::from(path)
    };
    [named(".loretmp"), named(".loretmp.rec")]
}

/// A get of a range shorter than a write that resumes, stopped before its second fetch, reports
/// its item cancelled, leaves the file at its path as it was and removes its temporary file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_file_stopped_between_its_fetches_removes_its_temporary_file() {
    use crate::storage::get_file::*;
    const LENGTH: usize = 4 * LEAF;
    let bare = in_memory_for_tests("check-sweep-get-file-between").await;
    let (content, _) = seeded_content(&[0; LEAVES]);
    let address = put_content(&bare, &content).await;
    let target_dir = TempDir::new("lore-check-sweep-get-file-between-");
    let target = target_dir.path().join("content.bin");
    std::fs::write(&target, b"old content").expect("write the target");
    let handle = lore::storage::handle::register(bare.clone());

    let (codes, stopped_at) = stopped_at_check(4, |token, callback| {
        get_range_into(handle, address, LENGTH, &target, token, callback)
    })
    .await;
    assert_eq!(
        stopped_at,
        (FETCH_LOOP.into(), LOOP_HEAD),
        "stopped before the second fetch"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    assert_eq!(
        std::fs::read(&target).expect("read the target"),
        b"old content",
        "the stopped get leaves the file at its path as it was"
    );
    for file in temporary_files(&target) {
        assert!(!file.exists(), "the stopped get removes {}", file.display());
    }

    let (events, callback) = recording_callback();
    assert_eq!(
        get_range_into(handle, address, LENGTH, &target, 0, callback).await,
        0
    );
    assert_completed_once(&events, 0);
    assert_eq!(
        std::fs::read(&target).expect("read the target"),
        content[..LENGTH]
    );
    lore::storage::handle::unregister(handle);
}

/// Gets the whole content at `address` into `target` on a handle over `bare`, stopped at the fetch
/// loop's check `check` for leaf `before`, [`LOOP_HEAD`] or [`AFTER_BUDGET`], and asserts that the
/// get reports its item cancelled, leaves `target` untouched, and keeps its temporary file and
/// resume record.
async fn stopped_before_leaf(
    bare: &std::sync::Arc<lore::storage::store::StoreInternal>,
    address: Address,
    target: &Path,
    before: usize,
    check: usize,
) {
    let handle = lore::storage::handle::register(bare.clone());
    let (codes, stopped_at) = stopped_at_check(2 + 2 * before + check, |token, callback| {
        crate::storage::get_file::get_range_into(handle, address, 0, target, token, callback)
    })
    .await;
    lore::storage::handle::unregister(handle);
    assert_eq!(
        stopped_at,
        (FETCH_LOOP.into(), check),
        "stopped at check {check} for leaf {before}"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    assert!(
        !target.exists(),
        "the stopped get leaves its path untouched"
    );
    for file in temporary_files(target) {
        assert!(file.exists(), "the stopped get keeps {}", file.display());
    }
}

/// Gets the whole `content` at `address`, whose leaves are `leaves`, into `target` on a handle over
/// `bare`, and asserts that the get loads leaf `first_unwritten` and none before it, writes
/// `content`, and removes its temporary file and resume record.
async fn assert_resumed_from(
    bare: &lore::storage::store::StoreInternal,
    address: Address,
    target: &Path,
    content: &[u8],
    leaves: &[Address],
    first_unwritten: usize,
) {
    use crate::storage::get_file::*;
    let (resumed, loads) = hooked_handle(bare, None);
    assert_eq!(get_into(resumed, address, target).await, 0, "the later get");
    let loaded = leaves_loaded(&loads, leaves);
    assert!(
        loaded.contains(&first_unwritten) && loaded.iter().all(|index| *index >= first_unwritten),
        "the later get loads leaf {first_unwritten} and none before it: {loaded:?}"
    );
    assert_eq!(std::fs::read(target).expect("read the target"), content);
    for file in temporary_files(target) {
        assert!(!file.exists(), "the later get removes {}", file.display());
    }
}

/// A get of a range of at least the length a write resumes from, stopped between its fetches,
/// reports its item cancelled, leaves its path untouched and keeps its temporary file and resume
/// record, and a later get loads none of the leaves the stopped get wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_file_of_a_resumable_range_stopped_between_its_fetches_is_resumed() {
    use crate::storage::get_file::*;
    let bare = in_memory_for_tests("check-sweep-get-file-resume").await;
    let (content, leaves) = seeded_content(&[0; LEAVES]);
    let address = put_content(&bare, &content).await;
    let target_dir = TempDir::new("lore-check-sweep-get-file-resume-");
    let target = target_dir.path().join("content.bin");

    stopped_before_leaf(&bare, address, &target, 8, LOOP_HEAD).await;
    assert_resumed_from(&bare, address, &target, &content, &leaves, 8).await;
}

/// A get of a range of at least the length a write resumes from, stopped once a leaf has its
/// budget, before it fetches the leaf, reports its item cancelled, leaves its path untouched and
/// keeps its temporary file and resume record, and a later get loads none of the leaves before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_file_of_a_resumable_range_stopped_after_a_leaf_budget_is_resumed_from_that_leaf() {
    use crate::storage::get_file::*;
    let bare = in_memory_for_tests("check-sweep-get-file-resume-budget").await;
    let (content, leaves) = seeded_content(&[0; LEAVES]);
    let address = put_content(&bare, &content).await;
    let target_dir = TempDir::new("lore-check-sweep-get-file-resume-budget-");
    let target = target_dir.path().join("content.bin");

    stopped_before_leaf(&bare, address, &target, 8, AFTER_BUDGET).await;
    assert_resumed_from(&bare, address, &target, &content, &leaves, 8).await;
}

/// A get that resumes from the temporary file of a stopped get, stopped between its fetches in
/// turn, reports its item cancelled, leaves its path untouched and keeps the temporary file and
/// resume record, and a later get loads none of the leaves either get wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_file_stopped_while_it_resumes_keeps_what_it_wrote() {
    use crate::storage::get_file::*;
    let bare = in_memory_for_tests("check-sweep-get-file-resume-stopped").await;
    let (content, leaves) = seeded_content(&[0; LEAVES]);
    let address = put_content(&bare, &content).await;
    let target_dir = TempDir::new("lore-check-sweep-get-file-resume-stopped-");
    let target = target_dir.path().join("content.bin");

    stopped_before_leaf(&bare, address, &target, 8, LOOP_HEAD).await;
    stopped_before_leaf(&bare, address, &target, 12, LOOP_HEAD).await;
    assert_resumed_from(&bare, address, &target, &content, &leaves, 12).await;
}

/// The item `id` that puts the file at `path` under `key`, chunked to [`LEAF`] bytes.
fn file_under(
    id: u64,
    path: &LoreString,
    key: Hash,
) -> lore::storage::put_file_resolved::LoreStoragePutFileResolvedItem {
    lore::storage::put_file_resolved::LoreStoragePutFileResolvedItem {
        id,
        partition: Partition::from(PARTITION_BYTES),
        key,
        path: path.clone(),
        fixed_size_chunk: LEAF as u64,
        ..Default::default()
    }
}

/// The item `id` that puts the file at `path`, chunked to [`LEAF`] bytes.
fn file_item(id: u64, path: &LoreString) -> lore::storage::put_file::LoreStoragePutFileItem {
    lore::storage::put_file::LoreStoragePutFileItem {
        id,
        partition: Partition::from(PARTITION_BYTES),
        path: path.clone(),
        fixed_size_chunk: LEAF as u64,
        ..Default::default()
    }
}

/// The address of fragment `index` of `content`, chunked to [`LEAF`] bytes.
fn fragment_address(content: &[u8], index: usize) -> Address {
    Address {
        hash: lore_storage::hash_slice(&content[index * LEAF..(index + 1) * LEAF]),
        context: Context::default(),
    }
}

/// The put of `item` on `handle` under `globals`.
fn put_file_under(
    globals: LoreGlobalArgs,
    handle: LoreStore,
    item: lore::storage::put_file_resolved::LoreStoragePutFileResolvedItem,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    use lore::storage::put_file_resolved::*;
    put_file_resolved(
        globals,
        LoreStoragePutFileResolvedArgs {
            handle,
            items: LoreArray::from_vec(vec![item]),
        },
        callback,
    )
}

/// The content hash `key` resolves to on `handle`.
async fn resolved_hash(root: &Path, handle: LoreStore, key: Hash) -> Hash {
    use lore::storage::mutable_load::*;
    let (events, callback) = recording_callback();
    let loaded = mutable_load(
        globals_with_token(root, 0),
        LoreStorageMutableLoadArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStorageMutableLoadItem {
                id: 1,
                partition: Partition::from(PARTITION_BYTES),
                key,
                key_type: KeyType::Resolve,
            }]),
        },
        callback,
    )
    .await;
    assert_eq!(loaded, 0, "the load");
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::StorageMutableLoadItemComplete(data) => Some(data.value),
            _ => None,
        })
        .expect("the load reports the key")
}

/// A put of a file of several fragments under a key, stopped before its second fragment, reports
/// its item cancelled and leaves the key with the mapping it had, and a later put of the file maps
/// the key to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_file_resolved_stopped_between_its_fragments_leaves_its_key() {
    let (root, handle) =
        handle_on_an_instance("lore-check-sweep-storage-put-file-res-between-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-res-between-items-");
    let key = keys()[0];
    let (earlier, later) = (item_path(files.path(), 1), item_path(files.path(), 2));
    std::fs::write(earlier.as_str(), fragmented_content(ITEMS + 2)).expect("write a file");
    std::fs::write(later.as_str(), fragmented_content(ITEMS + 3)).expect("write a file");

    let (events, callback) = recording_callback();
    assert_eq!(
        put_file_under(
            globals_with_token(root.path(), 0),
            handle,
            file_under(1, &earlier, key),
            callback
        )
        .await,
        0
    );
    let mapped = put_item_address(&events, 1);

    let (codes, stopped_at) = stopped_at_check(4, |token, callback| {
        put_file_under(
            globals_with_token(root.path(), token),
            handle,
            file_under(1, &later, key),
            callback,
        )
    })
    .await;
    assert_eq!(
        stopped_at,
        (STORE_LOOP.into(), LOOP_HEAD),
        "stopped before the second fragment"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    assert_eq!(
        resolved_hash(root.path(), handle, key).await,
        mapped.hash,
        "the stopped put leaves the key with the mapping it had"
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        put_file_under(
            globals_with_token(root.path(), 0),
            handle,
            file_under(1, &later, key),
            callback
        )
        .await,
        0
    );
    assert_eq!(
        resolved_hash(root.path(), handle, key).await,
        put_item_address(&events, 1).hash
    );
    carry_on(root.path(), handle, 4).await;
    crate::revision_graph::support::close_handle(handle).await;
}

/// A put of a file of several fragments under a key, on a handle with a remote, stopped after it
/// stored its first fragment, uploads that fragment and sends the remote no mapping of the key, and
/// the key keeps the mapping it had there and locally. A later put of the file maps the key to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_put_file_resolved_stopped_between_its_fragments_sends_no_mapping() {
    let root = TempDir::new("lore-check-sweep-storage-remote-put-file-res-between-");
    crate::call::new_local_repository(root.path()).await;
    let peer = std::sync::Arc::new(HoldingFirstPut::new());
    let scheme =
        lore_transport::test_util::held_protocol::register_scheme(std::sync::Arc::new(Serving {
            storage: Some(peer.clone()),
            ..Serving::default()
        }));
    let handle = open_handle_on_remote(root.path(), &format!("{scheme}://remote.invalid")).await;
    let files = TempDir::new("lore-check-sweep-storage-remote-put-file-res-between-items-");
    let key = keys()[0];
    let (earlier, later) = (item_path(files.path(), 1), item_path(files.path(), 2));
    std::fs::write(earlier.as_str(), fragmented_content(ITEMS + 4)).expect("write a file");
    let later_content = fragmented_content(ITEMS + 5);
    std::fs::write(later.as_str(), &later_content).expect("write a file");
    let online = |token| LoreGlobalArgs {
        offline: 0,
        ..globals_with_token(root.path(), token)
    };
    let remote_item = |path| lore::storage::put_file_resolved::LoreStoragePutFileResolvedItem {
        remote_write: 1,
        ..file_under(1, path, key)
    };

    let (events, callback) = recording_callback();
    assert_eq!(
        put_file_under(online(0), handle, remote_item(&earlier), callback).await,
        0
    );
    let mapped = put_item_address(&events, 1);
    assert_eq!(peer.mappings(), [(key, mapped.hash)]);

    let (codes, stopped_at) = stopped_at_check(4, |token, callback| {
        put_file_under(online(token), handle, remote_item(&later), callback)
    })
    .await;
    assert_eq!(
        stopped_at,
        (STORE_LOOP.into(), LOOP_HEAD),
        "stopped before the second fragment"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    assert!(
        peer.peer
            .held(&fragment_address(&later_content, 0))
            .is_some(),
        "the stopped put uploads the fragment it stored"
    );
    assert_eq!(
        peer.mappings(),
        [(key, mapped.hash)],
        "the stopped put sends the remote no mapping"
    );
    assert_eq!(resolved_hash(root.path(), handle, key).await, mapped.hash);

    let (events, callback) = recording_callback();
    assert_eq!(
        put_file_under(online(0), handle, remote_item(&later), callback).await,
        0
    );
    let remapped = put_item_address(&events, 1);
    assert_eq!(peer.mappings().last(), Some(&(key, remapped.hash)));
    assert_eq!(resolved_hash(root.path(), handle, key).await, remapped.hash);
    crate::revision_graph::support::close_handle(handle).await;
}

/// A put of a file of several fragments stopped once its first fragment has its budget, before the
/// fragment is stored, stores none of its fragments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_file_stopped_after_its_first_fragment_budget_stores_no_fragment() {
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-budget-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-budget-items-");
    let content = fragmented_content(ITEMS + 6);
    let path = item_path(files.path(), 1);
    std::fs::write(path.as_str(), &content).expect("write the file");

    let (codes, stopped_at) = stopped_at_check(3, |token, callback| {
        put_one_file(root.path(), handle, &path, token, callback)
    })
    .await;
    assert_eq!(
        stopped_at,
        (STORE_LOOP.into(), AFTER_BUDGET),
        "stopped once the first fragment has its budget"
    );
    assert_eq!(codes, [(1, Cancelled.ffi_code())]);
    for index in 0..FRAGMENTS {
        assert_eq!(
            get_code(root.path(), handle, fragment_address(&content, index)).await,
            lore_base::error::AddressNotFound::FFI_CODE,
            "fragment {index} is not stored"
        );
    }
    carry_on(root.path(), handle, 3).await;
    crate::revision_graph::support::close_handle(handle).await;
}
