// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_delete` — remove a batch of subtrees from the revision
//! being built. A node the loaded revision holds is staged for deletion and
//! stays in the tree until commit freezes it; a node this handle added has
//! nothing to delete and is discarded outright. The row of a link node removed
//! either way leaves the tree's link list.

use std::collections::HashSet;
use std::sync::Arc;

use lore_base::cancellation::CancellationCheck;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::SlowDown;
use lore_base::lore_spawn;
use lore_base::runtime::processor_count;
use lore_base::types::RepositoryId;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeDeleteCompleteEventData;
use lore_revision::interface::LoreArray;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::node::NodeIDExt;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::SiblingCycleGuard;
use lore_revision::repository::RepositoryContext;
use lore_revision::stage::StageError;
use lore_revision::state::LevelMark;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::state::StateNodeChildrenIterator;
use lore_revision::subtask;
use tokio::task::JoinSet;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::EntryFailure;
use crate::revision_tree::call::cancel_entries;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeGuard;
use crate::revision_tree::handle::RevisionTreeInternal;

/// One subtree to remove. The node must already exist and must not be the root.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreRevisionTreeDeleteEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's `DELETE_COMPLETE`
    pub entry_id: u64,
    /// Root of the subtree to remove, including its transitive children
    pub node_id: NodeID,
}

/// Arguments for `lore_revision_tree_delete`.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(delete_impl)]
pub struct LoreRevisionTreeDeleteArgs {
    /// Caller-chosen id echoed back as `batch_id` on `BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Subtrees to remove; each emits its own `DELETE_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeDeleteEntry>,
}

#[lore_macro::test_pub]
#[error_set]
enum DeleteError {
    InvalidArguments,
    SlowDown,
    Cancelled,
}

impl DeleteError {
    /// A rejection the arguments earned, alongside the generated `internal`
    /// constructor for a failure of ours.
    fn invalid(reason: impl Into<String>) -> Self {
        Self::from(InvalidArguments {
            reason: reason.into(),
        })
    }
}

fn emit_delete_complete(entry_id: u64, node_count: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeDeleteComplete(LoreRevisionTreeDeleteCompleteEventData {
        entry_id,
        node_count,
        error_code,
    })
    .send();
}

/// Emit the `entry_id`-carrying terminal for a failed entry, its count zero
/// whatever part of its subtree was removed.
fn emit_delete_error(entry_id: u64, error_code: LoreErrorCode) {
    emit_delete_complete(entry_id, 0, error_code);
}

/// Emit the terminal for the call as a whole, carrying its `batch_id`.
#[lore_macro::test_pub]
fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

/// An entry the planning refused: the whole batch is rejected as a bad argument, attributed to
/// `entry_id`.
///
/// The batch index goes into the reason as well, because a caller may leave
/// `entry_id` at zero — which any number of entries may share — so the id on its
/// own need not say which entry was at fault.
struct Rejection {
    entry_id: u64,
    entry_index: usize,
    reason: &'static str,
}

impl Rejection {
    /// Reports the rejection on its entry and makes the call's error.
    fn emit(self) -> DeleteError {
        emit_delete_error(self.entry_id, LoreErrorCode::InvalidArguments);
        DeleteError::invalid(format!("entry {}: {}", self.entry_index, self.reason))
    }
}

fn reject(entry_id: u64, entry_index: usize, reason: &'static str) -> Unplanned {
    Unplanned::Rejected(Rejection {
        entry_id,
        entry_index,
        reason,
    })
}

/// Why the planning produced no plan: an entry it refused, or a cancel of the call.
enum Unplanned {
    Rejected(Rejection),
    Cancelled,
}

impl Unplanned {
    /// Reports the rejection on its entry, or each of `entries` cancelled, and makes the call's
    /// error.
    fn emit(self, entries: &[LoreRevisionTreeDeleteEntry]) -> DeleteError {
        match self {
            Self::Rejected(rejection) => rejection.emit(),
            Self::Cancelled => cancel_deletes(entries),
        }
    }
}

/// Reports each of `entries` cancelled, for a cancel that came before the call applied any of
/// them, and makes the call's error, `Cancelled`.
fn cancel_deletes(entries: &[LoreRevisionTreeDeleteEntry]) -> DeleteError {
    cancel_entries(
        entries,
        |entry, code| emit_delete_error(entry.entry_id, code),
        "subtree deletions",
    )
}

/// A validated entry, ready to apply without further checks. The kind and
/// staging state are the ones the plan phase read, so the apply phase does not
/// fetch the target a second time.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
struct Planned {
    entry_id: u64,
    node_id: NodeID,
    /// The directory the node stood in, and its name's hash, as the plan read them: where an
    /// added root is detached from.
    parent: NodeID,
    name_hash: u64,
    staged_add: bool,
    directory: bool,
    link: bool,
}

/// Checks `entries` as a call does, reporting a rejection on its entry, or each entry cancelled.
#[cfg(feature = "test-util")]
pub async fn plan_entries(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    entries: &[LoreRevisionTreeDeleteEntry],
) -> Result<Vec<Planned>, DeleteError> {
    plan(state, context, entries, &CancellationCheck::current())
        .await
        .map_err(|unplanned| unplanned.emit(entries))
}

