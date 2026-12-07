// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Creates, restores, archives and protects of one branch, raced through every order of the steps
//! [`BranchStep`](lore_revision::test_util::BranchStep) marks between their reads and writes, or
//! every one within a bound on its preemptions. Each order must end in the state that the
//! operations that succeeded end in when run one at a time. That serial order runs an operation
//! that ended before another started ahead of it.

use std::collections::BTreeMap;

use crate::branch_races::BEE;
use crate::branch_races::EVERY_ORDER;
use crate::branch_races::Finished;
use crate::branch_races::Model;
use crate::branch_races::OLD;
use crate::branch_races::OTHER;
use crate::branch_races::Op;
use crate::branch_races::RACED;
use crate::branch_races::Run;
use crate::branch_races::SEA;
use crate::branch_races::Stamps;
use crate::branch_races::Start;
use crate::branch_races::archive;
use crate::branch_races::archive_local;
use crate::branch_races::create;
use crate::branch_races::run_order;
use crate::orders::every_order;
use crate::race_fixture::with_execution;

/// The switches away from an operation that hasn't ended that an order of three operations
/// makes at most.
const PREEMPTIONS: usize = 3;

/// Runs `ops` from `start` in every order of their steps that switches away from an operation
/// that hasn't ended at most `preemptions` times, and checks each with [`check`].
fn race(start: Start, ops: &[Op], preemptions: usize) {
    every_order(async |choices: &[usize]| {
        Box::pin(with_execution(async {
            let run = run_order(start, ops, preemptions, |point, _| {
                choices.get(point).copied().unwrap_or(0)
            })
            .await;
            check(start, ops, &run);
            run.order
        }))
        .await
    });
}

/// Checks that each operation of `run` that failed failed as one that finds the branch or a name
/// taken, or the branch gone, and that the operations that succeeded explain how the race ended
/// ([`explained`]).
fn check(start: Start, ops: &[Op], run: &Run) {
    let outcomes: Vec<_> = run
        .finished
        .iter()
        .map(|finished| {
            (
                finished.op,
                finished.outcome.as_ref().map_err(ToString::to_string),
            )
        })
        .collect();
    for finished in &run.finished {
        if let Err(err) = &finished.outcome {
            assert!(
                err.is_branch_already_exists() || err.is_branch_not_found(),
                "{start:?} {ops:?}: {:?} failed with {err:?}\nsteps: {:?}",
                finished.op,
                run.trace
            );
        }
    }
    assert!(
        explained(&run.initial, &run.finished, &run.end),
        "{start:?} {ops:?}: no order of the operations that succeeded ends as the race did\n\
         steps: {:?}\noutcomes: {outcomes:?}\nend: {:?}",
        run.trace,
        run.end
    );
    assert!(
        agrees(&run.end, &run.end_stamps),
        "{start:?} {ops:?}: the metadata disagrees with the names\nsteps: {:?}\n\
         outcomes: {outcomes:?}\nend: {:?}\nstamps: {:?}",
        run.trace,
        run.end,
        run.end_stamps
    );
}

/// Whether the metadata of each branch says what the names do: metadata that says the branch was
/// restored last has its name map to it, and metadata that says it was archived last, with no
/// pending restore, has no name map to it but the one it marks released.
fn agrees(end: &Model, end_stamps: &BTreeMap<u8, Stamps>) -> bool {
    end_stamps.iter().all(|(&id, stamps)| {
        if stamps.restored {
            end.metadata
                .get(&id)
                .is_some_and(|name| end.names.get(name) == Some(&id))
        } else if stamps.archived && stamps.restoring.is_none() {
            end.names
                .iter()
                .all(|(&name, &held)| held != id || Some(name) == stamps.released)
        } else {
            true
        }
    })
}

