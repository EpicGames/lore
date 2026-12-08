// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The operations, model and racers of the branch races: creates, restores, archives and protects
//! of one branch, each run as a task that stops at the steps [`BranchStep`] marks between their
//! reads and writes. Shared by the unit tests' targeted races and the exhaustive races of
//! `tests/race_orders`.
// Each binary that includes this uses a part of it the other doesn't.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use lore_base::error::BranchNotFound;
use lore_base::lore_spawn;
use lore_base::types::BranchId;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::repository::RepositoryContext;
use lore_revision::test_util::BranchStep;
use lore_revision::test_util::step_branch_writes;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::race_fixture::Order;
use crate::race_fixture::branch_id;
use crate::race_fixture::branch_point;
use crate::race_fixture::create_on;
use crate::race_fixture::mapped;
use crate::race_fixture::null_repository;

/// The branch the races are about.
pub(crate) const RACED: u8 = 1;
/// A branch that races the raced branch for a name.
pub(crate) const OTHER: u8 = 2;
/// The name the raced branch has when a race starts with it live or archived.
pub(crate) const OLD: &str = "old";
pub(crate) const BEE: &str = "bee";
pub(crate) const SEA: &str = "sea";
pub(crate) const NAMES: [&str; 3] = [OLD, BEE, SEA];

/// Every order of the steps.
pub(crate) const EVERY_ORDER: usize = usize::MAX;

/// An operation of a race.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    /// A create of branch `id` named `name`, as a file-system create does, which restores a branch
    /// that has metadata.
    Create { id: u8, name: &'static str },
    /// An archive of branch `id`, with `branch::archive_local` where `local`, which reads an
    /// archived branch as not found, as `branch::delete` answers it, and `branch::delete` otherwise.
    Archive { id: u8, local: bool },
    /// A protect of branch `id`, in a repository without a remote.
    Protect { id: u8 },
}

impl Op {
    pub(crate) async fn run(self, repository: Arc<RepositoryContext>) -> Result<(), BranchError> {
        match self {
            Op::Create { id, name } => {
                create_on(&repository, branch_id(id), name, vec![branch_point(9, 9)])
                    .await
                    .map(|_| ())
            }
            Op::Archive { id, local: false } => branch::delete(repository, branch_id(id))
                .await
                .map(|_name| ()),
            Op::Archive { id, local: true } => {
                match branch::archive_local(repository, branch_id(id)).await? {
                    branch::Archived::Now => Ok(()),
                    branch::Archived::Already => Err(BranchError::from(BranchNotFound {
                        branch: branch_id(id).to_string(),
                    })),
                }
            }
            Op::Protect { id } => branch::protect(repository, branch_id(id)).await,
        }
    }
}

pub(crate) fn create(id: u8, name: &'static str) -> Op {
    Op::Create { id, name }
}

pub(crate) fn archive(id: u8) -> Op {
    Op::Archive { id, local: false }
}

pub(crate) fn archive_local(id: u8) -> Op {
    Op::Archive { id, local: true }
}

/// What the raced branch is when a race starts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Start {
    Absent,
    /// Live as [`OLD`].
    Live,
    /// Archived from [`OLD`].
    Archived,
    /// Live as [`OLD`], then its name released and nothing else, as an older version archives.
    OlderArchived,
    /// [`Start::OlderArchived`] for a branch created without a latest revision.
    OlderArchivedWithoutLatest,
    /// [`Start::Archived`], then a restore under [`BEE`] stopped after its claim.
    Stopped,
    /// [`Start::Archived`], then a restore under [`OLD`], the branch's own name, stopped after its
    /// claim.
    StoppedUnderOld,
    /// [`Start::Stopped`], then an archive that settled the restore stopped before it released
    /// [`BEE`], which the metadata names as released.
    Released,
}

