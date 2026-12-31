// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::StreamExt;
use lore_base::types::TypedBytes;

use crate::lore::Hash;
use crate::node::NodeBlock;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::node::RefusedSlot;
use crate::repository::RepositoryContext;
use crate::runtime::check_cancelled;
use crate::state::State;
use crate::state::StateError;

/// The node blocks [`first_refused_introduced_name`] reads at once.
const BLOCKS_IN_FLIGHT: usize = 64;

/// The bytes of names past which the path of a [`RefusedName`] is cut short.
#[lore_macro::test_pub]
const MAX_REFUSED_PATH_BYTES: usize = 4096;

/// A node whose name the store rules refuse, and the path it sits at, each name read lossily
/// where it is not UTF-8, cut short at [`MAX_REFUSED_PATH_BYTES`] ([`refused_name`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedName {
    pub node: NodeID,
    pub path: String,
}

/// The first node of `state`, in block and slot order, whose name `state` introduces against
/// `parent` and the store rules refuse: not UTF-8, or refused by
/// [`crate::node::validate_node_name_for_store`]. A
/// name is introduced where `parent`'s block at the same position does not hold a node in the same
/// slot under the same bytes. The root holds no name and is not checked, so a revision that
/// changes the root's block reads no block of `parent` for it.
///
/// A revision's blocks keep their positions in the revisions edited from it, so only the blocks
/// whose stored address differs from `parent`'s at the same position are read, with their name
/// tables, [`BLOCKS_IN_FLIGHT`] at a time; `parent`'s block is read only for a name the rules
/// refuse. Stops at the first refused name, dropping the reads still in flight before it reads the
/// node's path: one of them may be of a block the path is in, which its reader has to itself
/// meanwhile.
///
/// Only `parent` is compared with: a name a revision below it introduced is taken as stored, so
/// a pushed revision on a parent that was never checked itself passes the names that parent
/// holds.
///
/// Only the slots below each block's stored node count are scanned: a slot at or past it that a
/// chain of children still reaches is not checked here, and a read skips its node when its name is
/// refused.
pub async fn first_refused_introduced_name(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent: &Arc<State>,
) -> Result<Option<RefusedName>, StateError> {
    let (ours, theirs) = tokio::try_join!(
        state.node_block_address_list(repository.clone()),
        parent.node_block_address_list(repository.clone()),
    )?;
    let (ours, theirs) = (ours.as_type_slice::<Hash>(), theirs.as_type_slice::<Hash>());
    let changed = (0..state.block_count()).filter(|&index| ours.get(index) != theirs.get(index));
    let mut blocks = futures::stream::iter(changed)
        .map(|index| first_refused_in_block(repository, state, parent, index))
        .buffered(BLOCKS_IN_FLIGHT);
    loop {
        check_cancelled()?;
        let Some(found) = blocks.next().await else {
            return Ok(None);
        };
        if let Some(node) = found? {
            drop(blocks);
            return Ok(Some(Box::pin(refused_name(repository, state, node)).await?));
        }
    }
}

/// [`first_refused_introduced_name`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub extern "C" fn first_refused_introduced_name_stacked_in_debug<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a Arc<State>,
    parent: &'a Arc<State>,
) -> impl Future<Output = Result<Option<RefusedName>, StateError>> + Send + 'a {
    first_refused_introduced_name(repository, state, parent)
}

/// The first node of `state`'s block `index` whose name the store rules refuse and `parent`'s
/// block at `index` does not hold in the same slot ([`parent_block`]); a name lying outside its
/// name table is held by no parent. `parent`'s block is read once, for the first refused name.
async fn first_refused_in_block(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent: &Arc<State>,
    index: usize,
) -> Result<Option<NodeID>, StateError> {
    let block = state
        .block_with_nametable(repository.clone(), index)
        .await?;
    let mut parent_read = false;
    let mut held = None;
    let mut start = usize::from(NodeBlock::node_id(index, 0) == ROOT_NODE);
    loop {
        let (slot, name) = match block.first_refused_name(start) {
            None => return Ok(None),
            Some(RefusedSlot::Unreadable(slot)) => {
                return Ok(Some(NodeBlock::node_id(index, slot)));
            }
            Some(RefusedSlot::Named { slot, name }) => (slot, name),
        };
        if !parent_read {
            held = Box::pin(parent_block(repository, parent, index)).await?;
            parent_read = true;
        }
        let parent_holds = held
            .as_ref()
            .is_some_and(|held: &Arc<NodeBlock>| held.holds_name_hashed(slot, name));
        if !parent_holds {
            return Ok(Some(NodeBlock::node_id(index, slot)));
        }
        start = slot + 1;
    }
}

/// `parent`'s block `index`, with its name table, or `None` past its last block.
///
/// A cold path, boxed by its caller: only a block holding a name the store rules refuse reaches
/// it.
async fn parent_block(
    repository: &Arc<RepositoryContext>,
    parent: &Arc<State>,
    index: usize,
) -> Result<Option<Arc<NodeBlock>>, StateError> {
    if index >= parent.block_count() {
        return Ok(None);
    }
    Ok(Some(
        parent
            .block_with_nametable(repository.clone(), index)
            .await?,
    ))
}

/// `node` and the path it sits at in `state`, each name read lossily and a name lying outside its
/// name table read as U+FFFD. The walk up the parents stops at the root, at a node outside the
/// tree, or once the path holds [`MAX_REFUSED_PATH_BYTES`] bytes of names, cutting the name that
/// reaches the bound ([`shown_within`]) and marking the names left out with `...`, so a pushed tree
/// of any depth, whose parents form a cycle, or holding a name of any length, names a path of at
/// most [`MAX_REFUSED_PATH_BYTES`] bytes and the marks.
///
/// A cold path, boxed by its callers or reached through a boxed caller: only a refused node reaches
/// it.
pub(crate) async fn refused_name(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node: NodeID,
) -> Result<RefusedName, StateError> {
    let mut names = Vec::new();
    let mut length = 0;
    let mut current = node;
    while current.is_valid_node_id() && NodeBlock::index(current) < state.block_count() {
        if length >= MAX_REFUSED_PATH_BYTES {
            names.push("...".to_string());
            break;
        }
        check_cancelled()?;
        let block = state
            .block_with_nametable(repository.clone(), NodeBlock::index(current))
            .await?;
        let room = MAX_REFUSED_PATH_BYTES - length;
        let (parent_node, name) = block.read_node_names(current, |record, names| {
            let name = match names.bytes_of(record) {
                Some(bytes) => shown_within(bytes, room),
                None => char::REPLACEMENT_CHARACTER.to_string(),
            };
            (record.parent, name)
        });
        length += name.len() + 1;
        names.push(name);
        current = parent_node;
    }
    names.reverse();
    Ok(RefusedName {
        node,
        path: names.join("/"),
    })
}

/// The bytes `name` read lossily, cut to at most `room` bytes of text and marked with `...` where
/// cut. Reads no more of `name` than `room` bytes, as a byte not UTF-8 reads as U+FFFD, three bytes
/// of text.
fn shown_within(name: &[u8], room: usize) -> String {
    let mut shown = String::from_utf8_lossy(&name[..name.len().min(room)]).into_owned();
    if shown.len() > room || name.len() > room {
        shown.truncate(shown.floor_char_boundary(room));
        shown.push_str("...");
    }
    shown
}
