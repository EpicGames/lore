// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Creates, renames, archives and restores of scopes, raced in pairs through every order of the
//! steps [`BranchStep`] marks between their reads and writes. Each order must end in a state the
//! operations that succeeded end in when run one at a time, in an order that runs one that ended
//! before another started ahead of it, and in which every name maps to the scope that holds it.

use lore_revision::test_util::BranchStep;

use crate::orders::every_order;
use crate::race_fixture::Order;
use crate::race_fixture::null_repository;
use crate::race_fixture::scoped;
use crate::scope_races::Advanced;
use crate::scope_races::BEE;
use crate::scope_races::Model;
use crate::scope_races::OLD;
use crate::scope_races::OTHER;
use crate::scope_races::Op;
use crate::scope_races::Outcome;
use crate::scope_races::RACED;
use crate::scope_races::Racer;
use crate::scope_races::SEA;
use crate::scope_races::Start;
use crate::scope_races::THIRD;
use crate::scope_races::known_name;

/// An operation of a race that ended, and the points of the race where it started and ended.
struct Finished {
    op: Op,
    outcome: Outcome,
    started: usize,
    ended: usize,
}

/// What one order of a race left.
struct Run {
    initial: Model,
    finished: Vec<Finished>,
    end: Model,
    trace: Vec<(usize, Option<BranchStep>)>,
    order: Order,
}

/// Runs `ops` from `start`, letting go on at each point the operation `pick` chooses among those
/// that haven't ended, by its index in them.
async fn run_order(start: Start, ops: &[Op], mut pick: impl FnMut(usize) -> usize) -> Run {
    let repository = null_repository().await;
    let initial = start.prepare(&repository).await;
    let mut racers: Vec<Racer> = ops.iter().map(|&op| Racer::new(op)).collect();
    let mut finished: Vec<Option<Finished>> = ops.iter().map(|_| None).collect();
    let (mut trace, mut taken, mut options) = (Vec::new(), Vec::new(), Vec::new());
    loop {
        let unended: Vec<usize> = (0..ops.len()).filter(|&i| finished[i].is_none()).collect();
        if unended.is_empty() {
            break;
        }
        let point = taken.len();
        let choice = pick(point);
        let next = unended[choice];
        taken.push(choice);
        options.push(unended.len());
        let racer = &mut racers[next];
        if racer.stepped.is_none() {
            racer.started = point;
        }
        match racer.advance(&repository).await {
            Advanced::Stopped(step) => trace.push((next, Some(step))),
            Advanced::Ended(outcome) => {
                finished[next] = Some(Finished {
                    op: racer.op,
                    outcome,
                    started: racer.started,
                    ended: point,
                });
                trace.push((next, None));
            }
        }
    }
    Run {
        initial,
        finished: finished
            .into_iter()
            .map(|finished| finished.expect("every operation ended"))
            .collect(),
        end: Model::read(&repository).await,
        trace,
        order: Order { taken, options },
    }
}

/// Runs `ops` from `start` in every order of their steps, and checks each with [`check`].
fn race(start: Start, ops: &[Op]) {
    every_order(async |choices: &[usize]| {
        scoped(async {
            let run = run_order(start, ops, |point| choices.get(point).copied().unwrap_or(0)).await;
            check(start, ops, &run);
            run.order
        })
        .await
    });
}

/// Checks that every name of `run`'s end maps to the scope that holds it ([`Model::agrees`]),
/// and that the operations that succeeded explain how the race ended ([`explained`]).
fn check(start: Start, ops: &[Op], run: &Run) {
    let outcomes: Vec<_> = run.finished.iter().map(|f| (f.op, f.outcome)).collect();
    assert!(
        run.end.agrees(),
        "{start:?} {ops:?}: a name maps to a scope that doesn't hold it\nsteps: {:?}\n\
         outcomes: {outcomes:?}\nend: {:?}",
        run.trace,
        run.end
    );
    assert!(
        explained(&run.initial, &run.finished, &run.end),
        "{start:?} {ops:?}: no order of the operations that succeeded ends as the race did\n\
         steps: {:?}\noutcomes: {outcomes:?}\nend: {:?}",
        run.trace,
        run.end
    );
}

