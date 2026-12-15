// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_mutable_list` — list a partition's mutable key-value pairs of a given type.
//!
//! Listing acts on the handle's local mutable store only; a remote-targeted call
//! (`globals.remote`, or a remote-bound handle) is rejected with `INVALID_ARGUMENTS`. Each found
//! pair is emitted as a `MUTABLE_LIST_ENTRY` event `{id, key, value}`, followed by one terminal
//! `MUTABLE_LIST_ITEM_COMPLETE` event `{id, error}` for the item. A default/zero partition
//! lists across every partition the caller can access.

use std::sync::Arc;

use futures::StreamExt;
use lore_base::error::InvalidArguments;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::store::event::LoreStorageMutableListEntryEventData;
use lore_revision::store::event::LoreStorageMutableListItemCompleteEventData;
use lore_storage::ReadConsistency;
use lore_storage::StorageError;
use lore_storage::StoreError;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::call::storage_call;
use crate::storage::handle::LoreStore;
use crate::storage::store::StoreInternal;
use crate::storage::unstarted_item;

/// One `mutable_list` item — the `(partition, key_type)` to list.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreStorageMutableListItem {
    /// Caller-chosen id echoed back on every entry and the terminal event
    pub id: u64,
    /// Partition (repository) to list; the zero/default partition lists every accessible partition
    pub partition: Partition,
    /// Kind of value to list
    pub key_type: KeyType,
}

/// Arguments for `lore_storage_mutable_list`.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(mutable_list_local)]
pub struct LoreStorageMutableListArgs {
    /// Open storage handle
    pub handle: LoreStore,
    /// Listings to perform; each runs independently and emits its own entries and terminal event
    pub items: LoreArray<LoreStorageMutableListItem>,
}

/// List one or more partitions' mutable key-value pairs.
pub fn mutable_list(
    globals: LoreGlobalArgs,
    args: LoreStorageMutableListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, mutable_list_local)
}

async fn mutable_list_local(
    globals: LoreGlobalArgs,
    args: LoreStorageMutableListArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    let per_call = crate::storage::store::PerCallFlags::from_globals(&globals);
    armed(storage_call(
        globals,
        callback,
        handle,
        args,
        mutable_list,
        async move |store, args| {
            let items = args.items.as_slice();
            if items.is_empty() {
                return Ok::<(), StorageError>(());
            }
            let effective = store.effective_flags(per_call)?;
            // Listing has no remote wire protocol, so a remote-targeted list is rejected up front
            // rather than attempting a per-item remote call.
            if effective.no_local {
                return Err(StorageError::from(InvalidArguments {
                    reason: "mutable_list is only supported on the local store".into(),
                }));
            }
            crate::storage::fan_out_items!(
                items,
                "mutable_list",
                |item| {
                    let store = store.clone();
                    async move { list_item(store, &item).await }
                },
                unstarted = |item| emit_complete(item, Err(unstarted_item())),
            )
        },
    ))
    .await
}

/// List one item's local mutable key-value pairs. Entries are emitted as they arrive, then a
/// single terminal event closes the item. Remote listing is rejected before reaching here.
async fn list_item(
    store: Arc<StoreInternal>,
    item: &LoreStorageMutableListItem,
) -> Result<(), StorageError> {
    let listed: Result<(), StoreError> = async {
        let mut stream = store
            .mutable
            .clone()
            .list(item.partition, item.key_type, ReadConsistency::Strong)
            .await?;
        loop {
            let Some(pair) = stream.next().await else {
                return Ok(());
            };
            let (key, value) = pair?;
            emit_entry(item, key, value);
        }
    }
    .await;
    emit_complete(item, listed.forward("listing mutable keys"))
}

fn emit_entry(item: &LoreStorageMutableListItem, key: Hash, value: Hash) {
    LoreEvent::StorageMutableListEntry(LoreStorageMutableListEntryEventData {
        id: item.id,
        key,
        value,
    })
    .send();
}

/// Emit the item's terminal event and return the outcome that was sent.
fn emit_complete(
    item: &LoreStorageMutableListItem,
    result: Result<(), StorageError>,
) -> Result<(), StorageError> {
    LoreEvent::StorageMutableListItemComplete(LoreStorageMutableListItemCompleteEventData {
        id: item.id,
        error: LoreErrorDetail::from_result(&result),
    })
    .send();
    result
}
