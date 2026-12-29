// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The caught-up check: how a branch's history of an unmergeable file relates to the file's chain
//! latest.
//!
//! A branch is caught up where the file's content at its latest revision is the chain's, which
//! [`relation_without_walk`] answers with one comparison. Otherwise [`CaughtUpWalk`] walks the
//! file's history back from the latest revision, along both sides of each merge, following the node
//! ID each history entry records. The branch is ahead where a line reaches the chain's revision, by
//! its hash, and behind where every line ends first: at a revision numbered below the chain
//! revision, which can't descend from it; at the revision that added the file without a merge; at
//! a slot naming no revision; or at a node that holds another file. The chain's content counts
//! nowhere else: revision numbers don't order revisions on different branches, so a branch can
//! hold a copy of the same bytes, taken without the chain's revision, by a push of those bytes or
//! by a merge of a branch that held them before, at a revision its own line numbers at or above the
//! chain revision.
//!
//! Against a chain latest marked [`kept`](Latest::kept), whose revision holds the file's content as
//! its first parent does, the walk also counts `K_c`, the revision the file's history at the chain
//! revision points back to, by its hash: a line that reaches it is ahead, whatever its number,
//! before the bound ends the line. Where `K_c` only carried the content
//! ([`Kept::RenamedSinceEdit`]), the first hop numbered below the bound, other than `K_c`, once
//! `K_c` is found, resolves the revisions from `K_c` back to the holder's edit, and a hop below the
//! bound among them is ahead.

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use lore_base::types::Context;
use lore_error_set::prelude::*;

use crate::find;
use crate::immutable::read_options_from_repository;
use crate::lock::causal::Kept;
use crate::lock::causal::Latest;
use crate::lore::*;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeFileMetadata;
use crate::node::NodeFileMetadataBlock;
use crate::node::NodeID;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::revision::DEFAULT_HISTORY_WALK_CONCURRENCY;
use crate::revision::HeldStates;
use crate::revision::deletions;
use crate::revision::last_modified::DeltaNodes;
use crate::revision::last_modified::Here;
use crate::revision::last_modified::ProducingRevision;
use crate::revision::last_modified::SlotContent;
use crate::revision::last_modified::gone_as_none;
use crate::revision::last_modified::history_block;
use crate::revision::last_modified::history_in;
use crate::revision::last_modified::in_tree;
use crate::revision::last_modified::is_gone;
use crate::revision::last_modified::slot_content;
use crate::runtime::CancellationCheck;
use crate::state::State;
use crate::state::StateError;
use crate::state::node_at_path;
use crate::state::path_counterpart;

/// The hops a walk takes for one entry by default, as an acquisition's walk does, before it answers
/// [`Relation::Indeterminate`]: a hop is one of the revisions of the file's history, each counted
/// once, and costs a revision read, a node block and a file metadata block. The walk stops at the
/// hop past the budget, having read its revision and node block; for a deleted file, the budget is
/// the number of history lines its deletion walk follows.
pub const HOP_BUDGET: u32 = 64;

/// The hops a conclusion's walk takes for one entry ([`CaughtUpWalk::with_budget`]), as the walk
/// from each producer candidate does ([`descending_producer`]). Past [`HOP_BUDGET`] hops the walk
/// of a file the branch holds releases what it holds, its queued lines' revisions included, so it
/// holds no more revisions or blocks than a walk within that budget does; its lines, the list of
/// revisions it reached and its queue grow by about 100 bytes per revision reached. A deletion walk
/// follows up to this many lines and releases nothing.
pub const CONCLUSION_HOP_BUDGET: u32 = 1024;

/// The most walking entries a caller holds back and gives one call of [`CaughtUpWalk::walk`],
/// which bounds what the call sorts and walks.
pub const WALK_GROUP: usize = 1024;

/// The blocks past which a walk releases what it holds before its next entry, and, once an entry's
/// walk has taken more than [`HOP_BUDGET`] hops, before its next hop: two per hop of a walk that
/// spends that budget, a node block and a file metadata block. A walk holds at most this many and
/// one entry's reads within [`HOP_BUDGET`] hops, however the entries' histories spread.
#[lore_macro::test_pub]
const HELD_BLOCKS: usize = 2 * (HOP_BUDGET as usize + 1);

/// The revisions past which a walk releases what it holds, as for [`HELD_BLOCKS`]: one per hop of a
/// walk that spends [`HOP_BUDGET`]. A walk holds at most this many and one entry's within that
/// budget, however many of their blocks the store still holds; one entry reads up to two revisions
/// per hop, the slots of a merge, so a walk holds about 200 revisions at most, each its tree's
/// block address lists: about 250 MB at 10 million files, 2.4 MB at 100,000. A queued line keeps
/// its own revision until it's visited, or until a release past [`HOP_BUDGET`] hops drops it.
#[lore_macro::test_pub]
const HELD_STATES: usize = HOP_BUDGET as usize + 1;

/// How a branch's history of a file relates to the file's chain latest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    /// The file's content at the branch's latest revision is the chain's.
    CaughtUp,
    /// The branch lacks the file and its history carries the delete the chain's tombstone
    /// concluded, which grants as caught up does.
    CarriesDelete,
    /// The file's history on the branch reached the chain's revision or, on a chain marked
    /// [`kept`](Latest::kept), a revision from `K_c` back to the holder's edit, `hops` revisions of
    /// that history back.
    Ahead { hops: u32 },
    /// Every line of the file's history ended, after `hops` hops, without what settles
    /// [`Relation::Ahead`].
    Behind { hops: u32 },
    /// The walk took its whole budget of `hops` without an answer; or every line ended without what
    /// settles ahead, one of them at or past a revision or a file history the store no longer
    /// holds, which leaves unknown whether it holds one; or, at 0 hops, the file's node at the
    /// latest revision is past its tree, or the store no longer holds the latest revision's delta
    /// or the file's history there. For a branch that lacks the file: `hops` is 0 where the store
    /// no longer holds the revision that concluded the tombstone's delete, and the budget where the
    /// deletion walk followed more lines than its budget or met a revision or a block the store no
    /// longer holds before it settled the deletion. On a chain marked [`kept`](Latest::kept), a
    /// line reached a hop below the bound, where `K_c`, or a revision from it back to the holder's
    /// edit, couldn't be read or found, and every line ended without proving ahead.
    Indeterminate { hops: u32 },
    /// The branch lacks the file and carries no delete of it the chain concluded.
    NotInBranch,
}

/// The relation of an entry answered without reading any history, or `None` where it takes a
/// walk: caught up where `content`, the file's content at the branch's latest revision, is the
/// chain's, and not in the branch where the branch lacks the file (`None`) and the chain is no
/// tombstone. One comparison.
pub fn relation_without_walk(content: Option<Hash>, latest: &Latest) -> Option<Relation> {
    match content {
        Some(content) if content == latest.content => Some(Relation::CaughtUp),
        None if latest.deleted.is_none() => Some(Relation::NotInBranch),
        _ => None,
    }
}