/// Checks every entry against the tree and against the rest of the batch, producing the apply plan.
/// Mutates nothing and reports nothing: the first invalid entry rejects the batch, handed back for
/// the call to report once its task has ended. Checks `cancellation` before each entry of its first
/// pass and each ancestor its second pass reads, and at a cancel hands back
/// [`Unplanned::Cancelled`]. A read of the tree takes no cancel, so no cancel reaches the refusal
/// of a node it cannot read.
///
/// A discarded slot and a slot the allocator never handed out both read back as
/// ordinary empty directories, so each is refused on its own terms; a zero name
/// length is what separates the second from a real node. Nesting is settled by
/// walking each target's ancestors — depth per entry, where comparing every pair
/// would cost the batch squared — with `cleared` holding the nodes already proven
/// to have no targeted ancestor so entries sharing a chain walk it once between
/// them.
async fn plan(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    entries: &[LoreRevisionTreeDeleteEntry],
    cancellation: &CancellationCheck,
) -> Result<Vec<Planned>, Unplanned> {
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut targets: HashSet<NodeID> = HashSet::with_capacity(entries.len());
    let mut ids: HashSet<u64> = HashSet::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(Unplanned::Cancelled);
        }
        let entry_id = entry.entry_id;
        if entry_id != 0 && !ids.insert(entry_id) {
            return Err(reject(entry_id, index, "two entries share one caller id"));
        }
        if !targets.insert(entry.node_id) {
            return Err(reject(
                entry_id,
                index,
                "two entries delete one node; a subtree is removed once",
            ));
        }
        if entry.node_id == ROOT_NODE {
            return Err(reject(
                entry_id,
                index,
                "the root is the revision itself and cannot be deleted",
            ));
        }

        let Ok(node) = state.node(context.clone(), entry.node_id).await else {
            return Err(reject(entry_id, index, "node id is unknown"));
        };
        if node.is_discarded() {
            return Err(reject(entry_id, index, "node has already been discarded"));
        }
        if node.name_length == 0 {
            return Err(reject(
                entry_id,
                index,
                "node id does not resolve to a named node",
            ));
        }
        if node.is_staged_delete() {
            return Err(reject(
                entry_id,
                index,
                "node is already staged for deletion",
            ));
        }

        planned.push(Planned {
            entry_id,
            node_id: entry.node_id,
            parent: node.parent,
            name_hash: node.name_hash,
            staged_add: node.is_staged_add(),
            directory: node.is_directory(),
            link: node.is_link(),
        });
    }

    let mut cleared: HashSet<NodeID> = HashSet::new();
    for (index, item) in planned.iter().enumerate() {
        let mut ancestor = item.node_id;
        loop {
            if cancellation.check().is_err() {
                return Err(Unplanned::Cancelled);
            }
            let Ok(node) = state.node(context.clone(), ancestor).await else {
                return Err(reject(
                    item.entry_id,
                    index,
                    "node id has an unreadable ancestor",
                ));
            };
            ancestor = node.parent;
            if !ancestor.is_valid_or_root_node_id() || ancestor == ROOT_NODE {
                break;
            }
            if targets.contains(&ancestor) {
                return Err(reject(
                    item.entry_id,
                    index,
                    "another entry deletes an ancestor of this node, which removes it already",
                ));
            }
            if !cleared.insert(ancestor) {
                break;
            }
        }
    }

    Ok(planned)
}

/// A tracked node of a level, below `parent`, reached by entry `entry_index`.
#[derive(Clone, Copy)]
struct Tracked {
    node_id: NodeID,
    parent: NodeID,
    entry_index: usize,
}

/// An added node standing in a tracked one, or an added entry root: the root of a subtree the
/// delete detaches whole.
#[derive(Clone, Copy)]
struct AddedRoot {
    node_id: NodeID,
    parent: NodeID,
    name_hash: u64,
    entry_index: usize,
}

/// What a group of a level found: its nodes staged, its failures per entry and the link nodes it
/// reached, in `T`, the tracked children making the next level, and the added children.
#[derive(Default)]
struct LevelFound<T> {
    tally: T,
    next: Vec<Tracked>,
    added: Vec<AddedRoot>,
}

/// Per entry of the batch, how many nodes the delete removed and how it failed, and the link nodes
/// the delete reached.
struct Applied {
    counts: Vec<u64>,
    failed: Vec<EntryFailure>,
    links: Vec<ReachedLink>,
}

/// The link nodes a fan-out task reached, and per entry its items reached, a count and how it
/// failed, consecutive items of one entry folded into one run, so a task's memory and its merge
/// follow its items, not the batch's entries.
#[derive(Default)]
struct Runs {
    runs: Vec<Run>,
    links: Vec<ReachedLink>,
}

/// A link node the delete reached, and the entry that reached it.
#[derive(Clone, Copy)]
struct ReachedLink {
    node_id: NodeID,
    entry: usize,
}

/// What consecutive items of one entry counted, and how they failed.
#[derive(Clone, Copy)]
struct Run {
    entry: usize,
    count: u64,
    failure: EntryFailure,
}

/// Where a group counts its entries' nodes and failures and notes the link nodes they reach: the
/// call's [`Applied`], or a fan-out task's [`Runs`].
trait Tally: Send {
    /// Counts `by` more nodes removed for `entry`.
    fn count(&mut self, entry: usize, by: u64);

