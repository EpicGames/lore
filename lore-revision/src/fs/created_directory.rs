// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Whether a plain instance creates a directory under its view, which is what a FUSE instance's
//! listing holds.

use std::collections::VecDeque;
use std::sync::Arc;

use lore_error_set::prelude::*;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::change::NodeChange;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::node::BLOCK_NODE_COUNT;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::repository::RepositoryContext;
use crate::repository::prefetch::FetchAhead;
use crate::repository::prefetch::WarmedBlocks;
use crate::state::ChainStep;
use crate::state::ChainWalk;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;

/// Whether an operation writing the working tree creates the directory `node`, held in `state`
/// as `node_id` at `path`, which the walk enters, with view states `states` stepped at it: as the
/// view decides at the directory ([`Filter::view_creates_directory`]), else where something
/// below it is created, which reads its subtree until one is found. The walk fetches ahead
/// through `tasks`, which keeps the fetches still running when it ends.
pub async fn creates_directory(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    (node_id, node): (NodeID, &Node),
    path: &RelativePath,
    states: FilterStates,
    tasks: &mut AheadTasks,
) -> Result<bool, StateError> {
    let decided =
        repository
            .filter
            .view_creates_directory(states, path, node.child().is_none(), true);
    match decided {
        Some(created) => Ok(created),
        None => holds_created(repository, state, node_id, path, states, tasks).await,
    }
}

/// The most fetch-ahead tasks a provider's decisions run at once ([`AheadTasks`]).
#[lore_macro::test_pub]
const FETCH_AHEAD_TASKS: usize = 128;

/// A provider's limit on the fetch-ahead tasks its decisions run at once.
pub fn fetch_ahead_limit() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(FETCH_AHEAD_TASKS))
}

/// The fetch-ahead tasks of the decisions one operation runs: the provider's limit on how many
/// run at once ([`fetch_ahead_limit`]), and those a decision left running when it ended, which
/// the operation awaits before it returns ([`Self::finish`]), so that none is detached.
pub struct AheadTasks {
    limit: Arc<Semaphore>,
    left: Vec<JoinHandle<WarmedBlocks>>,
}

impl AheadTasks {
    /// The fetch-ahead tasks under `limit`, with none left running.
    pub fn new(limit: Arc<Semaphore>) -> Self {
        Self {
            limit,
            left: Vec::new(),
        }
    }

    /// Takes the fetches `other` holds that are still running.
    pub fn take(&mut self, other: Self) {
        self.left
            .extend(other.left.into_iter().filter(|fetch| !fetch.is_finished()));
    }

    /// Waits for every fetch left running.
    pub async fn finish(self) {
        for fetch in self.left {
            let _ = fetch.await;
        }
    }
}

/// What the walk's ahead-scan decided of a child on a directory's chain ([`read_next`]): the
/// child, whether the view decides at it that it is created, and its view states.
type Verdict = (NodeID, Option<bool>, FilterStates);

/// A directory [`holds_created`] has entered and not yet decided, its chain walked as the
/// State's children walks walk one ([`ChainWalk`]), with the verdicts the ahead-scan read of the
/// children it visits next, in chain order.
struct Entered {
    states: FilterStates,
    next: Option<NodeID>,
    walk: ChainWalk,
    block: Option<(usize, Arc<NodeBlock>)>,
    seen: VecDeque<Verdict>,
}

impl Entered {
    /// The directory `dir`, held in `dir_block`, its head read with its chain change count.
    fn new(
        (dir, dir_block): (NodeID, Arc<NodeBlock>),
        states: FilterStates,
        seen: VecDeque<Verdict>,
    ) -> Self {
        let (node, changes) = dir_block.node_with_chain_changes(Node::index(dir));
        Self {
            states,
            next: node.child(),
            walk: ChainWalk::new(dir, dir_block, changes),
            block: None,
            seen,
        }
    }

    /// Starts the walk again from the directory's head as it stands, with no verdict queued.
    fn restart(&mut self) {
        self.seen.clear();
        self.next = self.walk.head_again();
    }
}

