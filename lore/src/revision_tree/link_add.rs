// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_link_add` — add a batch of links in one call, each with its pin, its
//! branch, its link flags and the folder it exposes. The checks and the apply are those of
//! `lore_revision_tree_add` ([`crate::revision_tree::add`]).

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::node::NodeID;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::add::EntryView;
use crate::revision_tree::add::NodeAdds;
use crate::revision_tree::add::add_batch;
use crate::revision_tree::call::emit_batch_complete;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;

/// One link to add.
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
pub struct LoreRevisionTreeLinkAddEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's
    /// `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`
    pub entry_id: u64,
    /// Directory the link is added under
    pub parent_node_id: NodeID,
    /// UTF-8 name of the link within its parent
    pub name: LoreString,
    /// Linked repository
    pub repository: RepositoryId,
    /// Revision of the linked repository the link pins
    pub revision: Hash,
    /// Branch of the linked repository the link follows; zero follows the branch of the revision
    /// holding the link
    pub branch: BranchId,
    /// Link flags. Bit 0 set: the link does not follow its parent onto new branches. Any other
    /// bit is rejected
    pub flags: u32,
    /// Folder the link exposes, as a node id of the pinned revision; the root node exposes the
    /// whole linked repository
    pub source_node_id: NodeID,
}

/// Arguments for `lore_revision_tree_link_add`.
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
#[handler(link_add_impl)]
pub struct LoreRevisionTreeLinkAddArgs {
    /// Caller-chosen id echoed back as `batch_id` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Links to add; each emits its own `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeLinkAddEntry>,
}

impl NodeAdds for LoreRevisionTreeLinkAddArgs {
    type Entry = LoreRevisionTreeLinkAddEntry;

    fn entries(&self) -> &[LoreRevisionTreeLinkAddEntry] {
        self.entries.as_slice()
    }

    fn view(entry: &LoreRevisionTreeLinkAddEntry) -> EntryView<'_> {
        EntryView {
            entry_id: entry.entry_id,
            parent_node_id: entry.parent_node_id,
            parent_entry_index: None,
            name: entry.name.as_str(),
            kind: LoreNodeType::Link as u32,
            mode: 0,
            size: 0,
            address: Address {
                hash: entry.revision,
                context: entry.repository.into(),
            },
            source_node_id: entry.source_node_id,
            stored: Some((entry.branch, entry.flags)),
        }
    }
}

/// Add a batch of links to the tree, each with the pin, the stored branch, the link flags and the
/// exposed folder its entry gives.
///
/// The call is `add` ([`crate::revision_tree::add::add`]) with every entry a link that gives its
/// row's values rather than taking defaults: each entry reports on `RevisionTreeAddComplete`, the
/// call on `RevisionTreeBatchComplete`, under the same checks, atomicity, concurrency and cancel.
/// An entry's parent is an existing directory. Beyond the checks `add` makes of a link, an entry is
/// rejected where its link flags hold a bit that is not a link flag, where its source node is not a
/// folder of the revision it pins, and where the tree already mounts its repository, or another
/// entry of the batch links it, with another branch or link flags.
pub fn link_add(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkAddArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, link_add_impl)
}

async fn link_add_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkAddArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        link_add,
        |args: &LoreRevisionTreeLinkAddArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeLinkAddArgs| {
            let call_id = args.batch_id;
            let result = add_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    ))
    .await
}
