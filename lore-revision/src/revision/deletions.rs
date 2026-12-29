// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Where the paths one side of a 3-way diff deleted were last held on that side's history line.
//!
//! Asking whether a conflicting deletion was already merged across needs the revision that
//! deleted the path, which only the line's history can tell. One walk of the line answers every
//! deleted path at once. It compares each revision with the one after it on the line, and only
//! looks below the directories that changed between them.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use lore_base::lore_spawn;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::TryAcquireError;
use tokio::task::JoinSet;

use crate::change::NodeChange;
use crate::find;
use crate::hash;
use crate::lore::*;
use crate::lore_debug;
use crate::lore_trace;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::repository::is_reserved_node_name;
use crate::runtime::CancellationCheck;
use crate::state::State;
use crate::state::StateError;
use crate::state::Stop;

/// Path lookups kept in flight at once: of the line's first revision, and of one level of a
/// comparison. Each comparison in flight keeps its own, so the walks of a diff keep up to this
/// many times their permits in flight.
#[lore_macro::test_pub]
const LOOKUPS: usize = 64;

/// Lookups of one revision kept in flight at once, for the paths a comparison could not rule out.
const HELD_LOOKUPS: usize = 16;

/// Where a path was last held on a history line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LastHeld {
    /// The revision after the newest one holding the path, which deleted it. The line's first
    /// revision where that one holds the path itself.
    pub removed_in: Hash,
    /// Revision number of [`Self::removed_in`].
    pub removed_in_number: u64,
    /// Revision number of the newest revision of the line holding the path.
    pub held_number: u64,
    /// The node the path names in that revision, in the line's repository.
    pub node: NodeID,
}

/// For each path the deleting sides of a 3-way diff's conflicts removed, where that side's
/// history line last held it.
#[derive(Debug)]
pub struct Deletions {
    /// The repository whose lines were walked.
    repository: RepositoryId,
    /// For each line walked, by the revision it starts at, the paths asked about and where each
    /// was last held.
    lines: BTreeMap<Hash, BTreeMap<String, Option<LastHeld>>>,
}

impl Deletions {
    /// Walks the line in `repository` of every side that deletes a path of `conflicts`, each once
    /// for all its paths, down to the first revision numbered `bound` or lower.
    ///
    /// A deletion by a side in another repository, below a link, is left out: see
    /// [`Self::last_held`]. Lines are walked at the same time, sharing `permits` revision
    /// comparisons in flight, and the first line that fails stops the others.
    pub async fn walk<'a>(
        conflicts: impl IntoIterator<Item = &'a (NodeChange, NodeChange)>,
        repository: RepositoryId,
        bound: u64,
        permits: usize,
    ) -> Result<Self, StateError> {
        let mut starts: BTreeMap<Hash, LineStart> = BTreeMap::new();
        for change in conflicts
            .into_iter()
            .flat_map(|(source, target)| [source, target])
        {
            let context = &change.to.mapping.repository;
            if change.to.mapping.node.is_valid_node_id() || context.id != repository {
                continue;
            }
            let start = &change.to.mapping.state;
            starts
                .entry(start.revision())
                .or_insert_with(|| LineStart {
                    repository: context.clone(),
                    start: start.clone(),
                    paths: Vec::new(),
                })
                .paths
                .push(change.path().as_str().to_string());
        }

        let shared = LineWalks::new(permits);
        let walks = starts.into_iter().map(|(key, line)| {
            let shared = &shared;
            async move {
                let LineStart {
                    repository,
                    start,
                    paths,
                } = line;
                let found = walk_line(repository, start, paths, bound, shared).await?;
                Ok::<_, StateError>((key, found))
            }
        });
        // Every line ends its comparisons in flight, so that a failed one cancels none of
        // another's.
        let mut lines = BTreeMap::new();
        for walked in futures::future::join_all(walks).await {
            let (key, found) = walked?;
            lines.insert(key, found);
        }
        Ok(Self { repository, lines })
    }

    /// Where the line from `start` in `repository` last held `path`, as [`Self::walk`] found.
    /// `None` where no revision of it down to the bound holds the path.
    ///
    /// A path in another repository, below a link, is answered `None`, as the walk leaves that
    /// repository's lines out. Walking them needs the path spelled from the link's own root, and
    /// a bound in that repository's numbering.
    pub fn last_held(
        &self,
        repository: &RepositoryContext,
        start: &State,
        path: &str,
    ) -> Result<Option<LastHeld>, StateError> {
        if repository.id != self.repository {
            return Ok(None);
        }
        self.lines
            .get(&start.revision())
            .and_then(|line| line.get(path))
            .copied()
            .ok_or_else(|| {
                StateError::internal(format!(
                    "The history line from revision {} was not walked for {path}",
                    start.revision()
                ))
            })
    }
}

/// A deletion whose presence in a history is asked about: the path it removed, as the revision
/// before it spelled it, and the revision that concluded it, with its number: the revision that
/// removed the path, or one that descends from it.
#[derive(Clone, Debug)]
pub struct SoughtDeletion<'a> {
    pub path: &'a str,
    pub deleted: Hash,
    pub deleted_number: u64,
}

/// Whether a history carries a [`SoughtDeletion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carried {
    /// A line of the history starts at the revision that concluded the deletion, or reaches it
    /// holding the path in none of its revisions down to it.
    Carries,
    /// No line carries it.
    Absent,
    /// The walk passed its budget of lines, or a line met a revision or a block the store no
    /// longer holds before it settled the deletion.
    Indeterminate,
}

/// A line of [`carried`], by its start's revision number, newest first, and its start.
type LineKey = (std::cmp::Reverse<u64>, Hash);

