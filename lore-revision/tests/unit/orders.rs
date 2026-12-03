// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Parallel search over every order of a race, backed by a process-wide worker pool.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::thread;

use lore_base::runtime::processor_count;

/// The points of one order of a race: the option it took at each, by its index among those the
/// point offered, and how many the point offered.
pub(crate) struct Order {
    pub(crate) taken: Vec<usize>,
    pub(crate) options: Vec<usize>,
}

impl Order {
    /// The choices that start each order that takes a later option than this one at a point past
    /// the first `given`. Where the order took the first option at every such point, as
    /// [`every_order`] runs it, these are every other order past those points.
    fn others(&self, given: usize) -> Vec<Vec<usize>> {
        let mut found = Vec::new();
        for point in given..self.taken.len() {
            for option in self.taken[point] + 1..self.options[point] {
                let mut choices = self.taken[..point].to_vec();
                choices.push(option);
                found.push(choices);
            }
        }
        found
    }
}

/// Runs `run` once for each order of a race, given the options the order takes at its first
/// points. `run` takes the first option at every later point, and returns the [`Order`] it ran.
///
/// Orders run on a process-wide pool of [`order_cores`] worker threads. Each worker owns one
/// current-thread Tokio runtime reused across orders for the life of the process, so orders must
/// cancel or drop any tasks they spawn before returning. Every option an order meets past the
/// choices it was given is queued as the start of another order, so each order runs once. If an
/// order panics, remaining orders for that race are skipped and the failure is re-raised on the
/// calling thread.
pub(crate) fn every_order<F>(run: F)
where
    F: AsyncFn(&[usize]) -> Order + Sync,
{
    let race = Arc::new(Race {
        state: Mutex::new(RaceState {
            pending: vec![Vec::new()],
            in_flight: 0,
            panic: None,
        }),
        done: Condvar::new(),
    });

    // `run_fn` is called only for choices taken while `in_flight` counts the order, and
    // `race.wait()` returns only once `in_flight == 0` and no pending choices can be taken, so
    // `run_ptr` is never dereferenced after `every_order` returns even if a worker drops its
    // `Arc<Job>` afterwards.
    let job = Arc::new(Job {
        race: Arc::clone(&race),
        run_ptr: (&raw const run).cast::<()>(),
        run_fn: run_erased::<F>,
    });

    POOL.submit(job);

    if let Some(payload) = race.wait() {
        // Re-panic on the test thread so the panic hook writes into this test's captured output;
        // pool workers inherit the first test's capture buffer, and `resume_unwind` skips the hook.
        if let Some(message) = payload.downcast_ref::<&'static str>() {
            panic!("{message}");
        } else if let Some(message) = payload.downcast_ref::<String>() {
            panic!("{message}");
        }
        resume_unwind(payload);
    }
}

/// The cores the orders of races run on: three in four of the machine's, which leaves the rest to
/// the tests that run beside the races, some of which measure their own time.
fn order_cores() -> usize {
    let cores = processor_count();
    (cores - cores / 4).max(1)
}

/// Runs one order of `F` on `runtime` using the type-erased closure pointer from [`Job`].
///
/// # Safety
/// `run_ptr` must point to a live `F` for the duration of the call.
unsafe fn run_erased<F>(
    run_ptr: *const (),
    runtime: &tokio::runtime::Runtime,
    choices: &[usize],
) -> Order
where
    F: AsyncFn(&[usize]) -> Order + Sync,
{
    // Safety: caller guarantees `run_ptr` points to the live `F` from `every_order`.
    let run = unsafe { &*run_ptr.cast::<F>() };
    runtime.block_on(run(choices))
}

struct Job {
    race: Arc<Race>,
    run_ptr: *const (),
    run_fn: unsafe fn(*const (), &tokio::runtime::Runtime, &[usize]) -> Order,
}

// Safety: `F: Sync`, and `run_ptr` is dereferenced only by `run_fn` while `every_order` is blocked
// in `race.wait()` with `run` still live on its stack.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

struct Race {
    state: Mutex<RaceState>,
    done: Condvar,
}

struct RaceState {
    pending: Vec<Vec<usize>>,
    in_flight: usize,
    panic: Option<Box<dyn Any + Send>>,
}

