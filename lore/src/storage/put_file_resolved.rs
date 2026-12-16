// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_put_file_resolved` — store a file's contents and publish a mutable key naming
//! them.
//!
//! `lore_storage_put_resolved` taking its content from a path rather than a buffer. Publish
//! ordering, last-writer-wins, `remote_write` and retraction are that operation's semantics; what
//! differs is the source and what it costs to read. A file at or below the fragment threshold is
//! read once into the single fragment it becomes, a larger one chunks straight off disk, so
//! residency follows the fragment rather than the file and the caller holds neither.
//!
//! Per item:
//! - `partition == Partition::default()`, a zero `key`, or an empty `path` → `INVALID_ARGUMENTS`.
//! - a `path` that does not exist or does not name a regular file → `INVALID_ARGUMENTS`, rejected
//!   on the first open rather than after the transient-failure back-off. It is never taken for a
//!   delete: a typo, or a directory whose reported size happens to be zero, would otherwise
//!   retract a live key.
//! - a zero-length file **retracts** `key`, exactly as a zero-length `data` does in
//!   `lore_storage_put_resolved`.
//! - otherwise: `write_resolved_from_file`, and the stored address is reported in
//!   `PUT_ITEM_COMPLETE`.
//! - a cancel before the next fragment of a file larger than one → `CANCELLED`; the fragments
//!   stored stay, no list naming them is stored, and `key` keeps the mapping it had.

use std::path::Path;
use std::sync::Arc;

use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_storage::StorageError;
use lore_storage::options::WriteOptions;
use lore_storage::write::write_resolved_from_file;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::PutItemOutcome;
use crate::storage::call::storage_call;
use crate::storage::handle::LoreStore;
use crate::storage::invalid_item;
use crate::storage::store::StoreInternal;
use crate::storage::unstarted_item;

/// One `put_file_resolved` item — the file to store and the mutable key to publish it under.
#[repr(C)]
#[derive(
    Clone,
    PartialEq,
    Default,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreStoragePutFileResolvedItem {
    /// Caller-chosen id echoed back in `PUT_ITEM_COMPLETE`
    pub id: u64,
    /// Target partition; the zero/default partition rejects with `INVALID_ARGUMENTS`
    pub partition: Partition,
    /// Mutable key to publish the stored hash under; a zero key rejects with `INVALID_ARGUMENTS`
    pub key: Hash,
    /// Dedup tag stored alongside the content hash in the resulting address, and the context a
    /// later `get_file_resolved` must read the key at
    pub context: Context,
    /// Source path; empty, missing, or non-file rejects with `INVALID_ARGUMENTS`. A zero-length
    /// file removes the key's mapping instead of publishing one
    pub path: LoreString,
    /// Also publish the content and the mapping to the remote; ignored when the handle has no
    /// remote or the call is offline/local
    pub remote_write: u8,
    /// Tag the fragments with `PayloadLocalCachePriority` so future remote reads always cache them
    /// locally
    pub local_cache: u8,
    /// Ask the remote whether it already holds each fragment at its exact address before
    /// compressing and uploading it, and upload none it holds. With `local_cache`, a fragment the
    /// remote holds is still compressed for the local copy, and only its upload is spared. Costs a
    /// round trip per fragment the local store does not know as stored remotely. A fragment it
    /// knows under another context the remote holds is copied from there first, and asked about
    /// only if the remote refuses the copy. Takes effect only where `remote_write` does. The field
    /// sits in what was padding, so zero the whole item with `memset`, or give it static storage,
    /// before setting its fields: a non-zero padding byte from a caller built against an older
    /// header turns the query on
    pub remote_query: u8,
    /// Store each hole of the file as a hole in the fragment list rather than reading it, as
    /// `lore_storage_put_file` does. The field sits in what was padding, after `remote_query`, so
    /// zero the whole item before setting its fields, as for `remote_query`
    pub skip_holes: u8,
    /// Leaf fragment size cap for large files; `0` lets the writer choose. Ignored for files under
    /// `FRAGMENT_SIZE_THRESHOLD`
    pub fixed_size_chunk: u64,
}

