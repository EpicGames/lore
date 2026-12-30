// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_put_file` — store a file's contents at a content address.
//!
//! Per item:
//! - `partition == Partition::default()` or an empty `path` → `INVALID_ARGUMENTS`.
//! - a `path` that does not exist or does not name a regular file → `INVALID_ARGUMENTS`, rejected
//!   on the first open rather than after the transient-failure back-off.
//! - a zero-length file → zero-hash short-circuit; the file is opened but never read.
//! - otherwise: `write_from_file` produces a single top-level address which lands in
//!   `PUT_ITEM_COMPLETE`.
//! - a cancel before the next fragment of a file larger than one → `CANCELLED`; the fragments
//!   stored stay, and neither a list naming them nor an address is stored.
//!
//! When `item.remote_write != 0` and the handle has a remote configured, the per-item
//! storage session is passed through to `write_from_file` so the local write and the remote
//! upload run within the call's lifecycle and `PUT_ITEM_COMPLETE` only fires after both
//! terminate — same contract as `lore_storage_put`.

use std::path::Path;
use std::sync::Arc;

use lore_base::types::Context;
use lore_base::types::Partition;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_storage::StorageError;
use lore_storage::options::WriteOptions;
use lore_storage::write::write_from_file;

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

/// One `put_file` item — read the file at `path` and store it at
/// `(partition, context)`.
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
pub struct LoreStoragePutFileItem {
    /// Caller-chosen id echoed back in `PUT_ITEM_COMPLETE`
    pub id: u64,
    /// Target partition; the zero/default partition rejects with `INVALID_ARGUMENTS`
    pub partition: Partition,
    /// Dedup tag stored alongside the content hash in the resulting address
    pub context: Context,
    /// Source path; empty, missing, or non-file rejects with `INVALID_ARGUMENTS`; a zero-length
    /// file maps to the zero-hash address
    pub path: LoreString,
    /// Opt into remote upload — honored on the remote path, ignored local-only
    pub remote_write: u8,
    /// Tag the resulting fragment with `PayloadLocalCachePriority` so future remote reads always cache it locally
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
    /// Read only the ranges of the file the file system holds data for, and store each hole between
    /// them as a hole in the fragment list: never read, hashed or stored. A hole is a range holding
    /// no data, never written, or allocated and never written (an unwritten extent), as the file
    /// system's extent map tells on Linux and `SEEK_DATA` on macOS, each with the file synced
    /// first. APFS allocates a hole of under 16 MiB beside data as zeros when it writes that data
    /// out, so such a range is data there. On Windows, on NTFS, everything at or past the
    /// file's valid data length was never written and is a hole, in a file that is sparse or not;
    /// below it, and on any other file system, a hole is a range a sparse file leaves unallocated,
    /// and every allocated range is data. Where the put cannot write the file's data out first, as
    /// for a read-only file or while another handle to it shares no write access, the whole file
    /// is data, with no hole, and so is a file whose data its file system may keep elsewhere until
    /// it is read, as a cloud placeholder, an offline file or one behind a reparse point, and a
    /// file on a file system that can't tell where its holes are, as a tmpfs on macOS can't.
    /// Without this field the file is read whole, and nothing here applies.
    /// Zeros written to the file are data and stored as such: a file with a hole and the same file
    /// with zeros written over it get different addresses, unless the file system itself leaves
    /// those zeros unallocated, as NTFS can for a small write of zeros alone in an allocation unit
    /// of a sparse file: then they are a hole. A file larger than one fragment that has holes gets
    /// a different address than it gets without this; one without holes gets the same.
    /// `lore_storage_get_file` leaves each hole unwritten, a hole of the file it writes. The field
    /// sits in what was padding, after `remote_query`, so zero the whole item before setting its
    /// fields, as for `remote_query`
    pub skip_holes: u8,
    /// Leaf fragment size cap for large files; `0` lets `write_content` choose
    pub fixed_size_chunk: u64,
}

// Lock the C ABI layout of `LoreStoragePutFileItem` on a 64-bit target. `remote_query` and
// `skip_holes` sit in the padding after `local_cache`, so a caller built against a header without
// them passes an item of the same size, with `fixed_size_chunk` at the same offset.
const _: () = assert!(std::mem::size_of::<LoreStoragePutFileItem>() == 72);
const _: () = assert!(std::mem::offset_of!(LoreStoragePutFileItem, fixed_size_chunk) == 64);
const _: () = assert!(
    std::mem::offset_of!(LoreStoragePutFileItem, remote_query)
        == std::mem::offset_of!(LoreStoragePutFileItem, local_cache) + 1
);
const _: () = assert!(
    std::mem::offset_of!(LoreStoragePutFileItem, skip_holes)
        == std::mem::offset_of!(LoreStoragePutFileItem, remote_query) + 1
);

impl core::fmt::Debug for LoreStoragePutFileItem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoreStoragePutFileItem")
            .field("id", &self.id)
            .field("path", &self.path.as_str())
            .field("remote_write", &self.remote_write)
            .field("remote_query", &self.remote_query)
            .field("skip_holes", &self.skip_holes)
            .field("fixed_size_chunk", &self.fixed_size_chunk)
            .finish()
    }
}

/// Arguments for `lore_storage_put_file`.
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
#[handler(put_file_local)]
pub struct LoreStoragePutFileArgs {
    /// Open storage handle
    pub handle: LoreStore,
    /// Files to store; each runs independently and emits its own `PUT_ITEM_COMPLETE`
    pub items: LoreArray<LoreStoragePutFileItem>,
}

/// Read one or more files into the content-addressed store.
pub fn put_file(
    globals: LoreGlobalArgs,
    args: LoreStoragePutFileArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, put_file_local)
}

async fn put_file_local(
    globals: LoreGlobalArgs,
    args: LoreStoragePutFileArgs,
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
        put_file,
        async move |store, args| {
            let items = args.items.as_slice();
            if items.is_empty() {
                return Ok::<(), StorageError>(());
            }
            let effective = store.effective_flags(per_call)?;
            let mut reuse = crate::storage::store::SessionReuse::default();

            crate::storage::fan_out_items!(
                items,
                "put_file",
                stats = stats,
                |item| {
                    let session = reuse.session_for(
                        &store,
                        item.partition,
                        item.remote_write != 0 && !effective.no_remote,
                    );
                    let store = store.clone();
                    async move { put_file_item(store, &item, session).await }
                },
                unstarted = |item| PutItemOutcome::emit(item.id, Err(unstarted_item())),
            )
        },
    ))
    .await
}

async fn put_file_item(
    store: Arc<StoreInternal>,
    item: &LoreStoragePutFileItem,
    session: Option<Arc<lore_transport::StorageSession>>,
) -> Result<(), StorageError> {
    PutItemOutcome::emit(item.id, resolve_put_file_item(store, item, session).await)
}

async fn resolve_put_file_item(
    store: Arc<StoreInternal>,
    item: &LoreStoragePutFileItem,
    remote_session: Option<Arc<lore_transport::StorageSession>>,
) -> Result<PutItemOutcome, StorageError> {
    if item.partition == Partition::default() {
        return Err(invalid_item("item names the default partition"));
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

    write_from_file(
        store.immutable.clone(),
        item.partition,
        &lore_storage::ContentSource::file(Path::new(path_str)),
        item.context,
        write_options,
        remote_session,
        lore_revision::immutable::counted_write_context(),
    )
    .await
    .map(PutItemOutcome::from_write)
}
