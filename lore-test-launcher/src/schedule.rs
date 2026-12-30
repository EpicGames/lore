// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Which test binary starts next, and with how many test threads, within the thread budget.

use std::cmp::Ordering;
use std::time::Duration;

use crate::libtest::RunTimes;
use crate::libtest::TAIL_SLACK;

/// The fewest threads a binary's `LORE_MAX_THREADS` gives it, unless the run's own limit is lower.
/// Lore's own floor is four pools of two threads, 8, but at 8 a test that blocks a pool thread while
/// a child process waits on it hangs: `lore-revision`'s
/// `global::external_dir::crash::a_command_waits_for_the_final_switch` never ends at 8 and passes
/// from 10 on. Twice Lore's floor leaves it room.
pub const LORE_MIN_THREADS: usize = 16;

/// The margin below a whole number of threads that a share is rounded down from, so that a share
/// of exactly a whole number of threads, computed in floating point, is not rounded past it.
const ROUNDING: f64 = 1e-9;

/// The runs a cap holds for once set ([`Cap`]), after which the binary may get more threads again.
pub const CAP_RUNS: usize = 5;

/// The state of the run a start decision reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slots {
    /// The thread budget of the whole run.
    pub budget: usize,
    /// The threads of the budget no running binary, and no reserve, holds.
    pub free: usize,
    /// The number of binaries running.
    pub running: usize,
    /// The work of the binaries that have not finished, running or waiting, per thread of the
    /// budget their shares take ([`work_per_thread`]).
    pub work_per_thread: f64,
    /// The thread count the user gave every binary with `--test-threads`.
    pub fixed_threads: Option<usize>,
}

/// What a binary's last run of every test measured, which shares out the next run's budget.
///
/// Libtest starts a test as soon as one of its threads is free, so its last test started at the
/// result line `threads + 1` from the end, and from then on the threads end one by one as the tests
/// still running end. The thread-seconds its tests ran are then the sum of the times of its last
/// `threads` result lines (`busy`), and its longest test ran at least from the start of the last
/// test to start to the end of the last to end (`tail`). A binary whose wall is set by one long
/// test has a long tail and few busy thread-seconds, however many threads it held.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunProfile {
    /// The test threads it ran with.
    pub threads: usize,
    /// Its wall time in seconds.
    pub wall: f64,
    /// The times of its result lines.
    pub times: RunTimes,
    /// Its listed tests.
    pub tests: usize,
    /// The threads past which it got no faster, while it runs the same tests.
    pub cap: Option<Cap>,
}

/// The threads a binary gets at most, for the runs left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    /// The threads it gets at most.
    pub threads: usize,
    /// The runs it holds for, the next one included: at least one.
    pub runs: usize,
}

impl RunProfile {
    /// The profile of a run of `tests` listed tests with `threads` threads, `wall` seconds long,
    /// whose result lines had the times `times`, after the run `previous`. It holds a cap at the
    /// previous run's threads for [`CAP_RUNS`] runs where this one ran with more and took as long
    /// or longer, and otherwise keeps the previous cap as [`RunProfile::aged`] does; a change of
    /// the tests drops the cap.
    pub fn after(
        previous: Option<&RunProfile>,
        threads: usize,
        wall: f64,
        times: RunTimes,
        tests: usize,
    ) -> RunProfile {
        let cap = match previous {
            Some(previous) if previous.tests == tests => {
                if threads > previous.threads && wall >= previous.wall {
                    Some(Cap {
                        threads: previous.threads,
                        runs: CAP_RUNS,
                    })
                } else {
                    previous.aged(threads).cap
                }
            }
            _ => None,
        };
        RunProfile {
            threads,
            wall,
            times,
            tests,
            cap,
        }
    }

