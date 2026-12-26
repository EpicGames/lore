// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Renumbering: moving a node's record to another slot of the node blocks, which gives the node
//! another node ID and keeps everything else about it.

use std::sync::Arc;

use lore_error_set::prelude::*;
use zerocopy::IntoBytes;

use super::detach::IfUnchanged;
use super::locks::BlockLocks;
use super::locks::ChainPosition;
use super::locks::Predecessor;
use crate::errors::InvalidArguments;
use crate::errors::NodeNotFound;
use crate::interface::LoreNodeType;
use crate::node;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::SiblingCycleGuard;
use crate::repository::RepositoryContext;
use crate::state::REATTACH_CHANGES;
use crate::state::State;
use crate::state::StateError;

/// Where [`State::node_renumber`] takes the node's new slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenumberTo {
    /// A free slot of the block at this index, which may be the node's own.
    Block(usize),
    /// The first slot of a new block, which goes to the head of the tree's unused chain.
    FreshBlock,
}

impl State {
    /// Moves `node_id`'s record to a free slot `to` names and answers the node's new ID, under an
    /// exclusive claim with nothing else running on the State, and where no chain mark, listing or
    /// copy of the node's ID another caller holds outlives the call: the slot it leaves may be
    /// taken again.
    ///
    /// The node keeps its name, flags, mode, address, size and file metadata record, and its place
    /// in its directory's chain: its predecessor's `sibling`, or the directory's `child` where it
    /// heads the chain, names the new slot in the section that clears the new slot's `Discarded`
    /// and frees the old slot, which keeps its name and file metadata record as a freed slot
    /// does. A renumbered directory keeps its children, each of which names the new slot as its
    /// parent right after that section. The node, its directory, its predecessor and every child's
    /// block are read before the section, and nothing awaits from the section to the last child,
    /// so no cancellation leaves a directory half moved. A call dropped before the section leaves
    /// the new slot in flight, holding no child, for the next sweep; a call that fails releases it.
    ///
    /// A node its directory's chain doesn't reach when read fails the call as internal before it
    /// takes a slot. The call fails as internal where, since they were read, the node left its
    /// place in its directory's chain or was renamed; its slot is flagged `Discarded` or holds a
    /// node of another kind; its directory's slot holds no directory, or one flagged `Discarded`;
    /// or, for a directory, its own chain changed (`publish_renumbered`, `walked_children_hold`).
    /// A file, or a directory holding no child where none was walked, that took the node's slot
    /// with its name and place is renumbered as it stands then. Counts the change on the parent's
    /// chain and skips its log forward, as the clause Counts and logs says.
    ///
    /// No block but the head of the unused chain gives up its last free slot, so no full block
    /// stands on the chain behind the head (Persistence): such a block, a block with no free slot
    /// and a block the tree doesn't hold are [`InvalidArguments`] ([`Self::renumber_slot_free`]).
    /// The root, [`INVALID_NODE`](crate::node::INVALID_NODE) and a link, which the revision's list
    /// of links names by ID, are refused as [`InvalidArguments`], and a detached node, a node whose
    /// directory is detached, or a slot that holds none as [`NodeNotFound`]. A name the new slot's
    /// block can't store, or a new block past the tree's limit, fails the call as `Oversized`.
    pub fn node_renumber<'a>(
        &'a self,
        repository: &'a Arc<RepositoryContext>,
        node_id: NodeID,
        to: RenumberTo,
    ) -> impl Future<Output = Result<NodeID, StateError>> + 'a {
        self.node_renumber_after_walk(repository, node_id, to, async || {})
    }

    /// [`Self::node_renumber`], running `after_walk` once it has read the node, its directory, its
    /// predecessor and its children, and before it reads the node's file metadata record and takes
    /// the new slot.
    pub async fn node_renumber_after_walk(
        &self,
        repository: &Arc<RepositoryContext>,
        node_id: NodeID,
        to: RenumberTo,
        after_walk: impl AsyncFnOnce(),
    ) -> Result<NodeID, StateError> {
        debug_assert!(!self.is_served(), "a served State renumbers no node");
        if !node_id.is_valid_node_id() {
            return Err(StateError::from(InvalidArguments {
                reason: "the node ID names no node to renumber".into(),
            }));
        }
        let block_index = NodeBlock::index(node_id);
        let block_count = match self.with_loaded_tree(|tree| tree.block_count) {
            Some(block_count) => block_count,
            None => self.tree(repository.clone()).await?.block_count,
        };
        if block_index >= block_count as usize {
            return Err(NodeNotFound.into());
        }
        let block = self
            .block_with_nametable(repository.clone(), block_index)
            .await?;
        if Node::index(node_id) >= block.read().node_count() {
            return Err(NodeNotFound.into());
        }
        let (record, name, changes) = block.read_node_and_name(node_id, |record, name| {
            (
                *record,
                name.map(str::to_owned),
                block.chain_changes(Node::index(node_id)),
            )
        });
        if record.is_discarded() {
            return Err(NodeNotFound.into());
        }
        let name = name.forward::<StateError>("reading the name of the node to renumber")?;
        if record.is_link() {
            return Err(StateError::from(InvalidArguments {
                reason: "a link keeps its node ID".into(),
            }));
        }
        let parent = record.parent;
        let parent_block = self
            .block(repository.clone(), NodeBlock::index(parent))
            .await?;
        if parent_block.node(Node::index(parent)).is_discarded() {
            return Err(NodeNotFound.into());
        }
        let (position, _) = self
            .find_predecessor(repository.clone(), parent, &parent_block, node_id)
            .await?;
        let ChainPosition::Found(predecessor, predecessor_block) = position else {
            return Err(StateError::internal(format!(
                "node {node_id} is not in the chain of its parent {parent}"
            )));
        };
        let (children, chain) = if record.is_directory() {
            (
                self.renumbered_children(repository, node_id, record.child())
                    .await?,
                Some(IfUnchanged::new(block.clone(), node_id, changes)),
            )
        } else {
            (Vec::new(), None)
        };
        after_walk().await;
        let metadata = self
            .try_block_file_metadata_existing(
                repository.clone(),
                NodeFileMetadataBlock::index(node::node_to_file_metadata(node_id)),
            )
            .await?
            .map(|block| {
                block.node(NodeFileMetadata::index(node::node_to_file_metadata(
                    node_id,
                )))
            });

        let new_id = self.grab_renumbered_slot(repository, to).await?;
        let filled = self
            .fill_renumbered_slot(repository, new_id, parent, &record, &name, metadata)
            .await;
        let new_block = match filled {
            Ok(new_block) => new_block,
            Err(error) => {
                return Err(self
                    .release_on_error(repository.clone(), new_id, error)
                    .await);
            }
        };

        let published = (chain.is_none() || walked_children_hold(&block, node_id, &children))
            && self.publish_renumbered(
                (parent, &parent_block),
                (predecessor, predecessor_block.as_ref()),
                (node_id, record.node_type(), &name, &block, chain.as_ref()),
                (new_id, &new_block),
            );
        if !published {
            let error = StateError::internal(format!(
                "node {node_id} changed while it was renumbered: it left the chain of its parent \
                 {parent} or was replaced in it, was renamed or discarded, its parent was detached \
                 or replaced in its slot, or its own chain changed"
            ));
            return Err(self
                .release_on_error(repository.clone(), new_id, error)
                .await);
        }

        for (child, child_block) in &children {
            let child = *child;
            let dirtied = {
                let mut writer = child_block.write();
                writer.node(Node::index(child)).parent = new_id;
                writer.mark_dirty()
            };
            if dirtied {
                self.block_modified(child_block.clone(), NodeBlock::index(child));
            }
        }
        Ok(new_id)
    }

    /// The section of [`Self::node_renumber`] under the write locks of the parent's, the
    /// predecessor's, the old and the new slot's blocks. It goes ahead where the node's slot holds
    /// a node of `kind` (the kind read before the walk) not flagged `Discarded` and naming
    /// `parent` as its parent; `parent`'s slot holds a directory not flagged `Discarded`; the
    /// predecessor still reaches the node; the node still has `name`, the name the new slot holds
    /// ([`holds_name`]); and, for a directory, `chain` holds (its chain counted no change since its
    /// record was read, before its children were walked). The new slot then takes the node's
    /// record but for the name it holds already, and its place in the chain, the change is counted
    /// on the parent's chain and its log skipped forward, as the clause Counts and logs says, and
    /// the old slot is freed. Answers whether it did.
    fn publish_renumbered(
        &self,
        (parent, parent_block): (NodeID, &Arc<NodeBlock>),
        (predecessor, predecessor_block): (Predecessor, Option<&Arc<NodeBlock>>),
        (node_id, kind, name, block, chain): (
            NodeID,
            LoreNodeType,
            &str,
            &Arc<NodeBlock>,
            Option<&IfUnchanged>,
        ),
        (new_id, new_block): (NodeID, &Arc<NodeBlock>),
    ) -> bool {
        let mut locks = BlockLocks::lock([
            Some((NodeBlock::index(parent), parent_block)),
            predecessor.locked(predecessor_block),
            Some((NodeBlock::index(node_id), block)),
            Some((NodeBlock::index(new_id), new_block)),
        ]);
        let Some(current) = locks
            .node(node_id)
            .filter(|current| {
                !current.is_discarded() && current.node_type() == kind && current.parent == parent
            })
            .filter(|_| {
                locks
                    .node(parent)
                    .is_some_and(|record| record.is_directory() && !record.is_discarded())
            })
            .filter(|_| chain.is_none_or(|chain| chain.holds(block, node_id)))
            .filter(|_| holds_name(&mut locks, node_id, name))
            .filter(|_| predecessor.reaches(&mut locks, parent, node_id))
        else {
            locks.release(self);
            return false;
        };
        if let Some(target) = locks.node_mut(new_id) {
            let (name_offset, name_length) = (target.name_offset, target.name_length);
            *target = current;
            target.name_offset = name_offset;
            target.name_length = name_length;
        }
        predecessor.set(&mut locks, parent, new_id);
        locks.note_unlogged(parent, REATTACH_CHANGES + 1);
        if let Some(held) = locks.entry(node_id) {
            held.writer
                .discard_node(NodeBlock::index(node_id), Node::index(node_id));
            held.written = true;
        }
        locks.release(self);
        true
    }

    /// The children of directory `directory` along its chain from `head`, each with its block.
    async fn renumbered_children(
        &self,
        repository: &Arc<RepositoryContext>,
        directory: NodeID,
        head: Option<NodeID>,
    ) -> Result<Vec<(NodeID, Arc<NodeBlock>)>, StateError> {
        let mut children = Vec::new();
        let mut cycle = SiblingCycleGuard::new(directory);
        let mut current = head;
        while let Some(child) = current {
            cycle.observe(child).map_err(StateError::from)?;
            let block = self
                .block(repository.clone(), NodeBlock::index(child))
                .await?;
            current = block.node(Node::index(child)).sibling();
            children.push((child, block));
        }
        Ok(children)
    }

    /// Whether block `index` can give up a free slot to a renumbered node: the tree holds it, and
    /// it has at least two, or it is the head of the unused chain and has one.
    pub async fn renumber_slot_free(
        &self,
        repository: &Arc<RepositoryContext>,
        index: usize,
    ) -> Result<bool, StateError> {
        Ok(self.renumber_block(repository, index).await?.is_some())
    }

    /// Block `index`, where it can give up a free slot to a renumbered node
    /// ([`Self::renumber_slot_free`]).
    async fn renumber_block(
        &self,
        repository: &Arc<RepositoryContext>,
        index: usize,
    ) -> Result<Option<Arc<NodeBlock>>, StateError> {
        let block_count = match self.with_loaded_tree(|tree| tree.block_count) {
            Some(block_count) => block_count,
            None => self.tree(repository.clone()).await?.block_count,
        };
        if index >= block_count as usize {
            return Ok(None);
        }
        let block = self.block(repository.clone(), index).await?;
        let free = block.read().node_block().free_slots();
        let gives = free >= 2 || (free == 1 && self.unused_head() as usize == index);
        Ok(gives.then_some(block))
    }

    /// Takes the slot [`Self::node_renumber`] moves a node to, flagged `Discarded` and its block
    /// flagged for the next sweep, as every grab leaves a slot.
    async fn grab_renumbered_slot(
        &self,
        repository: &Arc<RepositoryContext>,
        to: RenumberTo,
    ) -> Result<NodeID, StateError> {
        let target = match to {
            RenumberTo::Block(target) => target,
            RenumberTo::FreshBlock => return self.grab_fresh_block_slot(repository).await,
        };
        self.renumber_block(repository, target)
            .await?
            .and_then(|block| self.try_grab_in(&block, target))
            .ok_or_else(|| {
                StateError::from(InvalidArguments {
                    reason: format!("block {target} can give up no free slot"),
                })
            })
    }

    /// Takes the first slot of a new block and puts the block at the head of the unused chain,
    /// after retiring the full blocks at its head, so no full block stands behind it. The head it
    /// goes in front of gives up its mark of a slot freed while it was full: on the chain behind
    /// the new head, a save would thread it there a second time, closing a cycle in the chain.
    async fn grab_fresh_block_slot(
        &self,
        repository: &Arc<RepositoryContext>,
    ) -> Result<NodeID, StateError> {
        let _permit = self.acquire_unused().await?;
        loop {
            let head = self.unused_head();
            if head as usize >= self.block_count() {
                break;
            }
            let block = self.block(repository.clone(), head as usize).await?;
            {
                let mut writer = block.write();
                if !writer.is_full() {
                    writer.take_first_unused_node();
                    break;
                }
            }
            self.retire_full_block(head, &block);
        }
        self.grab_in_fresh_block()
    }

    /// Fills the grabbed slot `node_id` with `record`, named `name`, below `parent`, still
    /// `Discarded` and holding no child, and gives it `metadata`, the file metadata record of the
    /// slot it leaves, or a zero record where that record is zero or its block stores none, without
    /// adding a file metadata block to hold a zero record. Answers the slot's block. It stands
    /// beside the slot preparation every add runs (`prepare_child`) rather than generalizing it:
    /// that one is on every add's path and copies no file metadata record.
    async fn fill_renumbered_slot(
        &self,
        repository: &Arc<RepositoryContext>,
        node_id: NodeID,
        parent: NodeID,
        record: &Node,
        name: &str,
        metadata: Option<NodeFileMetadata>,
    ) -> Result<Arc<NodeBlock>, StateError> {
        let metadata_node = node::node_to_file_metadata(node_id);
        let metadata_index = NodeFileMetadataBlock::index(metadata_node);
        let metadata = metadata.filter(|kept| kept.as_bytes().iter().any(|&byte| byte != 0));
        let metadata_block = match metadata {
            Some(_) => Some(
                self.block_file_metadata(repository.clone(), metadata_index)
                    .await?,
            ),
            None => {
                self.try_block_file_metadata_existing(repository.clone(), metadata_index)
                    .await?
            }
        };
        let block = self
            .initialize_node(repository.clone(), node_id, parent, record, name)
            .await?;
        if let Some(metadata_block) = metadata_block {
            let dirtied = {
                let mut writer = metadata_block.write();
                let target = writer.node(NodeFileMetadata::index(metadata_node));
                let wanted = metadata.unwrap_or_else(zerocopy::FromZeros::new_zeroed);
                target.as_bytes() != wanted.as_bytes() && {
                    *target = wanted;
                    writer.mark_dirty()
                }
            };
            if dirtied {
                self.block_file_metadata_modified(metadata_block, metadata_index);
            }
        }
        Ok(block)
    }
}

