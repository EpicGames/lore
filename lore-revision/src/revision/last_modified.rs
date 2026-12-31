// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The revision that last modified a file in a revision's history, and the revision that produced
//! the file's content.
//!
//! Committing a revision records, in its file metadata, the last change of each node on the line of
//! each parent, as of that parent: `revision[0]` and `node[0]` for the first parent, `revision[1]`
//! and `node[1]` for the second. A merge whose tree was built from its other parent, as a sync of a
//! divergent branch commits, records the line of that tree in the first slot of a node that line
//! alone changed. Stored merges can do so for a node both lines hold alike too, so a reader can't
//! take the first slot of such a merge for the first parent's line. A revision's own changes are
//! recorded in its delta alone, until a revision is committed on top of it.

use std::sync::Arc;

use lore_base::types::Context;

use crate::errors::MaxHistorySearchDepth;
use crate::lore::*;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeDelta;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeID;
use crate::node::node_to_file_metadata;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::state::State;
use crate::state::StateError;

/// What the delta of a revision records for a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Here {
    /// The delta records no change to the node other than a deletion.
    Unchanged,
    /// The delta records a change to the node, which `added` says added its file without a merge.
    Changed { added: bool },
}

impl Here {
    /// What the delta entry `delta`, a change other than a deletion, records.
    pub fn of(delta: &NodeDelta) -> Self {
        Here::Changed {
            added: super::added_without_merge(delta.action, delta.flags),
        }
    }
}

/// The revision that last modified a file, as a revision's history records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastModified {
    /// The revision, zero where the history records none.
    pub revision: Hash,
    /// The file's node ID in that revision.
    pub node: NodeID,
    /// Whether that revision added the file without a merge, so that no history of the file
    /// precedes it.
    pub added: bool,
}

/// The most recent revision that changed the content or the entry of `node` in the history of
/// `state`, `state` itself included.
///
/// A change the delta of `state` records answers `state` ([`State::node_change`], which scans the
/// delta and passes over deletions). Otherwise the file metadata of `state` answers the last
/// change its first slot records (`revision[0]`): on the first parent's line, or, for a tree built
/// from the other parent, possibly on that tree's line. Costs one read of the delta and, where it
/// doesn't name the node, one file metadata block.
pub async fn last_modified_revision(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node: NodeID,
) -> Result<LastModified, StateError> {
    let here = match state.node_change(repository.clone(), node).await? {
        Some(delta) => Here::of(&delta),
        None => Here::Unchanged,
    };
    last_modified_revision_given(repository, state, node, here).await
}

/// [`last_modified_revision`], for a caller that knows what the delta of `state` records for
/// `node`: from [`DeltaNodes`] for many nodes of one state, or from a read of its own.
pub async fn last_modified_revision_given(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node: NodeID,
    here: Here,
) -> Result<LastModified, StateError> {
    match here {
        Here::Changed { added } => Ok(LastModified {
            revision: state.revision(),
            node,
            added,
        }),
        Here::Unchanged => {
            let history = recorded_history(repository, state, node).await?;
            Ok(LastModified {
                revision: history.revision[0],
                node: history.node[0],
                added: super::added_without_merge(history.action[0], history.flags[0]),
            })
        }
    }
}

/// The file metadata record of `node` in `state`: the last change on each parent's line, as of
/// that parent.
pub(crate) async fn recorded_history(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node: NodeID,
) -> Result<NodeFileMetadata, StateError> {
    let block = state
        .block_file_metadata(repository.clone(), history_block(node))
        .await?;
    Ok(history_in(&block, node))
}

/// The index of the file metadata block that holds the record of `node`.
pub(crate) fn history_block(node: NodeID) -> usize {
    NodeFileMetadataBlock::index(node_to_file_metadata(node))
}

/// The file metadata record of `node` in `block`, the block [`history_block`] names.
pub(crate) fn history_in(block: &NodeFileMetadataBlock, node: NodeID) -> NodeFileMetadata {
    *block
        .read()
        .node(NodeFileMetadata::index(node_to_file_metadata(node)))
}