/// The first of `produced`'s candidates, the authoring revision and then the merge, that descends
/// from `replaced`, the chain latest a conclusion replaces, with the file's node at that candidate:
/// the first whose walk, from the candidate, for the file `file` holding `content`, answers
/// [`Relation::Ahead`] against `replaced` without its [`kept`](Latest::kept) mark, so that only
/// reaching the chain revision itself counts, not the holder's edit beneath it. `None` where
/// neither does, for which the conclusion names the revision it lands
/// ([`producing_revision`](super::last_modified::producing_revision)). A walk that answers
/// anything else, indeterminate included, doesn't count.
///
/// One [`CaughtUpWalk`] per candidate tried, within [`CONCLUSION_HOP_BUDGET`]: a read of the
/// candidate's state, and the walk's reads and allocations for one entry ([`CaughtUpWalk::walk`]),
/// its lines, its queue and the revisions and blocks it holds. Where the authoring revision
/// descends, as it does where the concluding revision edited the file over the chain revision, that
/// walk is the only one. `repository` must read the local store strictly, as [`CaughtUpWalk::new`]
/// says.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn descending_producer<'a>(
    repository: &'a Arc<RepositoryContext>,
    produced: &'a ProducingRevision,
    file: Context,
    content: Hash,
    replaced: &'a Latest,
) -> impl Future<Output = Result<Option<(Hash, NodeID)>, StateError>> + 'a {
    async move {
        let mut results = Vec::with_capacity(1);
        for (revision, node) in
            std::iter::once((produced.revision, produced.node)).chain(produced.merge)
        {
            let state = State::deserialize(repository.clone(), revision).await?;
            let mut entries = [WalkEntry {
                index: 0,
                file,
                presence: Presence::Held { node, content },
                latest: Latest {
                    kept: Kept::No,
                    ..*replaced
                },
            }];
            results.clear();
            CaughtUpWalk::new(repository.clone(), state)
                .with_budget(CONCLUSION_HOP_BUDGET)
                .walk(&mut entries, &mut results)
                .await?;
            if results
                .first()
                .is_some_and(|walked| matches!(walked.relation, Relation::Ahead { .. }))
            {
                return Ok(Some((revision, node)));
            }
        }
        Ok(None)
    }
}

/// Where a walking entry's file stands at the branch's latest revision.
#[derive(Clone, Debug)]
pub enum Presence {
    /// The file is the node `node`, holding `content`.
    Held { node: NodeID, content: Hash },
    /// The branch lacks the file, which sat at `path` in a revision that held it.
    Removed { path: String },
}

/// An entry to walk.
#[derive(Clone, Debug)]
pub struct WalkEntry {
    /// The caller's name for the entry, which its result carries.
    pub index: u32,
    /// The file's ID.
    pub file: Context,
    pub presence: Presence,
    /// The file's chain latest.
    pub latest: Latest,
}

/// The relation a walk found for an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Walked {
    /// The entry's [`WalkEntry::index`].
    pub index: u32,
    pub relation: Relation,
}

/// A revision to visit on a line of a file's history.
struct Line {
    revision: Hash,
    /// The revision's state, `None` where the store no longer holds it.
    state: Option<Arc<State>>,
    /// The file's node ID there, as the history entry naming the revision records it.
    node: NodeID,
    /// Whether the revision is a hop where the walk reaches it at or above the chain revision's
    /// number: one counted and compared with the chain's revision. The last modification the latest
    /// revision's content comes from is not, as it holds other content than the chain's.
    compare: bool,
    /// Whether the revision added the file without a merge, which ends the line.
    added: bool,
    /// Whether the line reads no node at its hops, after a node block the store no longer held.
    nodeless: bool,
    /// Whether a release dropped `state`, which the line's visit reads again
    /// ([`CaughtUpWalk::visit_dropped`]).
    dropped: bool,
}

/// What a walk holds while it walks the entries of one node block: the revisions and the blocks
/// it read, which a `State` keeps only while something holds them.
#[derive(Default)]
struct Held {
    /// The node block of the entries the walk holds for.
    group: usize,
    states: HeldStates,
    nodes: HashMap<(Hash, usize), Arc<NodeBlock>>,
    histories: HashMap<(Hash, usize), Arc<NodeFileMetadataBlock>>,
}

impl Held {
    fn blocks(&self) -> usize {
        self.nodes.len() + self.histories.len()
    }

    fn release(&mut self, group: usize) {
        self.group = group;
        self.states.clear();
        self.nodes.clear();
        self.histories.clear();
    }
}

/// The results of a call of [`CaughtUpWalk::walk`], cut back to their first `len` when dropped:
/// the length they had before the call, until the call succeeds. A call that fails, or that is
/// dropped part way, so appends nothing.
struct Appended<'a> {
    results: &'a mut Vec<Walked>,
    len: usize,
}

impl Drop for Appended<'_> {
    fn drop(&mut self) {
        self.results.truncate(self.len);
    }
}

/// What the delta of the walk's latest revision records, read once for the walk.
enum LatestDelta {
    Unread,
    Read(DeltaNodes),
    /// Too large to read. A file whose history's first slot holds it then counts as carried where
    /// that slot's content is its content at the latest revision, and as changed otherwise; a
    /// rename at the latest revision costs one hop less than with the delta read. A file whose
    /// first slot doesn't show it counts as added without a merge where
    /// [`CaughtUpWalk::added_at_latest`] answers so, and otherwise as changed at the latest
    /// revision. A file the latest revision added again at the node ID it held before, with the
    /// same file ID, then counts as carried or changed, not added, and so does a file added at a
    /// path where the parent holds a file.
    Oversized,
    /// No longer held by the store: every entry that needs it is indeterminate.
    Gone,
}

/// What the latest revision's delta answers for a node.
#[derive(Clone, Copy)]
enum LatestHere {
    Recorded(Here),
    /// The delta is too large to read.
    Oversized,
    /// The store no longer holds the delta.
    Gone,
}

/// `K_c` of the entry a walk is on, with the file's node there, as far as the walk looked it up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeptEdit {
    /// Not looked up ([`CaughtUpWalk::kept_edit_once`]).
    Unread,
    /// `K_c`, the file's node there, and whether `K_c` added the file without a merge, which ends
    /// the revisions from it back to the holder's edit at `K_c`.
    Found(Hash, NodeID, bool),
    /// Looked up, and the store no longer holds the chain revision, or the file's history there
    /// once a node of it is known to be the file: no other lookup can find `K_c`
    /// ([`CaughtUpWalk::kept_edit`]).
    NotFound,
    /// Looked up, and not found: the chain revision holds the file neither at the latest revision's
    /// node ID nor at its path there, its history there points back to no revision, or a block a
    /// lookup read is one the store no longer holds. Each later hop below the bound looks it up
    /// again by the file's path at that hop ([`CaughtUpWalk::kept_edit_at_path`]).
    Missed,
}

impl KeptEdit {
    /// Whether this is `K_c` found at `at`, a revision and the file's node there.
    fn is(self, at: (Hash, NodeID)) -> bool {
        matches!(self, Self::Found(revision, node, _) if (revision, node) == at)
    }
}

/// What a lookup of `K_c` settles, and whether a read of a block or revision the store no longer
/// holds left it short, which leaves the entry indeterminate unless a line proves ahead.
type Probed = (KeptEdit, bool);

/// What a walk of one held entry compares against: the file, its node at the latest revision, its
/// chain latest, the number of the chain revision, the walk's bound, `None` where the store no
/// longer holds it, and the walk's cancellation check.
struct Visit<'a> {
    file: Context,
    node: NodeID,
    latest: &'a Latest,
    bound: Option<u64>,
    cancellation: &'a CancellationCheck,
}

