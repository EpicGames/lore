// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use super::LinkError;
use crate::branch;
use crate::event;
use crate::event::LoreLinkEntryEventData;
use crate::interface::LoreString;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::state::LinkReference;
use crate::state::State;
use crate::util::path::RelativePath;

type BranchNames = HashMap<(RepositoryId, BranchId), LoreString>;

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
        &mut BranchNames::new(),
    ))
    .await
}

/// [`list`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn list_stacked_in_debug(
    repository: Arc<RepositoryContext>,
) -> impl Future<Output = Result<(), LinkError>> + Send + 'static {
    list(repository)
}

/// A link of the state a listing walks, where the working tree holds it.
struct Row {
    reference: LinkReference,
    path: RelativePath,
    source_node: NodeID,
    branch: BranchId,
    link_context: Arc<RepositoryContext>,
}

/// Recursively enumerate links in `state`, held at `mount`, descending into each
/// linked repository so nested links are reported where the working tree holds
/// them. Bounded by `MAX_LINK_DEPTH` and a visited-repository set to terminate
/// on cycles.
///
/// A level's linked repositories are read concurrently before its links are reported, each in row
/// order up to its first failure, which is returned at its row, or its first refusal, from which on
/// [`super::skip_denied`] skips it.
async fn list_recursive(
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    mount: super::Mount,
    parent_branch: BranchId,
    link_depth: usize,
    seen: &mut std::collections::HashSet<RepositoryId>,
    branch_names: &mut BranchNames,
) -> Result<(), LinkError> {
    let (rows, rows_failure) = level_rows(&repository, &state, &mount, parent_branch).await;
    let Ok(reads) = super::try_join_links(
        super::group_by(rows.iter().enumerate(), |(_, row)| row.reference.repository)
            .into_iter()
            .map(async |(id, rows)| Ok::<_, Infallible>(describe_repository(id, rows).await))
            .collect(),
    )
    .await;

    let mut described: Vec<Option<(Arc<State>, RelativePath)>> = Vec::new();
    described.resize_with(rows.len(), || None);
    let mut failures = HashMap::new();
    for (repository_described, failure) in reads {
        for (index, link_state, source_path) in repository_described {
            described[index] = Some((link_state, source_path));
        }
        failures.extend(failure);
    }
    read_branch_names(
        rows.iter()
            .zip(&described)
            .filter_map(|(row, described)| described.as_ref().map(|_| row)),
        branch_names,
    )
    .await;

    for (index, (row, described)) in rows.into_iter().zip(described).enumerate() {
        if let Some(failure) = failures.remove(&index) {
            return Err(failure);
        }
        let Some((link_state, source_path)) = described else {
            continue;
        };

        event::LoreEvent::LinkEntry(LoreLinkEntryEventData {
            link: row.reference.repository,
            link_node: row.reference.local_node,
            link_path: row.path.as_str().into(),
            source_node: row.source_node,
            source_path: super::display_path(source_path.as_str()).into(),
            branch: row.branch,
            tracking: row.reference.is_tracking() as u8,
            revision: row.reference.signature,
            flags: row.reference.flags,
            branch_name: branch_names
                .get(&(row.reference.repository, row.branch))
                .cloned()
                .unwrap_or_default(),
        })
        .send();

        if link_depth + 1 < crate::state::MAX_LINK_DEPTH && seen.insert(row.reference.repository) {
            Box::pin(list_recursive(
                row.link_context,
                link_state,
                super::Mount {
                    path: row.path,
                    source: source_path,
                },
                row.branch,
                link_depth + 1,
                seen,
                branch_names,
            ))
            .await?;
            seen.remove(&row.reference.repository);
        }
    }

    rows_failure.map_or(Ok(()), Err)
}