/// The nodes the delta of one revision changes, other than by deletion, read once to answer
/// [`last_modified_revision_given`] for many nodes of the revision: the set-shaped form of
/// [`State::node_change`], which scans the delta on every call. A node the delta lists more than
/// once is answered from its first entry other than a deletion, as [`State::node_change`] answers
/// it. Costs one read of the delta, an unstable sort of the node and the place in the delta of each
/// entry other than a deletion, eight bytes, compacted in place to the four bytes held per changed
/// node, four more per node added without a merge, and per node asked about a binary search, and
/// a second for a node the delta changes.
#[derive(Debug)]
pub struct DeltaNodes {
    /// The changed nodes, sorted.
    changed: Vec<NodeID>,
    /// The changed nodes whose change added their file without a merge, sorted.
    added: Vec<NodeID>,
}

impl DeltaNodes {
    /// The changes the delta of `state` records.
    pub async fn of(
        repository: &Arc<RepositoryContext>,
        state: &State,
    ) -> Result<Self, StateError> {
        let delta = state
            .delta_block(repository.clone())
            .await?
            .to_aligned::<NodeDelta>();
        Ok(Self::of_entries(delta.as_type_slice::<NodeDelta>()))
    }

    /// The changes `entries`, a delta in its order, records.
    #[lore_macro::test_pub]
    pub(crate) fn of_entries(entries: &[NodeDelta]) -> Self {
        let mut first: Vec<(NodeID, u32)> = (0u32..)
            .zip(entries)
            .filter(|(_, entry)| entry.action != crate::change::FileAction::Delete as u16)
            .map(|(place, entry)| (entry.node, place))
            .collect();
        first.sort_unstable();
        first.dedup_by_key(|&mut (node, _)| node);
        let mut adds = 0;
        // The place is reused for the added flag, so each delta entry is read once.
        for (_, place) in &mut first {
            let entry = &entries[*place as usize];
            let added = super::added_without_merge(entry.action, entry.flags);
            adds += usize::from(added);
            *place = u32::from(added);
        }
        let mut added = Vec::with_capacity(adds);
        added.extend(
            first
                .iter()
                .filter(|&&(_, added)| added != 0)
                .map(|&(node, _)| node),
        );
        let mut changed: Vec<NodeID> = first.into_iter().map(|(node, _)| node).collect();
        changed.shrink_to_fit();
        Self { changed, added }
    }

    /// What the delta records for `node`.
    pub fn here(&self, node: NodeID) -> Here {
        if self.changed.binary_search(&node).is_err() {
            return Here::Unchanged;
        }
        Here::Changed {
            added: self.added.binary_search(&node).is_ok(),
        }
    }
}

/// The candidates for the revision that produced a file's content, as [`producing_revision`]
/// finds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProducingRevision {
    /// The revision that authored the content, past every revision that only carried it.
    pub revision: Hash,
    /// The file's node ID at `revision`.
    pub node: NodeID,
    /// The first merge the lookup stepped past that took the file from its other parent, with the
    /// file's node ID there: a merge it stepped past through its second slot, whose first slot
    /// names no revision, or a node that doesn't hold the file, or other content. `None` where it
    /// stepped past no such merge.
    pub merge: Option<(Hash, NodeID)>,
    /// Whether the lookup stepped past `K_c`, the first slot of the file's history at `state`,
    /// through `K_c`'s own first slot, so that `K_c` only carried the content, as a rename, a
    /// metadata change, or a merge that kept its first side's content does. A merge that took the
    /// file from its other parent changed it on its branch's line, and the lookup stepping past it
    /// through its second slot leaves this false.
    pub stepped_past_first: bool,
}

