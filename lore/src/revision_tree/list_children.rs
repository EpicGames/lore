// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_list_children` — stream the children of a directory
//! node as per-entry events terminated by `Complete`.

use std::sync::Arc;

use lore_base::cancellation::CancellationCheck;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::SlowDown;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeChildEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeListChildrenBeginEventData;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::node::NodeIDExt;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::MAX_LINK_DEPTH;
use lore_revision::state::State;
use lore_revision::state::StateNodeChildrenWithNameIterator;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::call::state_failure;
use crate::revision_tree::handle::LoreRevisionTree;

/// Arguments for `lore_revision_tree_list_children`.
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
#[handler(list_children_impl)]
pub struct LoreRevisionTreeListChildrenArgs {
    /// Per-call correlation id echoed back in events
    pub id: u64,
    /// Loaded revision-tree handle to read from
    pub handle: LoreRevisionTree,
    /// Directory node whose children are streamed
    pub parent_node_id: NodeID,
}

#[error_set]
enum ListChildrenError {
    InvalidArguments,
    SlowDown,
    Cancelled,
}

/// Emit one child entry. `kind` is derived from the node's flags.
fn emit_child(id: u64, node_id: NodeID, name: &str, parent_id: NodeID, node: &Node) {
    let kind = if node.is_file() {
        if node.mode & NodeFileMode::SYMBOLIC_LINK != 0 {
            LoreNodeType::SymbolicLink as u32
        } else {
            LoreNodeType::File as u32
        }
    } else if node.is_link() {
        LoreNodeType::Link as u32
    } else {
        LoreNodeType::Directory as u32
    };
    LoreEvent::RevisionTreeChild(LoreRevisionTreeChildEventData {
        id,
        node_id,
        name: LoreString::from(name),
        parent_id,
        kind,
        staged_action: node.staged_action() as u32,
        mode: NodeFileMode::caller_bits(node.mode),
        size: node.size,
        address: node.address,
        error_code: LoreErrorCode::None,
    })
    .send();
}

/// Emit the one-time list header. On success it carries the `(repository,
/// revision)` the children belong to with `error_code = None`; on failure it
/// carries the failure code with a zeroed repository/revision and no children
/// follow. This is the verb's id-carrying terminal.
fn emit_begin(id: u64, repository: RepositoryId, revision: Hash, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeListChildrenBegin(LoreRevisionTreeListChildrenBeginEventData {
        id,
        repository,
        revision,
        error_code,
    })
    .send();
}

fn invalid(reason: &str) -> ListChildrenError {
    ListChildrenError::from(InvalidArguments {
        reason: reason.into(),
    })
}

/// Report the call `id` stopped by a cancel, on its header, and make its error.
fn cancelled(id: u64) -> ListChildrenError {
    emit_begin(
        id,
        RepositoryId::default(),
        Hash::default(),
        LoreErrorCode::Cancelled,
    );
    ListChildrenError::from(Cancelled)
}

/// Resolve `parent_id` to the directory whose children should be listed,
/// following links to their target revision, answering
/// `Some((state, repository, None))` for a discarded node, which lists as empty.
/// Returns `Ok(None)` when the id is unknown, resolves to a non-directory (leaf)
/// node, or points through a link to a node that no longer exists. Following is
/// bounded by `MAX_LINK_DEPTH`: a chain longer than that, or a cycle, fails with
/// `InvalidArguments` rather than looping forever. Fails with `Cancelled` once `cancellation` is
/// cancelled, checked before each node is read and before the revision of each link is read.
async fn resolve_listing_target(
    mut state: Arc<State>,
    mut repository: Arc<RepositoryContext>,
    mut node_id: NodeID,
    cancellation: &CancellationCheck,
) -> Result<Option<(Arc<State>, Arc<RepositoryContext>, Option<NodeID>)>, ListChildrenError> {
    let mut link_depth = 0usize;
    loop {
        cancellation.check()?;
        let Ok(node) = state.node(repository.clone(), node_id).await else {
            return Ok(None);
        };
        // A discarded node lists as a freed slot does, as an empty directory, whatever it was.
        if node.is_discarded() {
            return Ok(Some((state, repository, None)));
        }
        if node.is_directory() {
            return Ok(Some((state, repository, Some(node_id))));
        }
        if !node.is_link() {
            return Ok(None);
        }
        if link_depth >= MAX_LINK_DEPTH {
            return Err(invalid("parent node id resolves through too many links"));
        }
        link_depth += 1;
        let link = node.linked_node();
        repository = repository.to_link_context(link.repository).await;
        cancellation.check()?;
        state = State::deserialize(repository.clone(), link.revision)
            .await
            .map_err(|error| {
                state_failure::<ListChildrenError>(error, "deserialize link target state")
            })?;
        node_id = link.node;
    }
}