// Lock the C ABI layout of `LoreStoragePutFileResolvedItem` on a 64-bit target. `remote_query` and
// `skip_holes` sit in the padding after `local_cache`, so a caller built against a header without
// them passes an item of the same size, with `fixed_size_chunk` at the same offset.
const _: () = assert!(std::mem::size_of::<LoreStoragePutFileResolvedItem>() == 104);
const _: () = assert!(std::mem::offset_of!(LoreStoragePutFileResolvedItem, fixed_size_chunk) == 96);
const _: () = assert!(
    std::mem::offset_of!(LoreStoragePutFileResolvedItem, remote_query)
        == std::mem::offset_of!(LoreStoragePutFileResolvedItem, local_cache) + 1
);
const _: () = assert!(
    std::mem::offset_of!(LoreStoragePutFileResolvedItem, skip_holes)
        == std::mem::offset_of!(LoreStoragePutFileResolvedItem, remote_query) + 1
);

impl core::fmt::Debug for LoreStoragePutFileResolvedItem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoreStoragePutFileResolvedItem")
            .field("id", &self.id)
            .field("path", &self.path.as_str())
            .field("remote_write", &self.remote_write)
            .field("remote_query", &self.remote_query)
            .field("local_cache", &self.local_cache)
            .field("skip_holes", &self.skip_holes)
            .field("fixed_size_chunk", &self.fixed_size_chunk)
            .finish()
    }
}

/// Arguments for `lore_storage_put_file_resolved`.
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
#[handler(put_file_resolved_local)]
pub struct LoreStoragePutFileResolvedArgs {
    /// Open storage handle
    pub handle: LoreStore,
    /// Files to store and publish; each runs independently and emits its own `PUT_ITEM_COMPLETE`
    pub items: LoreArray<LoreStoragePutFileResolvedItem>,
}

/// Store one or more files and publish a mutable key naming each.
pub fn put_file_resolved(
    globals: LoreGlobalArgs,
    args: LoreStoragePutFileResolvedArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, put_file_resolved_local)
}

async fn put_file_resolved_local(
    globals: LoreGlobalArgs,
    args: LoreStoragePutFileResolvedArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    let per_call = crate::storage::store::PerCallFlags::from_globals(&globals);
    let stats = globals.stats();
    armed(storage_call(
        globals,
        callback,
        handle,
        args,
        put_file_resolved,
        async move |store, args| {
            let items = args.items.as_slice();
            if items.is_empty() {
                return Ok::<(), StorageError>(());
            }
            let effective = store.effective_flags(per_call)?;
            let mut reuse = crate::storage::store::SessionReuse::default();

            crate::storage::fan_out_items!(
                items,
                "put_file_resolved",
                stats = stats,
                |item| {
                    let session = reuse.session_for(
                        &store,
                        item.partition,
                        item.remote_write != 0 && !effective.no_remote,
                    );
                    let store = store.clone();
                    async move { put_file_resolved_item(store, &item, session).await }
                },
                unstarted = |item| PutItemOutcome::emit(item.id, Err(unstarted_item())),
            )
        },
    ))
    .await
}

async fn put_file_resolved_item(
    store: Arc<StoreInternal>,
    item: &LoreStoragePutFileResolvedItem,
    session: Option<Arc<lore_transport::StorageSession>>,
) -> Result<(), StorageError> {
    PutItemOutcome::emit(
        item.id,
        resolve_put_file_resolved_item(store, item, session).await,
    )
}

async fn resolve_put_file_resolved_item(
    store: Arc<StoreInternal>,
    item: &LoreStoragePutFileResolvedItem,
    remote_session: Option<Arc<lore_transport::StorageSession>>,
) -> Result<PutItemOutcome, StorageError> {
    if item.partition == Partition::default() {
        return Err(invalid_item("item names the default partition"));
    }

    if item.key == Hash::default() {
        return Err(invalid_item("item names the zero key"));
    }

    let path_str = item.path.as_str();
    if path_str.is_empty() {
        return Err(invalid_item("item has an empty path"));
    }
    let mut write_options = WriteOptions::default();
    if item.fixed_size_chunk > 0 {
        write_options = write_options.with_fixed_size_chunk(item.fixed_size_chunk as usize);
    }
    if item.local_cache != 0 {
        write_options = write_options.with_local_cache_priority();
    }
    if item.remote_query != 0 {
        write_options = write_options.with_remote_query();
    }
    if item.skip_holes != 0 {
        write_options = write_options.with_skip_holes();
    }

    write_resolved_from_file(
        store.immutable.clone(),
        store.mutable.clone(),
        item.partition,
        item.key,
        item.context,
        Path::new(path_str),
        write_options,
        remote_session,
        lore_revision::immutable::counted_write_context(),
    )
    .await
    .map(PutItemOutcome::from_write)
}