/// Whether running the operations of `finished` that succeeded one at a time, in some order that
/// keeps one that ended before another started first, ends as `end`, from `initial` or, where an
/// operation that failed may have settled a pending claim before the others ran, from `initial`
/// with the claim settled.
fn explained(initial: &Model, finished: &[Finished], end: &Model) -> bool {
    let succeeded: Vec<usize> = (0..finished.len())
        .filter(|&i| finished[i].outcome == Outcome::Succeeded)
        .collect();
    let mut starts = vec![initial.clone()];
    if let Some((id, _)) = initial.pending {
        let mut settled = initial.clone();
        settled.settle(id);
        starts.push(settled);
    }
    if finished
        .iter()
        .any(|other| other.outcome != Outcome::Succeeded)
    {
        let mut released = initial.clone();
        released
            .names
            .retain(|name, id| released_scope(initial, *id, name).is_none());
        if released != *initial {
            starts.push(released);
        }
    }
    starts.into_iter().any(|start| {
        orders(&succeeded).into_iter().any(|order| {
            let in_time = order.iter().enumerate().all(|(position, &earlier)| {
                order[position + 1..]
                    .iter()
                    .all(|&later| finished[later].ended > finished[earlier].started)
            });
            let mut model = start.clone();
            in_time
                && order.iter().all(|&i| model.apply(finished[i].op))
                && model.names == end.names
                && model.scopes == end.scopes
                && model.pending == end.pending
                && model.purging == end.purging
        })
    })
}

/// The archived scope `id` that `name`, a name its metadata holds, maps to in `model`, as an
/// archive that stopped before its release leaves it, and which a failed operation may release.
fn released_scope(model: &Model, id: u8, name: &str) -> Option<u8> {
    (model.scopes.get(&id) == Some(&(known_name(name), true))).then_some(id)
}

/// Every order of `items`.
fn orders(items: &[usize]) -> Vec<Vec<usize>> {
    if items.is_empty() {
        return vec![Vec::new()];
    }
    (0..items.len())
        .flat_map(|first| {
            let mut rest = items.to_vec();
            let head = rest.remove(first);
            orders(&rest).into_iter().map(move |mut order| {
                order.insert(0, head);
                order
            })
        })
        .collect()
}

/// Each operation that writes the raced scope, and a create of another scope that takes a name
/// the raced scope's writes claim.
const OPS: [Op; 11] = [
    Op::Create(RACED, OLD),
    Op::Create(OTHER, BEE),
    Op::Rename(RACED, BEE),
    Op::Rename(RACED, SEA),
    Op::Archive(RACED),
    Op::Remove(RACED),
    Op::MarkPurging(RACED),
    Op::Restore(RACED, OLD),
    Op::Restore(RACED, BEE),
    Op::Restore(RACED, SEA),
    Op::Create(OTHER, OLD),
];

/// Races every pair of [`OPS`], from `start`.
fn race_pairs(start: Start) {
    for (i, &first) in OPS.iter().enumerate() {
        for &second in &OPS[i..] {
            race(start, &[first, second]);
        }
    }
}

#[test]
fn pairs_race_on_a_live_scope() {
    race_pairs(Start::Live);
}

#[test]
fn pairs_race_on_an_archived_scope() {
    race_pairs(Start::Archived);
}

#[test]
fn pairs_race_on_a_scope_whose_rename_stopped() {
    race_pairs(Start::StoppedRename);
}

#[test]
fn pairs_race_on_a_scope_whose_restore_stopped() {
    race_pairs(Start::StoppedRestore);
}

#[test]
fn pairs_race_on_a_scope_renamed_once() {
    race_pairs(Start::Renamed);
}

#[test]
fn pairs_race_on_a_scope_whose_archive_stopped() {
    race_pairs(Start::StoppedArchive);
}

#[test]
fn two_creates_of_new_scopes_race_for_one_name() {
    let creates = [Op::Create(OTHER, SEA), Op::Create(THIRD, SEA)];
    every_order(async |choices: &[usize]| {
        scoped(async {
            let run = run_order(Start::Live, &creates, |point| {
                choices.get(point).copied().unwrap_or(0)
            })
            .await;
            let succeeded = run
                .finished
                .iter()
                .filter(|f| f.outcome == Outcome::Succeeded)
                .count();
            assert_eq!(succeeded, 1, "steps: {:?}", run.trace);
            run.order
        })
        .await
    });
}
