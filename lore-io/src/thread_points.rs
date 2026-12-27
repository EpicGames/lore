// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The counts this crate's test points keep for a thread, created when a test first reads them on
//! that thread, so a thread no test reads counts nothing and holds an empty cell of thread-local
//! storage. The first check of the cell on a thread registers the cell's destructor, which in glibc
//! allocates and takes a lock, once for the thread; a check after that allocates nothing and takes
//! no lock.

use std::cell::Cell;
use std::cell::OnceCell;

/// The counts of one thread's test points.
#[derive(Default)]
pub(crate) struct ThreadPoints {
    /// The jobs this thread has queued, by their kind and by the priority they were queued at.
    pub(crate) queued: [[Cell<u64>; 3]; 2],
    /// The flushes this thread has made through `F_FULLFSYNC`.
    #[cfg(target_os = "macos")]
    pub(crate) full_syncs: Cell<usize>,
}

thread_local! {
    static POINTS: OnceCell<Box<ThreadPoints>> = const { OnceCell::new() };
}

/// Runs `count` on this thread's points once a test has read them on this thread, and does nothing
/// otherwise, nor once the thread's thread-locals are destroyed.
pub(crate) fn count(count: impl FnOnce(&ThreadPoints)) {
    let _ = POINTS.try_with(|points| {
        if let Some(points) = points.get() {
            count(points);
        }
    });
}

/// Runs `read` on this thread's points, which this creates, all counts zero, where no test read
/// them on this thread before: the counts start at a thread's first read.
pub(crate) fn read<T>(read: impl FnOnce(&ThreadPoints) -> T) -> T {
    POINTS.with(|points| read(points.get_or_init(Box::default)))
}