    /// Fails `entry` as `failure` says, keeping the stronger failure.
    fn fail(&mut self, entry: usize, failure: EntryFailure);

    /// Notes `node_id`, a link node `entry` reached, whose row leaves the link list where the
    /// delete removes the node ([`drop_link_rows`]).
    fn reach_link(&mut self, entry: usize, node_id: NodeID);
}

impl Tally for Applied {
    fn count(&mut self, entry: usize, by: u64) {
        self.counts[entry] += by;
    }

    fn fail(&mut self, entry: usize, failure: EntryFailure) {
        self.failed[entry].merge(failure);
    }

    fn reach_link(&mut self, entry: usize, node_id: NodeID) {
        self.links.push(ReachedLink { node_id, entry });
    }
}

impl Tally for Runs {
    fn count(&mut self, entry: usize, by: u64) {
        match self.runs.last_mut() {
            Some(run) if run.entry == entry => run.count += by,
            _ => self.runs.push(Run {
                entry,
                count: by,
                failure: EntryFailure::NONE,
            }),
        }
    }

    fn fail(&mut self, entry: usize, failure: EntryFailure) {
        match self.runs.last_mut() {
            Some(run) if run.entry == entry => run.failure.merge(failure),
            _ => self.runs.push(Run {
                entry,
                count: 0,
                failure,
            }),
        }
    }

    fn reach_link(&mut self, entry: usize, node_id: NodeID) {
        self.links.push(ReachedLink { node_id, entry });
    }
}

impl Applied {
    /// Nothing removed and nothing failed, for `entry_count` entries.
    fn new(entry_count: usize) -> Self {
        Self {
            counts: vec![0u64; entry_count],
            failed: vec![EntryFailure::NONE; entry_count],
            links: Vec::new(),
        }
    }

    /// Fails every entry that has not failed as cancelled, for a cancel before any was applied.
    fn cancelled(mut self) -> Self {
        for failure in &mut self.failed {
            failure.merge(EntryFailure::CANCELLED);
        }
        self
    }

    /// Takes in what a fan-out task counted, and the link nodes it reached.
    fn take_runs(&mut self, mut runs: Runs) {
        for run in &runs.runs {
            self.count(run.entry, run.count);
            self.fail(run.entry, run.failure);
        }
        take_all(&mut self.links, &mut runs.links);
    }

    /// Reports each entry's outcome, an entry that failed with a count of zero, whatever part
    /// of its subtree it removed, and makes the call's result once the staging of the moves
    /// queued on the tree answered `staged`, as [`EntryFailure::batch_outcome`] makes it.
    fn emit(self, planned: &[Planned], staged: Result<(), StageError>) -> Result<(), DeleteError> {
        let mut applied = 0usize;
        let mut strongest = EntryFailure::NONE;
        for (index, item) in planned.iter().enumerate() {
            let failure = self.failed[index];
            if failure.failed() {
                strongest.merge(failure);
                emit_delete_error(item.entry_id, failure.code());
            } else {
                applied += 1;
                emit_delete_complete(item.entry_id, self.counts[index], LoreErrorCode::None);
            }
        }
        strongest.batch_outcome(applied, planned.len(), staged, "subtree deletions")
    }
}

/// Stages every tracked node of `level` for deletion, over at most one task per processor,
/// each reading the node's chain head under the lock its mark takes
/// ([`State::node_delete_level`]) and sorting the children it reaches: tracked ones make the
/// next level, added ones are the roots of subtrees to detach, and nodes staged for deletion or
/// discarded already are passed over. A node that cannot be marked fails its own entry and no
/// other, and a group that dies without reporting fails every entry it held. A level one task
/// takes is marked in place, with no task, where a panic fails the whole batch rather than the
/// group's entries.
async fn mark_level(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    level: Vec<Tracked>,
    found: &mut LevelFound<Applied>,
) {
    let total = level.len();
    let task_count = processor_count().min(total).max(1);
    if task_count == 1 {
        mark_group(state, context, &level, found).await;
        return;
    }
    let chunk = total.div_ceil(task_count);
    let ranges: Vec<(usize, usize)> = (0..total)
        .step_by(chunk)
        .map(|start| (start, (start + chunk).min(total)))
        .collect();
    fan_out(state, context, level, ranges, found, mark_group::<Runs>).await;
}

/// What the groups of a fan-out find ([`fan_out`]): each task finds into a [`Self::Own`] of its
/// own, holding its items' entries alone, merged into the call's once the task ends.
trait Found {
    /// The items a group is made of.
    type Item: Send + Sync + 'static;

    /// What a group's task finds into.
    type Own: Default + Send + 'static;

    /// Takes in what a group's task found.
    fn merge(&mut self, own: Self::Own);

    /// Fails the entry that reached `item`.
    fn fail_item(&mut self, item: &Self::Item);
}

/// A function that works the items of a group of a fan-out, one after another, into what the
/// group's task finds ([`fan_out`]). Each such function is a type of its own, so a task holds only
/// the future of its own work, which this trait names and bounds `Send`.
trait WorkGroup<'a, F: Found>: Copy + Send + 'static {
    /// The future of [`Self::work`].
    type Work: Future<Output = ()> + Send + 'a;

    /// Works `items` into `own`.
    fn work(
        self,
        state: &'a Arc<State>,
        context: &'a Arc<RepositoryContext>,
        items: &'a [F::Item],
        own: &'a mut F::Own,
    ) -> Self::Work;
}