/// For each of `sought`, whether the history of `start` carries its deletion, as
/// [`Carried::Carries`] says.
///
/// A line is walked as [`Deletions::walk`] walks one, from its start back along self parents to the
/// revision that removed the path. It carries the deletion where it starts at the revision sought,
/// or reaches that revision holding the path in none of its revisions down to it.
/// Where the revision that removed the path is a merge numbered above the one sought, a line starts
/// at the merge's other parent and is walked the same way. A line ends where it holds the path at
/// its start, where it removed the path in a revision numbered at or below the one sought, or where
/// it holds the path in no revision down to that number. So a line that holds the path again, as
/// another file at the path does, ends there and misses a deletion it carries below; and a branch
/// that removed the path itself, in a revision that is no merge, misses a deletion a later merge of
/// it brought.
///
/// Lines are walked newest first, each once, for every deletion that reaches it; each line a
/// deletion follows counts against `budget`, past which it is [`Carried::Indeterminate`]. A line
/// that meets a revision the store no longer holds answers each deletion it settled above it as a
/// line walked for that deletion alone does, and the others [`Carried::Indeterminate`]; a block the
/// store no longer holds does so only for the deletions of the path whose lookup needed it, so the
/// answers don't depend on `permits`, which bounds the revision comparisons a line keeps in flight.
/// Lines are a cold path, so each line's walk is boxed, and each line copies the path of each
/// deletion it walks for, one `String` per deletion per line, since the comparisons it spawns
/// hold the paths for as long as they run. Costs a line's revisions down to the lowest number
/// sought, and per revision on the line that removed a path above the one sought, one read of it
/// and, where it is a merge, one of its other parent, however many deletions it removed. Checks for
/// cancellation before each line, before each removing revision it reads, and before it returns.
pub async fn carried(
    repository: Arc<RepositoryContext>,
    start: Arc<State>,
    sought: &[SoughtDeletion<'_>],
    budget: u32,
    permits: usize,
) -> Result<Vec<Carried>, StateError> {
    let mut answers = vec![Carried::Absent; sought.len()];
    let mut followed = vec![0u32; sought.len()];
    let mut lines: BTreeMap<LineKey, (Arc<State>, Vec<usize>)> = BTreeMap::new();
    let reaching: Vec<usize> = (0..sought.len())
        .filter(|&index| start.revision_number() >= sought[index].deleted_number)
        .collect();
    if !reaching.is_empty() {
        lines.insert(
            (std::cmp::Reverse(start.revision_number()), start.revision()),
            (start, reaching),
        );
    }
    let shared = LineWalks::new(permits);
    let cancellation = CancellationCheck::current();
    loop {
        cancellation.check()?;
        let Some((_, (line_start, mut entries))) = lines.pop_first() else {
            break;
        };
        entries.retain(|&index| {
            if sought[index].deleted == line_start.revision() {
                answers[index] = Carried::Carries;
                return false;
            }
            followed[index] += 1;
            if followed[index] > budget {
                answers[index] = Carried::Indeterminate;
                return false;
            }
            true
        });
        let Some(bound) = entries
            .iter()
            .map(|&index| sought[index].deleted_number)
            .min()
        else {
            continue;
        };
        let paths = entries
            .iter()
            .map(|&index| sought[index].path.to_string())
            .collect();
        let mut watched: Vec<(Hash, &str)> = entries
            .iter()
            .map(|&index| (sought[index].deleted, sought[index].path))
            .collect();
        watched.sort_unstable();
        watched.dedup();
        let mut met = vec![false; watched.len()];
        let walked = Box::pin(walk_line_meeting(
            repository.clone(),
            line_start.clone(),
            paths,
            &watched,
            &mut met,
            bound,
            &shared,
        ))
        .await?;
        let mut stepping = answer_line(
            walked,
            &line_start,
            entries,
            sought,
            &watched,
            &met,
            &mut answers,
            &shared,
        );
        step_to_other_parents(
            &repository,
            &mut stepping,
            sought,
            &mut answers,
            &mut lines,
            &cancellation,
        )
        .await?;
    }
    Ok(answers)
}

/// Answers in `answers` the deletions of `sought` at `entries` that the walk of the line of
/// [`carried`] from `line_start` decided: `walked` is what the walk found of each path, and `met`
/// says which of `watched` it met. A deletion whose revision the line met carries it. Returns the
/// rest that the line removed in a revision numbered above the one sought, with that revision,
/// for [`step_to_other_parents`]; a line that held the path at its start, or removed it at or
/// below the revision sought, leaves its deletion [`Carried::Absent`]. Where the walk met a
/// revision the store no longer holds, it lets `shared` issue comparisons again, and
/// answers [`Carried::Indeterminate`] each deletion whose path it didn't find, unless the walk
/// reached a revision numbered at or below the one sought first, as a walk for that deletion alone
/// stops. A deletion whose path's lookup met a read of something the store no longer holds, at the
/// line's start or in a comparison whose newer revision is numbered above the one sought, is
/// [`Carried::Indeterminate`].
#[allow(clippy::too_many_arguments)]
fn answer_line(
    walked: LineWalked,
    line_start: &State,
    entries: Vec<usize>,
    sought: &[SoughtDeletion<'_>],
    watched: &[(Hash, &str)],
    met: &[bool],
    answers: &mut [Carried],
    shared: &LineWalks,
) -> Vec<(Hash, usize)> {
    let meets = |index: usize| {
        watched
            .binary_search(&(sought[index].deleted, sought[index].path))
            .is_ok_and(|at| met[at])
    };
    if walked.ended.is_some() {
        shared.resume();
    }
    let mut stepping: Vec<(Hash, usize)> = Vec::new();
    for index in entries {
        let wanted = &sought[index];
        if meets(index) {
            answers[index] = Carried::Carries;
            continue;
        }
        let Some(Some(held)) = walked.found.get(wanted.path) else {
            if walked
                .ended
                .is_some_and(|reached| reached > wanted.deleted_number)
                || walked
                    .unknown
                    .binary_search_by(|(path, _)| path.as_str().cmp(wanted.path))
                    .is_ok_and(|at| walked.unknown[at].1 > wanted.deleted_number)
            {
                answers[index] = Carried::Indeterminate;
            }
            continue;
        };
        let held_at_start = held.removed_in == line_start.revision()
            && held.held_number == line_start.revision_number();
        if held_at_start || held.removed_in_number <= wanted.deleted_number {
            continue;
        }
        stepping.push((held.removed_in, index));
    }
    stepping
}

/// Queues on `lines` the line at the other parent of each revision `stepping` names, a revision
/// of a line of [`carried`] that removed the path of the deletion of `sought` at the index beside
/// it, for each such deletion numbered at or below that parent. A deletion whose removing revision
/// is no merge queues nothing; one whose removing revision or other parent the store no longer
/// holds is answered [`Carried::Indeterminate`] in `answers`. Sorts `stepping` and reads each
/// removing revision once, and its other parent once where it is a merge, holding one pair at a
/// time; allocates only for a line it queues first. Checks `cancellation` before it reads each
/// removing revision.
async fn step_to_other_parents(
    repository: &Arc<RepositoryContext>,
    stepping: &mut [(Hash, usize)],
    sought: &[SoughtDeletion<'_>],
    answers: &mut [Carried],
    lines: &mut BTreeMap<LineKey, (Arc<State>, Vec<usize>)>,
    cancellation: &CancellationCheck,
) -> Result<(), StateError> {
    stepping.sort_unstable();
    for group in stepping.chunk_by(|a, b| a.0 == b.0) {
        cancellation.check()?;
        let other_state = match other_parent(repository, group[0].0).await? {
            OtherParent::Merge(state) => state,
            OtherParent::NoMerge => continue,
            OtherParent::Gone => {
                for &(_, index) in group {
                    answers[index] = Carried::Indeterminate;
                }
                continue;
            }
        };
        for &(_, index) in group {
            if other_state.revision_number() < sought[index].deleted_number {
                continue;
            }
            lines
                .entry((
                    std::cmp::Reverse(other_state.revision_number()),
                    other_state.revision(),
                ))
                .or_insert_with(|| (other_state.clone(), Vec::new()))
                .1
                .push(index);
        }
    }
    Ok(())
}

/// The other parent of a revision that removed a path on a line of [`carried`].
enum OtherParent {
    /// The revision is a merge, whose other parent has this state.
    Merge(Arc<State>),
    /// The revision is no merge.
    NoMerge,
    /// The store no longer holds the revision, or its other parent.
    Gone,
}

/// The other parent of `removing`, a revision that removed a path on a line of [`carried`]. Reads
/// the state data of `removing` alone, for its parents, and the state of the other parent, which
/// starts a line.
async fn other_parent(
    repository: &Arc<RepositoryContext>,
    removing: Hash,
) -> Result<OtherParent, StateError> {
    let parents = find::pointed_state(
        repository,
        removing,
        crate::immutable::read_options_from_repository(repository),
    )
    .await
    .forward_any::<StateError>("reading the parents of a revision that removed a path");
    let Some(removing) = super::last_modified::gone_as_none(parents)?.flatten() else {
        return Ok(OtherParent::Gone);
    };
    let other = removing.parent[1];
    if other.is_zero() {
        return Ok(OtherParent::NoMerge);
    }
    Ok(
        match super::last_modified::gone_as_none(
            State::deserialize(repository.clone(), other).await,
        )? {
            Some(state) => OtherParent::Merge(state),
            None => OtherParent::Gone,
        },
    )
}

/// A line to walk, and the deleted paths to walk it for.
struct LineStart {
    repository: Arc<RepositoryContext>,
    start: Arc<State>,
    paths: Vec<String>,
}

/// What the walks of several lines share: the revision comparisons they may keep in flight
/// between them, the permits of their pagers to request pages ahead, and whether one failed, which
/// stops the others issuing more.
#[lore_macro::test_pub]
struct LineWalks {
    permits: Arc<Semaphore>,
    /// The most comparisons of a line issued and not yet taken in line order.
    window: usize,
    /// The permits of the walks' pagers to request pages ahead, as [`find::lines_ahead`] gives
    /// them.
    lines_ahead: Arc<Semaphore>,
    stopped: AtomicBool,
}

impl LineWalks {
    #[lore_macro::test_pub]
    fn new(permits: usize) -> Self {
        let permits = permits.max(1);
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            window: permits,
            lines_ahead: find::lines_ahead(),
            stopped: AtomicBool::new(false),
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    /// Lets the walks issue comparisons again once the walk that stopped them has ended, for a
    /// line walked after it.
    fn resume(&self) {
        self.stopped.store(false, Ordering::Relaxed);
    }

    #[lore_macro::test_pub]
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// A permit to compare two revisions: one free now, else, where `waiting` is false, the first
    /// to come free. `None` where none is free and the caller has comparisons of its own to wait
    /// on, which free one.
    async fn permit(&self, waiting: bool) -> Result<Option<OwnedSemaphorePermit>, StateError> {
        match self.permits.clone().try_acquire_owned() {
            Ok(permit) => Ok(Some(permit)),
            Err(TryAcquireError::NoPermits) if waiting => Ok(None),
            Err(TryAcquireError::NoPermits) => self
                .permits
                .clone()
                .acquire_owned()
                .await
                .map(Some)
                .map_err(permit_failed),
            Err(err) => Err(permit_failed(err)),
        }
    }
}

#[track_caller]
fn permit_failed(err: impl std::error::Error + Send + Sync + 'static) -> StateError {
    StateError::internal_with_context(
        err,
        "Failed to take a permit to compare revisions of a history line",
    )
}

/// A path the walk looks for, and where each of its components ends.
#[derive(Clone, Debug)]
struct Pending {
    path: String,
    ends: Vec<usize>,
}

impl Pending {
    fn new(path: String) -> Self {
        let ends = path
            .match_indices('/')
            .map(|(index, _)| index)
            .chain([path.len()])
            .collect();
        Self { path, ends }
    }

    /// The number of components.
    fn depth(&self) -> usize {
        self.ends.len()
    }

    /// The component at `depth`.
    fn component(&self, depth: usize) -> &str {
        let start = if depth == 0 {
            0
        } else {
            self.ends[depth - 1] + 1
        };
        &self.path[start..self.ends[depth]]
    }

    fn components(&self) -> impl Iterator<Item = &str> {
        (0..self.depth()).map(|depth| self.component(depth))
    }
}

/// What comparing a revision with the one after it on the line found.
struct Comparison {
    /// The newer revision of the two.
    newer: Hash,
    newer_number: u64,
    /// The older revision of the two, and its number.
    older: Hash,
    older_number: u64,
    /// The pending paths the older revision holds, by index, with the node each names.
    held: Vec<(u32, NodeID)>,
    /// The pending paths whose lookup in the older revision met a block the store no longer holds,
    /// where the comparison answers them per path, boxed: a cold path.
    missed: Option<Box<Missed>>,
}

/// The paths a comparison couldn't look up in its older revision, as the store no longer holds a
/// block: their indices, and the first such lookup's failure.
struct Missed {
    unknown: Vec<u32>,
    gone: StateError,
}

/// What the lookups of a line's pending paths at its start found.
struct StartLookups {
    /// For each pending path, by index, where the start holds it, a [`LastHeld`] naming the start;
    /// `None` where the start doesn't hold it or its lookup met a read of something the store no
    /// longer holds.
    held: Vec<Option<LastHeld>>,
    /// The indices of the paths whose lookup met such a read, ascending, each with `u64::MAX`, as
    /// [`LineWalked::unknown`] gives a lookup at the start.
    unknown: Vec<(u32, u64)>,
    /// The first such read's failure, boxed: a cold path.
    gone: Option<Box<StateError>>,
}

/// Looks up each of `pending` at `start`, the start of a line, [`LOOKUPS`] at a time. A lookup that
/// meets a read of something the store no longer holds is answered by `on_gone`: `Ok` with the
/// failure to keep, which leaves its path unknown and the lookups going on, or `Err` with the
/// failure that ends them, starting no further lookup. Any other failure fails. Checks for
/// cancellation before it takes each lookup's answer, so that a cancel starts no further lookup:
/// one cancellation check per path.
async fn start_lookups(
    repository: &Arc<RepositoryContext>,
    start: &Arc<State>,
    pending: &Arc<Vec<Pending>>,
    on_gone: impl Fn(StateError) -> Result<StateError, StateError>,
) -> Result<StartLookups, StateError> {
    let mut found = StartLookups {
        held: Vec::with_capacity(pending.len()),
        unknown: Vec::new(),
        gone: None,
    };
    let mut lookups = std::pin::pin!(
        futures::stream::iter(0..pending.len())
            .map(|index| {
                let (repository, start, pending) =
                    (repository.clone(), start.clone(), pending.clone());
                async move {
                    let node = held_in(&repository, &start, &pending[index].path).await?;
                    Ok::<_, StateError>(node.map(|node| LastHeld {
                        removed_in: start.revision(),
                        removed_in_number: start.revision_number(),
                        held_number: start.revision_number(),
                        node,
                    }))
                }
            })
            .buffered(LOOKUPS)
    );
    let cancellation = CancellationCheck::current();
    loop {
        cancellation.check()?;
        let Some(looked) = lookups.next().await else {
            break;
        };
        match looked {
            Ok(held) => found.held.push(held),
            Err(err) if super::last_modified::is_gone(&err) => {
                let err = on_gone(err)?;
                found.unknown.push((found.held.len() as u32, u64::MAX));
                found.held.push(None);
                found.gone.get_or_insert_with(|| Box::new(err));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(found)
}

/// What a walk of a line found.
struct LineWalked {
    /// Where the line last held each path, `None` where the walk didn't find it held.
    found: BTreeMap<String, Option<LastHeld>>,
    /// The first read the walk met of something the store no longer holds.
    gone: Option<StateError>,
    /// Where such a read ended the walk before the line's end, the number of the oldest revision
    /// it searched for the paths: a path it didn't find is held in no revision of the line from
    /// its start down to it. A path the walk found is settled all the same, as it is found in line
    /// order.
    ended: Option<u64>,
    /// The paths whose lookup met such a read, at the line's start or in a comparison the walk took
    /// before it settled them, sorted, which the walk left, each with the number of the revision
    /// down to which the line holds it in no revision: the newer revision of that comparison, and
    /// `u64::MAX` for a lookup at the start.
    unknown: Vec<(String, u64)>,
}

/// Results that arrive in any order, taken in the order of their indices from zero.
#[lore_macro::test_pub]
struct InOrder<T> {
    /// The index of the next result to take.
    next: usize,
    waiting: BTreeMap<usize, T>,
}

impl<T> InOrder<T> {
    #[lore_macro::test_pub]
    fn new() -> Self {
        Self {
            next: 0,
            waiting: BTreeMap::new(),
        }
    }

    /// Takes the result at `index`, and gives `each` those now next in order, each once.
    #[lore_macro::test_pub]
    fn take(&mut self, index: usize, result: T, mut each: impl FnMut(T)) {
        if index == self.next {
            each(result);
            self.next += 1;
        } else {
            self.waiting.insert(index, result);
        }
        while let Some(result) = self.waiting.remove(&self.next) {
            each(result);
            self.next += 1;
        }
    }

    /// How many results were answered.
    #[lore_macro::test_pub]
    fn taken(&self) -> usize {
        self.next
    }
}

/// Walks the line from `start` back along self parents for where each of `paths` was last held,
/// down to the first revision numbered `bound` or lower, or to the line's end. `start` is checked
/// too.
///
/// A revision is compared with the one after it, so one is only searched where the two differ
/// above a pending path. A path below a link is not held in `repository`. Revisions the local
/// store lacks are read from the remote by a [`find::LinePager`], which takes its permit to request
/// pages ahead from `shared`. Each comparison in flight holds one of the comparison permits
/// `shared` holds, a line issues at most its window past the comparisons taken, and results are
/// taken in line order, so each path is found in the newest revision holding it. A revision that
/// cannot be read fails the walk once the comparisons in flight end, with the first failure the
/// walk met, and stops the other walks sharing `shared` issuing comparisons. A path whose lookup
/// at the start meets a block the store no longer holds fails the walk too, at once: it starts no
/// further lookup and compares no revision. A cold path, which stops no other walk.
#[lore_macro::test_pub]
fn walk_line<'a>(
    repository: Arc<RepositoryContext>,
    start: Arc<State>,
    paths: Vec<String>,
    bound: u64,
    shared: &'a LineWalks,
) -> impl Future<Output = Result<BTreeMap<String, Option<LastHeld>>, StateError>> + Send + 'a {
    let (pending, _) = pending_paths(paths, &[]);
    async move {
        log_line_walk(&start, pending.len(), bound);
        let lookups = start_lookups(&repository, &start, &pending, Err).await?;
        let walked = walk_from_start(
            repository,
            start,
            pending,
            lookups,
            Watching {
                watched: &[],
                places: &[],
                met: &mut [],
                gone_yields: false,
            },
            bound,
            shared,
        )
        .await?;
        match walked.gone {
            Some(err) => Err(err),
            None => Ok(walked.found),
        }
    }
}

/// [`walk_line`], setting also, for each of `watched`, a revision and one of `paths` sorted, the
/// flag at its place in `met` where the line reaches the revision while it holds the path in no
/// revision from its start down to it: the start, or the older revision of a comparison the walk
/// took. The comparisons are taken in line order, so the flags don't depend on how many are in
/// flight, and a walk that fails keeps those of the revisions it reached, the older revision of
/// its last comparison taken included.
///
/// A revision the store no longer holds ends the walk where it is met, as any failure to read does,
/// and the walk answers what it found before it, with that failure in [`LineWalked::gone`]. A path
/// whose lookup, at the start or in a comparison, meets a block the store no longer holds is left
/// out of the walk from there, in [`LineWalked::unknown`], where the comparisons taken in line
/// order before it didn't settle it, and the others are walked, so the answers don't depend on how
/// many comparisons are in flight; the first such failure is held boxed until the walk ends, a cold
/// path. Any other failure fails the walk, met before or after such a read. Costs a binary search
/// of `paths` per watched revision, of `watched` per comparison taken and at the start, and of the
/// paths left out per path the walk keeps.
async fn walk_line_meeting(
    repository: Arc<RepositoryContext>,
    start: Arc<State>,
    paths: Vec<String>,
    watched: &[(Hash, &str)],
    met: &mut [bool],
    bound: u64,
    shared: &LineWalks,
) -> Result<LineWalked, StateError> {
    log_line_walk(&start, paths.len(), bound);
    let (pending, places) = pending_paths(paths, watched);
    let lookups = start_lookups(&repository, &start, &pending, Ok).await?;
    walk_from_start(
        repository,
        start,
        pending,
        lookups,
        Watching {
            watched,
            places: &places,
            met,
            gone_yields: true,
        },
        bound,
        shared,
    )
    .await
}

/// Logs the start of a walk of the line from `start` for `paths` deleted paths, down to `bound`.
fn log_line_walk(start: &State, paths: usize, bound: u64) {
    lore_debug!(
        "Walk history line from revision {} -> {} for {} deleted paths, down to revision number {bound}",
        start.revision(),
        start.revision_number(),
        paths
    );
}

/// `paths` as the walk's pending paths, sorted by their components with duplicates removed, and
/// for each of `watched`, the place of its path among them.
fn pending_paths(
    paths: Vec<String>,
    watched: &[(Hash, &str)],
) -> (Arc<Vec<Pending>>, Vec<Option<usize>>) {
    let mut pending: Vec<Pending> = paths.into_iter().map(Pending::new).collect();
    pending.sort_unstable_by(|a, b| a.components().cmp(b.components()));
    pending.dedup_by(|a, b| a.path == b.path);
    let watched_paths = watched
        .iter()
        .map(|(_, path)| {
            pending
                .binary_search_by(|held| held.components().cmp(path.split('/')))
                .ok()
        })
        .collect();
    (Arc::new(pending), watched_paths)
}

/// The watched revisions of [`walk_line_meeting`]: each a revision and one of its paths, the
/// place of each path among the walk's pending paths, and the flags the walk sets for them; and
/// whether a later failure takes the place of a read of what the store no longer holds, as
/// [`keep_failure`] says.
struct Watching<'w> {
    watched: &'w [(Hash, &'w str)],
    places: &'w [Option<usize>],
    met: &'w mut [bool],
    gone_yields: bool,
}

/// The walk of [`walk_line_meeting`] from what the lookups of `pending` at `start` found, setting
/// the flags of `watching`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn walk_from_start<'a>(
    repository: Arc<RepositoryContext>,
    start: Arc<State>,
    pending: Arc<Vec<Pending>>,
    lookups: StartLookups,
    watching: Watching<'a>,
    bound: u64,
    shared: &'a LineWalks,
) -> impl Future<Output = Result<LineWalked, StateError>> + Send + 'a {
    let StartLookups {
        mut held,
        mut unknown,
        mut gone,
    } = lookups;
    let Watching {
        watched,
        places,
        met,
        gone_yields,
    } = watching;
    async move {
        let mut reached = start.revision_number();
        meet(watched, places, met, start.revision(), &held, &unknown);
        let mut live: Arc<[u32]> = (0u32..)
            .zip(&held)
            .filter(|(index, held)| held.is_none() && !is_unknown(&unknown, *index))
            .map(|(index, _)| index)
            .collect();

        let mut comparisons: JoinSet<Result<(usize, Comparison), StateError>> = JoinSet::new();
        let mut in_order = InOrder::new();
        let mut issued = 0usize;
        let mut newer = start;
        let mut line_ended = newer.revision_number() <= bound;
        let mut pager: find::LinePager =
            find::LinePager::new(repository.clone(), shared.lines_ahead.clone());
        let mut failure = None;
        let cancellation = CancellationCheck::current();
        loop {
            while !line_ended
                && !live.is_empty()
                && !shared.stopped()
                && issued - in_order.taken() < shared.window
            {
                if let Err(cancelled) = cancellation.check() {
                    failure = Some(cancelled.into());
                    line_ended = true;
                    break;
                }
                let permit = match shared.permit(!comparisons.is_empty()).await {
                    Ok(Some(permit)) => permit,
                    Ok(None) => break,
                    Err(err) => {
                        failure = Some(err);
                        line_ended = true;
                        break;
                    }
                };
                // Another walk may have failed while this one waited for the permit.
                if shared.stopped() {
                    break;
                }
                let parent = newer.parent_self();
                if parent.is_zero() {
                    line_ended = true;
                    break;
                }
                if let Err(cancelled) = pager.page_in(parent, newer.revision_number(), bound).await
                {
                    failure = Some(cancelled.into());
                    line_ended = true;
                    break;
                }
                let older = match State::deserialize(repository.clone(), parent).await {
                    Ok(older) => older,
                    Err(err) => {
                        failure = Some(err);
                        line_ended = true;
                        break;
                    }
                };
                line_ended = older.revision_number() <= bound;
                lore_spawn!(
                    comparisons,
                    compare(
                        issued,
                        repository.clone(),
                        newer,
                        older.clone(),
                        pending.clone(),
                        live.clone(),
                        permit,
                        gone_yields,
                    )
                );
                issued += 1;
                newer = older;
            }
            if failure.is_some() {
                shared.stop();
            }

            let Some(joined) = comparisons.join_next().await else {
                break;
            };
            let (index, comparison) = match joined {
                Ok(Ok(done)) => done,
                Ok(Err(err)) => {
                    keep_failure(&mut failure, err, gone_yields);
                    line_ended = true;
                    shared.stop();
                    continue;
                }
                Err(err) => {
                    keep_failure(
                        &mut failure,
                        StateError::internal_with_context(
                            err,
                            "Failed to compare two revisions of a history line",
                        ),
                        gone_yields,
                    );
                    line_ended = true;
                    shared.stop();
                    continue;
                }
            };
            let mut taken_paths = false;
            in_order.take(index, comparison, |comparison| {
                reached = comparison.older_number;
                if let Some(missed) = comparison.missed {
                    taken_paths |= leave_unknown(
                        &held,
                        &mut unknown,
                        comparison.newer_number,
                        &mut gone,
                        *missed,
                    );
                }
                for (index, node) in comparison.held {
                    let last_held = &mut held[index as usize];
                    if last_held.is_some() || is_unknown(&unknown, index) {
                        continue;
                    }
                    lore_trace!(
                        "{} last held in revision number {}, deleted in {} -> {}",
                        pending[index as usize].path,
                        comparison.older_number,
                        comparison.newer,
                        comparison.newer_number
                    );
                    *last_held = Some(LastHeld {
                        removed_in: comparison.newer,
                        removed_in_number: comparison.newer_number,
                        held_number: comparison.older_number,
                        node,
                    });
                    taken_paths = true;
                }
                meet(
                    watched,
                    places,
                    &mut *met,
                    comparison.older,
                    &held,
                    &unknown,
                );
            });
            if taken_paths {
                live = live
                    .iter()
                    .copied()
                    .filter(|&index| held[index as usize].is_none() && !is_unknown(&unknown, index))
                    .collect();
            }
        }
        pager.finish().await;

        let ended = match failure {
            Some(err) if super::last_modified::is_gone(&err) => {
                gone.get_or_insert_with(|| Box::new(err));
                Some(reached)
            }
            Some(err) => return Err(err),
            None => None,
        };
        let mut unknown: Vec<(String, u64)> = unknown
            .iter()
            .map(|&(index, from)| (pending[index as usize].path.clone(), from))
            .collect();
        unknown.sort_unstable();

        lore_debug!(
            "Walked {issued} revisions of the history line, {} of {} deleted paths found held",
            held.iter().filter(|held| held.is_some()).count(),
            held.len()
        );
        // Every comparison has ended, so the walk holds the only reference.
        Ok(LineWalked {
            found: Arc::unwrap_or_clone(pending)
                .into_iter()
                .zip(held)
                .map(|(pending, held)| (pending.path, held))
                .collect(),
            gone: gone.map(|gone| *gone),
            ended,
            unknown,
        })
    }
}