/// The verdict of `child` at `path`, in a directory with view states `states`: the ahead-scan's
/// where `seen` holds it next, else the view's ([`child_created`]).
fn verdict(
    (seen, states): (&mut VecDeque<Verdict>, FilterStates),
    filter: &Filter,
    (child_id, child): (NodeID, &Node),
    path: &RelativePathBuf,
) -> (Option<bool>, FilterStates) {
    match seen.front() {
        Some(&(next, created, child_states)) if next == child_id => {
            seen.pop_front();
            (created, child_states)
        }
        _ => {
            seen.clear();
            child_created(filter, states, path, child)
        }
    }
}

/// The node blocks a decision fetches ahead of its walk at most at once ([`FetchAhead`]).
#[lore_macro::test_pub]
const FETCH_AHEAD: usize = 8;

/// The fetch a decision's walk fetches ahead through, connected when it first asks for a block.
#[derive(Default)]
enum Fetch {
    #[default]
    Unasked,
    /// The repository cannot fetch into its local store, or cannot connect.
    Unavailable,
    Connected(Box<FetchAhead>),
}

/// The fetches a decision's walk has started ahead of its reads ([`holds_created`]), the blocks
/// it has asked the local store about, one bit each, and the verdict queues of the directories it
/// left, for those it enters next. Dropped, it hands the fetches still running to `tasks`.
struct Ahead<'a> {
    tasks: &'a mut AheadTasks,
    fetch: Fetch,
    in_flight: Vec<(usize, JoinHandle<WarmedBlocks>)>,
    next: Vec<usize>,
    asked: Vec<u64>,
    spare: Vec<VecDeque<Verdict>>,
}

impl Drop for Ahead<'_> {
    fn drop(&mut self) {
        self.tasks.left.extend(
            self.in_flight
                .drain(..)
                .map(|(_, fetch)| fetch)
                .filter(|fetch| !fetch.is_finished()),
        );
    }
}

impl<'a> Ahead<'a> {
    fn new(tasks: &'a mut AheadTasks) -> Self {
        Self {
            tasks,
            fetch: Fetch::default(),
            in_flight: Vec::new(),
            next: Vec::new(),
            asked: Vec::new(),
            spare: Vec::new(),
        }
    }

    /// Waits for the fetch ahead of the block at `index`, where one is in flight, so the walk's
    /// read finds it in the local store rather than asking for it again.
    async fn landed(&mut self, index: usize) {
        if let Some(at) = self.in_flight.iter().position(|(held, _)| *held == index) {
            let (_, fetch) = self.in_flight.swap_remove(at);
            let _ = fetch.await;
        }
    }

