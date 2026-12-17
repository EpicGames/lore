// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_info` — fetch the loaded revision's record-level
//! metadata: parent revision signatures plus the creation timestamp, author
//! identity, and metadata key count from the revision's Metadata fragment.
//! Revision-scoped; it takes no node id.

use lore_base::cancellation::check_cancelled;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeInfoEventData;
use lore_revision::interface::LoreString;
use lore_revision::metadata::CREATED_BY;
use lore_revision::metadata::Metadata;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;

/// Arguments for `lore_revision_tree_info`.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(info_impl)]
pub struct LoreRevisionTreeInfoArgs {
    /// Per-call correlation id echoed back in events
    pub id: u64,
    /// Loaded revision-tree handle whose revision metadata is fetched
    pub handle: LoreRevisionTree,
}

#[error_set]
enum InfoError {
    InvalidArguments,
    Cancelled,
}

/// Emit the id-carrying terminal for a failed `info`: zeroed fields plus the
/// populated `error_code`.
fn emit_info_error(id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeInfo(LoreRevisionTreeInfoEventData {
        id,
        error_code,
        ..Default::default()
    })
    .send();
}

/// Report the call `id` stopped by a cancel, on its terminal, and make its error.
fn cancelled(id: u64) -> InfoError {
    emit_info_error(id, LoreErrorCode::Cancelled);
    InfoError::from(Cancelled)
}

/// Fetch the loaded revision's record-level metadata.
///
/// On success the caller receives `LORE_EVENT_REVISION_TREE_INFO` carrying the
/// `(repository, revision)` the handle represents, the parent revision
/// signatures, and — from the revision's Metadata fragment — the creation
/// timestamp, author identity, and metadata key count, with
/// `error_code = NONE`, before `Complete {status: 0}`. A revision with no
/// Metadata fragment reports zeroed metadata fields (not an error); a
/// present-but-unreadable fragment reports the read's own `error_code` and
/// completes with `INTERNAL`. The verb materializes no bytes to disk.
///
/// A cancel stops the call while it waits for the handle, as a commit holds the handle alone, and
/// right before it reads the revision's Metadata fragment. Stopped there, it reports `CANCELLED` on
/// its terminal and fails with `Cancelled`. Once that read has started, the call runs to its end
/// and reports its own status.
pub fn info(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, info_impl)
}

async fn info_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeInfoArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        info,
        |args: &LoreRevisionTreeInfoArgs| {
            emit_info_error(args.id, LoreErrorCode::InvalidArguments);
        },
        async move |internal, args: LoreRevisionTreeInfoArgs| {
            let id = args.id;

            let Ok(access) = unless_cancelled(internal.access_shared()).await else {
                return Err(cancelled(id));
            };
            let state = access.state();

            let metadata_hash = state.metadata_hash();
            let metadata = if metadata_hash.is_zero() {
                Metadata::default()
            } else {
                if check_cancelled().is_err() {
                    return Err(cancelled(id));
                }
                match Metadata::deserialize(internal.repository_context.clone(), metadata_hash)
                    .await
                {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        emit_info_error(id, LoreErrorCode::from_ffi_code(error.ffi_code()));
                        return Err(InfoError::internal_with_context(
                            error,
                            "Metadata::deserialize",
                        ));
                    }
                }
            };

            let creation_timestamp = metadata.get_timestamp().unwrap_or_default() as i64;
            let author_identity = metadata
                .get_string(CREATED_BY)
                .map_or_default(LoreString::from);
            let mut metadata_key_count = 0u32;
            metadata.walk(|_, _, _| metadata_key_count += 1);

            LoreEvent::RevisionTreeInfo(LoreRevisionTreeInfoEventData {
                id,
                repository: internal.repository,
                revision: state.revision(),
                parent: state.parents(),
                creation_timestamp,
                author_identity,
                metadata_key_count,
                error_code: LoreErrorCode::None,
            })
            .send();
            Ok(())
        },
    ))
    .await
}
