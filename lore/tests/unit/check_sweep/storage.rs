// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops each storage batch call before each of its items.
//!
//! A batch call checks before it spawns each item and again as each item's task first runs, so the
//! sweep stops it at each count of its checks. Stopped there, the call reports the items it started
//! with their own results and the others as cancelled, one terminal event each, then `COMPLETE`
//! with the cancelled status and `END`. After each stop a put, a get and a flush on the same handle
//! succeed.

use std::path::Path;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore::storage::handle::LoreStore;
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
/// one its call did not start, reports the item's local leg failed and its remote leg skipped.
fn assert_unstarted_obliterate_legs(event: &LoreEvent) {
    if let LoreEvent::StorageObliterateItemComplete(data) = event
        && data.error.error_code == Cancelled.ffi_code()
    {
        assert_eq!(
            (
                data.local_success,
                data.local_skipped,
                data.remote_success,
                data.remote_skipped
            ),
            (0, 0, 0, 1),
            "an unstarted obliterate item reports its local leg failed and its remote leg skipped"
        );
    }
}

/// The id and code of each item's terminal event in `events`, by id, asserting that each item has
/// one, that every one comes before `COMPLETE`, and that each unstarted obliterate item reports its
/// legs as [`assert_unstarted_obliterate_legs`] checks.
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
    events.iter().for_each(assert_unstarted_obliterate_legs);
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
    let events = events.lock().unwrap();
    (1..=contents.len() as u64)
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

/// Writes each of [`CONTENTS`] to the file of its item under `root`.
fn write_item_files(root: &Path) {
    for (id, content) in (1..).zip(CONTENTS) {
        std::fs::write(item_path(root, id).as_str(), content).expect("write an item's file");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_file_before_each_of_its_items() {
    use lore::storage::put_file::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-items-");
    write_item_files(files.path());
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..=ITEMS)
                .map(|id| LoreStoragePutFileItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    path: item_path(files.path(), id),
                    ..Default::default()
                })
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
        checks: spawned_checks("lore/src/storage/put_file.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_put_file_resolved_before_each_of_its_items() {
    use lore::storage::put_file_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-put-file-res-").await;
    let files = TempDir::new("lore-check-sweep-storage-put-file-res-items-");
    write_item_files(files.path());
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(keys())
                .map(|(id, key)| LoreStoragePutFileResolvedItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    key,
                    path: item_path(files.path(), id),
                    ..Default::default()
                })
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
        checks: spawned_checks("lore/src/storage/put_file_resolved.rs"),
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
async fn the_sweep_stops_a_get_file_before_each_of_its_items() {
    use lore::storage::get_file::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-file-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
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
        checks: spawned_checks("lore/src/storage/get_file.rs"),
    };
    sweep_batch(root.path(), handle, swept).await;
    crate::revision_graph::support::close_handle(handle).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_get_file_resolved_before_each_of_its_items() {
    use lore::storage::get_file_resolved::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-get-file-res-").await;
    stored_under_keys(root.path(), handle).await;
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
        checks: spawned_checks("lore/src/storage/get_file_resolved.rs"),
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

/// An address obliterated already is obliterated again with success, so every run succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_obliterate_before_each_of_its_items() {
    use lore::storage::obliterate::*;
    let (root, handle) = handle_on_an_instance("lore-check-sweep-storage-obliterate-").await;
    let addresses = stored(root.path(), handle, &CONTENTS).await;
    let swept = SweptBatch {
        call: |token, callback| {
            let items = (1..)
                .zip(&addresses)
                .map(|(id, address)| LoreStorageObliterateItem {
                    id,
                    partition: Partition::from(PARTITION_BYTES),
                    address: *address,
                })
                .collect();
            obliterate(
                globals_with_token(root.path(), token),
                LoreStorageObliterateArgs {
                    handle,
                    items: LoreArray::from_vec(items),
                },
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
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = call(token, callback).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(item_terminal)
        .collect()
}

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

/// An admin server that answers its first obliterate with `RESOURCE_EXHAUSTED` and every later one
/// with success, counting the obliterates it answers.
struct ThrottlingAdmin {
    answered: std::sync::Arc<std::sync::atomic::AtomicUsize>,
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
        _: tonic::Request<lore_proto::ObliterateRequest>,
    ) -> Result<tonic::Response<lore_proto::ObliterateResponse>, tonic::Status> {
        match self
            .answered
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        {
            0 => Err(tonic::Status::resource_exhausted("slow down")),
            _ => Ok(tonic::Response::new(lore_proto::ObliterateResponse {})),
        }
    }
}

/// A remote whose server advertises no authentication and serves only the storage and the admin
/// service it is given, refusing the others as disconnected.
#[derive(Default)]
struct Serving {
    storage: Option<std::sync::Arc<dyn lore_transport::Storage>>,
    admin: Option<std::sync::Arc<dyn lore_transport::Admin>>,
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
        Err(lore_base::error::Disconnected.into())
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
/// test, under a scheme of its own, and the server's count of answered obliterates.
async fn throttling_admin_remote() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let answered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = lore_proto::AdminServiceServer::new(ThrottlingAdmin {
        answered: answered.clone(),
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
    (format!("{scheme}://remote.invalid"), answered)
}

/// The remote leg of an obliterate item takes no cancel: stopped at its second check or wait, after
/// the one before its item, while the remote asked it to slow down, the item sends its obliterate
/// again and succeeds on the remote, and the call, which had started its one item, reports its own
/// status.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_obliterate_item_waiting_to_send_again_to_the_remote_runs_to_its_end_at_a_cancel() {
    use lore::storage::obliterate::*;
    let root = TempDir::new("lore-check-sweep-storage-obliterate-remote-");
    crate::call::new_local_repository(root.path()).await;
    let (url, answered) = throttling_admin_remote().await;
    let handle = open_handle_on_remote(root.path(), &url).await;

    let call = |token: u32, callback: LoreEventCallback| {
        obliterate(
            LoreGlobalArgs {
                offline: 0,
                ..globals_with_token(root.path(), token)
            },
            LoreStorageObliterateArgs {
                handle,
                items: LoreArray::from_vec(vec![LoreStorageObliterateItem {
                    id: 1,
                    partition: Partition::from(PARTITION_BYTES),
                    address: Address {
                        hash: lore_storage::hash_slice(b"obliterated on the remote"),
                        context: Context::default(),
                    },
                }]),
            },
            callback,
        )
    };
    let legs = |events: &Recorded| {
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
    };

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
    assert_eq!(status, 0, "the call started its every item");
    assert_completed_once(&events, 0);
    assert_eq!(
        legs(&events),
        (0, 1, 1),
        "the remote obliterates the address"
    );
    assert_eq!(
        answered.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the item sends its obliterate again"
    );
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
/// first put it receives until the test lets it go, and says when it holds it.
struct HoldingFirstPut {
    peer: std::sync::Arc<lore_transport::test_util::MemoryPeer>,
    holding: std::sync::atomic::AtomicBool,
    held: tokio::sync::Notify,
    released: tokio::sync::Semaphore,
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
        peer: lore_transport::test_util::MemoryPeer::new(),
        holding: std::sync::atomic::AtomicBool::new(true),
        held: tokio::sync::Notify::new(),
        released: tokio::sync::Semaphore::new(0),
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
    let (following, following_events) = spawn_remote_put(root.path(), handle, content, 0);
    let address = Address {
        hash: lore_storage::hash_slice(content),
        context: Context::default(),
    };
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
async fn open_handle_on_remote(root: &Path, url: &str) -> LoreStore {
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