    /// The run profile to keep after a run of every test with `threads` threads, `wall` seconds
    /// long, of `tests` listed tests where its listing worked, whose result lines up to its final
    /// one had the times `times` where the launcher read them, or `None` to keep `previous` as it
    /// is. A run with times gives its own profile ([`RunProfile::after`]); one without ages
    /// `previous` where it listed the profile's number of tests ([`RunProfile::aged`]) and keeps it
    /// otherwise; one whose listing failed keeps it, since its tests are unknown.
    pub fn next(
        previous: Option<&RunProfile>,
        tests: Option<usize>,
        threads: usize,
        wall: f64,
        times: Option<RunTimes>,
    ) -> Option<RunProfile> {
        let tests = tests?;
        match times {
            Some(times) => Some(RunProfile::after(previous, threads, wall, times, tests)),
            None => previous
                .filter(|previous| previous.tests == tests)
                .map(|previous| previous.aged(threads)),
        }
    }

    /// This profile after a run of its tests with `threads` threads that measured no times: the
    /// same times, and its cap for one run fewer where the run ran within it, else none.
    pub fn aged(&self, threads: usize) -> RunProfile {
        let cap = self
            .cap
            .filter(|cap| threads <= cap.threads && cap.runs > 1)
            .map(|cap| Cap {
                runs: cap.runs - 1,
                ..cap
            });
        RunProfile { cap, ..*self }
    }

    /// The thread-seconds its tests ran ([`RunTimes::busy`]), in proportion to `tests` listed tests
    /// where the profile has another number of them.
    pub fn busy_for(&self, tests: usize) -> f64 {
        if self.tests == tests {
            return self.times.busy;
        }
        self.times.busy * tests as f64 / self.tests.max(1) as f64
    }

    /// The threads of its long tests ([`RunTimes::long`]), and those that run the rest of its
    /// work ([`RunTimes::spread`]) in [`TAIL_SLACK`] of its tail, so that the rest lengthens its
    /// wall past the tail by at most that part even where its long tests start after it; every
    /// thread where it has no tail.
    pub fn useful_threads(&self) -> usize {
        let times = &self.times;
        if times.tail > 0.0 {
            let spread = (times.spread.max(0.0) / (TAIL_SLACK * times.tail) - ROUNDING).ceil();
            if spread.is_finite() {
                return (spread.min(usize::MAX as f64) as usize)
                    .saturating_add(times.long)
                    .max(1);
            }
        }
        usize::MAX
    }
}

/// What a waiting binary asks of the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Want {
    /// Its work, in tenths of a thread-second: the thread-seconds of its previous run for its listed
    /// tests ([`RunProfile::busy_for`]), or, without one, one per listed test.
    pub work: usize,
    /// The most threads its share gives it: its listed tests, and its useful threads
    /// ([`RunProfile::useful_threads`]) and its cap ([`RunProfile::cap`]) while its tests are those
    /// of the profile, whichever is fewest. `--test-threads` may give it more.
    pub limit: usize,
    /// The tail of its previous run ([`RunTimes::tail`]), in tenths of a second: the least its wall
    /// is predicted to be, whatever its threads. Zero without a previous run.
    pub tail: usize,
}

impl Want {
    /// The want of a binary with `tests` listed tests and the profile `previous` of its previous
    /// run of every test, if it ran; a caller whose run selects tests passes none, since the
    /// profile describes other tests. A profile of another number of tests, as after tests were
    /// added or removed, gives its busy thread-seconds in proportion to the listed tests and none
    /// of its limits, which its long tests and threads set.
    pub fn new(tests: usize, previous: Option<&RunProfile>) -> Want {
        let tests = tests.max(1);
        let Some(previous) = previous else {
            return Want {
                work: tests,
                limit: tests,
                tail: 0,
            };
        };
        let work = ((previous.busy_for(tests) * 10.0).ceil() as usize).max(1);
        let tail = (previous.times.tail * 10.0).ceil() as usize;
        if previous.tests != tests {
            return Want {
                work,
                limit: tests,
                tail,
            };
        }
        let cap = previous.cap.map_or(usize::MAX, |cap| cap.threads);
        Want {
            work,
            limit: tests.min(previous.useful_threads()).min(cap),
            tail,
        }
    }

    /// Its predicted wall with `threads` threads, in tenths of a second.
    pub fn wall(&self, threads: usize) -> f64 {
        (self.work as f64 / threads.max(1) as f64).max(self.tail as f64)
    }
}

