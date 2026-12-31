// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;

use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::filter::FilterReason;
use crate::hash;
use crate::lock;
use crate::lock::LockStore;
use crate::lore::BranchId;
use crate::node::Node;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;

/// The most resources one lock, unlock or status request names when no limit is given.
pub const LOCK_BATCH_SIZE: usize = 100;

/// How many resources belong in one lock, unlock or status request to the server `environment`
/// describes.
///
/// The limit the server advertises, or [`LOCK_BATCH_SIZE`] when it advertises none. Zero means no
/// advertised limit.
pub fn lock_batch_size(environment: &lore_transport::EnvironmentConfig) -> usize {
    environment
        .max_lock_batch()
        .filter(|size| *size > 0)
        .unwrap_or(LOCK_BATCH_SIZE)
}

/// The most resources one lock, unlock or status request may name against `store`.
///
/// The store's own limit, or [`LOCK_BATCH_SIZE`] when it names none.
pub fn store_lock_batch_size(store: &dyn LockStore) -> usize {
    store.max_lock_batch().unwrap_or(LOCK_BATCH_SIZE)
}

/// The tree a lock command reads its paths against, the staged one or the current one where
/// nothing is staged, and the branch the working tree is on.
pub async fn lock_tree(
    repository: &Arc<RepositoryContext>,
) -> Result<(Arc<State>, BranchId), StateError> {
    let (current_revision, branch) =
        crate::instance::load_current_anchor(repository)
            .await
            .forward::<StateError>("Failed to deserialize current revision anchor")?;
    let staged_revision = crate::instance::load_staged_revision(repository)
        .await
        .ok()
        .flatten()
        .unwrap_or(current_revision);
    Ok((
        State::deserialize_staged(repository.clone(), staged_revision, current_revision).await?,
        branch,
    ))
}

/// The filters an acquisition, a status or a query of a lock asks about a path it names: the view
/// and the ignore rules, or none where `force` puts the command past them.
pub fn lock_path_filters(force: bool) -> FilterMode {
    if force {
        FilterMode::empty()
    } else {
        FilterMode::Full
    }
}

/// The filters a release or a renewal of a lock asks about a path it names: the ignore rules, or
/// none where `force` puts it past them. Neither asks the view, since a branch holds a lock for a
/// user, whatever the instance materializes.
pub fn release_path_filters(force: bool) -> FilterMode {
    lock_path_filters(force).difference(FilterMode::View)
}

/// The node `tree` holds at `path`, which a lock command names, or `None` where one of `filters`
/// leaves the path out, emitting a `LoreEvent::FilterExclude` there. The path is asked about as the
/// kind the tree holds there, and is past the ignore slot where the tree tracks it
/// ([`State::tracks`]). [`lock_path_filtered`] says what the ignore rules alone answer for a path the
/// tree doesn't hold.
pub async fn lock_path_node(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    path: &RelativePath,
    filters: FilterMode,
) -> Result<Option<Result<Node, StateError>>, StateError> {
    let node = tree.find_node(repository.clone(), path.as_str()).await;
    lock_path_filtered(repository, tree, path, node, filters).await
}

/// `node`, which `tree` holds at `path`, through its links where `path` crosses one, or `None`
/// where one of `filters` leaves `path` out, as [`lock_path_node`] decides it, for a caller that has
/// found the node already.
///
/// Where `filters` is the ignore rules alone, a path the tree doesn't hold is left out where they
/// ignore a directory or a file there, whatever they include below it, and a node whose read failed
/// is answered as it is.
///
/// The tree is read again only where a filter would leave out a path the tree holds, a cold path,
/// which is boxed.
pub async fn lock_path_filtered(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    path: &RelativePath,
    node: Result<Node, StateError>,
    filters: FilterMode,
) -> Result<Option<Result<Node, StateError>>, StateError> {
    let filter = &repository.filter;
    let is_directory = Node::asked_as_directory(node.as_ref().ok());
    if let Err(err) = &node
        && filters == FilterMode::Ignore
    {
        let ignored = err.is_node_not_found()
            && (filter.excludes(path, true, filters) || filter.excludes(path, false, filters));
        let left_out = Filter::emit(path, ignored.then_some(FilterReason::Ignore));
        return Ok((!left_out).then_some(node));
    }
    if !filter.excludes_tree(path, is_directory, filters) {
        return Ok(Some(node));
    }
    let tracked = node.is_ok()
        && Box::pin(tree.relative_path_tracked_as(repository.clone(), ROOT_NODE, path.as_str()))
            .await?
            .is_some();
    let filters = filters.union(FilterMode::KeepTracked).at(tracked);
    if filter.emit_excludes(path, is_directory, filters) {
        return Ok(None);
    }
    Ok(Some(node))
}

/// The resource the original lock service names the file at `path` of `branch` by: the branch,
/// the BLAKE3 hash of the path and the path itself. Takes the path as an owned string where the
/// caller has one, so the resource keeps it without a copy.
pub fn assemble_resource_for_path(path: impl Into<String>, branch: BranchId) -> lock::LockResource {
    let description = path.into();
    let hash = hash::hash_slice(description.as_bytes());
    lock::LockResource {
        branch,
        hash,
        description,
    }
}

/// Folds per-batch outcomes into the collected items, the count of successful
/// batches, and the error of one failing batch, which carries the reason the
/// remote refused it. Batches complete out of order, so which failing batch the
/// error comes from is unspecified. `capacity` sizes the item vector up front
/// and is an upper bound on what the batches return.
pub fn fold_batch_results<T, E>(
    batch_results: Vec<Result<Vec<T>, E>>,
    capacity: usize,
) -> (Vec<T>, usize, Option<E>) {
    let mut items = Vec::with_capacity(capacity);
    let mut num_success = 0;
    let mut first_error = None;
    for batch_result in batch_results {
        match batch_result {
            Ok(mut batch_items) => {
                items.append(&mut batch_items);
                num_success += 1;
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    (items, num_success, first_error)
}
