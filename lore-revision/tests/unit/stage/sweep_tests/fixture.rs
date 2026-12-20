// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::state::State;

/// Whether `node`'s slot holds no node in `state`: on its block's free list or past its count.
pub(crate) async fn freed(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
) -> bool {
    let block = state
        .block(repository.clone(), NodeBlock::index(node))
        .await
        .expect("the slot's block loads");
    let reader = block.read();
    let data = reader.node_block();
    let index = Node::index(node);
    if index >= data.node_count as usize {
        return true;
    }
    let mut at = data.node_unused as usize;
    for _ in 0..data.node_unused_count {
        if at == index {
            return true;
        }
        at = data.node[at].sibling as usize;
    }
    false
}

/// Takes a slot from the block of `parent` in `state` and never publishes it, as an add
/// dropped right after its grab leaves one: `Discarded`, on no free list and in no chain.
pub(crate) async fn leak_a_slot(
    state: &State,
    repository: &Arc<RepositoryContext>,
    parent: NodeID,
) -> NodeID {
    let index = NodeBlock::index(parent);
    let block = state
        .block(repository.clone(), index)
        .await
        .expect("the block loads");
    let leaked = state
        .try_grab_in(&block, index)
        .expect("the block has a slot to take");
    assert!(
        !freed(state, repository, leaked).await,
        "the slot taken holds a node"
    );
    leaked
}

/// The staged State, its slot leaked by a dropped add saved into the staged anchor as an
/// earlier session leaves one. The slot.
pub(crate) async fn staged_with_a_leaked_slot(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
) -> NodeID {
    let staged = lore_revision::instance::load_staged_revision(repository)
        .await
        .expect("the staged anchor reads")
        .expect("something is staged");
    let state = State::deserialize(repository.clone(), staged)
        .await
        .expect("the staged State loads");
    let leaked = leak_a_slot(&state, repository, ROOT_NODE).await;
    let saved = state
        .serialize(repository.clone(), token)
        .await
        .expect("the staged State saves");
    lore_revision::instance::store_staged_anchor(repository, saved)
        .await
        .expect("the staged anchor stores");
    leaked
}