/// Walks the history of files on a branch for their relation to each file's chain latest, from the
/// branch's latest revision, one group of entries at a time.
///
/// A group is sorted by the node block of each file at the latest revision, and the entries of one
/// node block are walked together, holding every revision and block they read until the walk moves
/// to the next node block, so that entries whose histories share revisions read each block once,
/// and the blocks resident stay at about two per hop of one entry's walk, whatever the group's
/// size. A walk that holds more than `HELD_BLOCKS` blocks, or more than `HELD_STATES` revisions,
/// releases them before its next entry, and, past [`HOP_BUDGET`] hops of one entry, before its next
/// hop, with the revisions its queued lines hold, so that a walk with a larger budget holds no more
/// revisions or blocks than one within [`HOP_BUDGET`] does.
///
/// Per hop: a revision read, one node block and one file metadata block, each read once per node
/// block group: the node block tells the node still holds the file, and no hop reads anything for
/// the content it holds, so a line that holds a copy of the chain's content goes on down to the
/// bound, within the budget, as any other does. The first walking entry also reads the latest
/// revision's delta, and the walk holds the nodes it changes for its life ([`DeltaNodes`]). Where
/// that delta is too large to read, an entry whose history's first slot doesn't show its file also
/// reads, where the latest revision has one parent, that parent and the file's node block there,
/// and, where the parent doesn't hold the file at that node ID, the file's node block at the latest
/// revision and the blocks of its path there and in the parent. Each chain revision the entries
/// name, the revision that produced the chain's content or, for a deleted file, the one that
/// concluded its delete, costs a read of its state data for its number, once per call however many
/// entries name it, read before the call's walks, [`DEFAULT_HISTORY_WALK_CONCURRENCY`] at a time. A
/// chain marked [`kept`](Latest::kept) costs nothing more for a walk with no hop below the bound
/// and none whose revision the store no longer holds. Once its walk reaches one, it costs, once per
/// entry, a read of the chain revision, its node block at the file's node ID and its file metadata
/// block, through what the walk holds, and, where that node isn't the file, the file's path at the
/// latest revision, read and allocated, and the blocks of that path in the chain revision, the
/// lookup's future boxed, one allocation; and one comparison per such hop. Where neither the node
/// nor the path finds the file, each later hop below the bound, until one finds it, also costs its
/// node block and the lookup's future boxed, one allocation, and, where that node is the file, a
/// read of the chain revision through what the walk holds, its path, read and allocated, and the
/// blocks of that path in the chain revision. A chain marked [`Kept::RenamedSinceEdit`] also costs,
/// once per entry, at the walk's first hop below the bound other than `K_c` once `K_c` is found, a
/// revision read and a node block per revision from `K_c` back to the last holding the chain's
/// content, or to the hop that started it or a revision that added the file, and to the first whose
/// content differs, and a file metadata block for each of them but the last, each revision counted
/// as a hop once, a search of that list per hop below the bound, and one allocation per walk of a
/// place per hop of the budget, up to [`HOP_BUDGET`] places, grown past them only by a resolution
/// that reads more. Past [`HOP_BUDGET`] hops of one entry, a release before a hop costs a read
/// again of what a later step reads through what the walk holds: the revision of each queued line
/// it dropped, at that line's visit, whose future is boxed, one allocation, but for a line numbered
/// below the bound of a chain not marked kept, which ends unread; and the chain revision, for each
/// later hop below the bound that looks `K_c` up by its path. A deleted file also costs a deletion
/// walk ([`deletions::carried`]): every revision of each line it follows, down to that number, all
/// of a group's deleted files sharing each line.
pub struct CaughtUpWalk {
    repository: Arc<RepositoryContext>,
    latest: Arc<State>,
    budget: u32,
    delta: LatestDelta,
    held: Held,
    lines: Vec<Line>,
    /// The lines' revisions to visit, by revision number and place in `lines`.
    queue: BinaryHeap<(u64, u32)>,
    visited: Vec<Hash>,
    /// The numbers of the chain revisions read, `None` for a revision the store no longer holds.
    numbers: HashMap<Hash, Option<u64>>,
    /// The chain revisions whose numbers a call reads, kept for the next call.
    chain_revisions: Vec<Hash>,
    /// For the entry walked, on a chain marked [`kept`](Latest::kept), `K_c` with the file's node
    /// there once looked up ([`Self::kept_edit`]).
    kept_edit: KeptEdit,
    /// For the entry walked, on a chain marked [`Kept::RenamedSinceEdit`], the revisions from
    /// `K_c` back to the holder's edit ([`Self::resolve_edits`]), and whether they were resolved.
    edits: Vec<(Hash, NodeID)>,
    edits_resolved: bool,
    edit_resolutions: u64,
    block_loads: u64,
    peak_held: usize,
    peak_states: usize,
}

impl CaughtUpWalk {
    /// A walk from `latest`, the branch's latest revision, with a budget of [`HOP_BUDGET`].
    ///
    /// `repository` must read the local store strictly
    /// ([`RepositoryContext::strict_local_reads`]): a context that probes the local store reads a
    /// failed read as a miss, which the walk takes for a revision the store no longer holds.
    pub fn new(repository: Arc<RepositoryContext>, latest: Arc<State>) -> Self {
        Self {
            repository,
            latest,
            budget: HOP_BUDGET,
            delta: LatestDelta::Unread,
            held: Held::default(),
            lines: Vec::new(),
            queue: BinaryHeap::new(),
            visited: Vec::new(),
            numbers: HashMap::new(),
            chain_revisions: Vec::new(),
            kept_edit: KeptEdit::Unread,
            edits: Vec::new(),
            edits_resolved: false,
            edit_resolutions: 0,
            block_loads: 0,
            peak_held: 0,
            peak_states: 0,
        }
    }

    /// The walk with a budget of `budget` hops an entry, such as a conclusion's
    /// [`CONCLUSION_HOP_BUDGET`].
    pub fn with_budget(mut self, budget: u32) -> Self {
        self.budget = budget;
        self
    }

    /// Sorts `entries` in place by the node each file is at the latest revision, walks them as one
    /// group, and appends each one's relation to `results`, in no particular order. An entry that
    /// [`relation_without_walk`] answers is answered as it does, without a walk. The caller bounds
    /// a group at [`WALK_GROUP`] entries.
    ///
    /// A hop whose revision the store no longer holds is compared by revision identity, with the
    /// revision that produced the chain's content and, on a chain marked [`kept`](Latest::kept)
    /// whose chain revision the store holds, with `K_c`: a match settles ahead, and otherwise the
    /// hop ends its line, as does a hop whose file history it no longer holds: an entry none of
    /// whose lines proves ahead is then [`Relation::Indeterminate`]. A hop whose node block it no
    /// longer holds leaves its line reading no node at the revisions only lines that read none
    /// reach, and the line goes on. An entry whose history at the latest revision, or the latest
    /// revision's delta, it no longer holds is [`Relation::Indeterminate`] with no hop. An entry of
    /// a chain marked [`kept`](Latest::kept) whose walk reaches a hop below the bound, where `K_c`,
    /// or a revision from it back to the holder's edit, can't be read or found, is
    /// [`Relation::Indeterminate`] unless a line proves ahead. Any other failure to read, such as
    /// [`StateError::Disconnected`], fails the call, and nothing is appended; nor is anything where
    /// the call is dropped part way. Checks for cancellation at every entry, every hop and once
    /// more before it returns, so a call cancelled while a read is in flight appends nothing,
    /// however that read ends.
    ///
    /// Drops the revisions and blocks it holds, and the chain revision numbers it read, as it
    /// returns. A call dropped part way leaves them to the next call, which may reuse the revisions
    /// and blocks and reads the numbers again, or to the drop of the `CaughtUpWalk`.
    pub async fn walk(
        &mut self,
        entries: &mut [WalkEntry],
        results: &mut Vec<Walked>,
    ) -> Result<(), StateError> {
        let cancellation = CancellationCheck::current();
        entries.sort_unstable_by_key(|entry| match entry.presence {
            Presence::Held { node, .. } => (0, node),
            Presence::Removed { .. } => (1, 0),
        });
        let mut appended = Appended {
            len: results.len(),
            results,
        };
        let walked = self
            .walk_sorted(entries, appended.results, &cancellation)
            .await
            .and_then(|()| cancellation.check().map_err(StateError::from));
        self.release(0);
        self.numbers.clear();
        if walked.is_ok() {
            appended.len = appended.results.len();
        }
        walked
    }

