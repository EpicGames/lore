// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the thread shares and of which binary starts next.

use std::cmp::Ordering;

use lore_test_launcher::libtest::ResultTimes;
use lore_test_launcher::libtest::RunTimes;
use lore_test_launcher::schedule::CAP_RUNS;
use lore_test_launcher::schedule::Cap;
use lore_test_launcher::schedule::Priority;
use lore_test_launcher::schedule::RunProfile;
use lore_test_launcher::schedule::Running;
use lore_test_launcher::schedule::Slots;
use lore_test_launcher::schedule::Want;
use lore_test_launcher::schedule::doc_test_threads;
use lore_test_launcher::schedule::lore_max_threads;
use lore_test_launcher::schedule::next_start;
use lore_test_launcher::schedule::share;
use lore_test_launcher::schedule::soonest_work_per_thread;
use lore_test_launcher::schedule::start_order;
use lore_test_launcher::schedule::work_per_thread;

/// The slots of a run whose unfinished binaries have `unfinished_work` of work and no limit below
/// their proportional share.
fn slots(budget: usize, free: usize, running: usize, unfinished_work: usize) -> Slots {
    Slots {
        budget,
        free,
        running,
        work_per_thread: unfinished_work as f64 / budget as f64,
        fixed_threads: None,
    }
}

/// The share of `want` among unfinished binaries with `unfinished_work` of work and no limit below
/// their proportional share.
fn proportional(budget: usize, want: Want, unfinished_work: usize) -> usize {
    share(budget, want, unfinished_work as f64 / budget as f64)
}

/// A binary with as many tests as tenths of a thread-second of work: no previous run.
fn w(tests: usize) -> Want {
    Want::new(tests, None)
}

#[test]
fn share_is_proportional_to_the_tests_left() {
    assert_eq!(proportional(16, w(100), 400), 4);
    assert_eq!(proportional(16, w(300), 400), 12);
    assert_eq!(proportional(10, w(50), 200), 3);
}

#[test]
fn share_is_at_least_one() {
    assert_eq!(proportional(16, w(1), 10_000), 1);
}

#[test]
fn share_is_at_most_the_tests_and_the_budget() {
    assert_eq!(proportional(16, w(3), 3), 3);
    assert_eq!(proportional(16, w(1000), 1000), 16);
    assert_eq!(proportional(1, w(1000), 1000), 1);
}

/// The times of a run whose tests ran `busy` thread-seconds with a tail of `tail` seconds, set by
/// one long test.
fn run(busy: f64, tail: f64) -> RunTimes {
    RunTimes {
        busy,
        tail,
        long: usize::from(tail > 0.0),
        spread: busy - tail,
    }
}

/// The profile of a run with `threads` threads, `wall` seconds long, with the times `times`, of
/// 1,000 tests and no cap.
fn profile_of(threads: usize, wall: f64, times: RunTimes) -> RunProfile {
    RunProfile {
        threads,
        wall,
        times,
        tests: 1000,
        cap: None,
    }
}

/// The profile of a run with `threads` threads, `wall` seconds long, whose tests ran `busy`
/// thread-seconds with a tail of `tail` seconds set by one long test, of 1,000 tests and no cap.
fn profile(threads: usize, wall: f64, busy: f64, tail: f64) -> RunProfile {
    profile_of(threads, wall, run(busy, tail))
}

#[test]
fn busy_thread_seconds_of_the_previous_run_set_the_work_whatever_its_threads() {
    let many = Want::new(1000, Some(&profile(45, 100.0, 30.0, 1.0)));
    let one = Want::new(1000, Some(&profile(1, 30.0, 30.0, 1.0)));
    assert_eq!(many.work, 300);
    assert_eq!(many, one);
    assert_eq!(proportional(16, many, 400), 12);
}

/// The threads of the long tests and those that run the rest of the work in a tenth of the tail.
#[test]
fn useful_threads_run_the_rest_of_the_work_in_a_tenth_of_the_tail() {
    assert_eq!(profile(45, 110.0, 150.0, 100.0).useful_threads(), 6);
    assert_eq!(profile(1, 99.0, 99.0, 0.5).useful_threads(), 1971);
    assert_eq!(profile(4, 10.0, 0.1, 9.0).useful_threads(), 1);
    assert_eq!(profile(4, 10.0, 40.0, 0.0).useful_threads(), usize::MAX);
    let ten_equal = RunTimes {
        busy: 100.0,
        tail: 10.0,
        long: 10,
        spread: 0.0,
    };
    assert_eq!(profile_of(10, 10.0, ten_equal).useful_threads(), 10);
}

