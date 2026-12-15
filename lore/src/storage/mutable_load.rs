// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_mutable_load` — read a mutable key's value.
//!
//! Each item targets either the local or the remote mutable store, selected the same way the
//! immutable ops select their backend: the default and `globals.local`/`globals.offline` act on
//! the handle's local mutable store; `globals.remote` (or a remote-bound handle) acts on the
//! remote store over the shared storage session — the same session-based authz the immutable
//! ops use. Each item resolves to one terminal `MUTABLE_LOAD_ITEM_COMPLETE` carrying `{id,
//! value, error}`. A key with no stored value reports `AddressNotFound` from the local store and
//! `NotFound` from the remote, the code each backend raises rather than one normalised for both.

use std::sync::Arc;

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
use lore_revision::store::event::LoreStorageMutableLoadItemCompleteEventData;
use lore_storage::StorageError;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::call::storage_call;
use crate::storage::handle::LoreStore;
use crate::storage::invalid_item;
use crate::storage::store::EffectiveFlags;
use crate::storage::store::StoreInternal;
use crate::storage::unstarted_item;

/// One `mutable_load` item — the `(partition, key, key_type)` to read.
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
pub struct LoreStorageMutableLoadItem {
    /// Caller-chosen id echoed back in `MUTABLE_LOAD_ITEM_COMPLETE`
    pub id: u64,
    /// Partition (repository) to read from; the zero/default partition rejects with `INVALID_ARGUMENTS`
    pub partition: Partition,
    /// Key to read
    pub key: Hash,
    /// Kind of value the key refers to
    pub key_type: KeyType,
}

/// Arguments for `lore_storage_mutable_load`.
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
#[handler(mutable_load_impl)]
pub struct LoreStorageMutableLoadArgs {
    /// Open storage handle
    pub handle: LoreStore,
    /// Keys to read; each runs independently and emits its own `MUTABLE_LOAD_ITEM_COMPLETE`
    pub items: LoreArray<LoreStorageMutableLoadItem>,
}

/// Read one or more mutable key values.
pub fn mutable_load(
    globals: LoreGlobalArgs,
    args: LoreStorageMutableLoadArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, mutable_load_impl)
}

async fn mutable_load_impl(
    globals: LoreGlobalArgs,
    args: LoreStorageMutableLoadArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    let per_call = crate::storage::store::PerCallFlags::from_globals(&globals);
    armed(storage_call(
        globals,
        callback,
        handle,
        args,
        mutable_load,
        async move |store, args| {
            let items = args.items.as_slice();
            if items.is_empty() {
                return Ok::<(), StorageError>(());
            }
            let effective = store.effective_flags(per_call)?;
            if effective.no_local && store.remote.is_none() {
                return Err(StorageError::from(InvalidArguments {
                    reason: "remote mutable_load requires a handle opened with `remote_config`"
                        .into(),
                }));
            }
            let mut reuse = crate::storage::store::SessionReuse::default();

            crate::storage::fan_out_items!(
                items,
                "mutable_load",
                |item| {
                    let session = reuse.session_for(&store, item.partition, effective.no_local);
                    let store = store.clone();
                    async move { load_item(store, &item, effective, session).await }
                },
                unstarted = |item| emit_complete(item, Hash::default(), Err(unstarted_item())),
            )
        },
    ))
    .await
}

/// Resolve one load item against the selected backend. `effective.no_local` routes to the
/// remote mutable store via the handle's session; otherwise the local mutable store answers.
async fn load_item(
    store: Arc<StoreInternal>,
    item: &LoreStorageMutableLoadItem,
    effective: EffectiveFlags,
    session: Option<Arc<lore_transport::StorageSession>>,
) -> Result<(), StorageError> {
    if item.partition == Partition::default() {
        return emit_complete(
            item,
            Hash::default(),
            Err(invalid_item("item names the default partition")),
        );
    }

    if effective.no_local {
        let Some(session) = session else {
            return emit_complete(
                item,
                Hash::default(),
                Err(StorageError::internal(
                    "remote-only load with no session on the handle",
                )),
            );
        };
        match session.mutable_load(&item.key, item.key_type).await {
            Ok(value) => emit_complete(item, value, Ok(())),
            Err(err) => emit_complete(
                item,
                Hash::default(),
                Err(err).forward("loading the mutable key from the remote"),
            ),
        }
    } else {
        match store
            .mutable
            .clone()
            .load(item.partition, item.key, item.key_type)
            .await
        {
            Ok(value) => emit_complete(item, value, Ok(())),
            Err(err) => emit_complete(
                item,
                Hash::default(),
                Err(err).forward("loading the mutable key"),
            ),
        }
    }
}

/// Emit the item's terminal event and return the outcome that was sent.
fn emit_complete(
    item: &LoreStorageMutableLoadItem,
    value: Hash,
    result: Result<(), StorageError>,
) -> Result<(), StorageError> {
    let value = if result.is_ok() {
        value
    } else {
        Hash::default()
    };
    LoreEvent::StorageMutableLoadItemComplete(LoreStorageMutableLoadItemCompleteEventData {
        id: item.id,
        value,
        error: LoreErrorDetail::from_result(&result),
    })
    .send();
    result
}
