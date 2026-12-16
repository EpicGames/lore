// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The operations, model and racers of the scope races: creates, renames, archives, restores,
//! marks as being purged and removals of scopes, each run as a task that stops at the steps
//! [`BranchStep`] marks between their reads and writes. Shared by the unit tests' targeted races
//! and the exhaustive races of `tests/race_orders`.
// Each binary that includes this uses a part of it the other doesn't.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use lore_base::lore_spawn;
use lore_revision::branch;
use lore_revision::branch::record;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope;
use lore_revision::scope::Scopes;
use lore_revision::test_util::BranchStep;
use lore_revision::test_util::step_branch_writes;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::race_fixture::scope_id;

/// The scope the races are about.
pub(crate) const RACED: u8 = 1;
/// A scope that races the raced scope for a name.
pub(crate) const OTHER: u8 = 2;
/// A scope that races [`OTHER`] for a name.
pub(crate) const THIRD: u8 = 3;
/// The name the raced scope has when a race starts with it live or archived.
pub(crate) const OLD: &str = "old";
pub(crate) const BEE: &str = "bee";
pub(crate) const SEA: &str = "sea";
pub(crate) const NAMES: [&str; 3] = [OLD, BEE, SEA];

/// An operation of a race.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Create(u8, &'static str),
    Rename(u8, &'static str),
    Archive(u8),
    Restore(u8, &'static str),
    /// A purge's mark of the scope ([`scope::mark_purging`]), then its removal of the metadata the
    /// mark answered ([`scope::remove`]).
    Remove(u8),
    MarkPurging(u8),
}

/// How an operation ended: the error variants a race allows, and a refusal by the scope's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Succeeded,
    Refused,
    Taken,
    NotFound,
}

impl Op {
    pub(crate) async fn run(self, repository: Arc<RepositoryContext>) -> Outcome {
        let written = match self {
            Op::Create(id, name) => scope::create(repository, scope_id(id), name, "creator", 7)
                .await
                .map(|created| created.map(drop)),
            Op::Rename(id, name) => scope::rename(repository, scope_id(id), name)
                .await
                .map(|renamed| renamed.map(drop)),
            Op::Archive(id) => scope::archive(repository, scope_id(id))
                .await
                .map(|archived| archived.map(drop)),
            Op::Restore(id, name) => scope::restore(repository, scope_id(id), name)
                .await
                .map(|restored| restored.map(drop)),
            Op::Remove(id) => match scope::mark_purging(repository.clone(), scope_id(id)).await {
                Ok(Ok(marked)) => scope::remove(repository, scope_id(id), marked).await,
                marked => marked.map(|marked| marked.map(drop)),
            },
            Op::MarkPurging(id) => scope::mark_purging(repository, scope_id(id))
                .await
                .map(|marked| marked.map(drop)),
        };
        match written {
            Ok(Ok(_)) => Outcome::Succeeded,
            Ok(Err(_)) => Outcome::Refused,
            Err(err) if err.is_already_exists() => Outcome::Taken,
            Err(err) if err.is_not_found() => Outcome::NotFound,
            Err(err) => panic!("{self:?} failed with {err:?}"),
        }
    }
}

/// What the scopes are when a race starts.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Start {
    /// The raced scope is live as [`OLD`].
    Live,
    /// The raced scope is archived from [`OLD`].
    Archived,
    /// [`Start::Live`], then a rename to [`BEE`] stopped after its claim.
    StoppedRename,
    /// [`Start::Archived`], then a restore under [`BEE`] stopped after its claim.
    StoppedRestore,
    /// [`Start::Live`], then an archive stopped before it released [`OLD`], which still maps to
    /// the raced scope.
    StoppedArchive,
    /// The raced scope created as [`SEA`] and renamed [`OLD`], so its metadata marks [`SEA`]
    /// released.
    Renamed,
}

