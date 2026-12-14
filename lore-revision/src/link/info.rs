// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;

use super::LinkError;
use crate::branch;
use crate::errors::LinkPathNotFound;
use crate::event;
use crate::event::LoreLinkEntryEventData;
use crate::event::LoreLinkInfoEventData;
use crate::event::LoreLinkStagedState;
use crate::interface::LoreString;
use crate::link;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::repository::RepositoryContext;
use crate::state;
use crate::state::NodeMapping;
use crate::state::State;
use crate::util::path::RelativePath;

pub(crate) async fn info(
    repository: Arc<RepositoryContext>,
    link_path: RelativePath,
) -> Result<(), LinkError> {
    let (state_current, state_staged, parent_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<LinkError>("Failed deserializing state")?;
    let state_staged = state_staged.unwrap_or_else(|| state_current.clone());

    lore_debug!("Resolving link at {link_path}");

    // Resolve through any parent links so the branch resolves against the
    // innermost crossed link's branch rather than the top-level one.
    let chain = link::resolve_link_chain(
        NodeMapping::root(repository.clone(), state_staged.clone()),
        state_current.clone(),
        link_path.clone(),
        parent_branch,
    )
    .await?;

    let owner_repository = chain.innermost.repository.clone();
    let owner_state = chain.innermost.state.clone();
    let owner_branch = chain.owner_branch(parent_branch);

    let found = chain.innermost_link(&link_path).await;
    if !link::is_live_link(&found) && chain.stale_row().await?.is_some() {
        link::warn_stale_row(link_path.as_str());
        return Err(LinkPathNotFound {
            path: link_path.to_string(),
        }
        .into());
    }
    let (link_node_id, link_node) = found?;

    let link_context = owner_repository
        .to_link_context(link_node.address.context.into())
        .await;

    // Staging a removal drops the registry entry but leaves the node in the
    // tree, so fall back to the committed registry to describe a link on its
    // way out.
    let link_reference = match owner_state
        .link_find(owner_repository.clone(), link_context.id, link_node_id)
        .await
    {
        Ok(reference) => reference,
        Err(_) => chain
            .innermost_current_state
            .link_find(owner_repository.clone(), link_context.id, link_node_id)
            .await
            .forward::<LinkError>("Failed to find link")?,
    };

    let resolved_branch = link_reference.resolve_branch(owner_branch);

    let link_state = State::deserialize(link_context.clone(), link_reference.signature)
        .await
        .forward::<LinkError>("Failed deserializing state node block")?;
    let source_path = link::link_source_path(link_context.clone(), &link_state, link_node.child)
        .await
        .forward::<LinkError>("Failed resolving link source path")?;

    // Delete before add, matching `Node::staged_action`: a link staged for
    // addition and then for deletion reports the deletion.
    let staged_state = if link_node.is_staged_delete() {
        LoreLinkStagedState::Removed
    } else if link_node.is_staged_add() {
        LoreLinkStagedState::Added
    } else if link_node.is_staged() {
        LoreLinkStagedState::Modified
    } else {
        LoreLinkStagedState::None
    };

    // A link staged for addition has no committed content inside it yet, and one
    // staged for deletion is going away with everything in it.
    let staged_file_count = if matches!(staged_state, LoreLinkStagedState::Modified) {
        crate::state::count_staged_files(link_context.clone(), link_state.clone(), link_node.child)
            .await
            .count
    } else {
        0
    };

    let (remote_revision, branch_name) = tokio::join!(
        remote_latest(
            &owner_repository,
            &link_context,
            &link_reference,
            owner_branch
        ),
        branch::read_name(link_context.clone(), resolved_branch),
    );

    event::LoreEvent::LinkInfo(LoreLinkInfoEventData {
        entry: LoreLinkEntryEventData {
            link: link_context.id,
            link_node: link_node_id,
            link_path: LoreString::from(link_path.as_str()),
            source_node: link_node.child,
            source_path: LoreString::from(super::display_path(source_path.as_str())),
            branch: resolved_branch,
            tracking: link_reference.is_tracking() as u8,
            revision: link_reference.signature,
            flags: link_reference.flags,
            branch_name: branch_name.into(),
        },
        remote_revision: remote_revision.unwrap_or_default(),
        staged_state,
        staged_file_count,
    })
    .send();

    Ok(())
}

/// Boxed version of [`info`] for cross-crate use.
pub fn info_boxed(
    repository: Arc<RepositoryContext>,
    link_path: RelativePath,
) -> crate::BoxFuture<'static, Result<(), LinkError>> {
    Box::pin(info(repository, link_path))
}

/// The remote's latest of the branch the link `row`, held by `holder` on `holder_branch`, reads
/// ([`branch::link_read_branch`]): the branch it resolves to, or, where it follows `holder_branch`
/// and the remote lacks it, the nearest branch it came from that the remote holds. `None` when the
/// remote is not consulted or unreachable.
async fn remote_latest(
    holder: &Arc<RepositoryContext>,
    link_context: &Arc<RepositoryContext>,
    row: &state::LinkReference,
    holder_branch: BranchId,
) -> Option<Hash> {
    if execution_context().globals().offline_or_local() {
        return None;
    }
    let remote = link_context.remote().await.ok()?;
    match branch::load_remote(
        remote.clone(),
        link_context.id,
        row.resolve_branch(holder_branch),
    )
    .await
    {
        Ok(status) if !status.deleted => return Some(status.latest),
        Ok(_) | Err(branch::BranchError::BranchNotFound(_)) if row.is_tracking() => {}
        _ => return None,
    }
    let read = branch::lacking_read_branch(holder, link_context, holder_branch)
        .await
        .ok()?;
    branch::load_remote_latest(remote, link_context.id, read)
        .await
        .ok()
}