/// Adds to `unknown`, sorted, the paths of `missed` that a comparison taken in line order couldn't
/// look up, where `held` doesn't already settle them, each with `from`, the number of the
/// comparison's newer revision, and keeps in `gone` the first failure where any is added. Answers
/// whether it added any, which leaves the walk's live paths to narrow.
fn leave_unknown(
    held: &[Option<LastHeld>],
    unknown: &mut Vec<(u32, u64)>,
    from: u64,
    gone: &mut Option<Box<StateError>>,
    missed: Missed,
) -> bool {
    let mut added = false;
    for index in missed.unknown {
        if held[index as usize].is_some() {
            continue;
        }
        if let Err(at) = unknown.binary_search_by_key(&index, |&(at, _)| at) {
            unknown.insert(at, (index, from));
            added = true;
        }
    }
    if added {
        gone.get_or_insert_with(|| Box::new(missed.gone));
    }
    added
}

/// Whether the path at `index` is among `unknown`, sorted by index: one binary search.
fn is_unknown(unknown: &[(u32, u64)], index: u32) -> bool {
    unknown.binary_search_by_key(&index, |&(at, _)| at).is_ok()
}

/// Sets, for each of `watched` at `revision`, a revision the walk reached, the flag at its place
/// in `met` where the line holds its path in no revision from its start down to `revision`: the
/// entry of `held` that `places` gives for it is `None` and its index isn't in `unknown`.
/// Costs a binary search of `watched`, and one of `unknown` per entry at `revision`.
fn meet(
    watched: &[(Hash, &str)],
    places: &[Option<usize>],
    met: &mut [bool],
    revision: Hash,
    held: &[Option<LastHeld>],
    unknown: &[(u32, u64)],
) {
    let first = watched.partition_point(|&(at, _)| at < revision);
    for at in first..watched.len() {
        if watched[at].0 != revision {
            break;
        }
        if places[at].is_some_and(|path| held[path].is_none() && !is_unknown(unknown, path as u32))
        {
            met[at] = true;
        }
    }
}

