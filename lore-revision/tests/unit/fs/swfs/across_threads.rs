// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::Cell;
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use lore_revision::fs::swfs::across_threads::RUN;
use lore_revision::fs::swfs::across_threads::SPAN;
use lore_revision::fs::swfs::across_threads::answered_across_threads;
use lore_revision::fs::swfs::across_threads::sorted_across_threads;

/// `count` numbers in no order, many of them more than once.
fn scattered(count: usize) -> Vec<u32> {
    (0..count as u32)
        .map(|index| index.wrapping_mul(2_654_435_761) % 50_021)
        .collect()
}

/// Items in any number, few enough to sort on the calling task or many enough to hand out,
/// come back in the order a sort on one thread gives.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn items_sorted_across_threads_are_in_the_order_one_thread_sorts_them_in() {
    for count in [0, 1, RUN, RUN + 1, 2 * RUN, 12 * RUN + 7, 64 * RUN + 5] {
        let items = scattered(count);
        let mut expected = items.clone();
        expected.sort();

        let sorted = sorted_across_threads(items, u32::cmp)
            .await
            .expect("the sorting tasks finish");

        assert!(sorted == expected, "{count} items");
    }
}

/// With a number of runs that does not pair off, one is carried to the next round of merges.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn runs_that_do_not_pair_off_are_merged_in_order() {
    for count in [2 * RUN + 1, 5 * RUN, 6 * RUN + 3] {
        let items = scattered(count);
        let mut expected = items.clone();
        expected.sort();

        let sorted = sorted_across_threads(items, u32::cmp)
            .await
            .expect("the sorting tasks finish");

        assert!(sorted == expected, "{count} items");
    }
}

/// Items the comparison holds equal stay in the order they came in.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn items_held_equal_stay_in_the_order_they_came_in() {
    // Compared by the first number alone, so the second tells where each came in.
    let items: Vec<(u32, u32)> = scattered(20 * RUN)
        .into_iter()
        .enumerate()
        .map(|(index, key)| (key % 97, index as u32))
        .collect();
    let by_key = |a: &(u32, u32), b: &(u32, u32)| a.0.cmp(&b.0);
    let mut expected = items.clone();
    expected.sort_by(by_key);

    let sorted = sorted_across_threads(items, by_key)
        .await
        .expect("the sorting tasks finish");

    assert!(sorted == expected);
}

/// An order that puts one kind of item after every other, longest first, and the others by
/// their text is kept across threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_order_of_two_kinds_is_kept() {
    fn order(a: &(bool, String), b: &(bool, String)) -> Ordering {
        match (a.0, b.0) {
            (true, true) => b.1.len().cmp(&a.1.len()),
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => a.1.cmp(&b.1),
        }
    }
    let items: Vec<(bool, String)> = scattered(8 * RUN + 3)
        .into_iter()
        .map(|key| (key % 5 == 0, format!("{:x}/{key}", key % 13)))
        .collect();
    let mut expected = items.clone();
    expected.sort_by(order);

    let sorted = sorted_across_threads(items, order)
        .await
        .expect("the sorting tasks finish");

    assert!(sorted == expected);
}

/// A sort of more runs than the runtime has workers leaves a worker free.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_sort_of_many_runs_leaves_a_worker_free() {
    thread_local!(static FIRST: Cell<bool> = const { Cell::new(true) });
    static HELD: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);
    // Holds the calling worker for a while the first time it compares, and counts the workers
    // held so at once.
    fn order(a: &u32, b: &u32) -> Ordering {
        if FIRST.replace(false) {
            MOST.fetch_max(HELD.fetch_add(1, Relaxed) + 1, Relaxed);
            std::thread::sleep(Duration::from_millis(300));
            HELD.fetch_sub(1, Relaxed);
        }
        a.cmp(b)
    }

    sorted_across_threads(scattered(64 * RUN), order)
        .await
        .expect("the sorting tasks finish");

    let most = MOST.load(Relaxed);
    assert!((2..8).contains(&most), "{most} workers sorted at once");
}

/// How many times another task of a runtime of one thread ran while `work` went on.
async fn turns_of_another_task(work: impl Future<Output = ()>) -> usize {
    let done = Arc::new(AtomicBool::new(false));
    let over = done.clone();
    let other = lore_base::lore_spawn!(async move {
        let mut turns = 0;
        while !over.load(Relaxed) {
            turns += 1;
            tokio::task::yield_now().await;
        }
        turns
    });
    work.await;
    done.store(true, Relaxed);
    other.await.expect("the other task finishes")
}

/// A sort gives way to the other tasks of the runtime after each run it sorts and each span it
/// merges, so on one thread another task runs many times before the sort is over.
#[tokio::test]
async fn another_task_runs_while_items_are_sorted() {
    let turns = turns_of_another_task(async {
        sorted_across_threads(scattered(8 * RUN), u32::cmp)
            .await
            .expect("the sorting tasks finish");
    })
    .await;

    // Three rounds of merges over every item, a turn after nearly every span of them.
    assert!(turns > 2 * 8 * RUN / SPAN, "{turns} turns");
}

/// A call answering gives way to the other tasks of the runtime after each span.
#[tokio::test]
async fn another_task_runs_while_items_are_answered_for() {
    let turns = turns_of_another_task(async {
        answered_across_threads(Arc::new(scattered(32 * SPAN)), |item| *item)
            .await
            .expect("the answering tasks finish");
    })
    .await;

    assert!(turns >= 32, "{turns} turns");
}

/// The answers come in the order of the items, however many there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn answers_come_in_the_order_of_the_items() {
    for count in [0, 1, SPAN, SPAN + 1, 64 * SPAN + 4097] {
        let items = Arc::new(scattered(count));
        let expected: Vec<u64> = items.iter().map(|item| u64::from(*item) * 3).collect();

        let answers = answered_across_threads(items.clone(), |item| u64::from(*item) * 3)
            .await
            .expect("the answering tasks finish");

        assert!(answers == expected, "{count} items");
    }
}

/// A panic answering for an item on another thread is an error to the caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_panic_answering_for_an_item_is_an_error() {
    let items = Arc::new(scattered(32 * SPAN));
    assert!(items.contains(&7));

    let answers = answered_across_threads(items, |item| {
        assert!(*item != 7, "no answer for seven");
        *item
    })
    .await;

    assert!(answers.is_err_and(|error| error.is_panic()));
}
