// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::Cell;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

/// The queue of the syscall pool a job goes to. A pool thread takes a top-priority job first, and
/// picks between high and normal priority by the wait rule ([`super::takes_normal`]).
///
/// The pool decides no priority itself. A job takes the higher of its operation's default, high
/// for a read and normal for a write, and the priority of the scope its submitting thread is
/// polling ([`top_priority`], [`high_priority`], [`carry_priority`]). A priority only goes up:
/// nothing lowers a job below its operation's default or its scope.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
pub(crate) enum Priority {
    Normal = 0,
    High = 1,
    Top = 2,
}

impl Priority {
    /// Every priority, in the order of the pool's queues.
    #[lore_macro::test_pub]
    pub(crate) const ALL: [Priority; 3] = [Priority::Normal, Priority::High, Priority::Top];

    /// The index of the priority's queue.
    #[lore_macro::test_pub]
    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

thread_local! {
    /// The priority of the scope this thread is polling.
    static SCOPE: Cell<Priority> = const { Cell::new(Priority::Normal) };
}

/// The priority of the scope this thread is polling, normal outside every scope.
#[lore_macro::test_pub]
pub(crate) fn current_priority() -> Priority {
    SCOPE.get()
}

/// Sets this thread's scope back to what it was when dropped, a panic included.
struct Restore(Priority);

impl Drop for Restore {
    fn drop(&mut self) {
        SCOPE.set(self.0);
    }
}

/// A future whose polls submit their file operations at no less than one priority of the
/// process's syscall pool. Built by [`top_priority`], [`high_priority`] or [`carry_priority`].
///
/// The priority covers the jobs submitted on the polling thread while this future is polled,
/// including those of the futures it awaits inline, and no others: work it hands to another task
/// or thread is not covered, except a task wrapped in [`carry_priority`]. A scope inside another
/// keeps the higher of the two.
#[must_use = "a future does nothing unless polled"]
pub struct WithPriority<F> {
    /// The priority of the polls, or `None` to leave the polling thread's scope as it is.
    priority: Option<Priority>,
    future: F,
}

impl<F: Future> Future for WithPriority<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        let _restore = self.priority.map(|priority| {
            let outer = SCOPE.get();
            SCOPE.set(outer.max(priority));
            Restore(outer)
        });
        // SAFETY: `future` is never moved out of the pinned wrapper.
        unsafe { self.map_unchecked_mut(|wrapper| &mut wrapper.future) }.poll(context)
    }
}

/// Wraps `future` so that the file operations it submits while it is polled take the syscall
/// pool's top priority, which every pool thread takes first. For the operations whose latency
/// holds back the rest of the work.
pub fn top_priority<F: Future>(future: F) -> WithPriority<F> {
    WithPriority {
        priority: Some(Priority::Top),
        future,
    }
}

/// Wraps `future` so that the file operations it submits while it is polled take at least the
/// syscall pool's high priority, which a pool thread takes before normal priority unless the
/// oldest normal-priority job has waited more than the wait weight's times as long
/// ([`super::takes_normal`]). A read takes high priority without it; this lifts writes.
pub fn high_priority<F: Future>(future: F) -> WithPriority<F> {
    WithPriority {
        priority: Some(Priority::High),
        future,
    }
}

/// Wraps `future`, a task to spawn, so that it takes the priority of the scope it is built in,
/// as the work of that scope's future, and leaves it to the scope that polls it where it is built
/// outside every scope. For a task the scoped work awaits, or detaches to finish on its behalf;
/// never for one that serves other callers.
pub fn carry_priority<F: Future>(future: F) -> WithPriority<F> {
    WithPriority {
        priority: Some(SCOPE.get()).filter(|priority| *priority > Priority::Normal),
        future,
    }
}