/// `lore-io`'s two long tests, of 365 s, sort after its 998 short ones, 270 thread-seconds: at 3
/// threads they start after the short ones, at 90 s, and end at 455 s. Two threads for the long
/// tests and 8 that run the short ones in 36.5 s keep the wall within a tenth of the tail.
#[test]
fn a_binary_whose_long_tests_start_late_gets_the_threads_to_run_its_other_tests_first() {
    let mut times = ResultTimes::new(3);
    for test in 1..=998 {
        times.read(b"test short ... ok\n", 90.0 * f64::from(test) / 998.0);
    }
    times.read(b"test long_a ... ok\ntest long_b ... ok\n", 455.0);
    let late = profile_of(3, 455.0, times.run_times(455.0).unwrap());
    assert_eq!(late.useful_threads(), 10);
    assert_eq!(Want::new(1000, Some(&late)).limit, 10);
}

#[test]
fn the_fewest_of_the_tests_the_useful_threads_and_the_cap_limit_a_binary() {
    let bound = profile(45, 110.0, 150.0, 100.0);
    assert_eq!(Want::new(1000, Some(&bound)).limit, 6);
    assert_eq!(Want::new(3, Some(&bound)).limit, 3);
    let capped = RunProfile {
        cap: Some(Cap {
            threads: 2,
            runs: 1,
        }),
        ..bound
    };
    assert_eq!(Want::new(1000, Some(&capped)).limit, 2);
    assert_eq!(
        Want::new(999, Some(&capped)),
        Want {
            work: 1499,
            limit: 999,
            tail: 1000
        }
    );
    assert_eq!(proportional(48, Want::new(1000, Some(&bound)), 1500), 6);
}

/// The aarch64 unit job: `lore-io`'s two long tests held its wall at 372 s with 45 threads, while
/// `lore standalone`, wait-bound, ran 99 s at 1 thread. `lore-io`'s busy thread-seconds and tail
/// are modelled, not measured: two tests of 365 s and 270 thread-seconds of short ones. Shared by
/// busy thread-seconds and limited to its useful threads, `lore-io` leaves most of the budget to
/// the binaries that would use it.
#[test]
fn a_binary_whose_long_test_bounds_its_wall_leaves_the_threads_to_the_others() {
    let budget = 48;
    let lore_io_times = RunTimes {
        busy: 1000.0,
        tail: 365.0,
        long: 2,
        spread: 270.0,
    };
    let lore_io = Want::new(1000, Some(&profile_of(45, 371.9, lore_io_times)));
    let standalone = Want::new(300, Some(&profile(1, 99.4, 99.4, 1.0)));
    let others = [72.4, 67.6, 47.7].map(|wall| Want::new(300, Some(&profile(1, wall, wall, 1.0))));
    let mut unfinished: Vec<Want> = [lore_io, standalone].into_iter().chain(others).collect();
    let rate = work_per_thread(budget, &mut unfinished);
    let lore_io_threads = share(budget, lore_io, rate);
    let standalone_threads = share(budget, standalone, rate);
    assert!(lore_io_threads <= 10, "{lore_io_threads}");
    assert!(standalone_threads >= 8, "{standalone_threads}");
    let total: usize = unfinished
        .iter()
        .map(|&want| share(budget, want, rate))
        .sum();
    assert!(total <= budget + unfinished.len(), "{total}");
}

#[test]
fn the_threads_a_limit_holds_back_go_to_the_other_binaries() {
    let limited = Want {
        work: 1000,
        limit: 2,
        tail: 0,
    };
    let open = Want {
        work: 1000,
        limit: 1000,
        tail: 0,
    };
    let rate = work_per_thread(16, &mut [limited, open]);
    assert_eq!(share(16, limited, rate), 2);
    assert_eq!(share(16, open, rate), 14);
}

