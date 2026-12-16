// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_flush` — flush pending writes through the open handle.
//!
//! The immutable store flushes first, then the mutable store, whose values name content the
//! immutable store indexes. In-memory stores satisfy the trait with a no-op implementation, so the
//! same path serves both backends — the in-memory case completes successfully without touching
//! disk.
//!
//! The flush options come from `globals.sync_data` and `globals.fast_flush`, as the close-time
//! flush's do.

use lore_base::cancellation::check_cancelled;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::lore::execution_context;
use lore_storage::StorageError;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::call::storage_call;
use crate::storage::handle::LoreStore;

/// Arguments for `lore_storage_flush`.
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
#[handler(flush_local)]
pub struct LoreStorageFlushArgs {
    /// Open handle whose pending writes to flush
    pub handle: LoreStore,
}

/// Flush pending writes through the handle's stores. Disk-backed stores
/// write as `globals.sync_data` and `globals.fast_flush` ask; in-memory stores
/// no-op.
pub fn flush(
    globals: LoreGlobalArgs,
    args: LoreStorageFlushArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, flush_local)
}

fn flush_local(
    globals: LoreGlobalArgs,
    args: LoreStorageFlushArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    let handle = args.handle;
    armed(storage_call(
        globals,
        callback,
        handle,
        args,
        flush,
        async move |store, _args| {
            let options = execution_context().globals().flush_options();
            check_cancelled()?;
            store
                .immutable
                .clone()
                .flush(options)
                .await
                .forward::<StorageError>("flushing the storage handle's immutable store")?;
            check_cancelled()?;
            store
                .mutable
                .clone()
                .flush(options)
                .await
                .forward::<StorageError>("flushing the storage handle's mutable store")
        },
    ))
}
