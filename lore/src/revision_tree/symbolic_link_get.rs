// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `lore_revision_tree_symbolic_link_get` — read a batch of symbolic link nodes' stored target
//! text and what each resolves to in the tree the handle reads. Read-only: one entry that can't
//! be answered fails only itself.

use std::sync::Arc;

use lore_base::error::SlowDown;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeSymbolicLinkGetCompleteEventData;
use lore_revision::event::revision_tree::LoreSymbolicLinkResolution;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_revision::util::symlink::LinkResolution;
use lore_revision::util::symlink::MAX_SYMLINK_TEXT_BYTES;
use lore_revision::util::symlink::resolve_in_tree;

use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;

/// One symbolic link node to read.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreRevisionTreeSymbolicLinkGetEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's `SYMBOLIC_LINK_GET_COMPLETE`
    pub entry_id: u64,
    /// Symbolic link node to read
    pub node_id: NodeID,
}

/// Arguments for `lore_revision_tree_symbolic_link_get`.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(symbolic_link_get_impl)]
pub struct LoreRevisionTreeSymbolicLinkGetArgs {
    /// Caller-chosen id echoed back as `batch_id` on `BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to read
    pub handle: LoreRevisionTree,
    /// Nodes to read; each emits its own `SYMBOLIC_LINK_GET_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeSymbolicLinkGetEntry>,
}

fn emit_get_complete(
    entry_id: u64,
    node_id: NodeID,
    target: &str,
    resolution: LoreSymbolicLinkResolution,
    error_code: LoreErrorCode,
) {
    LoreEvent::RevisionTreeSymbolicLinkGetComplete(
        LoreRevisionTreeSymbolicLinkGetCompleteEventData {
            entry_id,
            node_id,
            target: LoreString::from(target),
            resolution,
            error_code,
        },
    )
    .send();
}

fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

#[error_set]
enum GetError {
    SlowDown,
}

fn resolution_of(resolution: LinkResolution) -> LoreSymbolicLinkResolution {
    match resolution {
        LinkResolution::File => LoreSymbolicLinkResolution::File,
        LinkResolution::Directory => LoreSymbolicLinkResolution::Directory,
        LinkResolution::Broken => LoreSymbolicLinkResolution::Broken,
        LinkResolution::Invalid => LoreSymbolicLinkResolution::Invalid,
    }
}

async fn get_batch(
    internal: Arc<RevisionTreeInternal>,
    args: LoreRevisionTreeSymbolicLinkGetArgs,
) -> Result<(), GetError> {
    let context = internal.repository_context.clone();
    let claim = internal.claim_shared().await;
    let state: &Arc<State> = claim.state();
    for entry in args.entries.as_slice() {
        let entry_id = entry.entry_id;
        let node = match state.node(context.clone(), entry.node_id).await {
            Ok(node) => node,
            Err(error) => {
                emit_get_complete(
                    entry_id,
                    entry.node_id,
                    "",
                    LoreSymbolicLinkResolution::File,
                    LoreErrorCode::from_ffi_code(error.ffi_code()),
                );
                continue;
            }
        };
        if node.is_discarded() || !node.is_file() || node.mode & NodeFileMode::SYMBOLIC_LINK == 0 {
            emit_get_complete(
                entry_id,
                entry.node_id,
                "",
                LoreSymbolicLinkResolution::File,
                LoreErrorCode::InvalidArguments,
            );
            continue;
        }
        let path: RelativePath = state
            .node_path(context.clone(), entry.node_id)
            .await
            .unwrap_or_default()
            .parse()
            .unwrap_or_default();
        let text = lore_revision::immutable::read(
            context.clone(),
            node.address,
            Some(0..MAX_SYMLINK_TEXT_BYTES + 1),
            lore_revision::immutable::read_options_from_repository(&context),
        )
        .await;
        match text {
            Ok(bytes) if bytes.len() as u64 == node.size => match std::str::from_utf8(&bytes) {
                Ok(text) => {
                    let resolution = resolve_in_tree(state, context.clone(), &path, text)
                        .await
                        .map(resolution_of)
                        .unwrap_or(LoreSymbolicLinkResolution::Unresolved);
                    emit_get_complete(
                        entry_id,
                        entry.node_id,
                        text,
                        resolution,
                        LoreErrorCode::None,
                    );
                }
                Err(_) => emit_get_complete(
                    entry_id,
                    entry.node_id,
                    "",
                    LoreSymbolicLinkResolution::Invalid,
                    LoreErrorCode::None,
                ),
            },
            _ => emit_get_complete(
                entry_id,
                entry.node_id,
                "",
                LoreSymbolicLinkResolution::Invalid,
                LoreErrorCode::None,
            ),
        }
    }
    Ok(())
}

async fn symbolic_link_get_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeSymbolicLinkGetArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    revision_tree_call(
        globals,
        callback,
        handle,
        args,
        symbolic_link_get,
        |args: &LoreRevisionTreeSymbolicLinkGetArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>,
                    args: LoreRevisionTreeSymbolicLinkGetArgs| {
            let call_id = args.batch_id;
            let result = get_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    )
    .await
}

/// Read a batch of symbolic link nodes from a loaded revision tree.
pub fn symbolic_link_get(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeSymbolicLinkGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, symbolic_link_get_impl)
}
