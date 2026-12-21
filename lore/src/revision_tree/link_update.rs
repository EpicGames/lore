// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_link_update` — set the pinned revision, the branch and the link flags of
//! the linked repository of each link a batch names, on every mount of it. The checks and the
//! apply are those of `lore_revision_tree_modify` ([`crate::revision_tree::modify`]).

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::interface::LoreArray;
use lore_revision::node::NodeID;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::emit_batch_complete;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;
use crate::revision_tree::modify::ModifyView;
use crate::revision_tree::modify::NodeModifies;
use crate::revision_tree::modify::modify_batch;

/// One linked repository to update, named by a link node mounting it.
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
pub struct LoreRevisionTreeLinkUpdateEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's
    /// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`
    pub entry_id: u64,
    /// Link node mounting the linked repository
    pub node_id: NodeID,
    /// Revision of the linked repository every mount of it pins
    pub revision: Hash,
    /// Branch of the linked repository every mount of it follows; zero follows the branch of the
    /// revision holding the link
    pub branch: BranchId,
    /// Link flags of every mount of the linked repository. Bit 0 set: the link does not follow its
    /// parent onto new branches. Any other bit is rejected
    pub flags: u32,
}

/// Arguments for `lore_revision_tree_link_update`.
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
#[handler(link_update_impl)]
pub struct LoreRevisionTreeLinkUpdateArgs {
    /// Caller-chosen id echoed back as `batch_id` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Linked repositories to update, each named by a link node; each entry emits its own
    /// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeLinkUpdateEntry>,
}

impl NodeModifies for LoreRevisionTreeLinkUpdateArgs {
    type Entry = LoreRevisionTreeLinkUpdateEntry;

    fn entries(&self) -> &[LoreRevisionTreeLinkUpdateEntry] {
        self.entries.as_slice()
    }

    fn view(entry: &LoreRevisionTreeLinkUpdateEntry) -> ModifyView {
        ModifyView {
            entry_id: entry.entry_id,
            node_id: entry.node_id,
            mode: 0,
            size: 0,
            address: Address {
                hash: entry.revision,
                context: Context::default(),
            },
            stored: Some((entry.branch, entry.flags)),
        }
    }
}

/// Set the pinned revision, the stored branch and the link flags of the linked repository of each
/// link a batch names, on every mount of it.
///
/// The call is `modify` ([`crate::revision_tree::modify::modify`]) with every entry naming a link
/// and giving the branch and link flags as well as the revision: each entry reports on
/// `RevisionTreeModifyComplete`, the call on `RevisionTreeBatchComplete`, under the same checks,
/// atomicity and cancel. Every mount of the repository takes the revision, the branch and the
/// flags, and exposes the folder it exposed before, found again by path in the new revision.
/// Beyond the checks `modify` makes of a link entry, an entry is rejected where its node is not a
/// link, where its link flags hold a bit that is not a link flag, and where another entry of the
/// batch reaching the same repository gives another branch or link flags.
pub fn link_update(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkUpdateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, link_update_impl)
}

async fn link_update_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeLinkUpdateArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        link_update,
        |args: &LoreRevisionTreeLinkUpdateArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeLinkUpdateArgs| {
            let call_id = args.batch_id;
            let result = modify_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    ))
    .await
}
