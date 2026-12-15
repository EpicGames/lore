// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use lore::storage::get::LoreStorageGetArgs;
use lore::storage::get::LoreStorageGetItem;
use lore::storage::get::get;
use lore::storage::store::in_memory_for_tests;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::error::Cancelled;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;

use super::held;

/// A `get` completes only once every buffer its items lent is let go: the store holds item 1's
/// buffer past its answer, as an I/O operation holds a dropped read's, while item 2, which names
/// content never stored, fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_get_completes_once_every_buffer_its_items_lent_is_let_go() {
    let bare = in_memory_for_tests("get-held-buffer").await;
    let partition = Partition::from([0x41; 16]);
    let payload = b"content whose buffer the store holds";
    let address = super::put_payload(&bare.immutable, partition, payload, 0).await;
    let (handle, holds) = held::holding_handle(&bare, address);

    let mut held_buffer = vec![0u8; payload.len()];
    let mut missing_buffer = vec![0u8; 8];
    let items = vec![
        LoreStorageGetItem {
            id: 1,
            partition,
            address,
            data_out: held::data_out(&mut held_buffer),
            ..Default::default()
        },
        LoreStorageGetItem {
            id: 2,
            partition,
            address: Address {
                hash: lore_storage::hash_slice(b"never stored"),
                context: Context::default(),
            },
            data_out: held::data_out(&mut missing_buffer),
            ..Default::default()
        },
    ];
    let (callback, completions) = held::item_completions();
    let call = get(
        LoreGlobalArgs::default(),
        LoreStorageGetArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    );
    held::assert_completes_once_let_go(call, holds, completions, 2, held::fill_and_let_go).await;

    assert!(held_buffer.iter().all(|byte| *byte == held::HELD_FILL));
    lore::storage::handle::unregister(handle);
}

/// What the test writes into every buffer a cancelled `get` lent once the call has sent `COMPLETE`.
const POISON: u8 = 0xd5;

/// A `get` stopped before its second item starts completes only once the read of its first, which
/// holds that item's buffer, lets the buffer go, reports the two items it did not start as
/// cancelled, and writes no buffer it was lent once it has sent `COMPLETE`, at which the callback
/// poisons them all. On a runtime of one thread the items' tasks run in the order they were spawned
/// once the call waits for them, so the call's fifth check, after the three before each item is
/// spawned and the first item's task's, is the second item's task's.
#[tokio::test]
async fn a_cancelled_get_waits_for_the_read_holding_a_lent_buffer_and_writes_none_after_complete() {
    let bare = in_memory_for_tests("get-cancelled-held-buffer").await;
    let partition = Partition::from([0x43; 16]);
    let payload = b"content whose buffer the store holds while the get is cancelled";
    let address = super::put_payload(&bare.immutable, partition, payload, 0).await;
    let (handle, holds) = held::holding_handle(&bare, address);

    let mut buffers = [
        vec![0u8; payload.len()],
        vec![0u8; payload.len()],
        vec![0u8; payload.len()],
    ];
    let lent: Vec<(usize, usize)> = buffers
        .iter_mut()
        .map(|buffer| (buffer.as_mut_ptr() as usize, buffer.len()))
        .collect();
    let items = (1..)
        .zip(buffers.iter_mut())
        .map(|(id, buffer)| LoreStorageGetItem {
            id,
            partition,
            address,
            data_out: held::data_out(buffer),
            ..Default::default()
        })
        .collect();
    let (sender, completions) = tokio::sync::mpsc::unbounded_channel();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| match event {
        LoreEvent::StorageGetItemComplete(data) => {
            let _ = sender.send((data.id, data.error.error_code));
        }
        LoreEvent::Complete(_) => {
            for &(ptr, len) in &lent {
                // SAFETY: the test keeps every buffer alive, and touches none, until the call
                // has returned.
                unsafe { std::ptr::write_bytes(ptr as *mut u8, POISON, len) };
            }
        }
        _ => {}
    }));

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 5);
    let call = get(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreStorageGetArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    );
    let (status, reported) =
        held::assert_completes_once_let_go(call, holds, completions, 3, held::fill_and_let_go)
            .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    assert_eq!(
        reported,
        [(1, 0), (2, Cancelled.ffi_code()), (3, Cancelled.ffi_code())],
        "item 1 is answered, and the others are reported cancelled"
    );
    for buffer in &buffers {
        assert!(
            buffer.iter().all(|byte| *byte == POISON),
            "a buffer was written after COMPLETE"
        );
    }
    lore::storage::handle::unregister(handle);
}
