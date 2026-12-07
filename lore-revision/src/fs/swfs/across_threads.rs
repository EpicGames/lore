// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Sorting and answering for the many paths of an operation, spread across the runtime's worker
//! threads.
//!
//! The work is computation, and it runs in tasks on the workers, which other tasks of the
//! process share. So a task here does a bounded amount of it between two yields to the runtime:
//! it sorts [`RUN`] items, or merges or answers for [`SPAN`] of them. Each call runs
//! [`task_count`] tasks at a time at most, a bound of its own that calls at once do not share.
use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio::task::JoinSet;

/// Items a task merges or answers for before it yields to the runtime.
#[lore_macro::test_pub]
const SPAN: usize = 4096;
/// Items a task sorts without yielding. No more are sorted on the calling task.
#[lore_macro::test_pub]
const RUN: usize = 4 * SPAN;
/// Tasks one call runs at a time, at most.
const MAX_TASKS: usize = 16;

/// Tasks one call runs at a time: one fewer than the runtime has workers, and [`MAX_TASKS`] at
/// most.
fn task_count() -> usize {
    lore_base::runtime::runtime()
        .metrics()
        .num_workers()
        .saturating_sub(1)
        .clamp(1, MAX_TASKS)
}

/// What `answer` gives for each of `items`, in their order. A task that panicked or that the
/// runtime stopped is the error.
pub async fn answered_across_threads<T, R>(
    items: Arc<Vec<T>>,
    answer: impl Fn(&T) -> R + Send + Sync + 'static,
) -> Result<Vec<R>, JoinError>
where
    T: Send + Sync + 'static,
    R: Send + 'static,
{
    let count = items.len();
    if count <= SPAN {
        return Ok(items.iter().map(answer).collect());
    }
    let answer = Arc::new(answer);
    // Where the next span to answer for starts.
    let next = Arc::new(AtomicUsize::new(0));
    let mut answering: JoinSet<Vec<(usize, Vec<R>)>> = JoinSet::new();
    for _ in 0..task_count() {
        let items = items.clone();
        let answer = answer.clone();
        let next = next.clone();
        lore_base::lore_spawn!(answering, async move {
            let mut spans = Vec::new();
            loop {
                let from = next.fetch_add(SPAN, std::sync::atomic::Ordering::Relaxed);
                if from >= items.len() {
                    break spans;
                }
                let to = (from + SPAN).min(items.len());
                spans.push((from, items[from..to].iter().map(&*answer).collect()));
                tokio::task::yield_now().await;
            }
        });
    }
    let mut spans = Vec::new();
    while let Some(answered) = answering.join_next().await {
        spans.extend(answered?);
    }
    spans.sort_unstable_by_key(|&(from, _)| from);
    let mut answers = Vec::with_capacity(count);
    for (_, span) in spans {
        answers.extend(span);
    }
    Ok(answers)
}

/// `items` in the order `compare` gives, items it holds equal staying in the order they came in.
///
/// Sorted in runs of [`RUN`] items, a task each, which are then merged two at a time, a task for
/// each pair, so the last merge alone is done by one thread. Holds the items twice over while it
/// merges. A task that panicked or that the runtime stopped is the error.
pub async fn sorted_across_threads<T: Send + 'static>(
    mut items: Vec<T>,
    compare: impl Fn(&T, &T) -> Ordering + Copy + Send + 'static,
) -> Result<Vec<T>, JoinError> {
    if items.len() <= RUN {
        items.sort_by(compare);
        return Ok(items);
    }
    // There are more runs than tasks to run at a time: a task waits here for its turn.
    let turns = Arc::new(Semaphore::new(task_count()));
    let mut rest = items.into_iter();
    let mut sorting: JoinSet<(usize, Vec<T>)> = JoinSet::new();
    let mut index = 0;
    loop {
        let mut run: Vec<T> = rest.by_ref().take(RUN).collect();
        if run.is_empty() {
            break;
        }
        let turns = turns.clone();
        lore_base::lore_spawn!(sorting, async move {
            // Never closed, so there is always a turn to wait for.
            let _turn = turns.acquire().await.ok();
            run.sort_by(compare);
            (index, run)
        });
        index += 1;
    }
    // Frees what the items came in, now that the runs hold them.
    drop(rest);
    let mut runs = in_order(sorting).await?;
    while runs.len() > 1 {
        let mut merging: JoinSet<(usize, Vec<T>)> = JoinSet::new();
        let mut unpaired = None;
        let mut pairs = runs.into_iter();
        let mut index = 0;
        while let Some(first) = pairs.next() {
            match pairs.next() {
                Some(second) => {
                    let turns = turns.clone();
                    lore_base::lore_spawn!(merging, async move {
                        let _turn = turns.acquire().await.ok();
                        (index, merged(first, second, compare).await)
                    });
                }
                None => unpaired = Some(first),
            }
            index += 1;
        }
        runs = in_order(merging).await?;
        runs.extend(unpaired);
    }
    Ok(runs.pop().unwrap_or_default())
}

/// What the tasks of `set` answered, in the order of the index each answered with.
async fn in_order<T: 'static>(mut set: JoinSet<(usize, Vec<T>)>) -> Result<Vec<Vec<T>>, JoinError> {
    let mut answered = Vec::new();
    while let Some(answer) = set.join_next().await {
        answered.push(answer?);
    }
    answered.sort_unstable_by_key(|&(index, _)| index);
    Ok(answered.into_iter().map(|(_, run)| run).collect())
}

/// Two sorted runs as one, an item of `first` before one of `second` that `compare` holds equal.
/// Yields to the runtime after every [`SPAN`] items.
async fn merged<T>(first: Vec<T>, second: Vec<T>, compare: impl Fn(&T, &T) -> Ordering) -> Vec<T> {
    let mut into = Vec::with_capacity(first.len() + second.len());
    let mut first = first.into_iter().peekable();
    let mut second = second.into_iter().peekable();
    loop {
        let stop = into.len() + SPAN;
        while into.len() < stop
            && let (Some(a), Some(b)) = (first.peek(), second.peek())
        {
            into.extend(if compare(a, b) == Ordering::Greater {
                second.next()
            } else {
                first.next()
            });
        }
        if into.len() < stop {
            break;
        }
        tokio::task::yield_now().await;
    }
    // One run is at its end. What is left of the other is moved over a span at a time too.
    for mut rest in [first, second] {
        loop {
            let before = into.len();
            into.extend(rest.by_ref().take(SPAN));
            if into.len() - before < SPAN {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    into
}