/// Records `err`, a failure of a line's walk, in `failure`, which keeps the first one. Where
/// `gone_yields`, as for [`walk_line_meeting`], `err` takes the place of a first failure that is a
/// read of a revision or a block the store no longer holds, where `err` is any other failure: the
/// walk then fails as a retry can clear, rather than answering as the line's history ends where the
/// store no longer holds it. [`walk_line`] keeps the first failure whatever it is.
fn keep_failure(failure: &mut Option<StateError>, err: StateError, gone_yields: bool) {
    let is_gone = super::last_modified::is_gone;
    if failure
        .as_ref()
        .is_none_or(|held| gone_yields && is_gone(held) && !is_gone(&err))
    {
        *failure = Some(err);
    }
}

/// The node `path` names in `state`, where it names one in the state's own tree: a path below a
/// link is not held there, and the link is not read. A path whose lookup fails for any reason but
/// the path's absence fails.
fn held_in<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a State,
    path: &'a str,
) -> impl Future<Output = Result<Option<NodeID>, StateError>> + Send + 'a {
    futures::FutureExt::map(
        state.find_to_link::<true>(repository, ROOT_NODE, path, false),
        |stop| stop.map(|stop| matches!(stop.at, Stop::End).then_some(stop.node)),
    )
}

/// The paths of `pending` at the indices `live` names that `older` holds, where `newer`, the
/// revision after it on the line, holds none of them. Answers with `index`, the comparison's place
/// on the line, and holds `permit` until it ends. Where `gone_yields`, a path whose lookup meets a
/// block the store no longer holds is answered as unknown, with the first such failure, and the
/// other paths are looked up. Any other failure, and any failure where not `gone_yields`, fails the
/// comparison with the first one in the order of the paths a lookup on the way left unsure
/// ([`candidates`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
#[allow(clippy::too_many_arguments)]
fn compare(
    index: usize,
    repository: Arc<RepositoryContext>,
    newer: Arc<State>,
    older: Arc<State>,
    pending: Arc<Vec<Pending>>,
    live: Arc<[u32]>,
    permit: OwnedSemaphorePermit,
    gone_yields: bool,
) -> impl Future<Output = Result<(usize, Comparison), StateError>> + Send {
    async move {
        let _permit = permit;
        let Candidates { mut held, unsure } =
            candidates(&repository, &newer, &older, &pending, &live).await;
        let mut resolved = std::pin::pin!(
            futures::stream::iter(unsure)
                .map(|candidate| {
                    let (repository, older, pending) =
                        (repository.clone(), older.clone(), pending.clone());
                    async move {
                        let node =
                            held_in(&repository, &older, &pending[candidate as usize].path).await;
                        (candidate, node)
                    }
                })
                .buffered(HELD_LOOKUPS)
        );
        let mut missed: Option<Box<Missed>> = None;
        loop {
            let Some((candidate, node)) = resolved.next().await else {
                break;
            };
            match node {
                Ok(node) => held.extend(node.map(|node| (candidate, node))),
                Err(err) if gone_yields && super::last_modified::is_gone(&err) => {
                    missed
                        .get_or_insert_with(|| {
                            Box::new(Missed {
                                unknown: Vec::new(),
                                gone: err,
                            })
                        })
                        .unknown
                        .push(candidate);
                }
                Err(err) => return Err(err),
            }
        }
        Ok((
            index,
            Comparison {
                newer: newer.revision(),
                newer_number: newer.revision_number(),
                older: older.revision(),
                older_number: older.revision_number(),
                held,
                missed,
            },
        ))
    }
}