    /// Walks `entries`, sorted with the files the latest revision holds first, in node order. What
    /// the held entries read is released before the removed ones' deletion walk; what that walk
    /// reads, and what a failed walk holds, the caller releases.
    async fn walk_sorted(
        &mut self,
        entries: &[WalkEntry],
        results: &mut Vec<Walked>,
        cancellation: &CancellationCheck,
    ) -> Result<(), StateError> {
        self.read_chain_numbers(entries, cancellation).await?;
        let mut removed = 0;
        for entry in entries {
            cancellation.check()?;
            let Presence::Held { node, content } = entry.presence else {
                removed += 1;
                continue;
            };
            let group = NodeBlock::index(node);
            if group != self.held.group
                || self.held.blocks() > HELD_BLOCKS
                || self.held.states.len() > HELD_STATES
            {
                self.release(group);
            }
            let relation = match relation_without_walk(Some(content), &entry.latest) {
                Some(relation) => relation,
                None => {
                    self.walk_held(entry.file, (node, content), &entry.latest, cancellation)
                        .await?
                }
            };
            results.push(Walked {
                index: entry.index,
                relation,
            });
        }
        self.release(0);
        if removed > 0 {
            Box::pin(self.walk_removed(&entries[entries.len() - removed..], results, cancellation))
                .await?;
        }
        Ok(())
    }

    /// The relation of the file `file`, node `node` at the latest revision holding `content`, which
    /// isn't the chain's.
    ///
    /// The revisions the lines reach are visited newest first, by revision number, each once, so
    /// that the hops counted are the revisions of the file's history numbered above the one the
    /// walk stops at, whichever line reaches each.
    ///
    /// A latest revision numbered below the chain revision is answered behind with no hop, before
    /// any read, a kept chain's included. Otherwise each line counts each hop it reaches numbered
    /// at or above the chain revision, compares it with the chain revision by its hash, and ends at
    /// the first revision it reaches numbered below it without counting it ([`Self::visit`]), but
    /// for `K_c` of a kept chain, which the walk looks up at its first hop below the bound or first
    /// hop whose revision the store no longer holds, and each such hop compares by hash, and, on
    /// [`Kept::RenamedSinceEdit`], the revisions from `K_c` back to the holder's edit
    /// ([`Self::below_bound`]). A kept chain whose holder's edit can't be read or found, once a
    /// line reaches such a hop, leaves the relation indeterminate where no line proves ahead. A
    /// revision the store no longer holds is compared by identity, against the chain revision and
    /// `K_c`, as its number is unknown and it may be below the bound. Where the store no longer
    /// holds the chain revision, no number bounds the lines: each counts every hop it reaches, and
    /// only reaching the chain revision itself settles ahead.
    async fn walk_held(
        &mut self,
        file: Context,
        (node, content): (NodeID, Hash),
        latest: &Latest,
        cancellation: &CancellationCheck,
    ) -> Result<Relation, StateError> {
        let bound = self.revision_number(latest.revision)?;
        let start = self.latest.clone();
        if bound.is_some_and(|bound| start.revision_number() < bound) {
            return Ok(Relation::Behind { hops: 0 });
        }
        self.lines.clear();
        self.queue.clear();
        self.visited.clear();
        self.visited.push(start.revision());
        let unchanged = match self.here(node).await? {
            LatestHere::Recorded(Here::Changed { added: true }) => {
                return Ok(Relation::Behind { hops: 0 });
            }
            LatestHere::Gone => return Ok(Relation::Indeterminate { hops: 0 }),
            LatestHere::Recorded(here) => Some(here == Here::Unchanged),
            LatestHere::Oversized => None,
        };
        let Some(Some(history)) = gone_as_none(self.history(&start, node).await)? else {
            return Ok(Relation::Indeterminate { hops: 0 });
        };
        let carried = match unchanged {
            Some(unchanged) => unchanged,
            None => match self.first_slot_content(&history, file).await?.content() {
                Some(slot) => slot == content,
                None if self.added_at_latest(node, file).await? => {
                    return Ok(Relation::Behind { hops: 0 });
                }
                None => false,
            },
        };
        self.push_slots(&history, false).await?;
        if carried {
            self.carry_first(history.revision[0]);
        }

        self.kept_edit = KeptEdit::Unread;
        self.edits.clear();
        self.edits_resolved = false;
        let mut hops = 0;
        let mut unknown = false;
        let visit = Visit {
            file,
            node,
            latest,
            bound,
            cancellation,
        };
        while let Some((number, at)) = self.queue.pop() {
            cancellation.check()?;
            self.release_passed(hops);
            if self.lines[at as usize].dropped
                && !latest.kept.is_kept()
                && bound.is_some_and(|bound| number < bound)
            {
                continue;
            }
            if let Some(relation) = self
                .visit(&visit, at as usize, &mut hops, &mut unknown)
                .await?
            {
                return Ok(relation);
            }
        }
        Ok(if unknown || self.kept_edit == KeptEdit::Missed {
            Relation::Indeterminate { hops }
        } else {
            Relation::Behind { hops }
        })
    }

    /// Visits the queued line at `at` in the walk's lines, for the walk `visit` describes: counts
    /// the line's revision in `hops` where it is a hop, and queues the revisions the file's history
    /// there records, unless the line ends there. Answers the relation a hop settles: ahead where
    /// the hop is the chain's revision, by its hash. A hop's content settles nothing, the chain's
    /// content included, as a copy of the same bytes counts nowhere. A line ends without counting a
    /// hop at a revision numbered below the chain revision's number, unless [`Self::below_bound`]
    /// finds it is `K_c` of a kept chain or among the revisions from `K_c` back to the holder's
    /// edit. It ends at a revision that added the file without a merge, and where the file's
    /// history there is past its tree. It ends at a node that holds another file. It ends at a
    /// revision the store no longer holds, compared by identity where it is a hop, and sets
    /// `unknown`, unless it is `K_c` of a kept chain whose chain revision the store holds
    /// ([`Self::kept_edit_once`]), which settles ahead. A node block the store no longer holds
    /// leaves the line reading no node at the revisions only lines that read none reach, and the
    /// line goes on: what the block holds settles nothing, and the line still compares each
    /// hop with the chain's revision. A file history it no longer holds ends the line and sets
    /// `unknown`.
    async fn visit(
        &mut self,
        visit: &Visit<'_>,
        at: usize,
        hops: &mut u32,
        unknown: &mut bool,
    ) -> Result<Option<Relation>, StateError> {
        let Line {
            revision,
            ref mut state,
            node,
            compare,
            added,
            mut nodeless,
            dropped,
        } = self.lines[at];
        let Some(state) = state.take() else {
            if dropped {
                return Box::pin(self.visit_dropped(visit, at, hops, unknown)).await;
            }
            if visit.bound.is_some()
                && visit.latest.kept.is_kept()
                && self
                    .kept_edit_once(visit, unknown)
                    .await?
                    .is((revision, node))
            {
                return Ok(Some(self.kept_hop(hops, revision, visit.latest)));
            }
            *unknown = true;
            return Ok(compare
                .then(|| self.hop(hops, revision, visit.latest))
                .flatten());
        };
        if visit
            .bound
            .is_some_and(|bound| state.revision_number() < bound)
        {
            return self
                .below_bound(visit, (&state, (revision, node)), hops, unknown)
                .await;
        }
        if compare {
            if !nodeless {
                match gone_as_none(self.node(&state, node).await)? {
                    Some(Some(found)) if found.address.context == visit.file => {}
                    Some(_) => return Ok(None),
                    None => nodeless = true,
                }
            }
            if let Some(relation) = self.hop(hops, revision, visit.latest) {
                return Ok(Some(relation));
            }
        }
        if added {
            return Ok(None);
        }
        match gone_as_none(self.history(&state, node).await)? {
            Some(Some(history)) => self.push_slots(&history, nodeless).await?,
            Some(None) => {}
            None => *unknown = true,
        }
        Ok(None)
    }