#[test]
fn every_binary_gets_its_limit_when_the_limits_fit_the_budget() {
    let wants = [
        Want {
            work: 1000,
            limit: 2,
            tail: 0,
        },
        Want {
            work: 10,
            limit: 3,
            tail: 0,
        },
    ];
    let rate = work_per_thread(16, &mut wants.clone());
    assert_eq!(share(16, wants[0], rate), 2);
    assert_eq!(share(16, wants[1], rate), 3);
}

#[test]
fn more_threads_that_made_a_binary_no_faster_cap_it_at_the_fewer() {
    let before = profile(8, 100.0, 300.0, 10.0);
    let slower = RunProfile::after(Some(&before), 32, 110.0, run(900.0, 10.0), 1000);
    assert_eq!(
        slower.cap,
        Some(Cap {
            threads: 8,
            runs: CAP_RUNS
        })
    );
    assert_eq!(Want::new(1000, Some(&slower)).limit, 8);
    let faster = RunProfile::after(Some(&before), 32, 60.0, run(900.0, 10.0), 1000);
    assert_eq!(faster.cap, None);
}

#[test]
fn a_cap_holds_for_its_runs_within_it_and_drops_with_more_threads_or_other_tests() {
    let capped = RunProfile {
        cap: Some(Cap {
            threads: 8,
            runs: CAP_RUNS,
        }),
        ..profile(32, 110.0, 900.0, 10.0)
    };
    let within = RunProfile::after(Some(&capped), 8, 100.0, run(300.0, 10.0), 1000);
    assert_eq!(
        within.cap,
        Some(Cap {
            threads: 8,
            runs: CAP_RUNS - 1
        })
    );
    let mut last = capped;
    for _ in 1..CAP_RUNS {
        last = RunProfile::after(Some(&last), 8, 100.0, run(300.0, 10.0), 1000);
        assert_eq!(Want::new(1000, Some(&last)).limit, 8);
    }
    let expired = RunProfile::after(Some(&last), 8, 100.0, run(300.0, 10.0), 1000);
    assert_eq!(expired.cap, None);
    let past = RunProfile::after(Some(&within), 12, 90.0, run(300.0, 10.0), 1000);
    assert_eq!(past.cap, None);
    let other_tests = RunProfile::after(Some(&within), 4, 120.0, run(300.0, 10.0), 1001);
    assert_eq!(other_tests.cap, None);
    assert_eq!(
        RunProfile::after(None, 4, 120.0, run(300.0, 10.0), 1000).cap,
        None
    );
}

/// A binary of one 300 s test and sixteen of 1 s has two useful threads. Run with a test fewer, it
/// wants the busy thread-seconds in proportion to its sixteen tests, and none of those limits.
#[test]
fn a_profile_of_another_number_of_tests_scales_the_work_and_sets_no_limit() {
    let full = RunProfile {
        tests: 17,
        ..profile_of(
            4,
            300.0,
            RunTimes {
                busy: 316.0,
                tail: 300.0,
                long: 1,
                spread: 16.0,
            },
        )
    };
    assert_eq!(Want::new(17, Some(&full)).limit, 2);
    assert_eq!(
        Want::new(16, Some(&full)),
        Want {
            work: 2975,
            limit: 16,
            tail: 3000
        }
    );
}

/// A run of the same tests that measured no times, such as one that printed to the launcher's own
/// output, holds a cap one run fewer and keeps the times; one past the cap drops it.
#[test]
fn a_run_that_measured_no_times_ages_the_cap_and_keeps_the_times() {
    let capped = RunProfile {
        cap: Some(Cap {
            threads: 8,
            runs: 2,
        }),
        ..profile(32, 110.0, 900.0, 10.0)
    };
    let aged = capped.aged(8);
    assert_eq!(
        aged,
        RunProfile {
            cap: Some(Cap {
                threads: 8,
                runs: 1
            }),
            ..capped
        }
    );
    assert_eq!(
        aged.aged(8),
        RunProfile {
            cap: None,
            ..capped
        }
    );
    assert_eq!(capped.aged(9).cap, None);
}