/// A child lookup of the comparison: the component at `depth` of the pending paths at the
/// positions `range` of the live indices, below `older_parent` in the older revision and
/// `newer_parent` in the newer one, where that holds the directory.
struct Lookup {
    older_parent: NodeID,
    newer_parent: Option<NodeID>,
    depth: usize,
    range: Range<usize>,
}

/// What a lookup found below its parent in one revision.
enum Child {
    /// Nothing of the name, so no path below it is held.
    Missing,
    /// A file or a link, which holds no path below it in this repository's tree.
    Leaf(NodeID),
    /// A directory, with the address of the tree below it, or none where it is staged.
    Directory(NodeID, Address),
}

/// The paths a comparison found the older revision may hold.
struct Candidates {
    /// Those it reached a node at, by index, with the node.
    held: Vec<(u32, NodeID)>,
    /// Those below a failed lookup, by index, each to resolve on its own.
    unsure: Vec<u32>,
}

/// The paths of `pending` at the indices `live` names that `older` may hold, where `newer` holds
/// none of them.
///
/// Both revisions are walked down the paths together, a level at a time, from the root. A
/// directory with the same address in both holds the same tree, so where `newer` holds none of the
/// paths below it, `older` holds none either and the walk leaves it. A directory without an
/// address, as the root is, is compared with none, and so is a staged directory, whose address can
/// predate the changes staged below it ([`Child::Directory`]). A path is held where `older` holds
/// a node at it, not held below a link, and unsure where a lookup on the way fails.
async fn candidates(
    repository: &Arc<RepositoryContext>,
    newer: &State,
    older: &State,
    pending: &[Pending],
    live: &[u32],
) -> Candidates {
    let path = |position: usize| &pending[live[position] as usize];
    let mut found = Candidates {
        held: Vec::new(),
        unsure: Vec::new(),
    };
    let mut level = Vec::new();
    groups(pending, live, 0, 0..live.len(), |range| {
        level.push(Lookup {
            older_parent: ROOT_NODE,
            newer_parent: Some(ROOT_NODE),
            depth: 0,
            range,
        });
    });
    while !level.is_empty() {
        let mut next = Vec::new();
        {
            // Each lookup's future is made as the stream reaches it, so that no more than
            // `LOOKUPS` exist at once. The closure takes an index rather than a borrowed lookup,
            // so the stream holds no closure over a borrow of its argument, which a spawned future
            // cannot be proven to hold for every lifetime.
            let level_ref = &level;
            let mut children = std::pin::pin!(
                futures::stream::iter(0..level.len())
                    .map(|position| {
                        let lookup = &level_ref[position];
                        look_up(repository, newer, older, path(lookup.range.start), lookup)
                    })
                    .buffered(LOOKUPS)
            );
            for lookup in &level {
                let Some((older_child, newer_child)) = children.next().await else {
                    break;
                };
                let below = lookup.depth + 1;
                let (older_node, older_address) = match older_child {
                    Ok(Child::Missing) => continue,
                    Err(_) => {
                        found
                            .unsure
                            .extend(lookup.range.clone().map(|position| live[position]));
                        continue;
                    }
                    Ok(Child::Leaf(node)) => (node, None),
                    Ok(Child::Directory(node, address)) => (node, Some(address)),
                };
                let newer_node = match (newer_child, older_address) {
                    (Some(Child::Directory(node, newer_address)), Some(older_address)) => {
                        if !older_address.is_zero() && newer_address == older_address {
                            continue;
                        }
                        Some(node)
                    }
                    _ => None,
                };
                let mut deeper = lookup.range.start;
                while deeper < lookup.range.end && path(deeper).depth() == below {
                    found.held.push((live[deeper], older_node));
                    deeper += 1;
                }
                if older_address.is_some() {
                    groups(pending, live, below, deeper..lookup.range.end, |range| {
                        next.push(Lookup {
                            older_parent: older_node,
                            newer_parent: newer_node,
                            depth: below,
                            range,
                        });
                    });
                }
            }
        }
        level = next;
    }
    found
}