impl<'a, F, W, R> WorkGroup<'a, F> for W
where
    F: Found,
    F::Item: 'a,
    W: Fn(&'a Arc<State>, &'a Arc<RepositoryContext>, &'a [F::Item], &'a mut F::Own) -> R
        + Copy
        + Send
        + 'static,
    R: Future<Output = ()> + Send + 'a,
{
    type Work = R;

    fn work(
        self,
        state: &'a Arc<State>,
        context: &'a Arc<RepositoryContext>,
        items: &'a [F::Item],
        own: &'a mut F::Own,
    ) -> R {
        self(state, context, items, own)
    }
}

/// Works `items` into `found`, each of `ranges` of them in a task of its own, as [`Found`] says:
/// `work` works the items of a range into a new [`Found::Own`]. A task that dies without reporting
/// fails every entry its range held.
async fn fan_out<F: Found>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    items: Vec<F::Item>,
    ranges: Vec<(usize, usize)>,
    found: &mut F,
    work: impl for<'a> WorkGroup<'a, F>,
) {
    let items = Arc::new(items);
    let mut tasks: JoinSet<(usize, F::Own)> = JoinSet::new();
    for (group, (start, end)) in ranges.iter().copied().enumerate() {
        let items = items.clone();
        let state = state.clone();
        let context = context.clone();
        lore_spawn!(
            tasks,
            subtask!(async move {
                let mut own = F::Own::default();
                work.work(&state, &context, &items[start..end], &mut own)
                    .await;
                (group, own)
            })
        );
    }

    let mut reported = vec![false; ranges.len()];
    while let Some(result) = tasks.join_next().await {
        if let Ok((group, own)) = result {
            reported[group] = true;
            found.merge(own);
        }
    }
    for (group, (start, end)) in ranges.iter().copied().enumerate() {
        if !reported[group] {
            for item in &items[start..end] {
                found.fail_item(item);
            }
        }
    }
}

impl Found for LevelFound<Applied> {
    type Item = Tracked;
    type Own = LevelFound<Runs>;

    fn merge(&mut self, mut own: LevelFound<Runs>) {
        self.tally.take_runs(own.tally);
        take_all(&mut self.next, &mut own.next);
        take_all(&mut self.added, &mut own.added);
    }

    fn fail_item(&mut self, item: &Tracked) {
        self.tally.fail(item.entry_index, EntryFailure::INTERNAL);
    }
}

impl Found for Applied {
    type Item = AddedRoot;
    type Own = Runs;

    fn merge(&mut self, own: Runs) {
        self.take_runs(own);
    }

    fn fail_item(&mut self, root: &AddedRoot) {
        self.fail(root.entry_index, EntryFailure::INTERNAL);
    }
}

/// Marks `items`, one after another, into `found`, as [`mark_level`] says.
async fn mark_group<T: Tally>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    items: &[Tracked],
    found: &mut LevelFound<T>,
) {
    for item in items {
        match state
            .node_delete_level(context, item.node_id, item.parent)
            .await
        {
            Ok(LevelMark::Marked(head)) => {
                found.tally.count(item.entry_index, 1);
                if let Err(error) = sort_children(state, context, item, head, found).await {
                    found.tally.fail(item.entry_index, EntryFailure::of(&error));
                }
            }
            Ok(LevelMark::Staged) => {}
            Ok(LevelMark::Other) => found.tally.fail(item.entry_index, EntryFailure::INTERNAL),
            Err(error) => found.tally.fail(item.entry_index, EntryFailure::of(&error)),
        }
    }
}

/// Moves everything `from` holds onto the end of `into`, taking its buffer where `into` holds
/// nothing, so the first group's findings are not copied.
fn take_all<T>(into: &mut Vec<T>, from: &mut Vec<T>) {
    if into.is_empty() {
        std::mem::swap(into, from);
    } else {
        into.append(from);
    }
}

/// Sorts the children of `item`, its chain starting at `head`, into `found`: tracked ones for
/// the next level, a tracked link noted as reached as well, and added ones as roots to detach.
async fn sort_children<T: Tally>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    item: &Tracked,
    head: Option<NodeID>,
    found: &mut LevelFound<T>,
) -> Result<(), StateError> {
    let mut cycle = SiblingCycleGuard::new(item.node_id);
    let mut next = head;
    // The block of the last child read, as siblings mostly share one.
    let mut held: Option<(usize, Arc<NodeBlock>)> = None;
    while let Some(child_id) = next {
        let block_index = NodeBlock::index(child_id);
        let block = match &held {
            Some((index, block)) if *index == block_index => block,
            _ => {
                let block = match state.resident_block(block_index) {
                    Some(block) => block,
                    None => state.block(context.clone(), block_index).await?,
                };
                &held.insert((block_index, block)).1
            }
        };
        let child = block.node(Node::index(child_id));
        child.walk_step(child_id, item.node_id, &mut cycle)?;
        next = child.sibling();
        if child.is_discarded() || child.is_staged_delete() {
            continue;
        }
        if child.is_staged_add() {
            found.added.push(AddedRoot {
                node_id: child_id,
                parent: item.node_id,
                name_hash: child.name_hash,
                entry_index: item.entry_index,
            });
        } else {
            if child.is_link() {
                found.tally.reach_link(item.entry_index, child_id);
            }
            found.next.push(Tracked {
                node_id: child_id,
                parent: item.node_id,
                entry_index: item.entry_index,
            });
        }
    }
    Ok(())
}