impl Start {
    /// Makes the scopes what `self` names in `repository`, answering the model of them.
    pub(crate) async fn prepare(self, repository: &Arc<RepositoryContext>) -> Model {
        let mut model = Model::default();
        let created: &[Op] = if matches!(self, Start::Renamed) {
            &[Op::Create(RACED, SEA), Op::Rename(RACED, OLD)]
        } else {
            &[Op::Create(RACED, OLD)]
        };
        let archived = matches!(self, Start::Archived | Start::StoppedRestore);
        for &op in created
            .iter()
            .chain(archived.then_some(&Op::Archive(RACED)))
        {
            assert_eq!(
                op.run(repository.clone()).await,
                Outcome::Succeeded,
                "{op:?}"
            );
            assert!(model.apply(op), "{op:?}");
        }
        let stopped = match self {
            Start::StoppedRename => Some(Op::Rename(RACED, BEE)),
            Start::StoppedRestore => Some(Op::Restore(RACED, BEE)),
            _ => None,
        };
        if let Some(op) = stopped {
            stop_at(repository, op, BranchStep::RestoreNameClaimed).await;
            model.names.insert(BEE, RACED);
            model.pending = Some((RACED, BEE));
        }
        if matches!(self, Start::StoppedArchive) {
            stop_at(repository, Op::Archive(RACED), BranchStep::ArchiveReleasing).await;
            model.scopes.insert(RACED, (OLD, true));
        }
        model
    }
}

/// Runs `op` in `repository` to `step`, and stops it there, as a process that ends there does.
pub(crate) async fn stop_at(repository: &Arc<RepositoryContext>, op: Op, step: BranchStep) {
    advance_to(&mut Racer::new(op), repository, step).await;
}

/// Lets `racer` in `repository` go on to `step`, failing where it ends first.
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