/// The work per thread at which the binaries that have not finished, `unfinished`, would end
/// together within `budget`: each takes its work divided by it in threads, up to its limit, and
/// those its limit holds back leave their part of the budget to the others. Sorts `unfinished`
/// in place, so that a caller's buffer serves every scheduling pass.
pub fn work_per_thread(budget: usize, unfinished: &mut [Want]) -> f64 {
    let budget = budget.max(1);
    let limited = |want: &Want| want.limit.clamp(1, budget);
    let ratio = |want: &Want| want.work.max(1) as f64 / limited(want) as f64;
    unfinished.sort_by(|a, b| ratio(b).total_cmp(&ratio(a)));
    let wants = &*unfinished;
    let mut rest_work: f64 = wants.iter().map(|want| want.work.max(1) as f64).sum();
    let mut rest_budget = budget;
    for want in wants {
        let rate = rest_work / rest_budget as f64;
        if ratio(want) < rate {
            return rate;
        }
        rest_work -= want.work.max(1) as f64;
        match rest_budget.checked_sub(limited(want)) {
            Some(rest) if rest > 0 => rest_budget = rest,
            _ => return ratio(want),
        }
    }
    wants.last().map_or(1.0, ratio)
}

/// The threads a binary gets: its work divided by the work per thread of the run
/// ([`work_per_thread`]), rounded up so that it is not set to end after the others, at least one,
/// and at most its limit and the whole budget.
pub fn share(budget: usize, want: Want, work_per_thread: f64) -> usize {
    let budget = budget.max(1);
    let proportional = (want.work.max(1) as f64 / work_per_thread - ROUNDING).ceil();
    (proportional.min(budget as f64) as usize).clamp(1, want.limit.clamp(1, budget))
}

/// The binary to start next, as its index in `waiting`, and its threads, or `None` when none
/// starts now. `waiting` holds what the waiting binaries want, in start order.
///
/// The first binary whose share fits the free threads starts, so a large one that doesn't fit
/// leaves the threads to smaller ones behind it. When none fits, the first whose share the free
/// threads are at least half of starts with all of them, so that threads rounded-up shares leave
/// over don't stay idle; as with a share that fits, a binary behind one that doesn't may take
/// them. Where none runs, the first starts with any free thread: none is free only while the doc
/// tests' reserve holds the whole budget. Where the user gave every binary its threads with
/// `--test-threads`, it starts with those once no reserve holds a part of the budget, all of the
/// budget free, even with more threads than the budget.
pub fn next_start(waiting: &[Want], slots: &Slots) -> Option<(usize, usize)> {
    if waiting.is_empty() {
        return None;
    }
    let share_of = |want: Want| {
        slots
            .fixed_threads
            .unwrap_or_else(|| share(slots.budget, want, slots.work_per_thread))
    };
    let fitting = waiting
        .iter()
        .enumerate()
        .map(|(index, &want)| (index, share_of(want)))
        .find(|&(_, threads)| threads <= slots.free);
    match (fitting, slots.fixed_threads) {
        (Some(start), _) => Some(start),
        (None, None) if slots.running > 0 => waiting
            .iter()
            .position(|&want| slots.free > 0 && 2 * slots.free >= share_of(want))
            .map(|index| (index, slots.free)),
        (None, None) => (slots.free > 0).then_some((0, slots.free)),
        (None, Some(_)) if slots.running > 0 => None,
        (None, Some(fixed)) => (slots.free >= slots.budget).then_some((0, fixed)),
    }
}

/// A running binary, as a prediction of the rest of the run reads it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Running {
    /// The threads it holds.
    pub threads: usize,
    /// The time from the start of the prediction to its predicted end, in tenths of a second: zero
    /// where it has run for longer.
    pub end: f64,
}

impl Running {
    /// A binary that wants `want` and has run for `ran` with `threads` threads.
    pub fn new(want: Want, threads: usize, ran: Duration) -> Running {
        Running {
            threads,
            end: (want.wall(threads) - ran.as_secs_f64() * 10.0).max(0.0),
        }
    }
}