    /// `K_c` of `revision`, a chain revision marked [`kept`](Latest::kept), with the file's node
    /// there: the revision the file's history at `revision` points back to, the last before it that
    /// changed the file's entry, which is the holder's edit, or, on [`Kept::RenamedSinceEdit`], a
    /// rename or a metadata change above it. The file is `file`, node `node` at the latest
    /// revision, read at node ID `node` in `revision` where that node is the file, and otherwise at
    /// the file's path at the latest revision ([`Self::kept_edit_by_path`]), as also where the
    /// store no longer holds the node block at node ID `node` in `revision`. Answers what the
    /// lookup settles ([`Probed`]): [`KeptEdit::NotFound`] only where the store no longer holds
    /// `revision`, or the file's history there once a node of `revision` is known to be the file,
    /// which no other path can avoid; [`KeptEdit::Missed`] where neither node is the file, where
    /// the history points back to no revision, and, with a read left short, where any other read
    /// of a block fails as the store no longer holds it, so a later hop looks `K_c` up again.
    /// Reads `revision` and its blocks through what the walk holds.
    async fn kept_edit(
        &mut self,
        file: Context,
        node: NodeID,
        revision: Hash,
    ) -> Result<Probed, StateError> {
        let Some(chain) = gone_as_none(self.state(revision).await)? else {
            return Ok((KeptEdit::NotFound, true));
        };
        let node_gone = match gone_as_none(self.node(&chain, node).await)? {
            Some(Some(found)) if found.address.context == file => {
                return self.kept_edit_in(&chain, node).await;
            }
            Some(_) => false,
            None => true,
        };
        let latest = self.latest.clone();
        let (found, short) = self
            .kept_edit_by_path(file, (&latest, node), &chain)
            .await?;
        Ok((found, short || (node_gone && found == KeptEdit::Missed)))
    }

    /// `K_c` of `revision`, a chain revision marked [`kept`](Latest::kept), found by the file's
    /// path at `at`, a hop's revision and the file's node there, as [`Self::kept_edit`] answers it.
    /// A hop at `K_c` holds the file at the path the chain revision holds it at, as `K_c` is the
    /// last revision before the chain revision that changed the file's entry, a rename included;
    /// a rename of a directory above the file changes no entry of the file, so a chain revision
    /// that renamed one isn't found this way, nor is `K_c` from a hop below it on
    /// [`Kept::RenamedSinceEdit`] that held the file at another path. A hop whose node is past
    /// its tree, or holds another file, has no path of the file, and one whose node block the
    /// store no longer holds has none it can read; both are [`KeptEdit::Missed`], the last with a
    /// read left short, read through the node block the walk holds before the chain revision or the
    /// path is read.
    async fn kept_edit_at_path(
        &mut self,
        file: Context,
        (hop, node): (&Arc<State>, NodeID),
        revision: Hash,
    ) -> Result<Probed, StateError> {
        match gone_as_none(self.node(hop, node).await)? {
            Some(Some(found)) if found.address.context == file => {}
            Some(_) => return Ok((KeptEdit::Missed, false)),
            None => return Ok((KeptEdit::Missed, true)),
        }
        let Some(chain) = gone_as_none(self.state(revision).await)? else {
            return Ok((KeptEdit::NotFound, true));
        };
        self.kept_edit_by_path(file, (hop, node), &chain).await
    }

    /// `K_c` in `chain`, found at the path the file `file` has at `from`, a revision and the
    /// file's node there, where the node at that path in `chain` holds the file: the path read in
    /// `from` and looked up in `chain`, as [`path_counterpart`] does, inline, which keeps this
    /// future 48 bytes smaller. A block the store no longer holds, of that path in `from` or in
    /// `chain`, or of the node it leads to in `chain`, leaves the lookup [`KeptEdit::Missed`], with
    /// a read left short, as another path may still find the file.
    async fn kept_edit_by_path(
        &mut self,
        file: Context,
        (from, node): (&Arc<State>, NodeID),
        chain: &Arc<State>,
    ) -> Result<Probed, StateError> {
        let path = from
            .node_path(self.repository.clone(), node)
            .await
            .forward::<StateError>("Failed reading the path of the file to look up K_c by");
        let Some(path) = gone_as_none(path)? else {
            return Ok((KeptEdit::Missed, true));
        };
        let found = node_at_path(&self.repository, chain, ROOT_NODE, path.as_str()).await;
        let Some(at) = gone_as_none(found)? else {
            return Ok((KeptEdit::Missed, true));
        };
        let Some(at) = at else {
            return Ok((KeptEdit::Missed, false));
        };
        match gone_as_none(self.node(chain, at).await)? {
            Some(Some(found)) if found.address.context == file => {
                self.kept_edit_in(chain, at).await
            }
            Some(_) => Ok((KeptEdit::Missed, false)),
            None => Ok((KeptEdit::Missed, true)),
        }
    }

    /// The revision the file's history at node `at` of `chain` points back to, with the file's node
    /// there and whether it added the file without a merge, [`KeptEdit::Missed`] where it points
    /// back to no revision, and [`KeptEdit::NotFound`] where the store no longer holds the history.
    async fn kept_edit_in(&mut self, chain: &Arc<State>, at: NodeID) -> Result<Probed, StateError> {
        let Some(history) = gone_as_none(self.history(chain, at).await)? else {
            return Ok((KeptEdit::NotFound, true));
        };
        Ok(match history {
            Some(history) if !history.revision[0].is_zero() => {
                let added = super::added_without_merge(history.action[0], history.flags[0]);
                (
                    KeptEdit::Found(history.revision[0], history.node[0], added),
                    false,
                )
            }
            _ => (KeptEdit::Missed, false),
        })
    }