/// A run with times gives its own run profile; one without ages the previous where it listed the
/// same tests and keeps it as it is where it listed others or its listing failed.
#[test]
fn the_run_profile_kept_after_a_run_depends_on_its_times_and_listing() {
    let capped = RunProfile {
        cap: Some(Cap {
            threads: 8,
            runs: 2,
        }),
        ..profile(32, 110.0, 900.0, 10.0)
    };
    let times = run(300.0, 10.0);
    assert_eq!(
        RunProfile::next(Some(&capped), Some(1000), 8, 100.0, Some(times)),
        Some(RunProfile::after(Some(&capped), 8, 100.0, times, 1000))
    );
    assert_eq!(
        RunProfile::next(Some(&capped), Some(1000), 8, 100.0, None),
        Some(capped.aged(8))
    );
    assert_eq!(
        RunProfile::next(Some(&capped), Some(1001), 8, 100.0, None),
        None
    );
    assert_eq!(RunProfile::next(Some(&capped), None, 8, 100.0, None), None);
    assert_eq!(
        RunProfile::next(Some(&capped), None, 8, 100.0, Some(times)),
        None
    );
    assert_eq!(RunProfile::next(None, Some(1000), 8, 100.0, None), None);
}

/// Three equal binaries left in a budget of 16 get six threads each: two start, and the third
/// starts with the four left, at least half its share, rather than leave them idle.
#[test]
fn a_binary_starts_with_the_free_threads_where_they_are_at_least_half_its_share() {
    assert_eq!(proportional(16, w(100), 300), 6);
    assert_eq!(next_start(&[w(100)], &slots(16, 4, 2, 300)), Some((0, 4)));
    assert_eq!(next_start(&[w(100)], &slots(16, 2, 2, 300)), None);
}

/// With shares of 10 and 6 waiting and 4 threads free, the second starts with the four, at least
/// half its share, though they are less than half the first's.
#[test]
fn the_first_binary_whose_share_the_free_threads_are_half_of_starts_with_them() {
    assert_eq!(proportional(16, w(250), 400), 10);
    assert_eq!(proportional(16, w(150), 400), 6);
    assert_eq!(
        next_start(&[w(250), w(150)], &slots(16, 4, 1, 400)),
        Some((1, 4))
    );
}

/// A binary with 248 of 2,700 tenths of a thread-second left in a budget of 12 would end after the
/// others at 1.1 threads rounded down to one; a share of a whole number of threads stays whole.
#[test]
fn share_rounds_up_but_not_past_a_whole_number_of_threads() {
    assert_eq!(proportional(12, w(248), 2700), 2);
    let rate = work_per_thread(14, &mut [w(1000)]);
    assert_eq!(share(14, w(1000), rate), 14);
}

#[test]
fn binaries_whose_limits_take_the_whole_budget_get_their_limits() {
    let wants = [
        Want {
            work: 100,
            limit: 2,
            tail: 0,
        },
        Want {
            work: 100,
            limit: 2,
            tail: 0,
        },
    ];
    let rate = work_per_thread(4, &mut wants.clone());
    assert_eq!(share(4, wants[0], rate), 2);
    assert_eq!(share(4, wants[1], rate), 2);
}

#[test]
fn share_grows_as_other_binaries_finish() {
    assert!(proportional(16, w(100), 200) > proportional(16, w(100), 800));
}

#[test]
fn first_binary_that_fits_starts() {
    assert_eq!(
        next_start(&[w(100), w(10)], &slots(16, 16, 0, 110)),
        Some((0, 15))
    );
}

#[test]
fn large_binary_that_does_not_fit_leaves_threads_to_a_smaller_one() {
    // The first needs 12 of 16 threads and 4 are free; the second needs 1.
    assert_eq!(
        next_start(&[w(300), w(10), w(90)], &slots(16, 4, 2, 400)),
        Some((1, 1))
    );
}

#[test]
fn nothing_starts_when_nothing_fits_and_fewer_than_half_of_any_share_is_free() {
    assert_eq!(next_start(&[w(300), w(100)], &slots(16, 1, 1, 400)), None);
    assert_eq!(next_start(&[w(5)], &slots(16, 0, 3, 50)), None);
}

#[test]
fn head_starts_with_every_free_thread_when_nothing_runs() {
    assert_eq!(
        next_start(&[w(300), w(100)], &slots(16, 1, 0, 400)),
        Some((0, 1))
    );
    assert_eq!(
        next_start(&[w(300), w(100)], &slots(16, 12, 0, 400)),
        Some((0, 12))
    );
}