impl Race {
    fn lock(&self) -> MutexGuard<'_, RaceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self) -> Option<Box<dyn Any + Send>> {
        let mut state = self.lock();
        while state.in_flight > 0 || (state.panic.is_none() && !state.pending.is_empty()) {
            state = self
                .done
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.panic.take()
    }
}

struct Pool {
    state: Mutex<PoolState>,
    available: Condvar,
}

struct PoolState {
    jobs: VecDeque<Arc<Job>>,
    waiting: usize,
}

static POOL: LazyLock<Pool> = LazyLock::new(|| {
    let pool = Pool {
        state: Mutex::new(PoolState {
            jobs: VecDeque::new(),
            waiting: 0,
        }),
        available: Condvar::new(),
    };
    for index in 0..order_cores() {
        thread::Builder::new()
            .name(format!("order-worker-{index}"))
            .spawn(worker_loop)
            .expect("spawning an order worker thread");
    }
    pool
});

impl Pool {
    fn submit(&self, job: Arc<Job>) {
        let mut pool = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        pool.jobs.push_back(job);
        if pool.waiting > 0 {
            self.available.notify_one();
        }
    }

    /// Picks the next `(job, choices)` pair across active races in round-robin order so multiple
    /// concurrent race tests share the pool fairly.
    fn take(&self) -> (Arc<Job>, Vec<usize>) {
        let mut pool = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let count = pool.jobs.len();
            for _ in 0..count {
                let job = pool.jobs.pop_front().expect("queue is non-empty");
                let mut state = job.race.lock();
                if state.panic.is_some() {
                    continue;
                }
                if let Some(choices) = state.pending.pop() {
                    state.in_flight += 1;
                    let has_more = !state.pending.is_empty();
                    drop(state);
                    if has_more {
                        pool.jobs.push_back(Arc::clone(&job));
                    }
                    return (job, choices);
                }
            }
            pool.waiting += 1;
            pool = self
                .available
                .wait(pool)
                .unwrap_or_else(PoisonError::into_inner);
            pool.waiting -= 1;
        }
    }

    fn finish_ok(&self, job: &Arc<Job>, found: Vec<Vec<usize>>) {
        let mut pool = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = job.race.lock();
        if state.panic.is_none() {
            state.pending.extend(found);
        }
        state.in_flight -= 1;
        let pending_len = if state.panic.is_none() {
            state.pending.len()
        } else {
            0
        };
        if state.in_flight == 0 && pending_len == 0 {
            job.race.done.notify_all();
        }
        drop(state);
        if pending_len > 0 {
            if !pool.jobs.iter().any(|queued| Arc::ptr_eq(queued, job)) {
                pool.jobs.push_back(Arc::clone(job));
            }
            for _ in 0..pending_len.min(pool.waiting) {
                self.available.notify_one();
            }
        }
    }

    fn finish_panic(&self, job: &Arc<Job>, payload: Box<dyn Any + Send>) {
        let mut pool = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut state = job.race.lock();
        if state.panic.is_none() {
            state.panic = Some(payload);
        }
        state.pending.clear();
        state.in_flight -= 1;
        if state.in_flight == 0 {
            job.race.done.notify_all();
        }
        drop(state);
        pool.jobs.retain(|queued| !Arc::ptr_eq(queued, job));
    }
}

fn worker_loop() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the orders of a race");

    loop {
        let (job, choices) = POOL.take();
        let result = catch_unwind(AssertUnwindSafe(|| {
            // Safety: `in_flight` was incremented by `POOL.take()` and is decremented only after
            // `run_fn` returns, so `run_ptr` stays valid for the duration of the call.
            unsafe { (job.run_fn)(job.run_ptr, &runtime, &choices) }
        }));
        match result {
            Ok(order) => {
                let found = order.others(choices.len());
                POOL.finish_ok(&job, found);
            }
            Err(payload) => {
                POOL.finish_panic(&job, payload);
            }
        }
    }
}

#[test]
#[should_panic(expected = "failed on order [1, 1]")]
fn failing_order_reports_its_panic_message() {
    every_order(async |choices: &[usize]| {
        let taken = vec![
            choices.first().copied().unwrap_or(0),
            choices.get(1).copied().unwrap_or(0),
        ];
        assert!(taken != [1, 1], "failed on order {taken:?}");
        Order {
            taken,
            options: vec![2, 2],
        }
    });
}