/// Whether running the operations of `finished` that succeeded one at a time, in some order that
/// keeps one that ended before another started first, ends as `end`. Outcomes no such order has
/// are allowed:
/// - Two creates of one branch under one name both succeed: they claim one mapping for it.
/// - An archive succeeds with the branch archived already, where it settled a restore of it that
///   failed, or released the name a restore of it that failed had claimed.
/// - An operation that failed settled a pending restore, or released a released name, before the
///   others ran.
/// - An archive that swapped the metadata, then failed with `BranchNotFound` because a failed
///   restore that stalled released the name first, ends as one that succeeded.
fn explained(initial: &Model, finished: &[Finished], end: &Model) -> bool {
    let succeeded: Vec<usize> = (0..finished.len())
        .filter(|&i| finished[i].outcome.is_ok())
        .collect();
    let preempted: Vec<usize> = (0..finished.len())
        .filter(|&i| {
            matches!(finished[i].op, Op::Archive { id, .. } if failed_create(finished, id, finished[i].released))
                && finished[i].released.is_some()
                && finished[i]
                    .outcome
                    .as_ref()
                    .is_err_and(|err| err.is_branch_not_found())
        })
        .collect();
    let mut counted = Vec::new();
    for subset in 0..(1usize << preempted.len()) {
        let mut ops = succeeded.clone();
        ops.extend(
            preempted
                .iter()
                .enumerate()
                .filter(|&(bit, _)| subset & (1 << bit) != 0)
                .map(|(_, &i)| i),
        );
        counted.push(ops);
    }
    let mut starts = vec![initial.clone()];
    if let Some((id, _)) = initial.pending
        && finished
            .iter()
            .any(|other| other.outcome.is_err() && other.settled)
    {
        let mut settled = initial.clone();
        settled.settle(id);
        starts.push(settled);
    }
    if let Some((id, _)) = initial.released && finished.iter().any(|other| {
        other.outcome.is_err()
            && matches!(other.op, Op::Create { id: of, .. } | Op::Archive { id: of, .. } if of == id)
    }) {
        let mut released = initial.clone();
        released.release_marked(id, None);
        starts.push(released);
    }
    starts.into_iter().any(|start| {
        counted.iter().flat_map(|ops| orders(ops)).any(|order| {
            let in_time = order.iter().enumerate().all(|(position, &earlier)| {
                order[position + 1..]
                    .iter()
                    .all(|&later| finished[later].ended > finished[earlier].started)
            });
            let mut model = start.clone();
            in_time
                && order
                    .iter()
                    .all(|&i| succeeds(&mut model, &finished[i], finished))
                && ends_as(&model, end)
        })
    })
}

/// Whether `finished`, which succeeded, succeeds on `model`, run alone or as an allowed outcome
/// of [`explained`].
fn succeeds(model: &mut Model, finished: &Finished, all: &[Finished]) -> bool {
    if model.apply(finished.op) {
        return true;
    }
    match finished.op {
        Op::Create { id, name } => {
            model.names.get(name) == Some(&id) && model.metadata.get(&id) == Some(&name)
        }
        Op::Archive { id, .. } => {
            (finished.settled && failed_create(all, id, None))
                || finished
                    .released
                    .is_some_and(|released| failed_create(all, id, Some(released)))
        }
        Op::Protect { .. } => false,
    }
}

/// Whether `model` matches `end` in its names, metadata and pending restore.
fn ends_as(model: &Model, end: &Model) -> bool {
    model.names == end.names && model.metadata == end.metadata && model.pending == end.pending
}