/// With a budget of one thread, the doc tests' reserve holds all of it while cargo runs, and no
/// binary starts until it ends.
#[test]
fn nothing_starts_while_the_doc_tests_hold_the_whole_budget() {
    let budget = 1;
    let free = budget - doc_test_threads(budget, None);
    assert_eq!(next_start(&[w(10)], &slots(budget, free, 0, 10)), None);
    assert_eq!(
        next_start(&[w(10)], &slots(budget, budget, 0, 10)),
        Some((0, 1))
    );
}

/// A binary given more threads with `--test-threads` than are free waits while the doc tests'
/// reserve holds a part of the budget, and starts with them once the whole budget is free, even
/// with more threads than the budget.
#[test]
fn fixed_threads_that_do_not_fit_wait_for_the_reserve() {
    let fixed = |threads, free| Slots {
        fixed_threads: Some(threads),
        ..slots(8, free, 0, 100)
    };
    assert_eq!(next_start(&[w(100)], &fixed(8, 6)), None);
    // With `--test-threads=6`, the doc tests run with six threads and hold six of eight.
    assert_eq!(
        next_start(&[w(100)], &fixed(6, 8 - doc_test_threads(8, Some(6)))),
        None
    );
    assert_eq!(next_start(&[w(100)], &fixed(4, 6)), Some((0, 4)));
    assert_eq!(next_start(&[w(100)], &fixed(8, 8)), Some((0, 8)));
    assert_eq!(next_start(&[w(100)], &fixed(64, 8)), Some((0, 64)));
}

#[test]
fn nothing_starts_with_nothing_waiting() {
    assert_eq!(next_start(&[], &slots(16, 16, 0, 0)), None);
}

#[test]
fn fixed_threads_replace_the_share() {
    let fixed = Slots {
        fixed_threads: Some(2),
        ..slots(16, 3, 1, 1000)
    };
    assert_eq!(next_start(&[w(900), w(50)], &fixed), Some((0, 2)));
}

/// Runs a whole schedule, finishing the binary that started first whenever none can start,
/// and checks the threads in use never pass the budget.
#[test]
fn simulated_run_stays_within_the_budget_and_runs_every_binary() {
    let budget = 8;
    let mut waiting: Vec<Want> = [500, 400, 40, 30, 20, 10, 5, 1, 1, 1].map(w).to_vec();
    let total = waiting.len();
    let mut running: Vec<(Want, usize)> = Vec::new();
    let mut started = 0;
    while !waiting.is_empty() || !running.is_empty() {
        let used: usize = running.iter().map(|&(_, threads)| threads).sum();
        let mut unfinished: Vec<Want> = waiting
            .iter()
            .copied()
            .chain(running.iter().map(|&(want, _)| want))
            .collect();
        let slots = Slots {
            work_per_thread: work_per_thread(budget, &mut unfinished),
            ..slots(budget, budget - used, running.len(), 0)
        };
        let Some((index, threads)) = next_start(&waiting, &slots) else {
            assert!(!running.is_empty(), "nothing starts while nothing runs");
            running.remove(0);
            continue;
        };
        let want = waiting.remove(index);
        assert!(threads >= 1 && threads <= want.limit.min(budget));
        running.push((want, threads));
        started += 1;
        assert!(running.iter().map(|&(_, threads)| threads).sum::<usize>() <= budget);
    }
    assert_eq!(started, total);
}

/// The recorded run of a binary: the threads it ran with, the thread-seconds its tests ran, its
/// tail in seconds, the threads of its long tests, the thread-seconds of its other tests, and its
/// tests.
type Recorded = (usize, f64, f64, usize, f64, usize);

/// The runs of 17 of the workspace's longest unit test binaries, recorded on Windows with 32 threads.
const RECORDED: [Recorded; 17] = [
    (4, 174.3, 1.4, 1, 173.0, 1152),
    (3, 164.7, 0.0, 0, 164.7, 359),
    (4, 124.7, 12.4, 4, 94.4, 142),
    (4, 120.3, 0.0, 0, 120.3, 751),
    (3, 105.2, 2.0, 2, 102.2, 590),
    (3, 92.1, 3.4, 1, 88.7, 1721),
    (3, 71.0, 0.1, 1, 70.9, 728),
    (3, 69.6, 0.5, 1, 69.2, 1098),
    (3, 57.6, 2.6, 2, 54.4, 988),
    (3, 52.2, 4.9, 3, 45.6, 918),
    (4, 48.1, 1.8, 2, 45.8, 1479),
    (1, 39.0, 0.1, 1, 38.9, 266),
    (1, 34.6, 0.0, 0, 34.6, 1123),
    (1, 26.0, 0.0, 0, 26.0, 575),
    (1, 25.3, 1.5, 1, 23.8, 72),
    (1, 15.2, 0.1, 1, 15.2, 243),
    (1, 6.9, 0.1, 1, 6.8, 30),
];