/// Whether the subtree of `item` holds an added directory holding a node that is not added: a
/// tracked node moved into it, which a detach of the directory would take along. Every directory
/// is walked, not only those holding the staged bit, so the answer does not rest on the staged
/// marks of the directories above an added node, which a climb that failed or was dropped leaves
/// incomplete. A node staged for deletion is passed over with all below it: the commit frees it
/// with the subtree. Links are leaves. `pending` is the caller's buffer for the directories still
/// to walk, each with whether it is added, cleared on entry. Checks `cancellation` before each
/// directory it walks and each child it reads, and at a cancel fails with `Cancelled`.
async fn mixed(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    item: &Planned,
    pending: &mut Vec<(NodeID, bool)>,
    cancellation: &CancellationCheck,
) -> Result<bool, StateError> {
    if !item.directory {
        return Ok(false);
    }
    pending.clear();
    pending.push((item.node_id, item.staged_add));
    while let Some((directory, added)) = pending.pop() {
        cancellation.check()?;
        let mut children =
            StateNodeChildrenIterator::new(state.clone(), context.clone(), directory).await?;
        while let Some((child_id, child)) = children.next().await? {
            cancellation.check()?;
            if child.is_staged_delete() {
                continue;
            }
            if added && !child.is_staged_add() {
                return Ok(true);
            }
            if child.is_directory() {
                pending.push((child_id, child.is_staged_add()));
            }
        }
    }
    Ok(false)
}

/// Detaches every added root of an entry that has not failed, grouped by parent, the groups over
/// at most one task per processor: detaches from one directory's chain run one after another, so
/// siblings do not fail each other's chain checks. Each root goes with its whole subtree onto the
/// State's pending queue ([`State::node_discard_pending`]), counted for its entry; one no longer
/// where the delete found it fails its entry. Where one task would take every group, they are
/// detached in place, with no task, where a panic fails the whole batch rather than the groups'
/// entries.
async fn detach_added(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    mut added: Vec<AddedRoot>,
    applied: &mut Applied,
) {
    added.retain(|root| !applied.failed[root.entry_index].failed());
    if added.is_empty() {
        return;
    }
    // Stable, so each parent's roots keep the order the delete read them in.
    added.sort_by_key(|root| root.parent);
    let group_count = 1 + added
        .windows(2)
        .filter(|pair| pair[0].parent != pair[1].parent)
        .count();
    let task_count = processor_count().min(group_count).max(1);
    if task_count == 1 {
        detach_group(state, context, &added, applied).await;
        return;
    }
    let mut groups: Vec<(usize, usize)> = Vec::with_capacity(group_count);
    let mut start = 0;
    for index in 1..=added.len() {
        if index == added.len() || added[index].parent != added[start].parent {
            groups.push((start, index));
            start = index;
        }
    }
    let per_task = groups.len().div_ceil(task_count);
    let batches: Vec<(usize, usize)> = groups
        .chunks(per_task)
        .map(|batch| (batch[0].0, batch[batch.len() - 1].1))
        .collect();
    fan_out(
        state,
        context,
        added,
        batches,
        applied,
        detach_group::<Runs>,
    )
    .await;
}

/// Detaches `roots` one after another onto the State's pending queue, counting each root's
/// subtree for its entry and noting the link nodes it discards; a root no longer where the delete
/// found it fails its entry.
async fn detach_group<T: Tally>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    roots: &[AddedRoot],
    tally: &mut T,
) {
    let mut links = Vec::new();
    for root in roots {
        match state
            .node_discard_pending(
                context.clone(),
                root.node_id,
                root.parent,
                root.name_hash,
                &mut links,
            )
            .await
        {
            Ok(Some(count)) => tally.count(root.entry_index, count),
            Ok(None) => tally.fail(root.entry_index, EntryFailure::INTERNAL),
            Err(error) => tally.fail(root.entry_index, EntryFailure::of(&error)),
        }
        for node_id in links.drain(..) {
            tally.reach_link(root.entry_index, node_id);
        }
    }
}

/// Takes the rows of the link nodes the delete reached out of the tree's link list, in one edit
/// for the batch, each where the delete left its node staged for deletion or discarded: a link
/// node it did not remove keeps its row, and a link node with no row is removed as any node is. A
/// link node that cannot be read fails the entry that reached it, and a link list that cannot be
/// read fails every entry that removed a link node.
///
/// A cold path, boxed by [`apply`]: only a batch that reaches a link node runs it, and its reads
/// would otherwise sit in the future of every delete.
async fn drop_link_rows(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    applied: &mut Applied,
) {
    let links = std::mem::take(&mut applied.links);
    let mut rows: Vec<(RepositoryId, NodeID, usize)> = Vec::with_capacity(links.len());
    for link in links {
        match state.node(context.clone(), link.node_id).await {
            Ok(node) if node.is_link() && (node.is_staged_delete() || node.is_discarded()) => {
                rows.push((node.address.context.into(), link.node_id, link.entry));
            }
            Ok(_) => {}
            Err(error) => applied.fail(link.entry, EntryFailure::of(&error)),
        }
    }
    if rows.is_empty() {
        return;
    }
    rows.sort_unstable();
    let removed = state
        .link_remove_if_present(context.clone(), |row| {
            rows.binary_search_by(|&(repository, node_id, _)| {
                (repository, node_id).cmp(&(row.repository(), row.local_node()))
            })
            .is_ok()
        })
        .await;
    if let Err(error) = removed {
        let failure = EntryFailure::of(&error);
        for &(_, _, entry) in &rows {
            applied.fail(entry, failure);
        }
    }
}