/// Whether the chain of directory `directory`, its record in `block`, holds exactly `children`, in
/// order, none flagged `Discarded` and each naming `directory` as its parent, so that writing each
/// one's parent reaches every child of `directory` and no other node. The chain's count doesn't
/// show a child freed by an exclusive discard, which counts nothing (Counts and logs); the
/// renumbering's new slot or another node may have taken that child's slot. Answers false where
/// the directory's record is flagged `Discarded` or is not a directory.
fn walked_children_hold(
    block: &NodeBlock,
    directory: NodeID,
    children: &[(NodeID, Arc<NodeBlock>)],
) -> bool {
    let record = block.node(Node::index(directory));
    if !record.is_directory() || record.is_discarded() {
        return false;
    }
    let mut next = record.child();
    for (child, child_block) in children {
        if next != Some(*child) {
            return false;
        }
        let child_record = child_block.node(Node::index(*child));
        if child_record.parent != directory || child_record.is_discarded() {
            return false;
        }
        next = child_record.sibling();
    }
    next.is_none()
}

/// Whether node `node_id`, as `locks` hold it, still stores `name`, the name read for the new
/// slot.
fn holds_name(locks: &mut BlockLocks<'_>, node_id: NodeID, name: &str) -> bool {
    locks.entry(node_id).is_some_and(|held| {
        held.writer.node_name_bytes(Node::index(node_id)) == Some(name.as_bytes())
    })
}