    /// The relation a hop at `at`, a revision numbered below the bound and the file's node there,
    /// settles: on a chain marked [`kept`](Latest::kept), ahead where `at` is `K_c`
    /// ([`Self::kept_edit_once`]); on a chain marked [`Kept::RenamedSinceEdit`], ahead where `at`
    /// is among the revisions from `K_c` back to the holder's edit, each at the file's node there,
    /// resolved at the first such hop that isn't `K_c` once `K_c` is found
    /// ([`Self::resolve_edits`]), which counts each of them as a hop once; otherwise none, and the
    /// line ends.
    async fn below_bound(
        &mut self,
        visit: &Visit<'_>,
        (state, at): (&Arc<State>, (Hash, NodeID)),
        hops: &mut u32,
        unknown: &mut bool,
    ) -> Result<Option<Relation>, StateError> {
        if !visit.latest.kept.is_kept() {
            return Ok(None);
        }
        if self.kept_edit_once(visit, unknown).await? == KeptEdit::Missed {
            let (found, short) =
                Box::pin(self.kept_edit_at_path(visit.file, (state, at.1), visit.latest.revision))
                    .await?;
            self.kept_edit = found;
            *unknown |= short;
        }
        if self.kept_edit.is(at) {
            return Ok(Some(self.kept_hop(hops, at.0, visit.latest)));
        }
        if visit.latest.kept != Kept::RenamedSinceEdit {
            return Ok(None);
        }
        if !self.edits_resolved
            && let Some(relation) = self.resolve_edits(visit, &at, hops, unknown).await?
        {
            return Ok(Some(relation));
        }
        Ok(self
            .edits
            .contains(&at)
            .then_some(Relation::Ahead { hops: *hops }))
    }

    /// `K_c` of the entry walked, on a chain marked [`kept`](Latest::kept), looked up with
    /// [`Self::kept_edit`] at the walk's first call, which then sets `unknown` where the store no
    /// longer holds what it reads; a chain revision that holds the file at neither probe leaves it
    /// [`KeptEdit::Missed`] for the hops below the bound to look up by their paths, and the walk
    /// answers indeterminate where it ends so. The lookup is boxed: a cold path, once per entry, at
    /// the walk's first hop below the bound or first hop whose revision the store no longer holds.
    async fn kept_edit_once(
        &mut self,
        visit: &Visit<'_>,
        unknown: &mut bool,
    ) -> Result<KeptEdit, StateError> {
        if self.kept_edit == KeptEdit::Unread {
            let (found, short) =
                Box::pin(self.kept_edit(visit.file, visit.node, visit.latest.revision)).await?;
            self.kept_edit = found;
            *unknown |= short;
        }
        Ok(self.kept_edit)
    }

    /// Reads into [`Self::edits`] the revisions from `K_c` back to the holder's edit, each with the
    /// file's node there, once `K_c` is found, which marks them resolved: from `K_c`, the file's
    /// history through each entry's first slot, at the node ID each entry records, each revision
    /// while the file's content there is the chain's, up to the first whose content differs, or to
    /// a revision that added the file without a merge, `K_c` included, whose history before the add
    /// counts for nothing, as a line of the walk ends there. Answers ahead at `at`, the hop below
    /// the bound that started the resolution, once the list reaches it. Each revision read counts
    /// as a hop: past the budget, answers indeterminate. A revision, node block or file history the
    /// store no longer holds ends the list and sets `unknown`. Per revision: a revision read and a
    /// node block, and a file metadata block for each revision it steps past, through what the walk
    /// holds. The list takes one allocation per walk, of a place per hop of the budget up to
    /// [`HOP_BUDGET`], and grows past it only where it holds more. Releases what the walk holds
    /// past [`HOP_BUDGET`] hops, as the walk does ([`Self::release_passed`]). Checks for
    /// cancellation before each revision. The list follows first slots only: a merge that took the
    /// file from its other parent is the holder's change under the lock, which the list holds and
    /// ends at, as its other side may hold a copy from before the previous chain latest.
    async fn resolve_edits(
        &mut self,
        visit: &Visit<'_>,
        at: &(Hash, NodeID),
        hops: &mut u32,
        unknown: &mut bool,
    ) -> Result<Option<Relation>, StateError> {
        let KeptEdit::Found(mut revision, mut node, mut added) = self.kept_edit else {
            return Ok(None);
        };
        self.edits_resolved = true;
        self.edit_resolutions += 1;
        if self.edits.capacity() == 0 {
            self.edits
                .reserve_exact(self.budget.min(HOP_BUDGET) as usize);
        }
        while !revision.is_zero() {
            visit.cancellation.check()?;
            self.release_passed(*hops);
            *hops += 1;
            if *hops > self.budget {
                return Ok(Some(Relation::Indeterminate { hops: self.budget }));
            }
            let Some(state) = gone_as_none(self.state(revision).await)? else {
                *unknown = true;
                break;
            };
            match gone_as_none(self.node(&state, node).await)? {
                Some(Some(found))
                    if found.address.context == visit.file
                        && found.address.hash == visit.latest.content => {}
                Some(_) => break,
                None => {
                    *unknown = true;
                    break;
                }
            }
            self.edits.push((revision, node));
            if (revision, node) == *at {
                return Ok(Some(Relation::Ahead { hops: *hops }));
            }
            if added {
                break;
            }
            match gone_as_none(self.history(&state, node).await)? {
                Some(Some(history)) => {
                    (revision, node) = (history.revision[0], history.node[0]);
                    added = super::added_without_merge(history.action[0], history.flags[0]);
                }
                Some(None) => break,
                None => {
                    *unknown = true;
                    break;
                }
            }
        }
        Ok(None)
    }

    /// The relation a hop at `K_c` settles: ahead, counted as a hop unless [`Self::resolve_edits`]
    /// counted it, and indeterminate where that hop is past the budget.
    fn kept_hop(&self, hops: &mut u32, revision: Hash, latest: &Latest) -> Relation {
        if self.edits_resolved {
            return Relation::Ahead { hops: *hops };
        }
        self.hop(hops, revision, latest)
            .unwrap_or(Relation::Ahead { hops: *hops })
    }

    /// Counts a hop at `revision` and answers the relation it settles without its content:
    /// indeterminate past the budget, and ahead where the hop is the chain's revision.
    fn hop(&self, hops: &mut u32, revision: Hash, latest: &Latest) -> Option<Relation> {
        *hops += 1;
        if *hops > self.budget {
            return Some(Relation::Indeterminate { hops: self.budget });
        }
        (revision == latest.revision).then_some(Relation::Ahead { hops: *hops })
    }

    /// What the first slot's node holds of the file `file`, in `history`, a file metadata record of
    /// the node that holds `file`.
    async fn first_slot_content(
        &mut self,
        history: &NodeFileMetadata,
        file: Context,
    ) -> Result<SlotContent, StateError> {
        if history.revision[0].is_zero() {
            return Ok(SlotContent::Absent);
        }
        let Some(state) = gone_as_none(self.state(history.revision[0]).await)? else {
            return Ok(SlotContent::Gone);
        };
        slot_content(self.node(&state, history.node[0]).await, file)
    }

    /// Whether the latest revision added `file`, its node `node`, without a merge, told without its
    /// delta: it has no parent, or one parent that neither holds the file at node ID `node` nor
    /// holds any file at the file's path at the latest revision ([`path_counterpart`]). Read only
    /// where the latest revision's delta is too large to read and the first slot of the node's
    /// history doesn't show the file, as a history left by a file that had the node ID before
    /// shows another. A merge, and a parent or block the store no longer holds, answer no. The only
    /// files it takes for an add that the latest revision didn't add are in a tree built from a
    /// revision other than its parent: one it renamed, and one the parent doesn't hold. The
    /// parent's node `node` is read through the blocks the walk holds, and, where it isn't the
    /// file, so is the latest revision's, before the path is walked in the parent.
    async fn added_at_latest(&mut self, node: NodeID, file: Context) -> Result<bool, StateError> {
        let [parent, other] = self.latest.parents();
        if !other.is_zero() {
            return Ok(false);
        }
        if parent.is_zero() {
            return Ok(true);
        }
        let Some(parent) = gone_as_none(self.state(parent).await)? else {
            return Ok(false);
        };
        match gone_as_none(self.node(&parent, node).await)? {
            Some(Some(found)) if found.address.context == file => return Ok(false),
            Some(_) => {}
            None => return Ok(false),
        }
        let latest = self.latest.clone();
        if gone_as_none(self.node(&latest, node).await)?.is_none() {
            return Ok(false);
        }
        let at_path = path_counterpart(&self.repository, &latest, node, &parent).await;
        let Some(at_path) = gone_as_none(at_path)? else {
            return Ok(false);
        };
        let Some(at_path) = at_path else {
            return Ok(true);
        };
        Ok(gone_as_none(self.node(&parent, at_path).await)?
            .is_some_and(|found| found.is_none_or(|found| !found.is_file())))
    }