/// The profile `recorded` gives where the binary ran with `threads` threads.
fn recorded_profile(recorded: &Recorded, threads: usize) -> RunProfile {
    let &(_, busy, tail, long, spread, tests) = recorded;
    let times = RunTimes {
        busy,
        tail,
        long,
        spread,
    };
    RunProfile {
        tests,
        ..profile_of(threads, (busy / threads as f64).max(tail), times)
    }
}

/// The seconds a run of `profiles` takes in a budget of `budget` threads, of which the doc tests
/// hold theirs for the first 45 s, where each binary takes its predicted wall.
fn replay(budget: usize, profiles: &[RunProfile]) -> f64 {
    let priority =
        |profile: &RunProfile| Priority::new(profile.tests, Some(profile), Some(profile.wall));
    let mut profiles = profiles.to_vec();
    profiles.sort_by(|a, b| start_order(&priority(a), &priority(b)));
    let mut waiting: Vec<Want> = profiles
        .iter()
        .map(|profile| Want::new(profile.tests, Some(profile)))
        .collect();
    let mut running: Vec<(Want, usize, f64)> = Vec::new();
    let mut now = 0.0;
    let doc_tests_end = 450.0;
    loop {
        let reserve = if now < doc_tests_end {
            doc_test_threads(budget, None)
        } else {
            0
        };
        let used: usize = running.iter().map(|&(_, threads, _)| threads).sum();
        let mut unfinished = waiting.clone();
        unfinished.extend(running.iter().map(|&(want, ..)| want));
        let mut slots = Slots {
            work_per_thread: work_per_thread(budget, &mut unfinished),
            ..slots(budget, budget - used - reserve, running.len(), 0)
        };
        let rest: Vec<Running> = running
            .iter()
            .map(|&(_, threads, end)| Running {
                threads,
                end: end - now,
            })
            .collect();
        slots.work_per_thread = soonest_work_per_thread(&waiting, &rest, &slots);
        while let Some((index, threads)) = next_start(&waiting, &slots) {
            let want = waiting.remove(index);
            running.push((want, threads, now + want.wall(threads)));
            slots.free -= threads;
            slots.running += 1;
        }
        let Some(end) = running.iter().map(|&(.., end)| end).min_by(f64::total_cmp) else {
            assert!(waiting.is_empty());
            return now / 10.0;
        };
        now = if now < doc_tests_end {
            end.min(doc_tests_end)
        } else {
            end
        };
        running.retain(|&(.., end)| end > now);
    }
}

/// With the threads each binary had in its previous run, or one more or fewer, the run ends within
/// the same time: a binary that had many threads doesn't start late with few. `most` is the wall
/// each budget may take, and the thread-seconds over the budget are 38, 28 and 26 s.
#[test]
fn a_replayed_run_ends_soon_whatever_threads_its_binaries_had_before() {
    for (budget, most) in [(32, 64.0), (44, 44.0), (48, 40.0)] {
        for shift in 0..3 {
            let profiles: Vec<RunProfile> = RECORDED
                .iter()
                .enumerate()
                .map(|(index, recorded)| {
                    let threads = recorded.0 + (index + shift) % 3;
                    recorded_profile(recorded, threads.saturating_sub(1).max(1))
                })
                .collect();
            let wall = replay(budget, &profiles);
            assert!(wall <= most, "{budget} threads, shift {shift}: {wall} s");
        }
    }
}

/// A binary whose number of tests changed starts by the work of its listed tests, as its share does,
/// not by that of the tests it had.
#[test]
fn the_start_order_scales_the_work_to_the_listed_tests() {
    let grown = profile(4, 2.0, 5.0, 0.0);
    let grown = RunProfile { tests: 10, ..grown };
    let same = profile(4, 10.0, 40.0, 0.0);
    let grown = Priority::new(1000, Some(&grown), None);
    let same = Priority::new(same.tests, Some(&same), None);
    assert_eq!(start_order(&grown, &same), std::cmp::Ordering::Less);
}