/// Whether a create of branch `id` failed, under `name` where one is given.
fn failed_create(finished: &[Finished], id: u8, name: Option<&str>) -> bool {
    finished.iter().any(|other| {
        other.outcome.is_err()
            && matches!(other.op, Op::Create { id: other_id, name: other_name }
                if other_id == id && name.is_none_or(|name| name == other_name))
    })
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

#[test]
fn racing_creates_of_a_new_branch_under_two_names_end_as_if_one_at_a_time() {
    race(
        Start::Absent,
        &[create(RACED, BEE), create(RACED, SEA)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_creates_of_a_new_branch_under_one_name_end_as_if_one_at_a_time() {
    race(
        Start::Absent,
        &[create(RACED, BEE), create(RACED, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_creates_of_two_new_branches_under_one_name_end_as_if_one_at_a_time() {
    race(
        Start::Absent,
        &[create(RACED, BEE), create(OTHER, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_archive_and_rename_of_a_live_branch_end_as_if_one_at_a_time() {
    race(
        Start::Live,
        &[archive(RACED), create(RACED, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn archive_local_racing_a_restore_ends_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[archive_local(RACED), create(RACED, BEE)],
        EVERY_ORDER,
    );
    race(
        Start::Stopped,
        &[archive_local(RACED), create(RACED, SEA)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_archives_of_a_live_branch_end_as_if_one_at_a_time() {
    race(Start::Live, &[archive(RACED), archive(RACED)], EVERY_ORDER);
}

#[test]
fn racing_archive_and_restore_under_its_name_of_a_live_branch_end_as_if_one_at_a_time() {
    race(
        Start::Live,
        &[archive(RACED), create(RACED, OLD)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_renames_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), create(RACED, SEA)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restore_under_its_name_and_rename_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, OLD), create(RACED, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restores_under_its_name_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, OLD), create(RACED, OLD)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_rename_of_an_archived_branch_and_create_of_another_under_the_name_end_as_if_one_at_a_time()
 {
    race(
        Start::Archived,
        &[create(RACED, BEE), create(OTHER, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_rename_and_archive_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restore_under_its_name_rename_and_archive_of_an_archived_branch_end_as_if_one_at_a_time()
{
    race(
        Start::Archived,
        &[create(RACED, OLD), create(RACED, BEE), archive(RACED)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_two_renames_and_archive_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), create(RACED, SEA), archive(RACED)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_two_restores_under_its_name_and_rename_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, OLD), create(RACED, OLD), create(RACED, BEE)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_two_renames_and_restore_under_its_name_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), create(RACED, SEA), create(RACED, OLD)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_creates_of_a_new_branch_under_three_names_end_as_if_one_at_a_time() {
    race(
        Start::Absent,
        &[create(RACED, OLD), create(RACED, BEE), create(RACED, SEA)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_archive_rename_and_restore_under_its_name_of_a_live_branch_end_as_if_one_at_a_time() {
    race(
        Start::Live,
        &[archive(RACED), create(RACED, BEE), create(RACED, OLD)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_three_renames_of_an_archived_branch_under_two_names_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), create(RACED, SEA), create(RACED, BEE)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_renames_of_a_branch_with_a_stopped_restore_end_as_if_one_at_a_time() {
    race(
        Start::Stopped,
        &[create(RACED, SEA), create(RACED, OLD)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restore_under_the_stopped_restores_name_and_archive_end_as_if_one_at_a_time() {
    race(
        Start::Stopped,
        &[create(RACED, BEE), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_rename_and_create_of_another_under_the_stopped_restores_name_end_as_if_one_at_a_time() {
    race(
        Start::Stopped,
        &[create(RACED, SEA), create(OTHER, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_archives_of_a_branch_with_a_stopped_restore_end_as_if_one_at_a_time() {
    race(
        Start::Stopped,
        &[archive(RACED), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_archives_of_a_branch_with_a_stopped_restore_under_its_own_name_end_as_if_one_at_a_time() {
    race(
        Start::StoppedUnderOld,
        &[archive(RACED), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_two_renames_and_archive_of_a_branch_with_a_stopped_restore_end_as_if_one_at_a_time() {
    race(
        Start::Stopped,
        &[create(RACED, BEE), create(RACED, SEA), archive(RACED)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_renames_of_a_branch_a_stopped_settle_left_end_as_if_one_at_a_time() {
    race(
        Start::Released,
        &[create(RACED, SEA), create(RACED, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_rename_and_archive_of_a_branch_a_stopped_settle_left_end_as_if_one_at_a_time() {
    race(
        Start::Released,
        &[create(RACED, SEA), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_rename_and_create_of_another_under_the_released_name_end_as_if_one_at_a_time() {
    race(
        Start::Released,
        &[create(RACED, SEA), create(OTHER, BEE)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_two_renames_and_archive_of_a_branch_a_stopped_settle_left_end_as_if_one_at_a_time() {
    race(
        Start::Released,
        &[create(RACED, BEE), create(RACED, SEA), archive(RACED)],
        PREEMPTIONS,
    );
}

#[test]
fn racing_restore_and_protect_of_an_archived_branch_end_as_if_one_at_a_time() {
    race(
        Start::Archived,
        &[create(RACED, BEE), Op::Protect { id: RACED }],
        EVERY_ORDER,
    );
}

#[test]
fn racing_renames_of_a_branch_an_older_version_archived_end_as_if_one_at_a_time() {
    race(
        Start::OlderArchived,
        &[create(RACED, BEE), create(RACED, SEA)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restore_and_archive_of_a_branch_an_older_version_archived_end_as_if_one_at_a_time() {
    race(
        Start::OlderArchived,
        &[create(RACED, OLD), archive(RACED)],
        EVERY_ORDER,
    );
}

#[test]
fn racing_restore_and_rename_of_a_branch_without_a_latest_revision_end_as_if_one_at_a_time() {
    race(
        Start::OlderArchivedWithoutLatest,
        &[create(RACED, OLD), create(RACED, BEE)],
        EVERY_ORDER,
    );
}