/// The names and metadata of the scopes of a race.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Model {
    /// The scope each name maps to.
    pub(crate) names: BTreeMap<&'static str, u8>,
    /// The name each scope's metadata holds, and whether it says the scope is archived.
    pub(crate) scopes: BTreeMap<u8, (&'static str, bool)>,
    /// A scope whose metadata records a claim that stopped, and the name it claimed, which maps
    /// to the scope.
    pub(crate) pending: Option<(u8, &'static str)>,
    /// The scopes whose metadata marks them as being purged.
    pub(crate) purging: BTreeSet<u8>,
}

impl Model {
    /// Runs `op` as it runs alone, answering whether it succeeds. A write of a scope with a
    /// pending claim settles it first, which releases the name the claim held.
    pub(crate) fn apply(&mut self, op: Op) -> bool {
        let id = match op {
            Op::Create(id, _)
            | Op::Rename(id, _)
            | Op::Archive(id)
            | Op::Restore(id, _)
            | Op::Remove(id)
            | Op::MarkPurging(id) => id,
        };
        if !matches!(op, Op::Create(..)) {
            self.settle(id);
        }
        let held = |model: &Self, name: &str| model.names.get(name).is_some_and(|&by| by != id);
        match (op, self.scopes.get(&id).copied()) {
            (Op::Create(_, name), None) => {
                if held(self, name) {
                    return false;
                }
                self.scopes.insert(id, (name, false));
                self.names.insert(name, id);
                true
            }
            (Op::Create(_, name), Some(record)) => {
                record == (name, false) && self.pending.is_none_or(|(of, _)| of != id)
            }
            (Op::Archive(_), Some((name, _))) => {
                if self.names.get(name) == Some(&id) {
                    self.names.remove(name);
                }
                self.scopes.insert(id, (name, true));
                true
            }
            (Op::Rename(_, name), Some((old, false))) => {
                if old == name {
                    return true;
                }
                if held(self, name) {
                    return false;
                }
                self.names.remove(old);
                self.names.insert(name, id);
                self.scopes.insert(id, (name, false));
                true
            }
            (Op::Restore(..), Some((_, true))) if self.purging.contains(&id) => false,
            (Op::Restore(_, name), Some((old, true))) => {
                if old != name && self.names.get(old) == Some(&id) {
                    self.names.remove(old);
                }
                if held(self, name) {
                    return false;
                }
                self.names.insert(name, id);
                self.scopes.insert(id, (name, false));
                true
            }
            (Op::Restore(_, name), Some((held, false))) => held == name,
            (Op::Remove(_), Some((name, true))) => {
                if self.names.get(name) == Some(&id) {
                    self.names.remove(name);
                }
                self.scopes.remove(&id);
                self.purging.remove(&id);
                true
            }
            (Op::MarkPurging(_), Some((_, true))) => {
                self.purging.insert(id);
                true
            }
            (Op::Remove(_), Some((_, false)) | None)
            | (Op::Rename(..) | Op::Restore(..) | Op::MarkPurging(_), _)
            | (Op::Archive(_), None) => false,
        }
    }

    /// Releases the name a pending claim of scope `id` claimed, and drops the claim.
    pub(crate) fn settle(&mut self, id: u8) {
        if let Some((of, name)) = self.pending
            && of == id
        {
            self.pending = None;
            if self.names.get(name) == Some(&id) {
                self.names.remove(name);
            }
        }
    }

    /// The names, metadata and pending claims `repository` holds.
    pub(crate) async fn read(repository: &Arc<RepositoryContext>) -> Model {
        let mut model = Model::default();
        for name in NAMES {
            let held = record::name_mapping::<Scopes>(repository.clone(), name)
                .await
                .expect("reading a name mapping");
            if !held.is_zero() {
                model.names.insert(name, known_scope(held));
            }
        }
        for id in [RACED, OTHER] {
            let Some(hash) = record::metadata_key::<Scopes>(repository.clone(), scope_id(id))
                .await
                .expect("reading a metadata key")
            else {
                continue;
            };
            let metadata = record::load_metadata::<scope::ScopeError>(repository.clone(), hash)
                .await
                .expect("reading scope metadata");
            let known = |key| metadata.get_string(key).ok().map(known_name);
            let name = known(branch::NAME).expect("the metadata names the scope");
            let archived = metadata.get_u64(branch::ARCHIVED).is_ok()
                && metadata.get_u64(branch::RESTORED).is_err();
            model.scopes.insert(id, (name, archived));
            if metadata.get_u64(scope::PURGING).is_ok() {
                model.purging.insert(id);
            }
            if let Some(pending) = known(branch::RESTORING) {
                model.pending = Some((id, pending));
            }
        }
        model
    }

    /// Whether every name maps to the scope that holds it and no other: a live scope's name maps
    /// to it, and a name maps only to a live scope that holds it, to the one a pending claim
    /// claims, or to an archived scope that holds it, as an archive that stopped before its release
    /// leaves it.
    pub(crate) fn agrees(&self) -> bool {
        let live = self
            .scopes
            .iter()
            .filter(|&(&id, &(_, archived))| {
                !archived && self.pending.is_none_or(|(of, _)| of != id)
            })
            .all(|(&id, &(name, _))| self.names.get(name) == Some(&id));
        let held = self.names.iter().all(|(&name, &id)| {
            self.pending == Some((id, name))
                || self.scopes.get(&id).is_some_and(|&(held, _)| held == name)
        });
        live && held
    }
}

/// The byte of the race's scope `id` is.
pub(crate) fn known_scope(id: lore_base::types::Context) -> u8 {
    [RACED, OTHER, THIRD]
        .into_iter()
        .find(|&byte| scope_id(byte) == id)
        .unwrap_or_else(|| panic!("a name maps to {id}, which is no scope of the race"))
}

/// The name of the race `name` is.
pub(crate) fn known_name(name: &str) -> &'static str {
    NAMES
        .into_iter()
        .find(|&known| known == name)
        .unwrap_or_else(|| panic!("{name} is no name of the race"))
}

/// Where an operation the test let go on stopped.
pub(crate) enum Advanced {
    Stopped(BranchStep),
    Ended(Outcome),
}

/// An operation run as a task that stops at each [`BranchStep`] it reaches, until the test lets
/// it go on. The task starts at the first [`Racer::advance`], so no two run at once.
pub(crate) struct Racer {
    pub(crate) op: Op,
    pub(crate) stepped: Option<(
        mpsc::UnboundedReceiver<BranchStep>,
        Arc<Notify>,
        JoinSet<Outcome>,
    )>,
    pub(crate) started: usize,
}

impl Racer {
    pub(crate) fn new(op: Op) -> Self {
        Self {
            op,
            stepped: None,
            started: 0,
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
