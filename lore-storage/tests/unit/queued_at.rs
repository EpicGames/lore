// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The reads and the writes a test's own thread queues on the syscall pool at each priority, for
//! the tests that check which priority a store operation's jobs take. The tests run on a
//! current-thread runtime, which runs every task they spawn on the test's thread, so the counts
//! take in those tasks.

use lore_io::pool::QueuedJobs;
use lore_io::pool::queued_on_this_thread;
use lore_io::pool::scope::Priority;

/// The reads and the writes this thread queued at each priority while `future` ran, those of the
/// tasks it spawns included.
pub async fn queued_while<T>(future: impl Future<Output = T>) -> (T, QueuedJobs) {
    let before = queued_on_this_thread();
    let output = future.await;
    (output, queued_on_this_thread().since(before))
}

/// The counts [`queued_while`] gives for `future` polled inside the scope of `scope`, or
/// inside none where it is normal.
pub async fn queued_in_scope<T>(
    scope: Priority,
    future: impl Future<Output = T>,
) -> (T, QueuedJobs) {
    match scope {
        Priority::Normal => queued_while(future).await,
        Priority::High => queued_while(lore_io::high_priority(future)).await,
        Priority::Top => queued_while(lore_io::top_priority(future)).await,
    }
}

/// Checks `queued`, the reads and the writes queued by work polled inside the scope of `scope`,
/// or inside none where it is normal: no read below the higher of a read's high priority and the
/// scope's, at least `reads` reads at that priority, and every write, at least `writes` of them,
/// at the higher of a write's normal priority and the scope's. A read may queue higher, as the
/// store's index loads take top priority in any scope.
pub fn assert_queued_at(scope: Priority, queued: QueuedJobs, reads: u64, writes: u64, what: &str) {
    let QueuedJobs {
        reads: read_counts,
        writes: write_counts,
    } = queued;
    let read_at = scope.max(Priority::High);
    for priority in Priority::ALL.into_iter().filter(|at| *at < read_at) {
        assert_eq!(
            read_counts[priority.index()],
            0,
            "{what} in {scope:?}: reads at {priority:?}, {read_counts:?}"
        );
    }
    assert!(
        read_counts[read_at.index()] >= reads,
        "{what} in {scope:?}: {read_counts:?} reads, fewer than {reads} at {read_at:?}"
    );
    for priority in Priority::ALL.into_iter().filter(|at| *at != scope) {
        assert_eq!(
            write_counts[priority.index()],
            0,
            "{what} in {scope:?}: writes at {priority:?}, {write_counts:?}"
        );
    }
    assert!(
        write_counts[scope.index()] >= writes,
        "{what} in {scope:?}: {write_counts:?} writes, fewer than {writes}"
    );
}