    /// Whether the block at `index` was asked about.
    fn was_asked(&self, index: usize) -> bool {
        self.asked
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    /// Starts the fetches of the blocks in `self.next` the local store lacks, through
    /// `repository`, connected on the first, while the provider's limit has a permit free, and
    /// marks each asked about. A fetch that cannot start is left to the walk's read.
    async fn start(&mut self, repository: &Arc<RepositoryContext>, state: &State) {
        if self.next.is_empty() {
            return;
        }
        for &index in &self.next {
            if self.asked.len() <= index / 64 {
                self.asked.resize(index / 64 + 1, 0);
            }
            self.asked[index / 64] |= 1 << (index % 64);
        }
        if matches!(self.fetch, Fetch::Unasked) {
            // Boxed: once a decision, and inline it would grow the future of every decision.
            let connect: crate::BoxFuture<'_, _> =
                Box::pin(FetchAhead::connect(repository.clone(), state));
            self.fetch = match connect.await {
                Ok(Some(fetch)) => Fetch::Connected(Box::new(fetch)),
                _ => Fetch::Unavailable,
            };
        }
        if let Fetch::Connected(fetch) = &self.fetch
            && let Ok(started) = fetch.start(&self.next, &self.tasks.limit).await
        {
            self.in_flight.extend(started);
        }
        self.next.clear();
    }

    /// An empty verdict queue, one a directory left where there is one.
    fn queue(&mut self) -> VecDeque<Verdict> {
        self.spare.pop().unwrap_or_default()
    }

    /// Keeps `seen`, emptied, for a directory entered later.
    fn recycle(&mut self, mut seen: VecDeque<Verdict>) {
        seen.clear();
        self.spare.push(seen);
    }
}

/// Whether an operation writing the working tree creates `child`, at `path` with the view states
/// of its parent `states`, as the view decides it at the child: `None` for a directory only what
/// lies below it decides. Answers the child's own view states with it.
fn child_created(
    filter: &Filter,
    states: FilterStates,
    path: &RelativePathBuf,
    child: &Node,
) -> (Option<bool>, FilterStates) {
    let (child_states, dropped) =
        filter.child_excludes_tree(states, path, child.is_directory(), FilterMode::View);
    let created = if dropped {
        Some(false)
    } else if !child.is_directory() {
        Some(true)
    } else {
        filter.view_creates_child_directory(
            states,
            child_states,
            path,
            child.child().is_none(),
            true,
        )
    };
    (created, child_states)
}

/// Reads ahead the chain of the directory `at`, at `path`, from `sibling` on, as far as it stays
/// in `block`, the block at `index`, and holds nothing created: queues in `at` the verdict of each
/// child for the walk to take in its turn, and adds to `ahead`'s next blocks, up to
/// [`FETCH_AHEAD`] in flight, the first block of each directory the walk enters, then the block
/// the chain goes on in. Leaves out the blocks resident in `state` and those asked about already.
/// Reads no block.
fn read_next(
    (filter, state): (&Filter, &State),
    (index, block): (usize, &NodeBlock),
    (at, mut sibling, path): (&mut Entered, Option<NodeID>, &mut RelativePathBuf),
    ahead: &mut Ahead<'_>,
) {
    at.seen.clear();
    let in_flight = ahead.in_flight.len();
    let add = |to: usize, ahead: &mut Ahead<'_>| {
        if to != index
            && in_flight + ahead.next.len() < FETCH_AHEAD
            && !ahead.next.contains(&to)
            && !ahead.was_asked(to)
            && state.resident_block(to).is_none()
        {
            ahead.next.push(to);
        }
    };
    for _ in 0..BLOCK_NODE_COUNT {
        let Some(id) = sibling else {
            return;
        };
        if NodeBlock::index(id) != index {
            add(NodeBlock::index(id), ahead);
            return;
        }
        let node = block.node(Node::index(id));
        sibling = node.sibling();
        if node.is_discarded() || node.is_staged_delete() {
            continue;
        }
        let Ok(Some(name)) = block.node_name_ref_or_skip(id) else {
            continue;
        };
        path.push(&*name);
        drop(name);
        let (created, states) = child_created(filter, at.states, path, &node);
        path.pop();
        at.seen.push_back((id, created, states));
        match created {
            Some(true) => return,
            None => {
                if let Some(first) = node.child() {
                    add(NodeBlock::index(first), ahead);
                }
            }
            Some(false) => {}
        }
    }
}

/// The nodes a decision's walk reads for each unit of the task's budget it spends, beside one for
/// each directory it enters: a task's budget of 128 units bounds one poll at about 8,000 nodes.
const NODES_PER_BUDGET_UNIT: u32 = 64;

