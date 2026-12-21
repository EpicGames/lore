// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_link_list` — stream the links of a loaded revision tree as per-link events
//! terminated by `Complete`.

use std::sync::Arc;

use lore_base::error::SlowDown;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeLinkEventData;
use lore_revision::link::is_stale_row;
use lore_revision::node::Node;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::LinkReference;
use lore_revision::state::State;

use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::call::state_failure;
use crate::revision_tree::handle::LoreRevisionTree;

/// Arguments for `lore_revision_tree_link_list`.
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
#[handler(link_list_impl)]
pub struct LoreRevisionTreeLinkListArgs {
    /// Per-call correlation id echoed back in events
    pub id: u64,
    /// Loaded revision-tree handle to read from
    pub handle: LoreRevisionTree,
}

#[error_set]
enum LinkListError {
    SlowDown,
}

/// Emits the event of `row`, a row of the link list whose local node is `node`, a live link.
fn emit_link(id: u64, row: &LinkReference, node: &Node) {
    LoreEvent::RevisionTreeLink(LoreRevisionTreeLinkEventData {
        id,
        node_id: row.local_node(),
        repository: row.repository(),
        revision: row.signature(),
        branch: row.branch(),
        flags: row.flags(),
        source_node_id: node.child,
        error_code: LoreErrorCode::None,
    })
    .send();
}

/// Emits the event of every row of the link list of `state` whose local node is a live link, in
/// list order ([`is_stale_row`]).
async fn emit_links(
    id: u64,
    state: &State,
    repository: &Arc<RepositoryContext>,
) -> Result<(), LinkListError> {
    let rows = state
        .link_list(repository.clone())
        .await
        .map_err(|error| state_failure::<LinkListError>(error, "read the link list"))?;
    for row in &rows {
        let node = state
            .node(repository.clone(), row.local_node())
            .await
            .map_err(|error| state_failure::<LinkListError>(error, "read a link node"))?;
        if !is_stale_row(row, &node) {
            emit_link(id, row, &node);
        }
    }
    Ok(())
}

/// Stream the links of a loaded revision tree.
///
/// Emits one `RevisionTreeLink` per row of the tree's link list whose node is a link of the tree
/// that is not staged for deletion and mounts the repository the row names, in list order, then
/// `Complete`. A row whose node is anything else is passed over: a revision a writer left with its
/// link list out of step with its tree can hold one. Each event carries the row as the list holds
/// it: the linked repository, the revision it pins, the stored branch and the link flags, with the
/// node id of the folder the link exposes from its node. Nothing is read from the linked
/// repository.
///
/// An unknown or closed handle completes with `INVALID_ARGUMENTS` and no event. A failure to read
/// the list or a link node completes with `INTERNAL` after the events before it, or with
/// `SLOW_DOWN` where the store asked the read to slow down, which a caller can retry. The call
/// holds the list it reads in memory, every row of it, and runs under the handle's shared claim,
/// beside its writes: a link added or deleted meanwhile may be reported or not, and a link whose
/// pin moves meanwhile may be reported with its row from before the move and the folder its node
/// exposes after it.
pub fn link_list(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, link_list_impl)
}

async fn link_list_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkListArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    revision_tree_call(
        globals,
        callback,
        handle,
        args,
        link_list,
        |_: &LoreRevisionTreeLinkListArgs| {},
        async move |internal, args: LoreRevisionTreeLinkListArgs| {
            let access = internal.access_shared().await;
            emit_links(args.id, &access.state(), &internal.repository_context).await
        },
    )
    .await
}
