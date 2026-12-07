// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A `put` over a composite store completes only once the local store's write of its content has
//! ended: the local cache put, which holds the caller's bytes, and the local record of the copy a
//! put becomes, which holds the payload the put passed on.

use std::sync::Arc;
use std::sync::Mutex;

use lore::interface::LoreGlobalArgs;
use lore::storage::put::LoreStoragePutArgs;
use lore::storage::put::LoreStoragePutItem;
use lore::storage::put::put;
use lore::storage::store::StoreInternal;
use lore::storage::store::in_memory_for_tests;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_revision::event::LoreBytes;
use lore_revision::interface::LoreArray;
use lore_storage::FragmentFlags;
use lore_storage::ImmutableStore;
use lore_storage::test_util::HeldPut;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;

use super::held;

/// What the tests put.
const PAYLOAD: &[u8] = b"content whose local write the store holds";

/// The partition the tests put into.
fn partition() -> Partition {
    Partition::from([0x42; 16])
}

/// Puts a copy of [`PAYLOAD`] into [`partition`] through a composite store over `local`'s store
/// and `durable` whose local store holds its put of the content open, and checks that the item is
/// reported while the put is held, that `check` accepts the held put with the bytes the caller
/// lent, and that the call completes only once the put is let go.
async fn assert_put_completes_once_its_local_write_is_let_go(
    local: &StoreInternal,
    durable: Arc<dyn ImmutableStore>,
    check: impl FnOnce(&HeldPut, &[u8]),
) {
    let lent = PAYLOAD.to_vec();
    let address = Address {
        hash: lore_storage::hash_slice(&lent),
        context: Context::default(),
    };
    let (handle, holds) = held::holding_composite_handle(local, durable, address);
    let items = vec![LoreStoragePutItem {
        id: 1,
        partition: partition(),
        context: Context::default(),
        data: LoreBytes {
            ptr: lent.as_ptr().cast(),
            len: lent.len(),
        },
        remote_write: 0,
        local_cache: 0,
        remote_query: 0,
        fixed_size_chunk: 0,
    }];
    let (callback, completions) = held::item_completions();
    let call = put(
        LoreGlobalArgs::default(),
        LoreStoragePutArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    );
    held::assert_completes_once_let_go(call, holds, completions, 1, |put: HeldPut| {
        check(&put, &lent);
    })
    .await;
    lore::storage::handle::unregister(handle);
}

/// The local store's put after the durable store has taken the content, which holds the caller's
/// bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_completes_once_its_local_cache_put_is_let_go() {
    let local = in_memory_for_tests("put-held-local").await;
    let durable = in_memory_for_tests("put-held-durable").await;
    assert_put_completes_once_its_local_write_is_let_go(
        &local,
        durable.immutable.clone(),
        |put, lent| {
            assert_eq!(
                put.payload.as_ref().map(|bytes| bytes.as_ptr()),
                Some(lent.as_ptr()),
                "the local put holds the caller's bytes"
            );
        },
    )
    .await;
}

/// The local record of the copy a put becomes where the local store holds the content, stored
/// durably, in another partition: the durable store copies it, and is given no put, and the local
/// store records the copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_put_made_as_a_copy_completes_once_its_local_record_is_let_go() {
    let local = in_memory_for_tests("copy-held-local").await;
    let durable = in_memory_for_tests("copy-held-durable").await;
    let elsewhere = Partition::from([0x43; 16]);
    super::put_payload(&durable.immutable, elsewhere, PAYLOAD, 0).await;
    super::put_payload(
        &local.immutable,
        elsewhere,
        PAYLOAD,
        FragmentFlags::PayloadStoredDurable.bits(),
    )
    .await;
    let calls: Arc<Mutex<Vec<ImmutableCall>>> = Arc::default();
    let seen = calls.clone();
    let durable = HookedImmutableStore::wrap(durable.immutable.clone(), move |call, _, _| {
        seen.lock().unwrap().push(call);
        Ok(())
    });
    assert_put_completes_once_its_local_write_is_let_go(&local, durable, |_, _| {}).await;

    let calls = calls.lock().unwrap();
    assert!(
        calls.contains(&ImmutableCall::Copy),
        "the durable store copies"
    );
    assert!(
        !calls.contains(&ImmutableCall::Put),
        "the durable store is given no put"
    );
}
