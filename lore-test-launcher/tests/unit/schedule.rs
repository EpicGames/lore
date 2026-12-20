// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the thread shares and of which binary starts next.

use std::cmp::Ordering;

use lore_test_launcher::schedule::Priority;
use lore_test_launcher::schedule::Slots;
use lore_test_launcher::schedule::Want;
use lore_test_launcher::schedule::doc_test_threads;
use lore_test_launcher::schedule::lore_max_threads;
use lore_test_launcher::schedule::next_start;
use lore_test_launcher::schedule::share;
use lore_test_launcher::schedule::start_order;

fn slots(budget: usize, free: usize, running: usize, unfinished_work: usize) -> Slots {
    Slots {
        budget,
        free,
        running,
        unfinished_work,
        fixed_threads: None,
    }
}

/// A binary with as many tests as tenths of a thread-second of work: no previous run.
fn w(tests: usize) -> Want {
    Want::new(tests, None)
}

#[test]
fn share_is_proportional_to_the_tests_left() {
    assert_eq!(share(16, w(100), 400), 4);
    assert_eq!(share(16, w(300), 400), 12);
    assert_eq!(share(10, w(50), 200), 3);
}

#[test]
fn share_is_at_least_one() {
    assert_eq!(share(16, w(1), 10_000), 1);
}

#[test]
fn share_is_at_most_the_tests_and_the_budget() {
    assert_eq!(share(16, w(3), 3), 3);
    assert_eq!(share(16, w(1000), 1000), 16);
    assert_eq!(share(1, w(1000), 1000), 1);
}

#[test]
fn work_of_the_previous_run_sets_the_share_and_the_tests_cap_it() {
    // 30 thread-seconds of 40 left: three quarters of the budget, as tests could not say.
    let heavy = Want::new(10, Some(30.0));
    assert_eq!(heavy.work, 300);
    assert_eq!(share(16, heavy, 400), 10);
    assert_eq!(share(16, Want::new(100, Some(30.0)), 400), 12);
}

#[test]
fn share_grows_as_other_binaries_finish() {
    assert!(share(16, w(100), 200) > share(16, w(100), 800));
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
fn nothing_starts_when_nothing_fits_and_something_runs() {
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
    let mut running: Vec<(usize, usize)> = Vec::new();
    let mut started = 0;
    while !waiting.is_empty() || !running.is_empty() {
        let used: usize = running.iter().map(|&(_, threads)| threads).sum();
        let unfinished = waiting.iter().map(|want| want.work).sum::<usize>()
            + running.iter().map(|&(tests, _)| tests).sum::<usize>();
        let slots = slots(budget, budget - used, running.len(), unfinished);
        let Some((index, threads)) = next_start(&waiting, &slots) else {
            assert!(!running.is_empty(), "nothing starts while nothing runs");
            running.remove(0);
            continue;
        };
        let tests = waiting.remove(index).tests;
        assert!(threads >= 1 && threads <= tests.min(budget));
        running.push((tests, threads));
        started += 1;
        assert!(running.iter().map(|&(_, threads)| threads).sum::<usize>() <= budget);
    }
    assert_eq!(started, total);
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