/// Whether the subtree of the directory `node_id` holds, at any depth, what an operation writing
/// the working tree creates: a file or link the view keeps, or a directory the view creates at the
/// directory itself. Walks the directories the view enters depth first, with one path buffer, and
/// stops at the first such node. Each block it loads, it reads ahead ([`read_next`]): it fetches
/// the blocks it reads next, so their round trips overlap, and decides each child it visits once.
/// A block the walk stops before reaching is fetched unread, by a fetch it hands to `tasks`. A
/// chain a move changes as the walk reads it is walked again from its head ([`ChainWalk`]). Each
/// directory it enters, and each [`NODES_PER_BUDGET_UNIT`] nodes it reads, spend a unit of the
/// task's budget, so a walk of blocks in memory, which awaits nothing else, gives the worker back to
/// the runtime once the budget is spent, however few directories it enters.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn holds_created<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a Arc<State>,
    node_id: NodeID,
    path: &'a RelativePath,
    states: FilterStates,
    tasks: &'a mut AheadTasks,
) -> impl Future<Output = Result<bool, StateError>> + 'a {
    async move {
        let dir_block = state
            .block(repository.clone(), NodeBlock::index(node_id))
            .await?;
        let filter = &repository.filter;
        let mut path = path.push_into_buf("");
        let mut ahead = Ahead::new(tasks);
        let mut entered = vec![Entered::new((node_id, dir_block), states, VecDeque::new())];
        let mut visited: u32 = 0;
        loop {
            let Some(at) = entered.last_mut() else {
                return Ok(false);
            };
            let Some(child_id) = at.next else {
                if at.walk.restart_at_end()? {
                    at.restart();
                    continue;
                }
                if let Some(left) = entered.pop() {
                    ahead.recycle(left.seen);
                }
                path.pop();
                continue;
            };
            visited = visited.wrapping_add(1);
            if visited.is_multiple_of(NODES_PER_BUDGET_UNIT) {
                tokio::task::coop::consume_budget().await;
            }
            let index = NodeBlock::index(child_id);
            let held = match at.block.take() {
                Some((held, block)) if held == index => block,
                _ => {
                    ahead.landed(index).await;
                    let loaded = state
                        .block_with_nametable(repository.clone(), index)
                        .await?;
                    ahead.in_flight.retain(|(_, fetch)| !fetch.is_finished());
                    read_next(
                        (filter, state),
                        (index, &loaded),
                        (at, Some(child_id), &mut path),
                        &mut ahead,
                    );
                    ahead.start(repository, state).await;
                    loaded
                }
            };
            let block = &at.block.insert((index, held)).1;
            let child = block.node(Node::index(child_id));
            match at.walk.step(child_id, &child)? {
                ChainStep::Restart => {
                    at.restart();
                    continue;
                }
                ChainStep::Skip => {
                    at.next = child.sibling();
                    continue;
                }
                ChainStep::Visit => at.next = child.sibling(),
            }
            if child.is_staged_delete() {
                continue;
            }
            let Some(name) = block
                .node_name_ref_or_skip(child_id)
                .forward::<StateError>("reading the name of a directory's child")?
            else {
                continue;
            };
            path.push(&*name);
            drop(name);
            match verdict((&mut at.seen, at.states), filter, (child_id, &child), &path) {
                (Some(true), _) => return Ok(true),
                (Some(false), _) => {
                    path.pop();
                }
                (None, child_states) => {
                    let seen = ahead.queue();
                    let dir = (child_id, block.clone());
                    entered.push(Entered::new(dir, child_states, seen));
                    tokio::task::coop::consume_budget().await;
                }
            }
        }
    }
}

/// What one change a sync makes, or one directory it leaves empty, can do to whether a plain
/// instance creates a directory above it ([`created_after`]).
#[derive(Clone, Copy, Default)]
pub struct ChangeEffect {
    /// It writes a file or link the view keeps, a directory the view creates at the directory
    /// itself, or leaves empty a directory the view keeps.
    creates: bool,
    /// It moves in a directory only its content decides, which the sync lists no change below.
    adds_undecided: bool,
    /// It adds a directory only its content decides, which the sync lists a change below unless
    /// the directory is empty ([`Self::of_emptied`]).
    adds_directory: bool,
    /// It takes away a node the view keeps.
    may_remove: bool,
}

impl ChangeEffect {
    /// The effect of `change` under the view of `filter`, read from the change alone.
    fn of(filter: &Filter, change: &NodeChange) -> Self {
        let (from, to) = (&change.from, &change.to);
        let added = !from.mapping.node.is_valid_node_id();
        let mut effect = Self::default();
        if to.mapping.node.is_valid_node_id() {
            match writes_created(filter, change.path(), to.flags.is_directory()) {
                Some(true) => effect.creates = true,
                Some(false) => {}
                None if change.relocated_from().is_some() => effect.adds_undecided = true,
                None => effect.adds_directory = added,
            }
        }
        if !added
            && (change.relocated_from().is_some()
                || !to.mapping.node.is_valid_node_id()
                || from.flags.is_directory() != to.flags.is_directory())
        {
            let at = change.relocated_from().unwrap_or(change.path());
            effect.may_remove |=
                !filter.excludes_tree(at, from.flags.is_directory(), FilterMode::View);
        }
        effect
    }

    /// The effect of a move at the path it moves from: what it may take away there, and nothing
    /// it writes.
    fn at_source(self) -> Self {
        Self {
            may_remove: self.may_remove,
            ..Self::default()
        }
    }