/// The part of the work per thread by which each step of [`soonest_work_per_thread`] raises it.
const WORK_PER_THREAD_STEP: f64 = 0.05;
/// The number of those steps.
const WORK_PER_THREAD_STEPS: u32 = 20;

/// The work per thread with which the run is predicted to end soonest ([`predicted_end`]): that of
/// `slots`, or up to twice it, the lowest where several end it as soon. That of `slots` where the
/// user gave every binary its threads, which it then doesn't change.
///
/// Shares are rounded up, so those at the work per thread of `slots` can add up to more than the
/// budget. The last binaries then wait for one of the first to end, and keep the few threads of
/// their share while the others' stay idle. A higher work per thread gives the first binaries fewer
/// threads and lets more binaries start at once.
pub fn soonest_work_per_thread(waiting: &[Want], running: &[Running], slots: &Slots) -> f64 {
    if slots.fixed_threads.is_some() {
        return slots.work_per_thread;
    }
    let mut soonest = (slots.work_per_thread, f64::INFINITY);
    let mut left_waiting = Vec::with_capacity(waiting.len());
    let mut left_running = Vec::with_capacity(waiting.len() + running.len());
    for step in 0..=WORK_PER_THREAD_STEPS {
        let work_per_thread =
            slots.work_per_thread * (1.0 + WORK_PER_THREAD_STEP * f64::from(step));
        left_waiting.clear();
        left_waiting.extend_from_slice(waiting);
        left_running.clear();
        left_running.extend_from_slice(running);
        let end = predicted_end(
            &mut left_waiting,
            &mut left_running,
            Slots {
                work_per_thread,
                ..*slots
            },
        );
        if end < soonest.1 {
            soonest = (work_per_thread, end);
        }
    }
    soonest.0
}

/// The time to the end of the last binary, in tenths of a second, where [`next_start`] starts the
/// `waiting` binaries at the work per thread of `slots`, each takes its predicted wall
/// ([`Want::wall`]), and what holds the rest of the budget keeps it. Infinite where a binary never
/// starts. Takes the binaries out of `waiting` and `running`, so that a caller's buffers serve every
/// prediction.
fn predicted_end(waiting: &mut Vec<Want>, running: &mut Vec<Running>, mut slots: Slots) -> f64 {
    let mut now = 0.0;
    loop {
        while let Some((index, threads)) = next_start(waiting, &slots) {
            let end = now + waiting.remove(index).wall(threads);
            running.push(Running { threads, end });
            slots.free = slots.free.saturating_sub(threads);
            slots.running += 1;
        }
        let first = (0..running.len()).min_by(|&a, &b| running[a].end.total_cmp(&running[b].end));
        let Some(first) = first else {
            return if waiting.is_empty() {
                now
            } else {
                f64::INFINITY
            };
        };
        let ended = running.swap_remove(first);
        now = ended.end;
        slots.free += ended.threads;
        slots.running -= 1;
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
    /// The thread-seconds of its previous run for its listed tests ([`RunProfile::busy_for`]), or its
    /// wall time where only that is known. They depend far less on the threads it had than the wall
    /// time does.
    pub previous_seconds: Option<f64>,
    pub tests: usize,
}

impl Priority {
    /// The priority of a binary with `tests` listed tests, the profile `previous` of its previous
    /// run of every test and the wall time `previous_wall` of its previous run, where known.
    pub fn new(
        tests: usize,
        previous: Option<&RunProfile>,
        previous_wall: Option<f64>,
    ) -> Priority {
        Priority {
            previous_seconds: previous
                .map(|previous| previous.busy_for(tests))
                .or(previous_wall),
            tests,
        }
    }
}

/// The start order: binaries without a previous time first, most tests first among them, then
/// the rest, most seconds first ([`Priority::previous_seconds`]).
pub fn start_order(a: &Priority, b: &Priority) -> Ordering {
    match (a.previous_seconds, b.previous_seconds) {
        (None, None) => b.tests.cmp(&a.tests),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a_seconds), Some(b_seconds)) => b_seconds.total_cmp(&a_seconds),
    }
}