    /// Leaves the queued line of `revision`, the first slot of the latest revision's history, which
    /// holds the content the latest revision carried, to be visited without a comparison.
    fn carry_first(&mut self, revision: Hash) {
        if let Some(line) = self.lines.first_mut()
            && line.revision == revision
        {
            line.compare = false;
        }
    }

    /// Queues the revisions `history` records that the walk has not reached, each with the file's
    /// node there, by revision number. A revision the store no longer holds is queued first. Reads
    /// both revisions of a merge at once where the walk has reached neither. Where the line reads
    /// nodes, a revision it reaches that a line reading none queued takes this line's node and add
    /// ([`Self::read_node_at`]).
    async fn push_slots(
        &mut self,
        history: &NodeFileMetadata,
        nodeless: bool,
    ) -> Result<(), StateError> {
        let slots = [
            !history.revision[0].is_zero(),
            !history.revision[1].is_zero() && history.revision[1] != history.revision[0],
        ];
        let wanted = [
            slots[0] && !self.visited.contains(&history.revision[0]),
            slots[1] && !self.visited.contains(&history.revision[1]),
        ];
        if !nodeless {
            for slot in 0..2 {
                if slots[slot] && !wanted[slot] {
                    self.read_node_at(history, slot);
                }
            }
        }
        if wanted == [true, true] {
            let [first, second] = self
                .held
                .states
                .get_both(&self.repository, history.revision)
                .await;
            self.queue_slot(history, 0, first, nodeless)?;
            return self.queue_slot(history, 1, second, nodeless);
        }
        for (slot, wanted) in wanted.into_iter().enumerate() {
            if wanted {
                let state = self.state(history.revision[slot]).await;
                self.queue_slot(history, slot, state, nodeless)?;
            }
        }
        Ok(())
    }

    /// Makes the queued line of the revision that slot `slot` of `history` names read the node that
    /// slot names, with the add it records, where a line reading no node queued it. A revision's
    /// number is below the numbers of the revisions whose lines reach it, so the walk visits it
    /// after them, except a revision the store no longer holds, which is queued first either way. A
    /// scan of the walk's lines, with no read.
    fn read_node_at(&mut self, history: &NodeFileMetadata, slot: usize) {
        let revision = history.revision[slot];
        if let Some(line) = self
            .lines
            .iter_mut()
            .find(|line| line.nodeless && line.revision == revision)
        {
            line.nodeless = false;
            line.node = history.node[slot];
            line.added = super::added_without_merge(history.action[slot], history.flags[slot]);
        }
    }

    /// Queues slot `slot` of `history`, given `state`, the read of its revision. Fails with
    /// `state`'s error unless the store no longer holds the revision.
    fn queue_slot(
        &mut self,
        history: &NodeFileMetadata,
        slot: usize,
        state: Result<Arc<State>, StateError>,
        nodeless: bool,
    ) -> Result<(), StateError> {
        let revision = history.revision[slot];
        self.visited.push(revision);
        let state = gone_as_none(state)?;
        let number = state
            .as_ref()
            .map_or(u64::MAX, |state| state.revision_number());
        self.queue.push((number, self.lines.len() as u32));
        self.lines.push(Line {
            revision,
            state,
            node: history.node[slot],
            compare: true,
            added: super::added_without_merge(history.action[slot], history.flags[slot]),
            nodeless,
            dropped: false,
        });
        Ok(())
    }

    /// The relations of entries whose branch lacks the file: carries the delete where the chain is
    /// a tombstone whose delete the branch's history carries, as [`deletions::Carried::Carries`]
    /// says. A cold path, boxed by the caller.
    async fn walk_removed(
        &mut self,
        entries: &[WalkEntry],
        results: &mut Vec<Walked>,
        cancellation: &CancellationCheck,
    ) -> Result<(), StateError> {
        let mut sought = Vec::new();
        let mut asked = Vec::new();
        for entry in entries {
            cancellation.check()?;
            let Presence::Removed { path } = &entry.presence else {
                continue;
            };
            let Some(deleted) = entry.latest.deleted else {
                results.push(Walked {
                    index: entry.index,
                    relation: Relation::NotInBranch,
                });
                continue;
            };
            let Some(deleted_number) = self.revision_number(deleted)? else {
                results.push(Walked {
                    index: entry.index,
                    relation: Relation::Indeterminate { hops: 0 },
                });
                continue;
            };
            sought.push(deletions::SoughtDeletion {
                path: path.as_str(),
                deleted,
                deleted_number,
            });
            asked.push(entry.index);
        }
        if sought.is_empty() {
            return Ok(());
        }
        let carried = deletions::carried(
            self.repository.clone(),
            self.latest.clone(),
            &sought,
            self.budget,
            DEFAULT_HISTORY_WALK_CONCURRENCY,
        )
        .await?;
        results.extend(
            asked
                .into_iter()
                .zip(carried)
                .map(|(index, carried)| Walked {
                    index,
                    relation: match carried {
                        deletions::Carried::Carries => Relation::CarriesDelete,
                        deletions::Carried::Absent => Relation::NotInBranch,
                        deletions::Carried::Indeterminate => {
                            Relation::Indeterminate { hops: self.budget }
                        }
                    },
                }),
        );
        Ok(())
    }

    /// Drops what the walk holds, for the entries of node block `group` next.
    fn release(&mut self, group: usize) {
        self.release_held(group);
        self.lines.clear();
    }

    /// Drops the revisions and blocks the walk holds, for the entries of node block `group` next,
    /// keeping its lines, each of which holds its own revision.
    fn release_held(&mut self, group: usize) {
        self.peak_states = self.peak_states.max(self.held.states.len());
        self.held.release(group);
    }

    /// Visits the queued line at `at` in the walk's lines, whose revision a release dropped
    /// ([`Self::release_passed`]), as [`Self::visit`] does, after reading the revision again, which
    /// visits it as one the store no longer holds where that read finds none. A cold path, past
    /// [`HOP_BUDGET`] hops only, boxed by [`Self::visit`].
    async fn visit_dropped(
        &mut self,
        visit: &Visit<'_>,
        at: usize,
        hops: &mut u32,
        unknown: &mut bool,
    ) -> Result<Option<Relation>, StateError> {
        let revision = self.lines[at].revision;
        let state = gone_as_none(self.state(revision).await)?;
        let line = &mut self.lines[at];
        line.state = state;
        line.dropped = false;
        self.visit(visit, at, hops, unknown).await
    }