    /// The effect of a sync leaving the directory at `path` empty in the repository, from one
    /// walk of the view to it.
    fn of_emptied(filter: &Filter, path: &RelativePath) -> Self {
        Self {
            creates: filter.creates_directory(filter.exclusion_states(path), path, true),
            ..Self::default()
        }
    }

    /// The effect of a move at the path it moves to: what it writes there, and nothing it takes
    /// away at its source.
    fn at_destination(self) -> Self {
        Self {
            may_remove: false,
            ..self
        }
    }
}

/// The effects of `changes`, those a sync makes, and of `emptied`, the directories it leaves
/// empty, at each path below one of `dirs`, sorted, the directories whose answers it settles,
/// sorted by path: each such change read once against the view, a move both where it writes and
/// where it takes away, and a directory it adds with no change listed below as left empty.
pub fn effects_below<'a>(
    filter: &Filter,
    changes: &'a [NodeChange],
    emptied: &'a [RelativePath],
    dirs: &[&str],
) -> Vec<(&'a RelativePath, ChangeEffect)> {
    let mut below: Vec<(&RelativePath, ChangeEffect)> = changes
        .iter()
        .flat_map(|change| {
            let moved = change.relocated_from().is_some();
            let at = below_any(dirs, change.path()).then_some(change.path());
            let from = change.relocated_from().filter(|from| below_any(dirs, from));
            let effect = (at.is_some() || from.is_some()).then(|| ChangeEffect::of(filter, change));
            effect.into_iter().flat_map(move |effect| {
                let written = if moved {
                    effect.at_destination()
                } else {
                    effect
                };
                at.map(|at| (at, written))
                    .into_iter()
                    .chain(from.map(|from| (from, effect.at_source())))
            })
        })
        .chain(
            emptied
                .iter()
                .filter(|path| below_any(dirs, path))
                .map(|path| (path, ChangeEffect::of_emptied(filter, path))),
        )
        .collect();
    below.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let mut inside = String::new();
    for index in 0..below.len() {
        let (path, effect) = below[index];
        if effect.adds_directory {
            inside.clear();
            inside.push_str(path.as_str());
            inside.push('/');
            let first = below.partition_point(|(path, _)| path.as_str() < inside.as_str());
            if !below
                .get(first)
                .is_some_and(|(path, _)| path.as_str().starts_with(inside.as_str()))
            {
                below[index].1 = ChangeEffect::of_emptied(filter, path);
            }
        }
    }
    below
}

/// Whether `path` lies below one of `dirs`, sorted.
fn below_any(dirs: &[&str], path: &RelativePath) -> bool {
    let path = path.as_str();
    path.match_indices('/')
        .any(|(at, _)| dirs.binary_search(&&path[..at]).is_ok())
}

/// Whether a plain instance creates a directory after a sync, from `effects`, those of the sync's
/// changes below it and the directories below it that the sync leaves empty, where `was` answered before
/// them. A change that creates something creates the directory. Without one, a directory that
/// held nothing created still holds none unless a change moves in a directory only its content
/// decides, and one that held something still does unless a change may take it away. `None`
/// where only reading below the directory can tell.
pub fn created_after(was: bool, effects: impl Iterator<Item = ChangeEffect>) -> Option<bool> {
    let (mut adds_undecided, mut may_remove) = (false, false);
    for effect in effects {
        if effect.creates {
            return Some(true);
        }
        adds_undecided |= effect.adds_undecided;
        may_remove |= effect.may_remove;
    }
    match was {
        false => (!adds_undecided).then_some(false),
        true => (!may_remove).then_some(true),
    }
}

/// Whether a node a sync writes at `path`, a directory where `is_directory` says, is created as it
/// stands: a file or link the view keeps is, a directory where the view decides at the directory
/// as it does; `None` for a directory only its content decides.
fn writes_created(filter: &Filter, path: &RelativePath, is_directory: bool) -> Option<bool> {
    if filter.excludes_tree(path, is_directory, FilterMode::View) {
        return Some(false);
    }
    if !is_directory {
        return Some(true);
    }
    filter.view_creates_directory(filter.exclusion_states(path), path, false, true)
}
