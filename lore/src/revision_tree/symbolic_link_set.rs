// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `lore_revision_tree_symbolic_link_set` — create or repoint a batch of symbolic link nodes from
//! target text. Each entry's text is validated at the node's path at the call and stored as the
//! node's content, so the node rides the same fragment path any file content takes.

use std::sync::Arc;

use bytes::Bytes;
use lore_base::error::InvalidArguments;
use lore_base::error::SlowDown;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeSymbolicLinkSetCompleteEventData;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::validate_node_name_for_store;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Content;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_revision::util::symlink::MAX_SYMLINK_TEXT_BYTES;
use lore_revision::util::symlink::is_root_ignore_file_path;
use lore_revision::util::symlink::link_depth;
use lore_revision::util::symlink::validate_link_text;
use lore_storage::hash::hash_string;

use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::call::state_failure;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;

/// One symbolic link to create or repoint.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreRevisionTreeSymbolicLinkSetEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's `SYMBOLIC_LINK_SET_COMPLETE`
    pub entry_id: u64,
    /// Node to repoint; the invalid-node sentinel to create one under `parent_node_id` with
    /// `name` instead
    pub node_id: NodeID,
    /// Parent for a new node; ignored when `node_id` names an existing node
    pub parent_node_id: NodeID,
    /// Name for a new node within its parent; ignored when repointing
    pub name: LoreString,
    /// Target text: relative and `/`-separated, validated at the node's path at the call
    pub target: LoreString,
}

/// Arguments for `lore_revision_tree_symbolic_link_set`.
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
#[handler(symbolic_link_set_impl)]
pub struct LoreRevisionTreeSymbolicLinkSetArgs {
    /// Caller-chosen id echoed back as `batch_id` on `BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Links to create or repoint; each emits its own `SYMBOLIC_LINK_SET_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeSymbolicLinkSetEntry>,
}

#[error_set]
enum SetError {
    InvalidArguments,
    SlowDown,
}

impl SetError {
    fn invalid(reason: impl Into<String>) -> Self {
        Self::from(InvalidArguments {
            reason: reason.into(),
        })
    }
}

fn emit_set_complete(entry_id: u64, node_id: NodeID, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeSymbolicLinkSetComplete(
        LoreRevisionTreeSymbolicLinkSetCompleteEventData {
            entry_id,
            node_id,
            error_code,
        },
    )
    .send();
}

fn emit_set_error(entry_id: u64, error_code: LoreErrorCode) {
    emit_set_complete(entry_id, INVALID_NODE, error_code);
}

fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

/// Reject the whole batch as a bad argument, attributing it to `entry_id`, as the batch index in
/// the reason does for a caller that left `entry_id` at zero.
fn reject(entry_id: u64, entry_index: usize, reason: &str) -> SetError {
    emit_set_error(entry_id, LoreErrorCode::InvalidArguments);
    SetError::invalid(format!("entry {entry_index}: {reason}"))
}

/// A validated entry, ready to apply: the target text's address in the store, and either the
/// node to repoint or the node to create under its parent.
struct Planned {
    entry_id: u64,
    repoint: Option<NodeID>,
    parent: NodeID,
    name: String,
    node: Node,
}

/// Validate `target` at `path` and store it, returning the node it makes: a symbolic link file
/// node whose content is the text.
async fn link_node_for_text(
    context: &Arc<RepositoryContext>,
    path: &RelativePath,
    target: &str,
    entry_id: u64,
    index: usize,
) -> Result<Node, SetError> {
    if target.len() > MAX_SYMLINK_TEXT_BYTES {
        return Err(reject(
            entry_id,
            index,
            "the symbolic link's target text is over the length limit",
        ));
    }
    if is_root_ignore_file_path(path) {
        return Err(reject(
            entry_id,
            index,
            "a symbolic link cannot sit at the root ignore file's path",
        ));
    }
    if let Err(error) = validate_link_text(target, link_depth(path)) {
        return Err(reject(
            entry_id,
            index,
            &format!("the symbolic link's target text is invalid at its path: {error}"),
        ));
    }
    let address = lore_revision::immutable::write(
        context.clone(),
        uuid::Uuid::now_v7().into(),
        Bytes::copy_from_slice(target.as_bytes()),
        lore_revision::immutable::write_options_from_repository(context.clone()),
    )
    .await
    .map_err(|error| {
        emit_set_error(entry_id, LoreErrorCode::Internal);
        SetError::internal(format!(
            "entry {index}: storing the symbolic link's text: {error}"
        ))
    })?;
    Ok(Node {
        flags: NodeFlags::File.bits(),
        mode: NodeFileMode::SYMBOLIC_LINK,
        size: target.len() as u64,
        address,
        name_hash: hash_string(path.name()),
        ..Default::default()
    })
}