/// The candidates for the revision that produced the content `node` holds in `state`: from the
/// [last-modified revision](last_modified_revision), past every revision that only carried the
/// content, the one that authored it, and the first merge stepped past that took the file from its
/// other parent. A merge that took the file unchanged from one side carries it, as does a revision
/// that changed only the file's path or metadata: the lookup steps to whichever recorded slot
/// (`revision[0]` with `node[0]`, `revision[1]` with `node[1]`) holds the same file with the same
/// content, read at the node the slot records. A revision where neither does, or that added the
/// file without a merge, authored it. A merge whose first slot's revision, tree or node block the
/// store no longer holds counts as only carrying the content, as does a merge that kept its first
/// side's content. A merge built from its other parent, as a sync of a divergent branch commits,
/// records the first slot of a file that parent's line alone changed on that line, so it counts as
/// only carrying the file.
///
/// The caller of a conclusion starts the lookup, as `state`, at the holder branch's revision that a
/// push carrying the holder's work to another branch carries, its second parent, never the pushed
/// merge, which takes the file from its other parent, so a lookup from it would name itself;
/// otherwise at the concluding revision on the holder branch, of a push to it or of a release that
/// concludes. A conclusion that leaves the file's content, and whether it's deleted, as the chain
/// latest records them keeps the chain latest's revision and its `kept` mark, and only clears an
/// off-protocol marker. A conclusion that replaces no chain latest, as for backfill or a first
/// edit, names the authoring revision. Otherwise it names the first candidate, the authoring
/// revision and then the merge, that descends from the chain latest it replaces, as
/// [`descending_producer`](super::caught_up::descending_producer) tells by a walk from each, since
/// a revision's number doesn't order it against revisions on other lines; and, where neither does,
/// the revision the conclusion lands: the concluding revision on the holder branch, or the revision
/// a push that carries the holder's work lands, which may be the holder's own revision landed on
/// the target. Where that landed revision holds the file's content exactly as its first parent
/// does, as a merge that kept the holder's content over other content does, or a revision that
/// only renamed the file or changed its mode, the caller marks the chain latest
/// [`kept`](crate::lock::causal::Latest::kept), so a walk counts the holder's edit beneath it by
/// its hash ([`CaughtUpWalk`](super::caught_up::CaughtUpWalk)):
/// [`Kept::RenamedSinceEdit`](crate::lock::causal::Kept::RenamedSinceEdit) where the lookup
/// `stepped_past_first`, as it does past a rename, a metadata change, or a merge that kept its
/// first side's content, made since the holder's edit, and
/// [`Kept::Yes`](crate::lock::causal::Kept::Yes) otherwise, from a lookup started at the revision
/// the conclusion lands, so that its first slot is the entry's `K_c`: for a push that carries the
/// holder's work, a second lookup, made only where the landed revision is kept.
///
/// Steps past at most `budget` revisions, and fails with [`MaxHistorySearchDepth`] past them. A
/// slot whose revision, tree or node block the store no longer holds, or that names a node its
/// revision's tree doesn't have, is passed over, and a revision whose file history the store no
/// longer holds authored the content. The last-modified revision itself is the start, not a slot:
/// the lookup fails where the store no longer holds that revision or, where it isn't `state`, its
/// tree. It also fails where the history of `state` names a node past that revision's tree, even
/// one recording the file added there without a merge. So `repository` must read the local store
/// strictly ([`RepositoryContext::strict_local_reads`]): a context that probes the local store
/// reads a failed read as a miss, and would name a revision that only carried the content. Costs
/// the last-modified lookup, a node read of `state`, and, where the last-modified revision isn't
/// `state`, a read of that revision and of its tree. Each revision the lookup reaches, the
/// authoring one included unless it added the file without a merge, then costs its file metadata
/// block, with its tree where no earlier read loaded it, and, per slot it tries, the slot's
/// revision, that revision's tree and one node block. `stepped_past_first` costs one comparison of
/// a hash and one of a slot per step.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn producing_revision<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a Arc<State>,
    node: NodeID,
    budget: u32,
) -> impl Future<Output = Result<ProducingRevision, StateError>> + 'a {
    async move {
        let last = last_modified_revision(repository, state, node).await?;
        if last.revision.is_zero() {
            return Err(StateError::internal(
                "the file metadata records no change of the file",
            ));
        }
        let mut current = if last.revision == state.revision() {
            state.clone()
        } else {
            let current = State::deserialize(repository.clone(), last.revision).await?;
            if !in_tree(repository, &current, NodeBlock::index(last.node)).await? {
                return Err(StateError::internal(
                    "the file history names a node past its revision's tree",
                ));
            }
            current
        };
        let mut current_node = last.node;
        let mut added = last.added;
        let held = state.node(repository.clone(), node).await?.address;
        let (file, content): (Context, Hash) = (held.context, held.hash);
        let cancellation = CancellationCheck::current();
        let mut steps = 0;
        let mut first_merge = None;
        let mut start_first_slot = (last.revision != state.revision()).then_some(last.revision);
        let mut stepped_past_first = false;
        'step: loop {
            let mut first_slot_gone = false;
            cancellation.check()?;
            if added {
                break;
            }
            let Some(history) =
                gone_as_none(recorded_history(repository, &current, current_node).await)?
            else {
                break;
            };
            let first_slot = *start_first_slot.get_or_insert(history.revision[0]);
            for slot in 0..2 {
                let revision = history.revision[slot];
                if revision.is_zero() {
                    continue;
                }
                let Some(earlier) =
                    gone_as_none(State::deserialize(repository.clone(), revision).await)?
                else {
                    first_slot_gone |= slot == 0;
                    continue;
                };
                let found = node_in_tree(repository, &earlier, history.node[slot]).await;
                match slot_content(found, file)? {
                    SlotContent::Held(held) if held == content => {}
                    SlotContent::Gone => {
                        first_slot_gone |= slot == 0;
                        continue;
                    }
                    _ => continue,
                }
                steps += 1;
                if steps > budget {
                    return Err(MaxHistorySearchDepth.into());
                }
                added = super::added_without_merge(history.action[slot], history.flags[slot]);
                let stepped = std::mem::replace(&mut current, earlier);
                let stepped_node = std::mem::replace(&mut current_node, history.node[slot]);
                stepped_past_first |= slot == 0 && stepped.revision() == first_slot;
                if first_merge.is_none() && slot == 1 && !first_slot_gone {
                    first_merge = Some((stepped.revision(), stepped_node));
                }
                continue 'step;
            }
            break;
        }
        Ok(ProducingRevision {
            revision: current.revision(),
            node: current_node,
            merge: first_merge,
            stepped_past_first,
        })
    }
}