/// Checks and applies `planned` as a call does, with no cancel, reporting each entry's outcome.
#[cfg(feature = "test-util")]
pub async fn apply_plan(
    state: Arc<State>,
    context: Arc<RepositoryContext>,
    planned: Vec<Planned>,
) -> Result<(), DeleteError> {
    match check_entries(&state, &context, &planned, &CancellationCheck::default()).await {
        Ok((found, level)) => apply(&state, &context, found, level).await,
        Err(stopped) => stopped,
    }
    .emit(&planned, Ok(()))
}

/// Walks every planned subtree and removes it, counting per entry how many nodes went, and hands
/// the outcome back for the call to report once its task has ended. The walk runs to completion
/// whatever fails: an entry reports its own outcome, and the call reports how many entries did not
/// finish. An entry that failed reports nothing removed, since part of its subtree is in whichever
/// state the failure left it. It has no check, and [`delete_batch`] runs it under a `no_cancel`
/// guard.
///
/// It starts from what [`check_entries`] found and sorted, `found` and `level`, the first level to
/// stage. Tracked nodes are staged for deletion a level at a time, top-down, each level read from
/// the chain heads the level above read under its marks' locks, so a child added or restored
/// meanwhile is reached, staged and counted, or refused under the lock, and the added subtrees the
/// entries that have not failed reached are detached onto the pending queue. Last, the rows of the
/// link nodes it removed leave the link list ([`drop_link_rows`]).
///
/// No added subtree is checked again after the marks: an added directory the check did not see,
/// added since, holds only added nodes. A tracked node stands below an added directory only where
/// a move put it or a restore took it back, and each takes the State's moves permit: a move
/// in `move_batch` (`move_node.rs`) before its plan, a restore below an added directory in
/// `State::restore_ordered` (lore-revision's `state/node/rewrite.rs`), and the restore of a link
/// in `add_links` (`add.rs`). This call holds the permit from before its plan to after its last
/// change ([`delete_batch`]), so the links an add adds under it, and the pins a modify or a link
/// update moves under it (`move_pins` in `modify.rs`), land with their rows before or after the
/// batch.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn apply<'a>(
    state: &'a Arc<State>,
    context: &'a Arc<RepositoryContext>,
    mut found: LevelFound<Applied>,
    mut level: Vec<Tracked>,
) -> impl Future<Output = Applied> + 'a {
    async move {
        while !level.is_empty() {
            mark_level(state, context, level, &mut found).await;
            level = std::mem::take(&mut found.next);
        }

        detach_added(
            state,
            context,
            std::mem::take(&mut found.added),
            &mut found.tally,
        )
        .await;
        if !found.tally.links.is_empty() {
            Box::pin(drop_link_rows(state, context, &mut found.tally)).await;
        }
        found.tally
    }
}

/// Checks each entry's subtree ([`mixed`]), failing in the [`LevelFound`] it answers an entry whose
/// subtree holds a tracked node below an added directory, or cannot be read, with nothing staged or
/// detached, and sorts the entries left: an added root into the [`LevelFound`], a tracked one into
/// the level answered beside it, the first to stage, a tracked link noted in the [`LevelFound`] as
/// reached as well. Mutates nothing. A subtree is walked only
/// while the State may hold a tracked node below an added directory
/// ([`State::may_hold_tracked_below_added`]): unset, no subtree can be mixed, whatever the staged
/// marks of its directories, since a move notes it before any mark, under the moves permit this
/// call holds. Set, the walk takes every directory, so it does not rest on those marks either, and
/// checks `cancellation` before each directory and child: at a cancel it answers every entry that
/// has not failed as cancelled ([`Applied::cancelled`]), for the call to report with nothing
/// applied.
async fn check_entries(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    planned: &[Planned],
    cancellation: &CancellationCheck,
) -> Result<(LevelFound<Applied>, Vec<Tracked>), Applied> {
    let mut found = LevelFound {
        tally: Applied::new(planned.len()),
        next: Vec::new(),
        added: Vec::new(),
    };
    let tracked_below_added = state.may_hold_tracked_below_added();
    let mut level = Vec::new();
    let mut pending = Vec::new();
    for (entry_index, item) in planned.iter().enumerate() {
        if tracked_below_added {
            let failure = match mixed(state, context, item, &mut pending, cancellation).await {
                Ok(false) => EntryFailure::NONE,
                Ok(true) => EntryFailure::INTERNAL,
                Err(error) if error.is_cancelled() => return Err(found.tally.cancelled()),
                Err(error) => EntryFailure::of(&error),
            };
            if failure.failed() {
                found.tally.fail(entry_index, failure);
                continue;
            }
        }
        if item.staged_add {
            found.added.push(AddedRoot {
                node_id: item.node_id,
                parent: item.parent,
                name_hash: item.name_hash,
                entry_index,
            });
        } else {
            if item.link {
                found.tally.reach_link(entry_index, item.node_id);
            }
            level.push(Tracked {
                node_id: item.node_id,
                parent: item.parent,
                entry_index,
            });
        }
    }
    Ok((found, level))
}