impl Start {
    /// Makes the raced branch what `self` names in `repository`, answering the model of it.
    pub(crate) async fn prepare(self, repository: &Arc<RepositoryContext>) -> Model {
        let mut model = Model::default();
        match self {
            Start::Absent => {}
            Start::OlderArchivedWithoutLatest => {
                create_on(repository, branch_id(RACED), OLD, Vec::new())
                    .await
                    .expect("the raced branch is created");
                assert!(model.apply(create(RACED, OLD)));
                model.no_latest.insert(RACED);
            }
            _ => {
                create(RACED, OLD)
                    .run(repository.clone())
                    .await
                    .expect("the raced branch is created");
                assert!(model.apply(create(RACED, OLD)));
            }
        }
        if matches!(
            self,
            Start::Archived | Start::Stopped | Start::StoppedUnderOld | Start::Released
        ) {
            archive(RACED)
                .run(repository.clone())
                .await
                .expect("the raced branch is archived");
            assert!(model.apply(archive(RACED)));
        }
        if matches!(
            self,
            Start::OlderArchived | Start::OlderArchivedWithoutLatest
        ) {
            branch::release_name(repository.clone(), OLD, branch_id(RACED))
                .await
                .expect("the raced branch's name is released");
            model.names.remove(OLD);
        }
        if matches!(self, Start::Stopped | Start::Released) {
            stop_at(
                repository,
                create(RACED, BEE),
                BranchStep::RestoreNameClaimed,
            )
            .await;
            model.names.insert(BEE, RACED);
            model.pending = Some((RACED, BEE));
        }
        if matches!(self, Start::StoppedUnderOld) {
            stop_at(
                repository,
                create(RACED, OLD),
                BranchStep::RestoreNameClaimed,
            )
            .await;
            model.names.insert(OLD, RACED);
            model.pending = Some((RACED, OLD));
        }
        if matches!(self, Start::Released) {
            stop_at(
                repository,
                archive(RACED),
                BranchStep::PendingRestoreSettled,
            )
            .await;
            model.pending = None;
            model.released = Some((RACED, BEE));
        }
        model
    }
}

/// Runs `op` in `repository` to `step`, and stops it there, as a process that ends there does.
pub(crate) async fn stop_at(repository: &Arc<RepositoryContext>, op: Op, step: BranchStep) {
    advance_to(&mut Racer::new(op), repository, step).await;
}

/// Lets `racer` go on in `repository` until it reaches `step`.
pub(crate) async fn advance_to(
    racer: &mut Racer,
    repository: &Arc<RepositoryContext>,
    step: BranchStep,
) {
    loop {
        match racer.advance(repository).await {
            Advanced::Stopped(reached) if reached == step => return,
            Advanced::Stopped(_) => {}
            Advanced::Ended(outcome) => {
                panic!("{:?} ended before {step:?}: {outcome:?}", racer.op)
            }
        }
    }
}

/// The names and metadata of the branches of a race.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Model {
    /// The branch each name maps to.
    pub(crate) names: BTreeMap<&'static str, u8>,
    /// The name each branch's metadata holds.
    pub(crate) metadata: BTreeMap<u8, &'static str>,
    /// A branch whose metadata records a restore that stopped, and the name it claimed, which maps
    /// to the branch.
    pub(crate) pending: Option<(u8, &'static str)>,
    /// A branch whose metadata names a name a settled restore had claimed, which may still map to
    /// the branch. Not read back.
    pub(crate) released: Option<(u8, &'static str)>,
    /// The branches without a latest revision, which a restore renames none of. Not read back.
    pub(crate) no_latest: BTreeSet<u8>,
}

impl Model {
    /// Runs `op` as it runs alone, answering whether it succeeds. A create of a branch with
    /// metadata restores it, which a rename refuses while the branch's old name maps to it, or
    /// where the branch has no latest revision. A restore or archive of a branch with a pending
    /// restore settles it first. A restore releases a released name first, and an archive one
    /// other than the branch's name, whether they then succeed or not. An archive succeeds where it
    /// released a name that mapped to the branch: the restore's it settled, or the branch's own.
    pub(crate) fn apply(&mut self, op: Op) -> bool {
        match op {
            Op::Create { id, name } => {
                if self.metadata.contains_key(&id) {
                    self.settle(id);
                    self.release_marked(id, None);
                }
                if self.names.contains_key(name) {
                    return false;
                }
                if let Some(old) = self.metadata.get(&id)
                    && *old != name
                    && (self.names.get(old) == Some(&id) || self.no_latest.contains(&id))
                {
                    return false;
                }
                if self.released.is_some_and(|(held, _)| held == id) {
                    self.released = None;
                }
                self.metadata.insert(id, name);
                self.names.insert(name, id);
                true
            }
            Op::Archive { id, .. } => {
                let released = if self.pending.is_some_and(|(held, _)| held == id) {
                    self.settle(id)
                } else {
                    self.release_marked(id, self.metadata.get(&id).copied());
                    false
                };
                match self.metadata.get(&id) {
                    Some(name) if self.names.get(name) == Some(&id) => {
                        self.names.remove(name);
                        true
                    }
                    _ => released,
                }
            }
            Op::Protect { id } => self.metadata.contains_key(&id),
        }
    }

    /// Releases the name a pending restore of branch `id` claimed, and marks it released in place
    /// of the restore, answering whether the name mapped to the branch.
    pub(crate) fn settle(&mut self, id: u8) -> bool {
        let Some((held, name)) = self.pending else {
            return false;
        };
        if held != id {
            return false;
        }
        self.pending = None;
        self.released = Some((id, name));
        if self.names.get(name) != Some(&id) {
            return false;
        }
        self.names.remove(name);
        true
    }

    /// Releases the name branch `id`'s metadata marks released, unless it is `except`.
    pub(crate) fn release_marked(&mut self, id: u8, except: Option<&'static str>) {
        if let Some((held, name)) = self.released
            && held == id
            && Some(name) != except
            && self.names.get(name) == Some(&id)
        {
            self.names.remove(name);
        }
    }

    /// The names, metadata and pending restores `repository` holds.
    pub(crate) async fn read(repository: &Arc<RepositoryContext>) -> Model {
        let mut model = Model::default();
        for name in NAMES {
            if let Some(held) = mapped(repository, name).await {
                model.names.insert(name, known(held));
            }
        }
        for id in [RACED, OTHER] {
            if let Some(name) = metadata_name(repository, id).await {
                model.metadata.insert(id, name);
            }
            if let Some(name) = stamps(repository, id)
                .await
                .and_then(|stamps| stamps.restoring)
            {
                model.pending = Some((id, name));
            }
        }
        model
    }
}

/// What the metadata of a branch says of archives and restores.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stamps {
    pub(crate) archived: bool,
    pub(crate) restored: bool,
    pub(crate) restoring: Option<&'static str>,
    pub(crate) released: Option<&'static str>,
}