/// Four equal binaries in a budget of 24 get six threads each and end together. Of six in a budget
/// of 20, each with a share of 3.3 threads rounded up to four, the sixth waits for a first one to
/// end: a higher work per thread starts them all at once, with three.
#[test]
fn a_higher_work_per_thread_is_used_only_where_the_run_ends_sooner() {
    let soonest = |budget: usize, waiting: &[Want]| {
        let work = waiting.iter().map(|want| want.work).sum();
        let slots = slots(budget, budget, 0, work);
        (
            slots.work_per_thread,
            soonest_work_per_thread(waiting, &[], &slots),
        )
    };
    let (lowest, used) = soonest(24, &[w(96); 4]);
    assert_eq!(used, lowest);
    let waiting = [w(100); 6];
    let (lowest, used) = soonest(20, &waiting);
    assert!(used > lowest);
    assert_eq!(share(20, waiting[0], lowest), 4);
    assert_eq!(share(20, waiting[0], used), 3);
}

/// A binary's predicted wall is its work over its threads, and at least its previous tail.
#[test]
fn a_predicted_wall_is_at_least_the_tail() {
    let want = Want::new(1000, Some(&profile(4, 40.0, 100.0, 30.0)));
    assert_eq!(want.wall(2), 500.0);
    assert_eq!(want.wall(10), 300.0);
}

/// A running binary's predicted end is its predicted wall less the time it has run, and zero past
/// its wall.
#[test]
fn a_running_binary_ends_its_wall_after_its_start() {
    let after = |seconds| Running::new(w(100), 2, std::time::Duration::from_secs(seconds)).end;
    assert_eq!(after(0), 50.0);
    assert_eq!(after(3), 20.0);
    assert_eq!(after(6), 0.0);
}

/// While the doc tests hold the whole budget, no work per thread starts a binary, and the lowest
/// is kept.
#[test]
fn the_work_per_thread_stays_where_no_binary_can_start() {
    let slots = slots(1, 0, 0, 10);
    assert_eq!(
        soonest_work_per_thread(&[w(10)], &[], &slots),
        slots.work_per_thread
    );
}

/// Where the user gave every binary its threads, the work per thread is kept as it is.
#[test]
fn the_work_per_thread_stays_where_the_threads_are_fixed() {
    let slots = Slots {
        fixed_threads: Some(4),
        ..slots(20, 20, 0, 600)
    };
    assert_eq!(
        soonest_work_per_thread(&[w(100); 6], &[], &slots),
        slots.work_per_thread
    );
}

#[test]
fn doc_test_threads_are_a_quarter_of_the_budget_from_one_to_eight_or_the_fixed_threads() {
    assert_eq!(doc_test_threads(1, None), 1);
    assert_eq!(doc_test_threads(3, None), 1);
    assert_eq!(doc_test_threads(16, None), 4);
    assert_eq!(doc_test_threads(64, None), 8);
    assert_eq!(doc_test_threads(8, Some(6)), 6);
    assert_eq!(doc_test_threads(64, Some(1)), 1);
}

#[test]
fn lore_max_threads_is_the_share_of_the_limit_and_at_least_sixteen_within_the_limit() {
    assert_eq!(lore_max_threads(64, 16, 32), 32);
    assert_eq!(lore_max_threads(64, 1, 32), 16);
    assert_eq!(lore_max_threads(10, 10, 10), 10);
    assert_eq!(lore_max_threads(10, 1, 10), 10);
}

#[test]
fn start_order_puts_unknown_durations_first_with_most_tests_first() {
    let unknown_small = Priority {
        previous_seconds: None,
        tests: 5,
    };
    let unknown_large = Priority {
        previous_seconds: None,
        tests: 500,
    };
    let known_short = Priority {
        previous_seconds: Some(1.0),
        tests: 1000,
    };
    let known_long = Priority {
        previous_seconds: Some(30.0),
        tests: 2,
    };
    let mut items = [known_short, unknown_small, known_long, unknown_large];
    items.sort_by(start_order);
    assert_eq!(
        items,
        [unknown_large, unknown_small, known_long, known_short]
    );
    assert_eq!(start_order(&known_long, &known_long), Ordering::Equal);
}