/// Remove a batch of subtrees from the revision being built.
///
/// Each entry names the root of a subtree and removes it whole, transitive
/// children included. Every entry emits `RevisionTreeDeleteComplete` carrying
/// its own `entry_id` and the number of nodes its subtree removed, before the
/// call's `Complete`. An empty batch succeeds.
///
/// A node the loaded revision holds is **staged** for deletion: it keeps its
/// name, its parent and its place among its siblings, and the commit that
/// freezes the tree is what discards it. So it still lists as a child and still
/// reports through `node_info`, carrying `LORE_NODE_STAGED_ACTION_DELETE` — that
/// is how a caller sees what a commit would remove. A node **this handle
/// added** is a different case: it is in no revision yet, so there is nothing
/// for a commit to delete and it leaves the tree outright: it stops being listed,
/// `node_info` reads it as a freed id does, and the next commit that goes ahead frees
/// its node id.
/// A link is staged or discarded as one node; its subtree lives in the linked
/// repository's tree, which this verb does not touch. The row of every link node the
/// delete stages or discards, an entry's own or one below it, leaves the tree's link
/// list, so the commit registers it no more; a link node with no row in the list is
/// removed as any node is.
///
/// A staged deletion is reversible through `add`: adding the same name under the
/// same parent with the same kind restores the node, staged as a modification.
/// Its `file_id` survives, because a zero `address.context` preserves the
/// identity the node already had; a caller supplying one replaces it, exactly as
/// on `modify`. Only the node named comes back: restoring a directory leaves every
/// child still staged for deletion, since a restore cannot know which of them the
/// caller wants, so each has to be added back in turn. A discarded node is not
/// restorable — its id is gone, and adding the name again creates a new node. A
/// link node restored so comes back with its row in the link list, as the add
/// pins it.
///
/// The call as a whole reports on `RevisionTreeBatchComplete`, carrying the
/// call's own `batch_id` and firing exactly once — after any per-entry
/// terminals and before `Complete`. A failure that belongs to the call rather
/// than to one entry is reported only there: an unknown or closed handle, a
/// moves permit that cannot be taken, and the batch's own task ending without a
/// result, as a panic in it does.
///
/// Every entry is checked before any node is touched, and a single bad entry
/// rejects the whole call with `INVALID_ARGUMENTS` on that entry's `entry_id`,
/// leaving every subtree in place. The reason names the entry's batch index,
/// since `entry_id` may be `0` on several entries at once. Rejected are a node
/// id that is unknown, that addresses a slot holding no node, that has already
/// been discarded, that is already staged for deletion, or that is the root; a
/// node id another entry in the same batch also names; a node another entry in
/// the batch deletes an ancestor of, since that entry removes it already; and a
/// non-zero `entry_id` used by another entry — `0` means "not correlating this
/// entry" and may repeat.
///
/// Atomicity covers the rules checked here, which is every rule a caller can
/// break through the arguments. A failure after the checks pass — a block that
/// cannot be read, or a tree changing under the walk — belongs to the entry
/// whose subtree hit it: that entry reports the State's own code, or `INTERNAL`
/// for a tree that changed under the walk, with nothing removed,
/// every other entry reports its own outcome, and the call reports `INTERNAL`
/// for the batch. An entry the tree gave up on under load, heavy concurrent
/// change or a store asking it to slow down, reports `SLOW_DOWN` instead, which a
/// caller can retry, and so does the batch where nothing failed otherwise. A
/// failed entry may leave part of its subtree removed; nothing is rolled back,
/// the handle stays usable, and no revision is published until `commit`.
///
/// Memory while a batch runs is proportional to its entry count, for the plan and
/// each entry's count and failure; a task a level or the detaches spread over keeps
/// a count and a failure only for the entries its own items reach. Added to
/// that are two adjacent levels of the tracked subtrees being removed, the one
/// being staged and the next, collected from the chain heads its marks read, at a
/// few dozen bytes per node; one record per added subtree root found, and one per
/// link node reached, held to the end of the batch; and, while an entry's subtree is
/// checked, its directories still to walk.
///
/// Each entry's subtree is checked before any of it is staged, walking every
/// directory of it but those staged for deletion: an added directory holding a
/// node the loaded revision holds, moved there, fails the entry with `INTERNAL`,
/// and the entry changes nothing. A subtree is walked only once a move has put a
/// node the loaded revision holds into an added directory since the last commit.
///
/// Staging fans out. Nodes are staged one depth level at a time and a level's
/// nodes spread over at most one task per processor, since a tag is a flag write
/// under the node's own block lock, beside a read lock of its parent's, and
/// touches no parent or sibling pointer. Each added subtree is then detached from
/// its directory in one step, its nodes kept for the commit to free; detaches
/// from one directory run one after another. Per-entry events fire
/// in entry order after the whole batch has been walked, and carry a count only
/// on success. A node staged for deletion inside an added subtree, by a move
/// there then a delete, is not counted again.
///
/// A call holds the tree's moves permit from before its checks to after its last
/// change, so deletes and moves apply one after another, each checking its
/// entries against the tree the one before left: a second delete of a subtree
/// the first removed is rejected. Adds, modifications and restores run
/// alongside: one that lands before the delete reaches its directory is removed
/// with it, and one after is refused. A restore of a node below an added
/// directory, which stands there only once a move put it there, waits for the
/// permit instead: landing first, it makes the added subtree mixed, so the
/// delete's entry fails with `INTERNAL` and changes nothing. An add adds its links
/// under the permit as well, each link node with its row, and a modify or a link update moves
/// pins under it, so the delete finds each link with its row or neither. The batch runs in a task
/// the call waits for, so a call dropped part way still finishes its batch, and reports nothing.
///
/// A cancel stops the call while it waits for a commit on the handle, while it waits for the
/// moves permit, and while it checks the entries and their subtrees. Stopped there, it removes
/// nothing, reports every entry cancelled but one whose subtree check failed, which reports its
/// own code, and fails with the call's error for such an entry, or `Cancelled`. From its first
/// change it takes no cancel: it removes the whole batch, stages the moves queued on the tree,
/// and reports as it does with no cancel. The subtrees it removes and the moves queued bound
/// that stretch.
pub fn delete(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeDeleteArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, delete_impl)
}