/// The [`Stamps`] of branch `id`'s metadata, `None` where it has none.
pub(crate) async fn stamps(repository: &Arc<RepositoryContext>, id: u8) -> Option<Stamps> {
    let metadata = match branch::metadata(repository.clone(), branch_id(id)).await {
        Ok(metadata) => metadata,
        Err(err) if err.is_branch_not_found() => return None,
        Err(err) => panic!("reading the metadata of branch {id}: {err:?}"),
    };
    let known = |key: &str| {
        metadata.get_string(key).ok().map(|name| {
            NAMES
                .into_iter()
                .find(|&known| known == name)
                .unwrap_or_else(|| panic!("branch {id} records {name} as {key}"))
        })
    };
    Some(Stamps {
        archived: metadata.get_u64(branch::ARCHIVED).is_ok(),
        restored: metadata.get_u64(branch::RESTORED).is_ok(),
        restoring: known(branch::RESTORING),
        released: known(branch::RELEASED),
    })
}

/// The byte of the race's branch `id` is.
pub(crate) fn known(id: BranchId) -> u8 {
    [RACED, OTHER]
        .into_iter()
        .find(|&byte| branch_id(byte) == id)
        .unwrap_or_else(|| panic!("a name maps to {id}, which is no branch of the race"))
}

/// The name the metadata of branch `id` holds, `None` where it has none.
pub(crate) async fn metadata_name(
    repository: &Arc<RepositoryContext>,
    id: u8,
) -> Option<&'static str> {
    match branch::metadata(repository.clone(), branch_id(id)).await {
        Ok(metadata) => {
            let name = branch::name(&metadata).expect("the metadata holds a name");
            Some(
                NAMES
                    .into_iter()
                    .find(|&known| known == name)
                    .unwrap_or_else(|| panic!("branch {id} is named {name}")),
            )
        }
        Err(err) if err.is_branch_not_found() => None,
        Err(err) => panic!("reading the metadata of branch {id}: {err:?}"),
    }
}

/// Where an operation the test let go on stopped.
pub(crate) enum Advanced {
    Stopped(BranchStep),
    Ended(Result<(), BranchError>),
}

/// The task running an operation, the steps it reports and what it waits for to go on.
pub(crate) type Stepped = (
    mpsc::UnboundedReceiver<BranchStep>,
    Arc<Notify>,
    JoinSet<Result<(), BranchError>>,
);

/// An operation run as a task that stops at each [`BranchStep`] it reaches, until the test lets
/// it go on. The task starts at the first [`Racer::advance`], so no two run at once.
pub(crate) struct Racer {
    pub(crate) op: Op,
    pub(crate) stepped: Option<Stepped>,
    pub(crate) started: usize,
    pub(crate) settled: bool,
    pub(crate) released: Option<&'static str>,
}

impl Racer {
    pub(crate) fn new(op: Op) -> Self {
        Self {
            op,
            stepped: None,
            started: 0,
            settled: false,
            released: None,
        }
    }