    /// Drops the revisions and blocks the walk holds, and the revisions its queued lines hold,
    /// where an entry's walk has taken more than [`HOP_BUDGET`] hops, `hops` so far, and holds more
    /// than [`HELD_BLOCKS`] blocks or [`HELD_STATES`] revisions, so that a walk with a larger
    /// budget holds no more revisions or blocks than one within [`HOP_BUDGET`]. Records how many
    /// revisions the queued lines held for [`Self::peak_held_states`]. What it drops serves a later
    /// step only as a read it saves: a queued line reads its revision again at its visit, and the
    /// walk keeps `K_c` and the revisions back to the holder's edit once found. Within
    /// [`HOP_BUDGET`] hops it costs one comparison.
    fn release_passed(&mut self, hops: u32) {
        if hops > HOP_BUDGET
            && (self.held.blocks() > HELD_BLOCKS || self.held.states.len() > HELD_STATES)
        {
            let queued = self
                .lines
                .iter()
                .filter(|line| line.state.is_some())
                .count();
            self.peak_states = self.peak_states.max(queued);
            self.release_held(self.held.group);
            for line in &mut self.lines {
                line.dropped |= line.state.take().is_some();
            }
        }
    }

    /// What the latest revision's delta records for `node`, the delta read once for the walk.
    async fn here(&mut self, node: NodeID) -> Result<LatestHere, StateError> {
        if matches!(self.delta, LatestDelta::Unread) {
            self.delta = match DeltaNodes::of(&self.repository, &self.latest).await {
                Ok(delta) => LatestDelta::Read(delta),
                Err(err) if err.is_oversized() => LatestDelta::Oversized,
                Err(err) if is_gone(&err) => LatestDelta::Gone,
                Err(err) => return Err(err),
            };
        }
        Ok(match &self.delta {
            LatestDelta::Read(delta) => LatestHere::Recorded(delta.here(node)),
            LatestDelta::Unread | LatestDelta::Oversized => LatestHere::Oversized,
            LatestDelta::Gone => LatestHere::Gone,
        })
    }

    /// The number of `revision`, a chain revision of an entry of the call of [`Self::walk`], which
    /// [`Self::read_chain_numbers`] read: `None` where the store no longer holds it. Fails with an
    /// internal error where that read didn't read it.
    fn revision_number(&self, revision: Hash) -> Result<Option<u64>, StateError> {
        if revision == self.latest.revision() {
            return Ok(Some(self.latest.revision_number()));
        }
        self.numbers.get(&revision).copied().ok_or_else(|| {
            StateError::internal(format!(
                "The number of chain revision {revision} was not read"
            ))
        })
    }

    /// Reads into the walk's numbers the number of each distinct chain revision of `entries` that
    /// a walk bounds itself by: the revision that produced a held entry's chain content, and the
    /// revision that concluded a removed entry's tombstone delete. Entries that
    /// [`relation_without_walk`] answers name none. Each is read from its state data alone,
    /// without building its state, [`DEFAULT_HISTORY_WALK_CONCURRENCY`] at a time. A revision the
    /// store no longer holds is recorded `None`; any other failure fails, and so does a cancel,
    /// checked before the reads and as each one ends, which drops the reads in flight. The list of
    /// the revisions is kept for the next call, so it allocates only past the most a call named
    /// before, or anew after a call dropped while it read; the stream allocates a place for each
    /// read.
    async fn read_chain_numbers(
        &mut self,
        entries: &[WalkEntry],
        cancellation: &CancellationCheck,
    ) -> Result<(), StateError> {
        let latest = self.latest.revision();
        let mut revisions = std::mem::take(&mut self.chain_revisions);
        revisions.clear();
        revisions.extend(
            entries
                .iter()
                .filter_map(|entry| match entry.presence {
                    Presence::Held { content, .. } => {
                        relation_without_walk(Some(content), &entry.latest)
                            .is_none()
                            .then_some(entry.latest.revision)
                    }
                    Presence::Removed { .. } => entry.latest.deleted,
                })
                .filter(|&revision| revision != latest),
        );
        revisions.sort_unstable();
        revisions.dedup();
        let read = self.read_numbers(&revisions, cancellation).await;
        self.chain_revisions = revisions;
        read
    }

    /// Reads the number of each of `revisions` into the walk's numbers, as
    /// [`Self::read_chain_numbers`] describes.
    async fn read_numbers(
        &mut self,
        revisions: &[Hash],
        cancellation: &CancellationCheck,
    ) -> Result<(), StateError> {
        if revisions.is_empty() {
            return Ok(());
        }
        cancellation.check()?;
        let repository = &self.repository;
        let mut reads = std::pin::pin!(
            futures::stream::iter(revisions.iter().copied())
                .map(|revision| async move {
                    let data = find::pointed_state(
                        repository,
                        revision,
                        read_options_from_repository(repository),
                    )
                    .await
                    .forward_any::<StateError>("reading the number of a chain revision");
                    (revision, data)
                })
                .buffer_unordered(DEFAULT_HISTORY_WALK_CONCURRENCY)
        );
        loop {
            let Some((revision, data)) = reads.next().await else {
                break;
            };
            let number = gone_as_none(data)?
                .flatten()
                .map(|data| data.revision_number);
            self.numbers.insert(revision, number);
            cancellation.check()?;
        }
        Ok(())
    }

    /// The state of `revision`, held for the group.
    async fn state(&mut self, revision: Hash) -> Result<Arc<State>, StateError> {
        if revision == self.latest.revision() {
            return Ok(self.latest.clone());
        }
        self.held.states.get(&self.repository, revision).await
    }

    /// Node `node` of `state`, its block held for the group; `None` where the tree has no such
    /// node, as a history naming the wrong node records.
    async fn node(&mut self, state: &State, node: NodeID) -> Result<Option<Node>, StateError> {
        let key = (state.revision(), NodeBlock::index(node));
        let block = if let Some(block) = self.held.nodes.get(&key) {
            block.clone()
        } else {
            if !in_tree(&self.repository, state, key.1).await? {
                return Ok(None);
            }
            let block = state.block(self.repository.clone(), key.1).await?;
            self.held.nodes.insert(key, block.clone());
            self.loaded();
            block
        };
        Ok(Some(*block.read().node(Node::index(node))))
    }

    /// The file metadata record of `node` in `state`, its block held for the group; `None` where
    /// the tree has no such node.
    async fn history(
        &mut self,
        state: &State,
        node: NodeID,
    ) -> Result<Option<NodeFileMetadata>, StateError> {
        let key = (state.revision(), history_block(node));
        let block = if let Some(block) = self.held.histories.get(&key) {
            block.clone()
        } else {
            if !in_tree(&self.repository, state, key.1).await? {
                return Ok(None);
            }
            let block = state
                .block_file_metadata(self.repository.clone(), key.1)
                .await?;
            self.held.histories.insert(key, block.clone());
            self.loaded();
            block
        };
        Ok(Some(history_in(&block, node)))
    }

    fn loaded(&mut self) {
        self.block_loads += 1;
        self.peak_held = self.peak_held.max(self.held.blocks());
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use super::CaughtUpWalk;

    impl CaughtUpWalk {
        /// The walk taking the latest revision's delta for one too large to read.
        pub fn with_oversized_delta(mut self) -> Self {
            self.delta = super::LatestDelta::Oversized;
            self
        }

        /// The most blocks the walk held at once.
        pub fn peak_held_blocks(&self) -> usize {
            self.peak_held
        }

        /// How many times the walk resolved the revisions from `K_c` back to the holder's edit.
        pub fn edit_resolutions(&self) -> u64 {
            self.edit_resolutions
        }

        /// The most revisions the walk held at once, or its queued lines held at a release past
        /// [`super::HOP_BUDGET`] hops.
        pub fn peak_held_states(&self) -> usize {
            self.peak_states
        }

        /// The blocks the walk read that it did not hold.
        pub fn block_loads(&self) -> u64 {
            self.block_loads
        }
    }
}
