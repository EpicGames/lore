// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::change::FileAction;
use lore_revision::node::NodeDelta;

use crate::revision::instance::Instance;
use crate::revision::instance::revision_state;

/// Each entry the delta of `revision` records, as its action, path, flags and whether its node is a
/// file: a deleted node's path read from the first parent, the tree that holds it.
pub(in crate::revision) async fn delta_entries(
    instance: &Instance,
    revision: Hash,
) -> Vec<(u16, String, u16, bool)> {
    let state = revision_state(instance, revision).await;
    let parent = revision_state(instance, state.parent_self()).await;
    let delta = state
        .delta_block(instance.repository.clone())
        .await
        .expect("Failed to read the delta")
        .to_aligned::<NodeDelta>();
    let mut entries = Vec::new();
    for entry in delta.as_type_slice::<NodeDelta>() {
        let tree = if entry.action == FileAction::Delete as u16 {
            &parent
        } else {
            &state
        };
        let node = tree
            .node(instance.repository.clone(), entry.node)
            .await
            .expect("Failed to read a delta node");
        let path = tree
            .node_path(instance.repository.clone(), entry.node)
            .await
            .expect("Failed to read a delta path");
        entries.push((entry.action, path, entry.flags, node.is_file()));
    }
    entries
}