/// Stream the children of a directory node.
///
/// Emits a `RevisionTreeListChildrenBegin` header carrying the target's
/// `(repository, revision)`, then one `RevisionTreeChild` per child, then
/// `Complete {status: 0}`. An empty directory emits the header then no children.
/// A link parent is resolved to its target, so the header carries the target's
/// `(repository, revision)` and the children are the target's; link following is
/// bounded by `MAX_LINK_DEPTH`, so a chain longer than that or a cycle is
/// rejected with `INVALID_ARGUMENTS` instead of looping forever. An unknown
/// parent node id or a non-directory (leaf) parent emits the header with
/// `error_code = INVALID_ARGUMENTS` and a zeroed repository/revision, then fails.
/// Iteration is streaming: at most one child is held in memory at a time. The
/// verb materializes no bytes to disk. It runs under the handle's shared claim,
/// beside the handle's moves and deletions, so a child moved away may be left
/// out or, where the walk loses its place, reported twice
/// ([`StateNodeChildrenWithNameIterator::may_repeat`]).
///
/// Node ids are opaque values issued by the API. An id the API never issued
/// that happens to land on an unallocated slot of an existing block reads back
/// as an empty directory rather than `INVALID_ARGUMENTS`; only ids resolving to
/// a non-existent block or the reserved invalid sentinel are rejected.
///
/// A failure of the tree's reads completes with `INTERNAL`; one before the header
/// fires reports the read's own code on the header. A walk the tree gave up on
/// under load, heavy changes beside it or a store asking it to slow down, reports
/// `SLOW_DOWN`, which a caller can retry. The header is the only
/// id-carrying terminal: a failure that surfaces after a successful header has
/// fired — a tree-block read error, or a walk given up, mid-iteration — is
/// reported on the trailing `Complete`, which carries no `id`. Such a mid-stream
/// failure is therefore not attributable to this call on a multiplexed
/// transport; callers treat a non-zero `Complete` after a successful header as
/// "the listing was truncated".
///
/// A cancel stops the call while it waits for the handle, as a commit holds the handle alone,
/// right before it reads the parent node and each node a link points to, right before it reads
/// the revision a link points to, right before it starts the listing, and before it reads each
/// next child, the end of the listing included. Stopped before the header, it reports `CANCELLED`
/// on the header; after it, it reports no more children, a truncated listing, even when it had
/// reported every child. Either way it fails with `Cancelled`. A read in flight runs to its end,
/// so the reads in flight bound how long a cancel takes to stop it.
pub fn list_children(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeListChildrenArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, list_children_impl)
}

async fn list_children_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeListChildrenArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        list_children,
        |args: &LoreRevisionTreeListChildrenArgs| {
            emit_begin(
                args.id,
                RepositoryId::default(),
                Hash::default(),
                LoreErrorCode::InvalidArguments,
            );
        },
        async move |internal, args: LoreRevisionTreeListChildrenArgs| {
            let id = args.id;
            let parent_id = args.parent_node_id;

            if !parent_id.is_valid_or_root_node_id() {
                emit_begin(
                    id,
                    RepositoryId::default(),
                    Hash::default(),
                    LoreErrorCode::InvalidArguments,
                );
                return Err(invalid("parent node id is invalid"));
            }

            let Ok(access) = unless_cancelled(internal.access_shared()).await else {
                return Err(cancelled(id));
            };
            let cancellation = CancellationCheck::current();
            let (list_state, list_repository, list_node) = match resolve_listing_target(
                access.state(),
                internal.repository_context.clone(),
                parent_id,
                &cancellation,
            )
            .await
            {
                Ok(Some(target)) => target,
                Ok(None) => {
                    emit_begin(
                        id,
                        RepositoryId::default(),
                        Hash::default(),
                        LoreErrorCode::InvalidArguments,
                    );
                    return Err(invalid("parent node id is unknown or not a directory"));
                }
                Err(error) => {
                    emit_begin(
                        id,
                        RepositoryId::default(),
                        Hash::default(),
                        LoreErrorCode::from_ffi_code(error.ffi_code()),
                    );
                    return Err(error);
                }
            };

            let begin_repository = list_repository.id;
            let begin_revision = list_state.revision();
            let Some(list_node) = list_node else {
                emit_begin(id, begin_repository, begin_revision, LoreErrorCode::None);
                return Ok(());
            };

            if cancellation.check().is_err() {
                return Err(cancelled(id));
            }
            let mut children = match StateNodeChildrenWithNameIterator::new(
                list_state,
                list_repository,
                list_node,
            )
            .await
            {
                Ok(children) => children,
                Err(error) => {
                    emit_begin(
                        id,
                        RepositoryId::default(),
                        Hash::default(),
                        LoreErrorCode::from_ffi_code(error.ffi_code()),
                    );
                    return Err(state_failure(
                        error,
                        "StateNodeChildrenWithNameIterator::new",
                    ));
                }
            };

            emit_begin(id, begin_repository, begin_revision, LoreErrorCode::None);

            loop {
                cancellation.check()?;
                match children.next().await {
                    Ok(Some((child_id, child_node, name))) => {
                        emit_child(id, child_id, &name, list_node, &child_node);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        return Err(state_failure(
                            error,
                            "StateNodeChildrenWithNameIterator::next",
                        ));
                    }
                }
            }
            Ok(())
        },
    ))
    .await
}
