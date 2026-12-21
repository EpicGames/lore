// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Contents of several leaves put on in-memory stores, and gets of them into files through storage
//! handles.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use lore::storage::get_file::LoreStorageGetFileArgs;
use lore::storage::get_file::LoreStorageGetFileItem;
use lore::storage::get_file::get_file;
use lore::storage::handle;
use lore::storage::handle::LoreStore;
use lore::storage::put::LoreStoragePutArgs;
use lore::storage::put::LoreStoragePutItem;
use lore::storage::put::put;
use lore::storage::store::BoundFlags;
use lore::storage::store::StoreInternal;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_revision::event::LoreBytes;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_storage::ImmutableStore;
use lore_storage::StoreError;
use lore_storage::errors::Disconnected;
use lore_storage::local::store_lock::StoreHold;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;

/// The leaves of each content here, each [`LEAF`] bytes: one leaf more than a get must write to
/// resume.
pub(crate) const LEAVES: usize = lore_storage::options::RESUME_WRITE_MIN_LEN / LEAF + 1;

/// The size each content here is chunked to, the most a fragment holds. The content is larger than
/// one fragment holds, so a put stores a fragment list.
pub(crate) const LEAF: usize = lore_base::types::FRAGMENT_SIZE_THRESHOLD;

/// The partition each content here is put in and got from.
pub(crate) fn partition() -> Partition {
    Partition::from([0xD4; 16])
}

/// The context of each content here and of its leaves.
pub(crate) fn context() -> Context {
    Context::from([0xD4; 16])
}

/// Content of [`LEAVES`] leaves, leaf `index` made with `seeds[index]`: the index and the seed,
/// then a fill. Returns the content and the addresses of its leaves in content order.
pub(crate) fn seeded_content(seeds: &[u8; LEAVES]) -> (Vec<u8>, Vec<Address>) {
    let mut content = Vec::with_capacity(LEAVES * LEAF);
    for (index, seed) in seeds.iter().enumerate() {
        let start = content.len();
        content.resize(start + LEAF, seed.wrapping_add(0x5A));
        content[start..start + 8].copy_from_slice(&(index as u64).to_le_bytes());
        content[start + 8] = *seed;
    }
    let leaves = content
        .chunks(LEAF)
        .map(|leaf| Address {
            hash: lore_storage::hash_slice(leaf),
            context: context(),
        })
        .collect();
    (content, leaves)
}

/// Puts `content` through a handle over `bare`, chunked to [`LEAF`] bytes, returning its address.
pub(crate) async fn put_content(bare: &Arc<StoreInternal>, content: &[u8]) -> Address {
    let handle = handle::register(bare.clone());
    let stored = Arc::new(Mutex::new(Vec::new()));
    let sink = stored.clone();
    let status = put(
        LoreGlobalArgs::default(),
        LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStoragePutItem {
                id: 1,
                partition: partition(),
                context: context(),
                data: LoreBytes {
                    ptr: content.as_ptr().cast(),
                    len: content.len(),
                },
                remote_write: 0,
                local_cache: 0,
                remote_query: 0,
                fixed_size_chunk: LEAF as u64,
            }]),
        },
        Some(Box::new(move |event| {
            if let lore_revision::event::LoreEvent::StoragePutItemComplete(data) = event {
                sink.lock().unwrap().push(data.address);
            }
        })),
    )
    .await;
    handle::unregister(handle);
    assert_eq!(status, 0, "the put succeeds");
    let stored = stored.lock().unwrap();
    stored[0]
}

/// A handle over `bare` whose store fails every load of `failing`, with the address of every load
/// it forwards kept in the returned list.
pub(crate) fn hooked_handle(
    bare: &StoreInternal,
    failing: Option<Address>,
) -> (LoreStore, Arc<Mutex<Vec<Address>>>) {
    let loads = Arc::new(Mutex::new(Vec::new()));
    let kept = loads.clone();
    let immutable: Arc<dyn ImmutableStore> =
        HookedImmutableStore::wrap(bare.immutable.clone(), move |call, _partition, address| {
            if call != ImmutableCall::Get {
                return Ok(());
            }
            if Some(address) == failing {
                return Err(StoreError::from(Disconnected));
            }
            kept.lock().unwrap().push(address);
            Ok(())
        });
    let store = StoreInternal::new(
        bare.identity.clone(),
        immutable,
        bare.mutable.clone(),
        None,
        BoundFlags::default(),
        false,
        StoreHold::default(),
    );
    (handle::register(Arc::new(store)), loads)
}

/// The indices of the `leaves` loaded to be written, in order and once each. The walk of the list
/// loads its first leaf once to learn that the list holds leaves, so that leaf counts only from
/// its second load.
pub(crate) fn leaves_loaded(loads: &Mutex<Vec<Address>>, leaves: &[Address]) -> Vec<usize> {
    let loads = loads.lock().unwrap();
    (0..leaves.len())
        .filter(|index| {
            let count = loads.iter().filter(|load| **load == leaves[*index]).count();
            count > usize::from(*index == 0)
        })
        .collect()
}

/// Gets `address` into `target` through `handle`, returning the call's status.
pub(crate) async fn get_into(handle: LoreStore, address: Address, target: &Path) -> i32 {
    let status = get_range_into(handle, address, 0, target, 0, None).await;
    handle::unregister(handle);
    status
}

/// The get of the first `length` bytes of `address` into `target` through `handle`, `0` meaning
/// the whole content, carrying `token` and reporting to `callback`.
pub(crate) fn get_range_into(
    handle: LoreStore,
    address: Address,
    length: usize,
    target: &Path,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    get_file(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreStorageGetFileArgs {
            handle,
            items: LoreArray::from_vec(vec![LoreStorageGetFileItem {
                id: 1,
                partition: partition(),
                address,
                path: LoreString::from(target.to_string_lossy().as_ref()),
                length: length as u64,
                ..Default::default()
            }]),
        },
        callback,
    )
}
