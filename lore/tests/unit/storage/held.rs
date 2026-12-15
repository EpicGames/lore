// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A storage handle whose store holds the buffer of one item's read past its answer, as an I/O
//! operation holds a dropped read's, or holds one item's local put open, and the checks a call
//! over it must pass.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use lore::interface::LoreEventCallback;
use lore::storage::handle;
use lore::storage::handle::LoreStore;
use lore::storage::store::BoundFlags;
use lore::storage::store::StoreInternal;
use lore_base::types::Address;
use lore_revision::event::LoreBytesMut;
use lore_revision::event::LoreEvent;
use lore_revision::store::composite::CompositeStoreBuilder;
use lore_storage::CallerBuffer;
use lore_storage::ImmutableStore;
use lore_storage::test_util::HeldAnswer;
use lore_storage::test_util::HeldPut;
use lore_storage::test_util::HoldingStore;
use tokio::sync::mpsc::UnboundedReceiver;

/// What the holder writes into the buffer it holds before letting it go.
pub(super) const HELD_FILL: u8 = 0x77;

/// The time a wait that should end is given before the test fails.
const PATIENCE: Duration = Duration::from_secs(5);

/// `buffer` as an item's `data_out`.
pub(super) fn data_out(buffer: &mut [u8]) -> LoreBytesMut {
    LoreBytesMut {
        ptr: buffer.as_mut_ptr().cast(),
        len: buffer.len(),
    }
}

/// A handle over `bare`'s stores whose immutable side holds the buffer of every read into a
/// caller's buffer of `held`, sending it to the receiver, and answers that it placed the payload.
pub(super) fn holding_handle(
    bare: &StoreInternal,
    held: Address,
) -> (LoreStore, UnboundedReceiver<CallerBuffer>) {
    let (immutable, holds) = HoldingStore::wrap(bare.immutable.clone(), held, HeldAnswer::Placed);
    (handle_over(bare, immutable), holds.buffers)
}

/// A handle over a composite store whose durable store is `durable` and whose local store is
/// `local`'s, holding every put of `held` open and sending it to the receiver.
pub(super) fn holding_composite_handle(
    local: &StoreInternal,
    durable: Arc<dyn ImmutableStore>,
    held: Address,
) -> (LoreStore, UnboundedReceiver<HeldPut>) {
    let (holding, holds) = HoldingStore::wrap(local.immutable.clone(), held, HeldAnswer::Placed);
    let composite = CompositeStoreBuilder::default()
        .with_durable("durable".to_string(), durable)
        .expect("one durable store")
        .with_local("local".to_string(), holding)
        .expect("one local store")
        .build()
        .expect("the composite store builds");
    (handle_over(local, Arc::new(composite)), holds.puts)
}

/// A handle over `immutable` and `bare`'s mutable store.
fn handle_over(bare: &StoreInternal, immutable: Arc<dyn ImmutableStore>) -> LoreStore {
    let store = StoreInternal::new(
        bare.identity.clone(),
        immutable,
        bare.mutable.clone(),
        None,
        BoundFlags::default(),
        false,
        lore_storage::local::store_lock::StoreHold::default(),
    );
    handle::register(Arc::new(store))
}

/// A callback sending the id and error code of each get, put or copy item as it completes.
pub(super) fn item_completions() -> (LoreEventCallback, UnboundedReceiver<(u64, i32)>) {
    let (sender, completions) = tokio::sync::mpsc::unbounded_channel();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        let completed = match event {
            LoreEvent::StorageGetItemComplete(data) => (data.id, data.error.error_code),
            LoreEvent::StoragePutItemComplete(data) => (data.id, data.error.error_code),
            LoreEvent::StorageCopyItemComplete(data) => (data.id, data.error.error_code),
            _ => return,
        };
        let _ = sender.send(completed);
    }));
    (callback, completions)
}

/// Run `call`, whose `items` items are numbered from 1, whose item 1 has an operation held by the
/// store, which `holds` gives, and whose other items fail, and check that every item is reported
/// as it ended and that the call completes only once `let_go` has let the held operation go.
/// Returns the call's status and each item's id and code, by id.
pub(super) async fn assert_completes_once_let_go<H>(
    call: impl Future<Output = i32> + Send + 'static,
    mut holds: UnboundedReceiver<H>,
    mut completions: UnboundedReceiver<(u64, i32)>,
    items: u64,
    let_go: impl FnOnce(H),
) -> (i32, Vec<(u64, i32)>) {
    let mut call = lore_base::lore_spawn!(call);
    let held = tokio::time::timeout(PATIENCE, holds.recv())
        .await
        .expect("the store is asked for item 1")
        .expect("the store holds item 1's operation");
    let mut ended = Vec::new();
    for _ in 0..items {
        ended.push(
            tokio::time::timeout(PATIENCE, completions.recv())
                .await
                .expect("each item completes")
                .expect("the call reports each item"),
        );
    }
    ended.sort_unstable();
    assert_eq!(ended[0], (1, 0), "item 1 is answered");
    for (expected, (id, code)) in (2..).zip(&ended[1..]) {
        assert_eq!(*id, expected);
        assert_ne!(*code, 0, "item {id} fails");
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut call)
            .await
            .is_err(),
        "the call completed while the store held an operation of it"
    );
    let_go(held);
    let status = tokio::time::timeout(PATIENCE, call)
        .await
        .expect("the call completes once the store lets go")
        .expect("the call's task finishes");
    (status, ended)
}

/// Writes [`HELD_FILL`] into the buffer the store holds, and lets it go.
pub(super) fn fill_and_let_go(mut held: CallerBuffer) {
    held.as_mut_slice().fill(HELD_FILL);
}
