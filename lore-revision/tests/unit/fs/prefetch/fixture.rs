// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The trees with more nodes than one node block holds, which the prefetch tests and the FUSE
//! provider's tests share.

use std::sync::Arc;

use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_storage::TypedBytes;

/// The paths of a tree of more nodes than one node block holds: `b.txt`, then the files of `big`.
pub(crate) fn more_than_a_block() -> Vec<String> {
    std::iter::once("b.txt".to_string())
        .chain((0..600).map(|file| format!("big/{file:03}.txt")))
        .collect()
}

/// The revision `stored` holds of `repository`, read anew with no block loaded, and the addresses
/// of its node blocks.
pub(crate) async fn read_anew(
    repository: &Arc<RepositoryContext>,
    stored: lore_base::types::Hash,
) -> (Arc<State>, Vec<lore_base::types::Hash>) {
    let state = State::deserialize(repository.clone(), stored)
        .await
        .expect("reading the stored revision");
    let blocks = state
        .node_block_address_list(repository.clone())
        .await
        .expect("reading the node block addresses")
        .as_type_slice::<lore_base::types::Hash>()
        .to_vec();
    (state, blocks)
}

/// The revision `stored` holds of `repository`, read anew with no block loaded, after which the
/// store fails each read of the state's second node block.
pub(crate) async fn with_second_block_unreadable(
    repository: &Arc<RepositoryContext>,
    store: &crate::paged_remote::CountingStore,
    stored: lore_base::types::Hash,
) -> Arc<State> {
    let (state, blocks) = read_anew(repository, stored).await;
    assert!(blocks.len() > 1, "the tree fills more than one node block");
    store.fail_reads_of([blocks[1]]);
    state
}
