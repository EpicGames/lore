// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::change::FileAction;
use lore_revision::node::NodeDelta;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;

use crate::revision::instance::Instance;

/// [`delta_entries_in`] the repository of `instance`.
pub(in crate::revision) async fn delta_entries(
    instance: &Instance,
    revision: Hash,
) -> Vec<(u16, String, u16, bool)> {
    delta_entries_in(&instance.repository, revision).await
}

/// Each entry the delta of `revision` in `repository` records, as its action, path, flags and
/// whether its node is a file: a deleted node's path read from the first parent, the tree that
/// holds it.
pub(crate) async fn delta_entries_in(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> Vec<(u16, String, u16, bool)> {
    let read = |revision| async move {
        State::deserialize(repository.clone(), revision)
            .await
            .expect("Failed to read the revision")
    };
    let state = read(revision).await;
    let parent = read(state.parent_self()).await;
    let delta = state
        .delta_block(repository.clone())
        .await
        .expect("Failed to read the delta");
    let mut entries = Vec::new();
    for entry in delta.as_type_slice::<NodeDelta>() {
        let tree = if entry.action == FileAction::Delete as u16 {
            &parent
        } else {
            &state
        };
        let node = tree
            .node(repository.clone(), entry.node)
            .await
            .expect("Failed to read a delta node");
        let path = tree
            .node_path(repository.clone(), entry.node)
            .await
            .expect("Failed to read a delta path");
        entries.push((entry.action, path, entry.flags, node.is_file()));
    }
    entries
}
