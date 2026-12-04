// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::UnsafeCell;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

/// The result is in the task's cell, and the work is no longer.
const COMPLETE: usize = 1;
/// The awaiter is storing its waker, which the thread running the work then leaves alone.
const REGISTERING: usize = 2;
/// The waker cell holds the awaiter's waker.
const WAKER_SET: usize = 4;

/// What a [`Task`] holds: its work until a thread takes it, then the work's result until the
/// awaiter takes it.
#[lore_macro::test_pub]
enum TaskCell<T, F> {
    Work(F),
    /// `Err` carries a panic to resume on the awaiter.
    Done(std::thread::Result<T>),
    Empty,
}

/// Submitted work, the slot its result is published into and the awaiter's waker, in one
/// allocation, synchronized by `state` alone.
///
/// The queue holds it as a [`Job`] to run and the awaiting future holds it as a [`Completion`] to
/// read: two views of the same `Arc`. The protocol every `unsafe` access below relies on:
///
/// - `cell` belongs to the thread running the work until that thread sets `COMPLETE`, and to the
///   awaiter once it has seen `COMPLETE`.
/// - `waker` belongs to the awaiter while it holds `REGISTERING`, and to the thread running the
///   work once that thread sets `COMPLETE` and finds `WAKER_SET` without `REGISTERING`.
/// - Only the awaiter sets `REGISTERING` and `WAKER_SET`, and only the thread running the work
///   sets `COMPLETE`.
#[lore_macro::test_pub]
struct Task<T, F> {
    state: AtomicUsize,
    cell: UnsafeCell<TaskCell<T, F>>,
    waker: UnsafeCell<Option<Waker>>,
}

// SAFETY: `cell` and `waker` are only reached as the protocol on `Task` allows, which gives each
// to one thread at a time.
unsafe impl<T: Send, F: Send> Send for Task<T, F> {}
// SAFETY: as for `Send`.
unsafe impl<T: Send, F: Send> Sync for Task<T, F> {}

/// The runnable view of a [`Task`], which the queues hold.
#[lore_macro::test_pub]
pub(crate) trait Job: Send + Sync {
    /// Runs the work and publishes its result, waking the awaiter if one is waiting.
    ///
    /// # Safety
    ///
    /// Called at most once per task. The pool holds each task in one queue entry, or hands it to
    /// one thread, so it is called once by construction.
    unsafe fn run(&self);
}

/// The awaitable view of a [`Task`], which [`SyscallTask`] holds.
trait Completion<T>: Send + Sync {
    fn poll_result(&self, context: &mut Context<'_>) -> Poll<std::thread::Result<T>>;
}

/// The jobs every pool of the process has run, on its threads or on the threads that submitted
/// them, which only a test build counts.
#[cfg(feature = "test-util")]
static JOBS_RUN: AtomicUsize = AtomicUsize::new(0);

/// The jobs every pool of the process has run so far.
#[cfg(feature = "test-util")]
pub fn jobs_run() -> usize {
    JOBS_RUN.load(Ordering::Relaxed)
}

impl<T, F> Job for Task<T, F>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    unsafe fn run(&self) {
        // SAFETY: the cell is this thread's until it sets COMPLETE, and this is the only run.
        let TaskCell::Work(work) =
            std::mem::replace(unsafe { &mut *self.cell.get() }, TaskCell::Empty)
        else {
            return;
        };
        #[cfg(feature = "test-util")]
        JOBS_RUN.fetch_add(1, Ordering::Relaxed);
        let result = std::panic::catch_unwind(AssertUnwindSafe(work));
        // SAFETY: as above; COMPLETE is not set yet.
        unsafe { *self.cell.get() = TaskCell::Done(result) };
        let previous = self.state.fetch_or(COMPLETE, Ordering::AcqRel);
        if previous & (REGISTERING | WAKER_SET) == WAKER_SET {
            // SAFETY: the awaiter finished storing the waker and, with COMPLETE set, stores no
            // other.
            if let Some(waker) = unsafe { (*self.waker.get()).take() } {
                waker.wake();
            }
        }
    }
}

impl<T, F> Completion<T> for Task<T, F>
where
    T: Send + 'static,
    F: Send + 'static,
{
    /// Takes the result once the work has completed, else leaves the context's waker for the
    /// thread running the work. A poll that loses the race to the completion takes the result.
    fn poll_result(&self, context: &mut Context<'_>) -> Poll<std::thread::Result<T>> {
        if self.state.load(Ordering::Acquire) & COMPLETE == 0 {
            let previous = self.state.fetch_or(REGISTERING, Ordering::Acquire);
            if previous & COMPLETE == 0 {
                // SAFETY: REGISTERING is held and COMPLETE was not set, so the thread running
                // the work leaves the waker alone.
                let stored = unsafe { &mut *self.waker.get() };
                if !stored
                    .as_ref()
                    .is_some_and(|waker| waker.will_wake(context.waker()))
                {
                    *stored = Some(context.waker().clone());
                }
                if self
                    .state
                    .compare_exchange(
                        previous | REGISTERING,
                        previous | WAKER_SET,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    return Poll::Pending;
                }
            }
        }
        // SAFETY: COMPLETE was seen with acquire ordering, so the cell is the awaiter's, and the
        // awaiter is the only poller.
        match std::mem::replace(unsafe { &mut *self.cell.get() }, TaskCell::Empty) {
            TaskCell::Done(result) => Poll::Ready(result),
            _ => panic!("a syscall task was polled after it completed"),
        }
    }
}

/// A task for `work`, as a queue or a thread runs it and as its caller awaits it. The one
/// allocation of a job's own; a queue the job waits in allocates a block of 31 entries for each
/// 31 jobs pushed into it, and pushers that meet at the end of a block each allocate the next one,
/// all but one freeing theirs. Measured at 1.03 allocations per job from one submitter, and 1.04
/// from 256.
#[lore_macro::test_pub]
pub(crate) fn new_task<T, F>(work: F) -> (Arc<dyn Job>, SyscallTask<T>)
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let task = Arc::new(Task {
        state: AtomicUsize::new(0),
        cell: UnsafeCell::new(TaskCell::Work(work)),
        waker: UnsafeCell::new(None),
    });
    let job: Arc<dyn Job> = task.clone();
    (job, SyscallTask { completion: task })
}

/// Completion future for work submitted to the syscall pool.
///
/// Wakes through a plain waker and therefore runs under any executor. A panic of the work resumes
/// on the awaiting task.
///
/// Dropping this cancels nothing: the work owns its buffer and runs to completion, publishing a
/// result nobody reads, and the allocation, with that buffer in it, is freed once the thread
/// running the work has released its own handle. That is what makes an early free of
/// kernel-visible memory unrepresentable rather than merely avoided.
///
/// Work that is discarded rather than run leaves this pending forever. Only a pool dropped with
/// jobs still queued can do that, which the process-wide pool never is.
#[lore_macro::test_pub]
pub(crate) struct SyscallTask<T> {
    completion: Arc<dyn Completion<T>>,
}

impl<T> Future for SyscallTask<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        match self.completion.poll_result(context) {
            Poll::Ready(Ok(value)) => Poll::Ready(value),
            Poll::Ready(Err(panic)) => std::panic::resume_unwind(panic),
            Poll::Pending => Poll::Pending,
        }
    }
}
