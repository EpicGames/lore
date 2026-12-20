// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Which test binary starts next, and with how many test threads, within the thread budget.

use std::cmp::Ordering;

/// The fewest threads a binary's `LORE_MAX_THREADS` gives it, unless the run's own limit is lower.
/// Lore's own floor is four pools of two threads, 8, but at 8 a test that blocks a pool thread while
/// a child process waits on it hangs: `lore-revision`'s
/// `global::external_dir::crash::a_command_waits_for_the_final_switch` never ends at 8 and passes
/// from 10 on. Twice Lore's floor leaves it room.
pub const LORE_MIN_THREADS: usize = 16;

/// The state of the run a start decision reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slots {
    /// The thread budget of the whole run.
    pub budget: usize,
    /// The threads of the budget no running binary, and no reserve, holds.
    pub free: usize,
    /// The number of binaries running.
    pub running: usize,
    /// The work of every binary that has not finished, running or waiting ([`Want::work`]).
    pub unfinished_work: usize,
    /// The thread count the user gave every binary with `--test-threads`.
    pub fixed_threads: Option<usize>,
}

/// What a waiting binary asks of the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    /// Its work, in tenths of a thread-second: its wall time times its threads in the previous
    /// run, or, without one, one per listed test.
    pub work: usize,
    /// Its listed tests: it never gets more threads than that.
    pub tests: usize,
}

impl Want {
    /// The want of a binary with `tests` listed tests that ran `previous` thread-seconds in the
    /// previous run, if it ran.
    pub fn new(tests: usize, previous: Option<f64>) -> Want {
        let work = previous.map_or(tests, |seconds| (seconds * 10.0).ceil() as usize);
        Want {
            work: work.max(1),
            tests: tests.max(1),
        }
    }
}

/// The threads a binary gets: its part of the budget in proportion to its share of the unfinished
/// work, at least one, and at most one per test and the whole budget.
pub fn share(budget: usize, want: Want, unfinished_work: usize) -> usize {
    let budget = budget.max(1);
    let work = want.work.max(1);
    let unfinished_work = unfinished_work.max(work);
    let proportional = (2 * budget * work + unfinished_work) / (2 * unfinished_work);
    proportional.clamp(1, want.tests.max(1).min(budget))
}

/// The binary to start next, as its index in `waiting`, and its threads, or `None` when none
/// starts now. `waiting` holds what the waiting binaries want, in start order.
///
/// The first binary whose share fits the free threads starts, so a large one that doesn't fit
/// leaves the threads to smaller ones behind it. When none fits and none runs, the first starts
/// with every free thread, where any is free: none is only while the doc tests' reserve holds the
/// whole budget. Where the user gave every binary its threads with `--test-threads`, it starts
/// with those once no reserve holds a part of the budget, all of the budget free, even with more
/// threads than the budget.
pub fn next_start(waiting: &[Want], slots: &Slots) -> Option<(usize, usize)> {
    if waiting.is_empty() {
        return None;
    }
    let share_of = |want: Want| {
        slots
            .fixed_threads
            .unwrap_or_else(|| share(slots.budget, want, slots.unfinished_work))
    };
    let fitting = waiting
        .iter()
        .enumerate()
        .map(|(index, &want)| (index, share_of(want)))
        .find(|&(_, threads)| threads <= slots.free);
    match (fitting, slots.fixed_threads) {
        (Some(start), _) => Some(start),
        (None, _) if slots.running > 0 => None,
        (None, None) => (slots.free > 0).then_some((0, slots.free)),
        (None, Some(fixed)) => (slots.free >= slots.budget).then_some((0, fixed)),
    }
}

/// The threads of the doc tests cargo runs while the launcher runs the test binaries, which the
/// launcher holds back from the budget while cargo runs: those `--test-threads` gives every test
/// (`fixed_threads`), which cargo passes to the doc tests too, else a quarter of the budget, at least
/// one and at most eight.
pub fn doc_test_threads(budget: usize, fixed_threads: Option<usize>) -> usize {
    fixed_threads.unwrap_or((budget / 4).clamp(1, 8))
}

/// The `LORE_MAX_THREADS` of a binary running with `threads` of the `budget`: its part of the
/// run's limit `max_threads`, and at least [`LORE_MIN_THREADS`], or `max_threads` where that is
/// lower.
pub fn lore_max_threads(max_threads: usize, threads: usize, budget: usize) -> usize {
    let budget = budget.max(1);
    ((2 * max_threads * threads + budget) / (2 * budget))
        .max(LORE_MIN_THREADS)
        .min(max_threads)
}

/// What orders the binaries waiting to start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Priority {
    /// The binary's wall time in the previous run, when known.
    pub previous_seconds: Option<f64>,
    pub tests: usize,
}

/// The start order: binaries without a previous time first, most tests first among them, then
/// the rest, longest first.
pub fn start_order(a: &Priority, b: &Priority) -> Ordering {
    match (a.previous_seconds, b.previous_seconds) {
        (None, None) => b.tests.cmp(&a.tests),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a_seconds), Some(b_seconds)) => b_seconds.total_cmp(&a_seconds),
    }
}