/// The links of `state`, held at `mount`, that the working tree holds, in the order the state
/// lists them, up to the first that fails to read, with that failure.
async fn level_rows(
    repository: &Arc<RepositoryContext>,
    state: &State,
    mount: &super::Mount,
    parent_branch: BranchId,
) -> (Vec<Row>, Option<LinkError>) {
    let mut rows = Vec::new();
    let failure = async {
        let link_list = state
            .link_list(repository.clone())
            .await
            .forward::<LinkError>("Failed to list links")?;
        rows.reserve(link_list.len());
        let mut link_contexts = HashMap::new();
        for reference in link_list {
            let local_path = match state
                .node_path(repository.clone(), reference.local_node)
                .await
            {
                Ok(local_path) => local_path,
                Err(err) if err.is_slow_down_or_cancelled() => {
                    return Err(err).forward::<LinkError>("Failed resolving link node");
                }
                Err(err) => {
                    let node = state
                        .node(repository.clone(), reference.local_node)
                        .await
                        .forward::<LinkError>("Specified node is not a link node")?;
                    if !super::is_stale_row(&reference, &node) {
                        return Err(err).forward::<LinkError>("Failed resolving link node");
                    }
                    super::warn_stale_row_without_path(reference.repository, reference.local_node);
                    continue;
                }
            };
            let Some(path) = mount.spell_str(&local_path) else {
                continue;
            };
            let node = state
                .node(repository.clone(), reference.local_node)
                .await
                .forward::<LinkError>("Specified node is not a link node")?;
            if super::is_stale_row(&reference, &node) {
                super::warn_stale_row(path.as_str());
                continue;
            }
            let link_context = if let Some(link_context) = link_contexts.get(&reference.repository)
            {
                Arc::clone(link_context)
            } else {
                let link_context = repository.to_link_context(reference.repository).await;
                link_contexts.insert(reference.repository, link_context.clone());
                link_context
            };
            rows.push(Row {
                branch: reference.resolve_branch(parent_branch),
                reference,
                path,
                source_node: node.child,
                link_context,
            });
        }
        Ok::<_, LinkError>(())
    }
    .await
    .err();
    (rows, failure)
}

/// The pinned state and source path of each of `rows`, the rows of a level that link repository
/// `id`, with their indexes, up to the first that fails, with its index and failure, or that `id`
/// refuses.
async fn describe_repository(
    id: RepositoryId,
    rows: Vec<(usize, &Row)>,
) -> (
    Vec<(usize, Arc<State>, RelativePath)>,
    Option<(usize, LinkError)>,
) {
    let mut described = Vec::with_capacity(rows.len());
    let mut states = HashMap::new();
    for (index, row) in rows {
        match describe_row(id, row, &mut states).await {
            Ok(Some((link_state, source_path))) => described.push((index, link_state, source_path)),
            Ok(None) => break,
            Err(failure) => return (described, Some((index, failure))),
        }
    }
    (described, None)
}

/// The pinned state and source path of `row`, which links repository `id`, reading its pin only
/// where `states` lacks it, or `None` where `id` refuses the caller.
async fn describe_row(
    id: RepositoryId,
    row: &Row,
    states: &mut HashMap<Hash, Arc<State>>,
) -> Result<Option<(Arc<State>, RelativePath)>, LinkError> {
    let link_state = if let Some(link_state) = states.get(&row.reference.signature) {
        Arc::clone(link_state)
    } else {
        let Some(link_state) = super::skip_denied(
            (id, row.path.as_str()),
            State::deserialize(row.link_context.clone(), row.reference.signature),
        )
        .await
        .forward::<LinkError>("Failed deserializing state node block")?
        else {
            return Ok(None);
        };
        states.insert(row.reference.signature, link_state.clone());
        link_state
    };
    let Some(source_path) = super::skip_denied(
        (id, row.path.as_str()),
        super::link_source_path(row.link_context.clone(), &link_state, row.source_node),
    )
    .await
    .forward::<LinkError>("Failed resolving link source path")?
    else {
        return Ok(None);
    };
    Ok(Some((link_state, source_path)))
}

/// Reads the names `branch_names` lacks of the branches `rows` read.
async fn read_branch_names<'a>(
    rows: impl Iterator<Item = &'a Row>,
    branch_names: &mut BranchNames,
) {
    let mut missing = HashMap::new();
    for row in rows {
        let key = (row.reference.repository, row.branch);
        if !branch_names.contains_key(&key) {
            missing.entry(key).or_insert(&row.link_context);
        }
    }
    let Ok(names) = super::try_join_links(
        missing
            .into_iter()
            .map(async |(key, link_context)| {
                Ok::<_, Infallible>((
                    key,
                    branch::read_name(link_context.clone(), key.1).await.into(),
                ))
            })
            .collect(),
    )
    .await;
    branch_names.extend(names);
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