/// Splits the positions `range` of `live`, whose paths of `pending` are sorted by components, into
/// the runs sharing the component at `depth`.
fn groups(
    pending: &[Pending],
    live: &[u32],
    depth: usize,
    range: Range<usize>,
    mut each: impl FnMut(Range<usize>),
) {
    let component = |position: usize| pending[live[position] as usize].component(depth);
    let mut start = range.start;
    while start < range.end {
        let name = component(start);
        let mut end = start + 1;
        while end < range.end && component(end) == name {
            end += 1;
        }
        each(start..end);
        start = end;
    }
}

/// `lookup` in both revisions, for the component of `path` at its depth: always in the older one,
/// and in the newer one where that holds the parent directory and the older one holds a directory
/// of the name, which the newer one's may match.
async fn look_up(
    repository: &Arc<RepositoryContext>,
    newer: &State,
    older: &State,
    path: &Pending,
    lookup: &Lookup,
) -> (Result<Child, StateError>, Option<Child>) {
    let name = path.component(lookup.depth);
    let older_child = child(repository, older, lookup.older_parent, name).await;
    let newer_child = match (&older_child, lookup.newer_parent) {
        (Ok(Child::Directory(..)), Some(parent)) => {
            child(repository, newer, parent, name).await.ok()
        }
        _ => None,
    };
    (older_child, newer_child)
}

/// The child `name` of `parent` in `state`, as a path lookup reaches it: a node not marked deleted
/// preferred, and a name no node may carry missing.
async fn child(
    repository: &Arc<RepositoryContext>,
    state: &State,
    parent: NodeID,
    name: &str,
) -> Result<Child, StateError> {
    if is_reserved_node_name(name) {
        return Ok(Child::Missing);
    }
    let Some((node_id, _staged_delete)) = state
        .find_live_subnode_if_present(repository.clone(), parent, hash::hash_string(name))
        .await?
    else {
        return Ok(Child::Missing);
    };
    let node = state.node(repository.clone(), node_id).await?;
    Ok(if node.is_directory() {
        let address = if node.is_staged() {
            Address::default()
        } else {
            node.address
        };
        Child::Directory(node_id, address)
    } else {
        Child::Leaf(node_id)
    })
}
