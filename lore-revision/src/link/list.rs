// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use super::LinkError;
use crate::event;
use crate::event::LoreLinkEntryEventData;
use crate::interface::LoreString;
use crate::lore::BranchId;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::state::State;

pub async fn list(repository: Arc<RepositoryContext>) -> Result<(), LinkError> {
    let (state_staged, parent_branch) = super::current_or_staged_state(repository.clone()).await?;

    lore_debug!("Listing links in repository");

    let mut seen = std::collections::HashSet::new();
    seen.insert(repository.id);
    Box::pin(list_recursive(
        repository,
        state_staged,
        super::Mount::root(),
        parent_branch,
        0,
        &mut seen,
    ))
    .await
}

/// Recursively enumerate links in `state`, held at `mount`, descending into each
/// linked repository so nested links are reported where the working tree holds
/// them. Bounded by `MAX_LINK_DEPTH` and a visited-repository set to terminate
/// on cycles.
async fn list_recursive(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    mount: super::Mount,
    parent_branch: BranchId,
    link_depth: usize,
    seen: &mut std::collections::HashSet<RepositoryId>,
) -> Result<(), LinkError> {
    let link_list = state
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;

    for link_reference in link_list {
        let local_path = state
            .node_path(repository.clone(), link_reference.local_node)
            .await
            .forward::<LinkError>("Failed resolving link node")?;
        let Some(full_path) = mount.spell_str(&local_path) else {
            continue;
        };

        let local_node = state
            .node(repository.clone(), link_reference.local_node)
            .await
            .forward::<LinkError>("Specified node is not a link node")?;

        let link_context = repository.to_link_context(link_reference.repository).await;

        let resolved_branch = link_reference.resolve_branch(parent_branch);

        let Some(described) = super::skip_denied(
            (link_reference.repository, full_path.as_str()),
            super::describe_link(link_context.clone(), link_reference.signature, &local_node),
        )
        .await?
        else {
            continue;
        };

        event::LoreEvent::LinkEntry(LoreLinkEntryEventData {
            link: link_reference.repository,
            link_node: link_reference.local_node,
            link_path: full_path.as_str().into(),
            source_node: local_node.child,
            source_path: super::display_path(described.source_path.as_str()).into(),
            branch: resolved_branch,
            tracking: link_reference.is_tracking() as u8,
            revision: link_reference.signature,
            flags: link_reference.flags,
        })
        .send();

        if link_depth + 1 < crate::state::MAX_LINK_DEPTH && seen.insert(link_reference.repository) {
            Box::pin(list_recursive(
                link_context,
                described.link_state,
                super::Mount {
                    path: full_path,
                    source: described.source_path,
                },
                resolved_branch,
                link_depth + 1,
                seen,
            ))
            .await?;
            seen.remove(&link_reference.repository);
        }
    }

    Ok(())
}

/// Data for an event describing a link that has staged changes.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkStagedEntryEventData {
    /// Path of the link within the parent repository.
    pub path: LoreString,
    /// Identifier of the repository the link points to.
    pub repository: RepositoryId,
    /// Number of staged files inside the link.
    pub staged_file_count: u64,
}

#[derive(Clone, Debug)]
pub struct StagedLinkInfo {
    pub mount_path: String,
    pub repository: RepositoryId,
    pub staged_file_count: u64,
}

pub async fn list_staged(
    repository: Arc<RepositoryContext>,
) -> Result<Vec<StagedLinkInfo>, LinkError> {
    let staged_revision = match crate::instance::load_staged_revision(&repository).await {
        Ok(Some(revision)) => revision,
        Ok(None) | Err(_) => return Ok(Vec::new()),
    };

    let state_staged = State::deserialize(repository.clone(), staged_revision)
        .await
        .forward::<LinkError>("Failed deserializing state")?;

    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(repository.id);
    Box::pin(list_staged_recursive(
        repository,
        state_staged,
        super::Mount::root(),
        0,
        &mut seen,
        &mut result,
    ))
    .await?;
    Ok(result)
}

/// Recursively collect staged links in `state`, held at `mount`, descending into
/// each linked repository so a nested link with staged content is reported
/// where the working tree holds it. Bounded by `MAX_LINK_DEPTH` and a
/// visited-repository set.
async fn list_staged_recursive(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    mount: super::Mount,
    link_depth: usize,
    seen: &mut std::collections::HashSet<RepositoryId>,
    result: &mut Vec<StagedLinkInfo>,
) -> Result<(), LinkError> {
    let link_list = state
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;

    for link_ref in &link_list {
        let node = state
            .node(repository.clone(), link_ref.local_node)
            .await
            .forward::<LinkError>("Failed deserializing state node block")?;

        // A staged-add link has no staged content inside it yet, and an
        // unchanged link has nothing to report — but we must still descend
        // through an unchanged link to reach a nested link that did change.
        let local_path = state
            .node_path(repository.clone(), link_ref.local_node)
            .await
            .forward::<LinkError>("Failed resolving link node")?;
        let Some(full_path) = mount.spell_str(&local_path) else {
            continue;
        };

        let link_repository = repository.to_link_context(link_ref.repository).await;
        let Some(link_state) = super::skip_denied(
            (link_ref.repository, full_path.as_str()),
            State::deserialize(link_repository.clone(), link_ref.signature),
        )
        .await
        .forward::<LinkError>("Failed deserializing state")?
        else {
            continue;
        };

        if node.is_staged() && !node.is_staged_add() {
            let staged_file_count = crate::state::count_staged_files(
                link_repository.clone(),
                link_state.clone(),
                node.child,
            )
            .await
            .count;

            event::LoreEvent::LinkStagedEntry(LoreLinkStagedEntryEventData {
                path: LoreString::from_str(full_path.as_str()),
                repository: link_ref.repository,
                staged_file_count,
            })
            .send();

            result.push(StagedLinkInfo {
                mount_path: full_path.to_string(),
                repository: link_ref.repository,
                staged_file_count,
            });
        }

        if link_depth + 1 < crate::state::MAX_LINK_DEPTH && seen.insert(link_ref.repository) {
            let link_mount =
                super::Mount::of_link(&link_repository, &link_state, node.child, full_path)
                    .await
                    .forward::<LinkError>("Failed resolving link source path")?;
            Box::pin(list_staged_recursive(
                link_repository,
                link_state,
                link_mount,
                link_depth + 1,
                seen,
                result,
            ))
            .await?;
            seen.remove(&link_ref.repository);
        }
    }

    Ok(())
}