/// Check every entry against the tree and against the rest of the batch, producing the apply
/// plan. Mutates nothing; the first invalid entry rejects the batch.
async fn plan_entries(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    entries: &[LoreRevisionTreeSymbolicLinkSetEntry],
) -> Result<Vec<Planned>, SetError> {
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut ids: std::collections::HashSet<u64> = std::collections::HashSet::new();

    for (index, entry) in entries.iter().enumerate() {
        let entry_id = entry.entry_id;
        if entry_id != 0 && !ids.insert(entry_id) {
            return Err(reject(entry_id, index, "two entries share one caller id"));
        }
        let target = entry.target.as_str();

        if entry.node_id != INVALID_NODE {
            // Repoint an existing symbolic link node.
            let Ok(node) = state.node(context.clone(), entry.node_id).await else {
                return Err(reject(entry_id, index, "node id is unknown"));
            };
            if node.is_discarded() || node.is_staged_delete() {
                return Err(reject(entry_id, index, "node has been deleted"));
            }
            if !node.is_file() || node.mode & NodeFileMode::SYMBOLIC_LINK == 0 {
                return Err(reject(
                    entry_id,
                    index,
                    "node is not a symbolic link; repoint a file with modify instead",
                ));
            }
            let path: RelativePath = state
                .node_path(context.clone(), entry.node_id)
                .await
                .unwrap_or_default()
                .parse()
                .unwrap_or_default();
            let link = link_node_for_text(context, &path, target, entry_id, index).await?;
            planned.push(Planned {
                entry_id,
                repoint: Some(entry.node_id),
                parent: INVALID_NODE,
                name: String::new(),
                node: Node {
                    mode: node.mode,
                    size: link.size,
                    address: link.address,
                    ..node
                },
            });
        } else {
            // Create a new symbolic link node under its parent.
            let name = entry.name.as_str();
            if name.is_empty() {
                return Err(reject(entry_id, index, "name must not be empty"));
            }
            if let Err(error) = validate_node_name_for_store(name) {
                return Err(reject(entry_id, index, &error.to_string()));
            }
            let parent = entry.parent_node_id;
            let Ok(parent_node) = state.node(context.clone(), parent).await else {
                return Err(reject(entry_id, index, "parent node id is unknown"));
            };
            if !parent_node.is_directory() {
                return Err(reject(entry_id, index, "parent node is not a directory"));
            }
            let parent_path = state
                .node_path(context.clone(), parent)
                .await
                .unwrap_or_default();
            let path: RelativePath = if parent_path.is_empty() {
                name.parse().unwrap_or_default()
            } else {
                format!("{parent_path}/{name}").parse().unwrap_or_default()
            };
            let link = link_node_for_text(context, &path, target, entry_id, index).await?;
            planned.push(Planned {
                entry_id,
                repoint: None,
                parent,
                name: name.to_owned(),
                node: link,
            });
        }
    }

    Ok(planned)
}

async fn set_batch(
    internal: Arc<RevisionTreeInternal>,
    args: LoreRevisionTreeSymbolicLinkSetArgs,
) -> Result<(), SetError> {
    if args.entries.is_empty() {
        return Ok(());
    }
    let context = internal.repository_context.clone();
    let claim = internal.claim_shared().await;
    let planned = plan_entries(claim.state(), &context, args.entries.as_slice()).await?;
    let state: &State = claim.state();
    for item in &planned {
        match item.repoint {
            Some(node_id) => {
                let content = Content {
                    mode: item.node.mode,
                    size: item.node.size,
                    address: item.node.address,
                };
                match state.node_modify_staged(&context, node_id, &content).await {
                    Ok(()) => emit_set_complete(item.entry_id, node_id, LoreErrorCode::None),
                    Err(error) => {
                        emit_set_error(
                            item.entry_id,
                            LoreErrorCode::from_ffi_code(error.ffi_code()),
                        );
                        return Err(state_failure(error, "repointing a symbolic link node"));
                    }
                }
            }
            None => match state
                .node_add_staged(context.clone(), item.parent, item.node, &item.name)
                .await
            {
                Ok(node_id) => emit_set_complete(item.entry_id, node_id, LoreErrorCode::None),
                Err(error) => {
                    emit_set_error(
                        item.entry_id,
                        LoreErrorCode::from_ffi_code(error.ffi_code()),
                    );
                    return Err(state_failure(error, "creating a symbolic link node"));
                }
            },
        }
    }
    Ok(())
}

async fn symbolic_link_set_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeSymbolicLinkSetArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    revision_tree_call(
        globals,
        callback,
        handle,
        args,
        symbolic_link_set,
        |args: &LoreRevisionTreeSymbolicLinkSetArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>,
                    args: LoreRevisionTreeSymbolicLinkSetArgs| {
            let call_id = args.batch_id;
            let result = set_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    )
    .await
}

/// Create or repoint a batch of symbolic link nodes in a loaded revision tree.
pub fn symbolic_link_set(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeSymbolicLinkSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, symbolic_link_set_impl)
}