/// What a history slot's node holds of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotContent {
    /// The node holds the file, with this content.
    Held(Hash),
    /// The slot names no revision, or a node that is another file or that the revision's tree
    /// doesn't have.
    Absent,
    /// The store no longer holds the slot's revision, its tree or the node's block.
    Gone,
}

impl SlotContent {
    /// The file's content, where the node holds the file.
    pub(crate) fn content(self) -> Option<Hash> {
        match self {
            SlotContent::Held(content) => Some(content),
            SlotContent::Absent | SlotContent::Gone => None,
        }
    }
}

/// What a history slot's node holds of the file `file`, given `found`, the read of that node from
/// the slot's revision.
pub(crate) fn slot_content(
    found: Result<Option<Node>, StateError>,
    file: Context,
) -> Result<SlotContent, StateError> {
    Ok(match gone_as_none(found)? {
        None => SlotContent::Gone,
        Some(Some(found)) if found.address.context == file => SlotContent::Held(found.address.hash),
        Some(_) => SlotContent::Absent,
    })
}

/// Node `node` of `state`, `None` where the tree of `state` has no such node.
async fn node_in_tree(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node: NodeID,
) -> Result<Option<Node>, StateError> {
    if !in_tree(repository, state, NodeBlock::index(node)).await? {
        return Ok(None);
    }
    state.node(repository.clone(), node).await.map(Some)
}

/// Whether the tree of `state` has block `index`, of its nodes and of their file metadata alike: a
/// history written wrongly can name a node past it, which no read finds.
pub(crate) async fn in_tree(
    repository: &Arc<RepositoryContext>,
    state: &State,
    index: usize,
) -> Result<bool, StateError> {
    let blocks = state.tree(repository.clone()).await?.block_count;
    Ok(index < blocks as usize)
}

/// Whether `err` says the store no longer holds what was read, as for revision data obliterated by
/// its address, rather than that the read failed.
pub fn is_gone(err: &StateError) -> bool {
    err.is_not_found()
        || err.is_address_not_found()
        || err.is_payload_not_found()
        || err.is_revision_not_found()
}

/// `result`, with what [`is_gone`] reads as no longer held answered `None`.
pub(crate) fn gone_as_none<T>(result: Result<T, StateError>) -> Result<Option<T>, StateError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_gone(&err) => Ok(None),
        Err(err) => Err(err),
    }
}