    /// Lets the operation go on, starting it the first time, to its next step or its end.
    pub(crate) async fn advance(&mut self, repository: &Arc<RepositoryContext>) -> Advanced {
        let (reached, _, task) = if let Some(stepped) = &mut self.stepped {
            stepped.1.notify_one();
            stepped
        } else {
            let (sender, reached) = mpsc::unbounded_channel();
            let resume = Arc::new(Notify::new());
            let mut task = JoinSet::new();
            lore_spawn!(
                task,
                step_branch_writes(sender, resume.clone(), self.op.run(repository.clone()))
            );
            self.stepped.insert((reached, resume, task))
        };
        match reached.recv().await {
            Some(step) => Advanced::Stopped(step),
            None => Advanced::Ended(
                task.join_next()
                    .await
                    .expect("the operation's task")
                    .expect("the operation runs to its end"),
            ),
        }
    }
}

/// An operation of a race that ended, and the points of the race where it started and ended.
/// `settled` says whether it settled a pending restore, and an archive's `released` is the name
/// the metadata held where it was about to release it.
pub(crate) struct Finished {
    pub(crate) op: Op,
    pub(crate) outcome: Result<(), BranchError>,
    pub(crate) started: usize,
    pub(crate) ended: usize,
    pub(crate) settled: bool,
    pub(crate) released: Option<&'static str>,
}

/// What one order of a race left.
pub(crate) struct Run {
    pub(crate) initial: Model,
    pub(crate) finished: Vec<Finished>,
    pub(crate) end: Model,
    /// The [`Stamps`] of each branch with metadata, as the race left them.
    pub(crate) end_stamps: BTreeMap<u8, Stamps>,
    /// The operation let go on at each point, and the step it stopped at, `None` for its end.
    pub(crate) trace: Vec<(usize, Option<BranchStep>)>,
    /// The option taken at each point, and how many there were.
    pub(crate) order: Order,
}

/// Runs `ops` from `start`, letting go on at each point the operation `pick` chooses among those
/// that haven't ended, by its index in them. Where the last operation let go on hasn't ended and
/// the order has switched away from such operations `preemptions` times, it is the only choice.
pub(crate) async fn run_order(
    start: Start,
    ops: &[Op],
    preemptions: usize,
    mut pick: impl FnMut(usize, &[usize]) -> usize,
) -> Run {
    let repository = null_repository().await;
    let initial = start.prepare(&repository).await;
    let mut racers: Vec<Racer> = ops.iter().map(|&op| Racer::new(op)).collect();
    let mut finished: Vec<Option<Finished>> = ops.iter().map(|_| None).collect();
    let (mut trace, mut taken, mut options) = (Vec::new(), Vec::new(), Vec::new());
    let mut last = None;
    let mut preempted = 0;
    loop {
        let unended: Vec<usize> = (0..ops.len()).filter(|&i| finished[i].is_none()).collect();
        if unended.is_empty() {
            break;
        }
        let choices = match last {
            Some(last) if preempted >= preemptions && unended.contains(&last) => vec![last],
            _ => unended.clone(),
        };
        let point = taken.len();
        let choice = pick(point, &choices);
        let next = choices[choice];
        if last.is_some_and(|last| last != next && unended.contains(&last)) {
            preempted += 1;
        }
        taken.push(choice);
        options.push(choices.len());
        let racer = &mut racers[next];
        if racer.stepped.is_none() {
            racer.started = point;
        }
        match racer.advance(&repository).await {
            Advanced::Stopped(step) => {
                racer.settled |= step == BranchStep::PendingRestoreSettled;
                if let (BranchStep::ArchiveReleasing, Op::Archive { id, .. }) = (step, racer.op) {
                    racer.released = metadata_name(&repository, id).await;
                }
                trace.push((next, Some(step)));
            }
            Advanced::Ended(outcome) => {
                finished[next] = Some(Finished {
                    op: racer.op,
                    outcome,
                    started: racer.started,
                    ended: point,
                    settled: racer.settled,
                    released: racer.released,
                });
                trace.push((next, None));
            }
        }
        last = Some(next);
    }
    let mut end_stamps = BTreeMap::new();
    for id in [RACED, OTHER] {
        if let Some(stamps) = stamps(&repository, id).await {
            end_stamps.insert(id, stamps);
        }
    }
    Run {
        initial,
        end_stamps,
        finished: finished
            .into_iter()
            .map(|finished| finished.expect("every operation ended"))
            .collect(),
        end: Model::read(&repository).await,
        trace,
        order: Order { taken, options },
    }
}