/// What the task of a batch found.
enum Ran {
    /// The plan, each entry's outcome, and how the staging of the moves queued on the tree ended.
    Applied(Vec<Planned>, Applied, Result<(), StageError>),
    /// Why it planned nothing, with the arguments it was given.
    Unplanned(Unplanned, LoreRevisionTreeDeleteArgs),
}

/// Plan and apply one batch in a task of its own, then report what it found. Split out of the
/// dispatcher closure so the batch terminal fires on every path the batch can take, including an
/// early return.
///
/// The task holds a guard of its own, so a close waits for it, and takes the shared claim and
/// then the moves permit itself, as a move batch does: a delete and a move never interleave, and
/// a call dropped while its task runs leaves no subtree half deleted. Every event the batch
/// reports, its rejection included, is emitted here after the task ends, so a dropped call
/// reports nothing. A dropped call drops the task's `JoinHandle`, which detaches the task, as a
/// `DetachingJoinSet` would without its several hundred instructions per call. Otherwise the call
/// awaits the task, which is spawned under the call's context, so its cancellation reaches the
/// task and the call's completion waits for it.
///
/// The task's waits for the claim and the permit give way at a cancel, and the planning and the
/// check of each entry's subtree check for one, and the task checks once more before its first
/// change, so a cancel that came during the last read stops it too. A cancel there applies nothing
/// and reports every entry that has not failed cancelled. From the first change to the end of the
/// staging the task holds a `no_cancel` guard, bounded by the subtrees the batch removes and the
/// moves queued on the tree.
async fn delete_batch(
    internal: Arc<RevisionTreeInternal>,
    args: LoreRevisionTreeDeleteArgs,
) -> Result<(), DeleteError> {
    if args.entries.is_empty() {
        return Ok(());
    }
    let Some(guard) = RevisionTreeGuard::join(internal.clone()) else {
        return Err(DeleteError::invalid(
            "revision tree handle is unknown or has been closed",
        ));
    };
    let task = lore_spawn!(subtask!(async move {
        let context = internal.repository_context.clone();
        let Ok(access) = unless_cancelled(internal.access_shared()).await else {
            return Ok(Ran::Unplanned(Unplanned::Cancelled, args));
        };
        let state = access.state();
        let Ok(permit) = unless_cancelled(state.moves_permit()).await else {
            return Ok(Ran::Unplanned(Unplanned::Cancelled, args));
        };
        let permit = permit
            .map_err(|error| DeleteError::internal_with_context(error, "take the moves permit"))?;
        let cancellation = CancellationCheck::current();
        let planned = match plan(&state, &context, args.entries.as_slice(), &cancellation).await {
            Ok(planned) => planned,
            Err(unplanned) => return Ok(Ran::Unplanned(unplanned, args)),
        };
        let (found, level) = match check_entries(&state, &context, &planned, &cancellation).await {
            Ok(checked) => checked,
            Err(stopped) => return Ok(Ran::Applied(planned, stopped, Ok(()))),
        };
        if cancellation.check().is_err() {
            return Ok(Ran::Applied(planned, found.tally.cancelled(), Ok(())));
        }
        drop(cancellation);
        let applying = no_cancel();
        let applied = apply(&state, &context, found, level).await;
        let drained = if state.holds_promoted_moves() {
            lore_revision::file::stage::stage_promoted_moves_of_call_boxed(
                &context,
                &state,
                Some(&permit),
            )
            .await
            .map(drop)
        } else {
            Ok(())
        };
        drop(applying);
        drop(permit);
        drop(access);
        drop(guard);
        Ok::<_, DeleteError>(Ran::Applied(planned, applied, drained))
    }));
    match task.await.internal("run the delete's task")?? {
        Ran::Applied(planned, applied, drained) => applied.emit(&planned, drained),
        Ran::Unplanned(unplanned, args) => Err(unplanned.emit(args.entries.as_slice())),
    }
}

async fn delete_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeDeleteArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        delete,
        |args: &LoreRevisionTreeDeleteArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeDeleteArgs| {
            let call_id = args.batch_id;
            let result = delete_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    ))
    .await
}
