// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cell::Cell;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::atomic::fence;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use arc_swap::ArcSwapOption;
use crossbeam_queue::SegQueue;
use crossbeam_utils::CachePadded;

#[cfg(not(feature = "test-util"))]
mod scope;
#[cfg(feature = "test-util")]
pub mod scope;
#[cfg(not(feature = "test-util"))]
mod task;
#[cfg(feature = "test-util")]
pub mod task;

pub(crate) use scope::Priority;
pub use scope::WithPriority;
pub use scope::carry_priority;
pub use scope::high_priority;
pub use scope::top_priority;
use task::Job;
pub(crate) use task::SyscallTask;
#[cfg(feature = "test-util")]
pub use task::jobs_run;
use task::new_task;

/// How long a pool thread with no work waits for some before it ends, counted from its first park
/// after its last job. A wake that finds no work starts the wait again.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Largest pool the override or a process default will hand out. A thread is only spawned when
/// there is queued work and no idle thread, so an absurd value costs nothing until a burst
/// arrives — and then costs that many threads at once. The ceiling is the tokio blocking pool's,
/// so neither can size the engine above the pool it replaces.
#[lore_macro::test_pub]
const MAX_POOL_THREADS: usize = 128;

/// The pool cap override, read once when the process-wide pool is created.
#[lore_macro::test_pub]
const POOL_THREADS_VAR: &str = "LORE_IO_POOL_THREADS";

/// Default syscall pool size: `min(2 × cores, 16)`.
///
/// Sized to absorb syscalls that block on slow media (cold cache, network filesystems) without
/// stalling async worker threads, while keeping this pool's claim on the process-wide thread budget
/// small enough to leave room for the populations it shares that budget with.
///
/// Doubling the cap buys 4–6% warm and 2–8% cold on Windows/NTFS, and nothing outside ±4% on
/// Linux/ext4. No cap wins every phase, so this is a position on a curve rather than an optimum;
/// `lore-io/BENCHMARKS.md` has the sweeps. What does cost is falling well below the workload's
/// concurrency: 8 threads measured 0.54× against 32 on 16,384 evicted files read at 64-way
/// concurrency, and 4 threads measured 0.65× on macOS/APFS cold reads offering 64 and 128. That
/// ratio is pool size against in-flight requests rather than against core count, so it is what a
/// machine small enough for `2 × cores` to reach those sizes runs into.
#[lore_macro::test_pub]
pub(crate) fn default_max_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(2, |count| count.get());
    std::cmp::min(2 * cores, 16)
}

/// Parses a [`POOL_THREADS_VAR`] value. Separate from reading the variable so the accepted range
/// and the error are testable without a process-global environment.
#[lore_macro::test_pub]
fn max_threads_from_value(value: &str) -> std::io::Result<usize> {
    let invalid = |detail: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, detail);
    let count: usize = value.trim().parse().map_err(|error| {
        invalid(format!(
            "unsupported {POOL_THREADS_VAR} \"{value}\": {error} \
             (expected a whole number of threads)"
        ))
    })?;
    if count == 0 {
        return Err(invalid(format!(
            "{POOL_THREADS_VAR} must be at least 1; a pool of 0 threads runs nothing"
        )));
    }
    if count > MAX_POOL_THREADS {
        return Err(invalid(format!(
            "{POOL_THREADS_VAR} of {count} exceeds the {MAX_POOL_THREADS}-thread ceiling"
        )));
    }
    Ok(count)
}

/// The pool size the process asks for in place of [`default_max_threads`].
static PROCESS_DEFAULT_MAX_THREADS: OnceLock<usize> = OnceLock::new();

/// Sets the pool size this process asks for in place of [`default_max_threads`], clamped to
/// between 1 and [`MAX_POOL_THREADS`]. [`POOL_THREADS_VAR`] and [`set_max_threads`] take
/// precedence. Must run before the pool is sized; returns false if a default was already set.
pub fn set_default_max_threads(count: usize) -> bool {
    PROCESS_DEFAULT_MAX_THREADS
        .set(count.clamp(1, MAX_POOL_THREADS))
        .is_ok()
}

/// The pool size the process asks for when [`POOL_THREADS_VAR`] names no usable count.
fn process_default_max_threads() -> usize {
    PROCESS_DEFAULT_MAX_THREADS
        .get()
        .copied()
        .unwrap_or_else(default_max_threads)
}

/// The pool size this crate asks for on its own: the process default ([`set_default_max_threads`],
/// else [`default_max_threads`]) unless [`POOL_THREADS_VAR`] names a usable count.
///
/// The variable is for measurement and rollback — sweeping the cap against a real workload is how
/// the formula gets checked, and BENCHMARKS.md reports that no single value wins every phase — so
/// an unusable one reports itself and yields to the process default rather than failing a host
/// application's first file read. It is a request rather than a final size: sizing the engine for
/// production stays with the `ThreadCounts` apportionment in `lore-base`, which reads this and
/// hands back the pool's share of the budget through [`set_max_threads`].
pub fn requested_max_threads() -> usize {
    match std::env::var(POOL_THREADS_VAR) {
        Ok(value) => max_threads_from_value(&value).unwrap_or_else(|error| {
            eprintln!("lore-io: {error}; using the default pool size instead");
            process_default_max_threads()
        }),
        Err(_) => process_default_max_threads(),
    }
}

/// The pool's share of the process thread budget, set before the pool is built.
static BUDGETED_MAX_THREADS: OnceLock<usize> = OnceLock::new();

/// Sets the pool's cap from the process thread budget, taking precedence over
/// [`requested_max_threads`].
///
/// `lore-base` calls this as it sizes the runtime, so a total thread limit binds this pool as it
/// binds the others rather than leaving the engine to grow outside it. Must run before the first
/// file operation, which is what builds the pool; returns false if a cap was already set.
pub fn set_max_threads(count: usize) -> bool {
    BUDGETED_MAX_THREADS.set(count.max(1)).is_ok()
}

/// Functions a pool thread runs around its waits for work. The pool holds no lock while they run,
/// so either may wait.
#[derive(Clone, Copy)]
pub struct IdleHooks {
    /// Runs as the thread finds no work and begins waiting for it.
    pub begin: fn(),
    /// Runs once the thread has work after a wait, before it runs the work. A thread taking work
    /// queued as it ends a job runs neither, and a thread can end after `begin` without `end`.
    pub end: fn(),
}

static IDLE_HOOKS: OnceLock<IdleHooks> = OnceLock::new();

/// Sets the functions the pool threads run around their waits for work. Applies to the threads
/// started after the call, so like [`set_max_threads`] it must run before the first file operation.
/// Returns false if hooks were already set.
pub fn set_idle_hooks(hooks: IdleHooks) -> bool {
    IDLE_HOOKS.set(hooks).is_ok()
}

/// The cap the process-wide pool is built with: its budgeted share when one has been set, else
/// what the crate asks for on its own.
#[lore_macro::test_pub]
fn configured_max_threads() -> usize {
    BUDGETED_MAX_THREADS
        .get()
        .copied()
        .unwrap_or_else(requested_max_threads)
}

/// The wait weight override, read once when the process-wide pool is created.
#[lore_macro::test_pub]
const WAIT_WEIGHT_VAR: &str = "LORE_IO_POOL_WAIT_WEIGHT";

/// The wait weight W of the rule between high and normal priority ([`takes_normal`]): a pool
/// thread takes the oldest normal-priority job only once it has waited more than W times as long
/// as the oldest high-priority job. A higher W lengthens the longest wait a normal-priority job
/// can have behind a high-priority backlog.
///
/// Chosen from measurements on Windows/NTFS with 16 threads, where W of 16, 24 and 32 did not
/// separate on wall time and the longest normal-priority wait grew with W, from 5.4 s at 16 to
/// 7.1 s at 32. [`WAIT_WEIGHT_VAR`] re-tunes it for another platform or filesystem.
#[lore_macro::test_pub]
const DEFAULT_WAIT_WEIGHT: u64 = 24;

/// The largest wait weight [`WAIT_WEIGHT_VAR`] accepts.
#[lore_macro::test_pub]
const MAX_WAIT_WEIGHT: u64 = 100;

/// Parses a [`WAIT_WEIGHT_VAR`] value. Separate from reading the variable so the accepted range
/// and the error are testable without a process-global environment.
#[lore_macro::test_pub]
fn wait_weight_from_value(value: &str) -> std::io::Result<u64> {
    let invalid = |detail: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, detail);
    let weight: u64 = value.trim().parse().map_err(|error| {
        invalid(format!(
            "unsupported {WAIT_WEIGHT_VAR} \"{value}\": {error} (expected a whole number)"
        ))
    })?;
    if weight == 0 {
        return Err(invalid(format!("{WAIT_WEIGHT_VAR} must be at least 1")));
    }
    if weight > MAX_WAIT_WEIGHT {
        return Err(invalid(format!(
            "{WAIT_WEIGHT_VAR} of {weight} exceeds the ceiling of {MAX_WAIT_WEIGHT}"
        )));
    }
    Ok(weight)
}

/// The wait weight the process-wide pool is built with: what [`WAIT_WEIGHT_VAR`] names, else
/// [`DEFAULT_WAIT_WEIGHT`], as [`wait_weight_or_default`] reads it.
fn configured_wait_weight() -> u64 {
    wait_weight_or_default(std::env::var(WAIT_WEIGHT_VAR).ok().as_deref())
}

/// The wait weight that `value`, the value of [`WAIT_WEIGHT_VAR`] where it is set, names, else
/// [`DEFAULT_WAIT_WEIGHT`]. An unusable value reports itself and yields to the default rather than
/// failing a host application's first file operation, as [`POOL_THREADS_VAR`] does.
#[lore_macro::test_pub]
fn wait_weight_or_default(value: Option<&str>) -> u64 {
    match value {
        Some(value) => wait_weight_from_value(value).unwrap_or_else(|error| {
            eprintln!("lore-io: {error}; using the default wait weight of {DEFAULT_WAIT_WEIGHT}");
            DEFAULT_WAIT_WEIGHT
        }),
        None => DEFAULT_WAIT_WEIGHT,
    }
}

/// Runs `call`, retrying for as long as the syscall reports it was interrupted by a signal.
///
/// `EINTR` says a signal handler ran before the call made progress. It carries no cancellation
/// intent — the process need not even be shutting down, and a handler installed with
/// `SA_RESTART`, which is what the signal handling above this crate uses, has the kernel restart
/// an interrupted call so that nothing surfaces here at all. Retrying is therefore what `std`'s
/// own wrappers do, and what the file paths this crate replaces did; propagating instead would
/// report a failure for an operation that had not failed. Only operations that document `EINTR`
/// and are idempotent under retry are wrapped.
///
/// Deliberate cancellation is a separate mechanism and never arrives here: dropping the future
/// abandons the result while the submitted job runs to completion, and the completion backends
/// report an aborted operation as its own status, interpreted where it arrives.
#[lore_macro::test_pub]
pub(crate) fn retry_on_interrupt<T>(
    mut call: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// A snapshot of the syscall pool's occupancy, its queues of every priority together.
///
/// Each field is an atomic the pool keeps, read on its own, so the fields of one snapshot need not
/// agree with each other.
///
/// The high-water marks are what the thread budget needs in order to be checked against reality:
/// a cap is only the right size if the workload actually reaches it, and a queue that runs deep
/// while threads sit idle means the cap is not the limit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoolStats {
    /// Jobs submitted and not yet started, at every priority.
    pub queued: usize,
    /// Jobs currently running on a pool thread. Work run on the submitting thread or on a thread
    /// of its own is not counted.
    pub executing: usize,
    /// Threads alive, idle ones included.
    pub threads: usize,
    /// Most threads alive at once since the pool was created.
    pub threads_high_water: usize,
    /// Deepest the queues have been, together, since the pool was created.
    pub queue_high_water: usize,
    /// The cap `threads` never exceeds.
    pub max_threads: usize,
    /// Threads of the cap lent out, which `threads` stays below the cap by once the idle threads
    /// past it have woken and ended.
    pub lent: usize,
    /// Jobs queued for a pool thread since the pool was created. Work run on the submitting
    /// thread, or on a thread of its own that started, never queues and is not counted.
    pub submitted: u64,
    /// Jobs a thread has taken from a queue since the pool was created.
    pub started: u64,
    /// Jobs queued with no thread idle and no room under the cap, less the threads lent, to start
    /// one.
    pub saturated: u64,
    /// Submissions whose new thread the operating system refused to start.
    pub spawn_refused: u64,
    /// Total time the `started` jobs spent queued, from submission until a thread took them.
    /// Dividing its increase by the increase in `started` gives the mean wait over an interval. A
    /// job's submission time is the time of a take, which lags the pool's latest take by up to
    /// 10 µs, or by the time a taker spends between its clock read and its compare-and-swap of the
    /// time, so a wait reads up to the time since the latest take, plus that lag, longer than it
    /// was. A job submitted while a thread was idle counts from the first take that weighs or takes
    /// from its queue, so its wait can read shorter than it was: behind a backlog of top-priority
    /// jobs, by up to the time the backlog takes.
    pub queue_wait: Duration,
}

thread_local! {
    /// Whether this thread runs the work it submits itself
    /// ([`run_file_operations_on_this_thread`]).
    static RUNS_OWN_WORK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the current thread is inside [`run_file_operations_on_this_thread`].
#[lore_macro::test_pub]
pub(crate) fn runs_file_operations_on_this_thread() -> bool {
    RUNS_OWN_WORK.get()
}

/// Runs `call` with every job this thread submits to a syscall pool within it run on this thread,
/// inside the submission, rather than on a pool thread, which saves the two thread hand-offs of
/// each job.
///
/// Only for a thread that meets all of these:
///
/// - It isn't an async runtime worker, which a job would block.
/// - It blocks until the operations it starts within `call` finish, as a thread inside `block_on`
///   does, so that running them delays nothing else.
/// - The work awaits its file operations one at a time. Joined ones run one after another, and a
///   timeout around one can't fire while it runs.
///
/// It applies to every pool and to all code `call` reaches on this thread, and to no other
/// thread. Work given a thread of its own still gets one
/// ([`crate::IoDriver::remove_dir_all_in_background`]), and the positional reads and writes of
/// the completion backends, which submit no job, are issued as they are without it.
pub fn run_file_operations_on_this_thread<T>(call: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            RUNS_OWN_WORK.set(self.0);
        }
    }
    let _restore = Restore(RUNS_OWN_WORK.replace(true));
    call()
}

/// Lends up to `wanted` threads of the cap of the process's syscall pool, the one every file
/// operation runs on, to work that runs them itself, as [`SyscallPool::lend`] does.
pub fn lend_threads(wanted: usize) -> Lent<'static> {
    SyscallPool::global().lend(wanted)
}

/// Threads of a [`SyscallPool`]'s cap that [`SyscallPool::lend`] lent, given back when dropped.
pub struct Lent<'a> {
    pool: &'a SyscallPool,
    count: usize,
}

impl Lent<'_> {
    /// How many threads were lent.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Takes over the threads `other` holds, which the same pool lent, so they are given back with
    /// these.
    pub fn absorb(&mut self, mut other: Lent<'_>) {
        debug_assert!(std::ptr::eq(self.pool, other.pool), "lent by another pool");
        self.count += std::mem::take(&mut other.count);
    }

    /// Gives `count` of the threads back before the rest, as when the work they were lent to
    /// could not start them, and starts a thread in each slot given back for a job that queued
    /// while they were lent and that no idle thread will take, so the queue drains at the full
    /// cap again rather than waiting for a later submission to start one.
    pub fn give_back(&mut self, count: usize) {
        let count = count.min(self.count);
        if count == 0 {
            return;
        }
        self.count -= count;
        self.pool.give_back_lent(count);
    }
}

impl Drop for Lent<'_> {
    /// Gives every thread still lent back, as [`Lent::give_back`] does.
    fn drop(&mut self) {
        self.give_back(self.count);
    }
}

/// The estimated waits of the oldest high- and normal-priority jobs, in nanoseconds
/// ([`Shared::waits`]).
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Waits {
    high: u64,
    normal: u64,
}

/// The wait rule: whether a pool thread takes the oldest normal-priority job rather than the
/// oldest high-priority one, with both queued. True once the normal one has waited more than
/// `weight` times as long as the high one.
///
/// Neither priority starves under a backlog of the other, as long as the backlog's submitters await
/// their jobs before they submit more, as file operations' callers do: the queue taken from then
/// holds at most one job per submitter, so the wait at its head stays bounded, while the wait of
/// the queue no thread takes from grows with the time that passes, and the ratio crosses `weight`
/// in a bounded time.
#[lore_macro::test_pub]
fn takes_normal(waits: Waits, weight: u64) -> bool {
    waits.normal > weight.saturating_mul(waits.high)
}

/// The resolution of [`Shared::clock`]: a take stores its time only when it is at least this much
/// later, so that the threads rarely write the word every submission reads. Far below any wait the
/// rule weighs, and below the time a syscall takes.
const CLOCK_STEP_NANOS: u64 = 10_000;

/// The value of [`Shared::clock`] once a thread has found the queues empty and announced itself
/// idle, until the next take. A job submitted meanwhile is stamped with it, and the first take
/// that weighs or takes from its queue gives it the queue's bound in its place
/// ([`Queue::oldest_submitted_at`]): such a job counts its wait from that take.
#[lore_macro::test_pub]
const FRESH: u64 = u64::MAX;

/// Shards of the counts every submission adds to, so that submitters add to different cache lines.
const COUNTER_SHARDS: usize = 16;

thread_local! {
    /// The counter shard this thread adds to, assigned on its first submission.
    static COUNTER_SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// The counter shard of the calling thread.
fn counter_shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let shard = COUNTER_SHARD.get();
    if shard != usize::MAX {
        return shard;
    }
    let shard = NEXT.fetch_add(1, Ordering::Relaxed) % COUNTER_SHARDS;
    COUNTER_SHARD.set(shard);
    shard
}

/// The priority a read takes outside every scope: an operation that only looks, such as reading,
/// checking a file, opening one to read, or listing a directory. A read is almost always what a
/// decision about a write waits on.
#[lore_macro::test_pub]
const READ_PRIORITY: Priority = Priority::High;

/// The priority a write takes outside every scope: an operation that changes something, such as
/// writing, creating, deleting, renaming, setting metadata, or flushing.
#[lore_macro::test_pub]
const WRITE_PRIORITY: Priority = Priority::Normal;

/// What a job's operation does to the file system, which gives it its default priority.
#[derive(Clone, Copy)]
enum Kind {
    /// Only looks, at [`READ_PRIORITY`].
    Read = 0,
    /// Changes something, at [`WRITE_PRIORITY`].
    Write = 1,
}

impl Kind {
    /// The priority a job of this kind takes outside every scope.
    fn default_priority(self) -> Priority {
        match self {
            Kind::Read => READ_PRIORITY,
            Kind::Write => WRITE_PRIORITY,
        }
    }
}

/// The jobs a thread has queued on any pool, by kind, each array indexed by [`Priority::index`]:
/// `reads[Priority::High.index()]` counts the reads queued at high priority. Jobs a thread ran
/// itself ([`run_file_operations_on_this_thread`]) queue at no priority.
#[cfg(feature = "test-util")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QueuedJobs {
    pub reads: [u64; 3],
    pub writes: [u64; 3],
}

#[cfg(feature = "test-util")]
impl QueuedJobs {
    /// The jobs queued since `earlier`, an earlier count of the same thread.
    pub fn since(self, earlier: QueuedJobs) -> QueuedJobs {
        QueuedJobs {
            reads: std::array::from_fn(|at| self.reads[at] - earlier.reads[at]),
            writes: std::array::from_fn(|at| self.writes[at] - earlier.writes[at]),
        }
    }
}

/// The jobs the calling thread has queued on any pool since its first call of this, a count only a
/// test build keeps, as [`jobs_run`] is. The first call on a thread starts the count and returns
/// zero counts, so a test calls it before the jobs it counts.
#[cfg(feature = "test-util")]
pub fn queued_on_this_thread() -> QueuedJobs {
    crate::thread_points::read(|points| QueuedJobs {
        reads: std::array::from_fn(|at| points.queued[Kind::Read as usize][at].get()),
        writes: std::array::from_fn(|at| points.queued[Kind::Write as usize][at].get()),
    })
}

/// A job in a queue, with when it was submitted, in nanoseconds since the pool's epoch, as the
/// pool's clock read then ([`Shared::clock`]).
#[lore_macro::test_pub]
struct Queued {
    job: Arc<dyn Job>,
    submitted_at: u64,
}

/// One priority's jobs, first in, first out, and the two times that bound the wait of its oldest
/// job, which a `SegQueue` cannot show ([`Self::oldest_submitted_at`]).
#[lore_macro::test_pub]
struct Queue {
    jobs: SegQueue<Queued>,
    /// The submission time of the job a thread took last. Stored, not read-modified-written, by
    /// every take.
    taken_at: CachePadded<AtomicU64>,
    /// The submission time of the last push that found the queue empty.
    since: CachePadded<AtomicU64>,
}

impl Queue {
    fn new() -> Queue {
        Queue {
            jobs: SegQueue::new(),
            taken_at: CachePadded::new(AtomicU64::new(0)),
            since: CachePadded::new(AtomicU64::new(0)),
        }
    }

    /// About the submission time of the oldest job queued, as `now`, the time of a take, reads
    /// it: the later of the job taken last and the last push into the queue empty, either of which
    /// the oldest job was pushed after, first in, first out. Earlier by at most one gap between
    /// submissions, or by the time another thread is between a take and its store. Later where two
    /// pushes both found the queue empty and the later-stamped one stored its stamp last, by the
    /// gap between their stamps. A
    /// push into the empty queue at [`FRESH`] counts from the first take that reads it, which
    /// stores its own time in its place with a compare-and-swap, and can then read later than
    /// that submission by the time an idle thread takes to wake.
    fn oldest_submitted_at(&self, now: u64) -> u64 {
        let since = match self.since.load(Ordering::Relaxed) {
            FRESH => {
                match self
                    .since
                    .compare_exchange(FRESH, now, Ordering::Relaxed, Ordering::Relaxed)
                {
                    Ok(_) => now,
                    Err(since) => since,
                }
            }
            since => since,
        };
        self.taken_at.load(Ordering::Relaxed).max(since)
    }

    /// [`Self::oldest_submitted_at`] as a read alone, which leaves a push into the empty queue at
    /// [`FRESH`] for a take to count from: [`FRESH`] itself, so a wait counted from it is zero.
    fn oldest_seen(&self) -> u64 {
        self.taken_at
            .load(Ordering::Relaxed)
            .max(self.since.load(Ordering::Relaxed))
    }

    /// Takes the oldest job at `now`, noting its submission time as the time taken last. A job
    /// submitted at [`FRESH`] takes the queue's bound instead ([`Self::oldest_submitted_at`]),
    /// as its submission time from then on, so that its wait, and that of the jobs behind it,
    /// counts from no later than the first take that weighed or emptied the queue.
    fn pop(&self, now: u64) -> Option<Queued> {
        let mut queued = self.jobs.pop()?;
        if queued.submitted_at == FRESH {
            queued.submitted_at = self.oldest_submitted_at(now);
        }
        self.taken_at.store(queued.submitted_at, Ordering::Relaxed);
        Some(queued)
    }
}

/// What one thread slot records. Only the thread holding the slot adds to the counters, with a load
/// and a store rather than a read-modify-write, and a reader sums the slots. The reader resets the
/// window peak, which the holder raises with a read-modify-write.
#[lore_macro::test_pub]
#[derive(Default)]
struct Slot {
    /// The thread holding the slot, which a submitter that claims its idle bit unparks.
    thread: ArcSwapOption<Thread>,
    started: AtomicU64,
    queue_wait_nanos: AtomicU64,
    /// The longest wait since the window was last taken.
    window_max_wait_nanos: AtomicU64,
}

/// Adds `by` to a counter only the calling thread adds to.
fn bump(counter: &AtomicU64, by: u64) {
    counter.store(counter.load(Ordering::Relaxed) + by, Ordering::Relaxed);
}

/// Raises `peak` to `value` where `value` is higher, and writes nothing where the peak read holds
/// `value` or more. A raise orders nothing, whether or not it writes: a caller that needs its
/// raise ordered issues a fence.
///
/// Built with LSE, `fetch_max` is one instruction that always completes.
#[cfg(all(target_arch = "aarch64", target_feature = "lse"))]
#[lore_macro::test_pub]
fn raise_peak(peak: &AtomicUsize, value: usize) {
    if value > peak.load(Ordering::Relaxed) {
        peak.fetch_max(value, Ordering::Relaxed);
    }
}

/// Raises `peak` to `value` where `value` is higher, and writes nothing where it isn't. A raise
/// orders nothing, whether or not it writes: a caller that needs its raise ordered issues a fence.
///
/// A compare-and-swap loop rather than `fetch_max`: on aarch64 without LSE as a target feature,
/// `fetch_max` is a load-exclusive and store-exclusive loop, which another processor's atomics on
/// the same cache line can keep failing for milliseconds, while outline atomics run a
/// compare-and-swap as one LSE instruction on a processor that has it. On x86-64 `fetch_max` is
/// also a compare-and-swap loop, one that always writes.
#[cfg(not(all(target_arch = "aarch64", target_feature = "lse")))]
#[lore_macro::test_pub]
fn raise_peak(peak: &AtomicUsize, value: usize) {
    let mut current = peak.load(Ordering::Relaxed);
    while value > current {
        match peak.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(now) => current = now,
        }
    }
}

impl Slot {
    /// Counts a job its thread took after `waited` nanoseconds queued.
    fn count_start(&self, waited: u64) {
        bump(&self.started, 1);
        bump(&self.queue_wait_nanos, waited);
        if waited > self.window_max_wait_nanos.load(Ordering::Relaxed) {
            self.window_max_wait_nanos
                .fetch_max(waited, Ordering::Relaxed);
        }
    }
}

/// The running count is the low half of [`Shared::threads`] and the lent count the high half.
const LENT_ONE: u64 = 1 << 32;

/// The running and lent counts of a [`Shared::threads`] word.
fn split_threads(word: u64) -> (usize, usize) {
    ((word & (LENT_ONE - 1)) as usize, (word >> 32) as usize)
}

/// Why a thread left [`serve`].
enum Ended {
    /// It ended a surplus left by lending, and gave its reservation back and its count in
    /// `alive` doing so.
    Surplus,
    /// It waited its keep-alive out with the queues empty, and still holds its reservation.
    Idle,
}

/// The state a [`SyscallPool`] and its threads share.
#[lore_macro::test_pub]
struct Shared {
    /// The queues, indexed by [`Priority::index`].
    queues: [Queue; 3],
    /// The time of a take, which a submission stamps its job with rather than reading the clock;
    /// [`FRESH`] while a thread may be idle. It lags the latest take by up to
    /// [`CLOCK_STEP_NANOS`], or by the time a taker spends between its clock read and its
    /// compare-and-swap ([`Self::note_take_time`]).
    clock: CachePadded<AtomicU64>,
    /// Threads running or reserved for spawning, and threads of the cap lent, packed so that one
    /// compare-and-swap decides a start, a lend or a give-back against both.
    threads: CachePadded<AtomicU64>,
    /// One bit per slot whose thread is idle: announced, and parked or about to park.
    idle: Box<[CachePadded<AtomicU64>]>,
    /// One bit per slot a thread holds.
    held: Box<[AtomicU64]>,
    slots: Box<[CachePadded<Slot>]>,
    alive: AtomicUsize,
    threads_high_water: AtomicUsize,
    window_threads_high_water: AtomicUsize,
    queue_high_water: AtomicUsize,
    window_queue_high_water: AtomicUsize,
    submitted: [CachePadded<AtomicU64>; COUNTER_SHARDS],
    saturated: [CachePadded<AtomicU64>; COUNTER_SHARDS],
    spawn_refused: AtomicU64,
    /// Jobs run by a submitter recovering from a refused thread, which holds no slot.
    started_elsewhere: AtomicU64,
    queue_wait_elsewhere_nanos: AtomicU64,
    window_max_wait_elsewhere_nanos: AtomicU64,
    max_threads: usize,
    wait_weight: u64,
    /// How long a thread with no work waits before it ends.
    keep_alive: Duration,
    epoch: Instant,
}

impl Shared {
    /// Nanoseconds since the pool's epoch, read from the clock: once by each take, and once more by
    /// a thread's first park after a job or after a wake that found no work.
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    /// Advances [`Self::clock`] to `now`, the time of a take. The compare-and-swap leaves the
    /// clock as it is where another take advanced it, or an idle thread marked it [`FRESH`], since
    /// the load: so the clock never moves back, and keeps a [`FRESH`] stored meanwhile.
    fn note_take_time(&self, now: u64) {
        let clock = self.clock.load(Ordering::Relaxed);
        if clock == FRESH || now >= clock + CLOCK_STEP_NANOS {
            let _ = self
                .clock
                .compare_exchange(clock, now, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    /// The queue of `priority`.
    fn queue(&self, priority: Priority) -> &Queue {
        &self.queues[priority.index()]
    }

    /// Jobs queued at every priority.
    #[lore_macro::test_pub]
    fn queued(&self) -> usize {
        self.queues.iter().map(|queue| queue.jobs.len()).sum()
    }

    /// Whether every queue is empty.
    fn queues_empty(&self) -> bool {
        self.queues.iter().all(|queue| queue.jobs.is_empty())
    }

    /// The estimated waits at `now` of the oldest high- and normal-priority jobs, each counted
    /// from its queue's [`Queue::oldest_submitted_at`], whose doc gives how far that can read
    /// earlier or later than the job's submission.
    #[lore_macro::test_pub]
    fn waits(&self, now: u64) -> Waits {
        Waits {
            high: now.saturating_sub(self.queue(Priority::High).oldest_submitted_at(now)),
            normal: now.saturating_sub(self.queue(Priority::Normal).oldest_submitted_at(now)),
        }
    }

    /// Takes a job as [`Self::take_at`] does, at the time read from the clock, which it notes as
    /// the pool's clock for the submissions that follow. A take reads the clock once, and one that
    /// finds every queue empty reads it not at all; a thread's first park after a job reads it
    /// once more ([`serve`]).
    #[lore_macro::test_pub]
    fn take(&self) -> Option<(Queued, u64)> {
        if self.queues_empty() {
            return None;
        }
        let now = self.now();
        let taken = self.take_at(now);
        if taken.is_some() {
            self.note_take_time(now);
        }
        taken
    }

    /// Takes the oldest top-priority job, else the oldest high- or normal-priority one: of the
    /// queue holding jobs where only one does, and of the one [`takes_normal`] picks at `now`
    /// where both do, else of the other. Returns it with `now`. The queues are checked with loads
    /// first, as a pop of an empty `SegQueue` issues a full fence.
    ///
    /// It returns nothing only when every queue read empty, or every job it found was taken by
    /// another thread first, so a thread that announced itself idle before taking strands no job:
    /// a pop that fails as another thread takes the last job falls back to the other queue.
    #[lore_macro::test_pub]
    fn take_at(&self, now: u64) -> Option<(Queued, u64)> {
        let top = self.queue(Priority::Top);
        if !top.jobs.is_empty()
            && let Some(queued) = top.pop(now)
        {
            return Some((queued, now));
        }
        let high = self.queue(Priority::High);
        let normal = self.queue(Priority::Normal);
        let (first, second) = match (high.jobs.is_empty(), normal.jobs.is_empty()) {
            (true, true) => return None,
            (true, false) => (normal, high),
            (false, false) if takes_normal(self.waits(now), self.wait_weight) => (normal, high),
            (false, _) => (high, normal),
        };
        first
            .pop(now)
            .or_else(|| second.pop(now))
            .map(|queued| (queued, now))
    }

    /// Puts `job` in the queue of `priority`, then wakes an idle thread, or starts one under the
    /// cap, or counts the pool saturated.
    #[lore_macro::test_pub]
    fn enqueue(self: &Arc<Self>, priority: Priority, job: Arc<dyn Job>) {
        let submitted_at = self.clock.load(Ordering::Relaxed);
        let queue = self.queue(priority);
        if queue.jobs.is_empty() {
            queue.since.store(submitted_at, Ordering::Relaxed);
        }
        queue.jobs.push(Queued { job, submitted_at });
        self.submitted[counter_shard()].fetch_add(1, Ordering::Relaxed);
        // Orders the push before the idle mask is read, against the fence a thread issues between
        // announcing itself idle and checking the queues: one of the two sees the other.
        fence(Ordering::SeqCst);
        if self.wake_one() {
            return;
        }
        self.note_depth(self.queued());
        if self.reserve_thread() {
            if spawn_worker_thread(Arc::clone(self)).is_err() {
                self.run_without_worker();
            }
        } else {
            self.saturated[counter_shard()].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Raises the depth peaks to `depth`, the depth after a push that woke no idle thread. A push
    /// that wakes one finds the queues about as short as an idle thread left them, and reads no
    /// depth, so the peaks are those of the pushes that queued behind busy threads.
    fn note_depth(&self, depth: usize) {
        raise_peak(&self.queue_high_water, depth);
        raise_peak(&self.window_queue_high_water, depth);
    }

    /// Reserves a thread under the cap less what is lent.
    fn reserve_thread(&self) -> bool {
        let mut word = self.threads.load(Ordering::Acquire);
        loop {
            let (running, lent) = split_threads(word);
            if running + lent >= self.max_threads {
                return false;
            }
            match self.threads.compare_exchange_weak(
                word,
                word + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => word = current,
            }
        }
    }

    /// Clears one idle bit and unparks its thread. False when no thread is idle.
    #[lore_macro::test_pub]
    fn wake_one(&self) -> bool {
        for (word_index, word) in self.idle.iter().enumerate() {
            let mut bits = word.load(Ordering::SeqCst);
            while bits != 0 {
                let bit = bits.isolate_lowest_one();
                match word.compare_exchange_weak(
                    bits,
                    bits & !bit,
                    Ordering::AcqRel,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => {
                        self.unpark(word_index * 64 + bit.trailing_zeros() as usize);
                        return true;
                    }
                    Err(current) => bits = current,
                }
            }
        }
        false
    }

    /// Clears every idle bit and unparks those threads, so each checks the cap again.
    fn wake_all(&self) {
        for (word_index, word) in self.idle.iter().enumerate() {
            let mut bits = word.swap(0, Ordering::AcqRel);
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                self.unpark(word_index * 64 + bit);
            }
        }
    }

    /// Unparks the thread holding `slot`. A thread that has moved on finds the token on its next
    /// park, which only makes that park return early.
    fn unpark(&self, slot: usize) {
        if let Some(thread) = self.slots[slot].thread.load().as_deref() {
            thread.unpark();
        }
    }

    /// Threads whose idle bit is set.
    fn idle_count(&self) -> usize {
        self.idle
            .iter()
            .map(|word| word.load(Ordering::Relaxed).count_ones() as usize)
            .sum()
    }

    /// Announces the thread of `slot` idle, and marks the pool's clock [`FRESH`] for the jobs
    /// submitted until the next take. The fence orders the announcement before the queues are
    /// checked again, against the fence of [`Self::enqueue`].
    #[lore_macro::test_pub]
    fn announce_idle(&self, slot: usize) {
        self.clock.store(FRESH, Ordering::Relaxed);
        self.idle[slot / 64].fetch_or(1 << (slot % 64), Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Clears the idle bit of `slot`. False when a submitter cleared it first, which then unparks
    /// the thread.
    fn withdraw_idle(&self, slot: usize) -> bool {
        let bit = 1 << (slot % 64);
        self.idle[slot / 64].fetch_and(!bit, Ordering::AcqRel) & bit != 0
    }

    /// Whether the idle bit of `slot` is set.
    #[lore_macro::test_pub]
    fn is_idle(&self, slot: usize) -> bool {
        self.idle[slot / 64].load(Ordering::Acquire) & (1 << (slot % 64)) != 0
    }

    /// Withdraws the idle bit of `slot` for a thread that found work after announcing itself.
    /// Where a submitter claimed the bit meanwhile, that submitter woke no other thread for its
    /// job, so this wakes one for any work still queued.
    #[lore_macro::test_pub]
    fn withdraw_idle_for_work(&self, slot: usize) {
        if !self.withdraw_idle(slot) && !self.queues_empty() {
            self.wake_one();
        }
    }

    /// Parks the thread of `slot` until a submitter claims its idle bit, or until its keep-alive
    /// has passed since `idle_since`, when it withdraws the bit itself. True when it was claimed.
    /// `idle_since` is the time the thread first parked after its last job or its last claim: an
    /// unset one is set from the clock, and a claim unsets it, so the keep-alive counts again from
    /// the next park where the claim left no work. The thread reads the clock otherwise only when
    /// a park returns with its bit still set, at the keep-alive or early, so a job that wakes it
    /// costs no clock read here.
    #[lore_macro::test_pub]
    fn park_until_claimed(&self, slot: usize, idle_since: &mut Option<u64>) -> bool {
        let since = *idle_since.get_or_insert_with(|| self.now());
        let mut timeout = self.keep_alive;
        loop {
            std::thread::park_timeout(timeout);
            if self.is_idle(slot) {
                let idle = Duration::from_nanos(self.now().saturating_sub(since));
                if idle < self.keep_alive {
                    timeout = self.keep_alive - idle;
                    continue;
                }
                if self.withdraw_idle(slot) {
                    return false;
                }
            }
            *idle_since = None;
            return true;
        }
    }

    /// Gives back the reservation of a thread past the cap less what is lent, and its count in
    /// `alive` before it, so that a thread started in the reservation never counts beside it. True
    /// when this thread is the surplus and must end. A surplus thread can have parked idle after
    /// the lend woke the idle threads, and been woken by a submitter that then woke no other, so
    /// one that leaves with jobs queued wakes another idle thread.
    #[lore_macro::test_pub]
    fn leave_if_surplus(&self) -> bool {
        let mut word = self.threads.load(Ordering::Acquire);
        let (running, lent) = split_threads(word);
        if running + lent <= self.max_threads {
            return false;
        }
        self.alive.fetch_sub(1, Ordering::Relaxed);
        loop {
            let (running, lent) = split_threads(word);
            if running + lent <= self.max_threads {
                self.alive.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            match self.threads.compare_exchange_weak(
                word,
                word - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if !self.queues_empty() {
                        self.wake_one();
                    }
                    return true;
                }
                Err(current) => word = current,
            }
        }
    }

    /// Gives back the reservation of a thread ending at its keep-alive, and its count in `alive`,
    /// then checks the queues again. True where it found a job queued meanwhile and reserved the
    /// thread again, under the cap, which then serves on. A submitter that pushed meanwhile either
    /// saw the reservation given back and started a thread, or saw the pool at its cap, and then
    /// this check sees the job: the fence orders the give-back before the check, against the fence
    /// of [`Self::enqueue`].
    #[lore_macro::test_pub]
    fn give_back_idle_reservation(&self) -> bool {
        self.alive.fetch_sub(1, Ordering::Relaxed);
        self.threads.fetch_sub(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if self.queues_empty() || !self.reserve_thread() {
            return false;
        }
        self.thread_started();
        true
    }

    /// Takes a free slot. There are twice as many slots as the cap. A thread ending at its
    /// keep-alive frees its slot before it gives its reservation back, and one ending as surplus
    /// after, so a thread can find every slot held only while more than the cap's worth of surplus
    /// threads are between those two steps. It yields and looks again until one frees its slot.
    fn claim_slot(&self) -> usize {
        loop {
            for (word_index, word) in self.held.iter().enumerate() {
                let mut bits = word.load(Ordering::Relaxed);
                loop {
                    let free = !bits;
                    if free == 0 {
                        break;
                    }
                    let slot = word_index * 64 + free.trailing_zeros() as usize;
                    if slot >= self.slots.len() {
                        break;
                    }
                    let bit = 1 << (slot % 64);
                    match word.compare_exchange_weak(
                        bits,
                        bits | bit,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => return slot,
                        Err(current) => bits = current,
                    }
                }
            }
            std::thread::yield_now();
        }
    }

    /// Frees `slot` for the next thread to start.
    fn release_slot(&self, slot: usize) {
        self.held[slot / 64].fetch_and(!(1 << (slot % 64)), Ordering::Release);
    }

    /// Counts a thread once it is running, and raises the thread peaks to match. The fence orders
    /// the count before the window's peak is read, against the take of
    /// [`SyscallPool::take_threads_high_water`]: a take that resets the peak after that read reads
    /// the count.
    #[lore_macro::test_pub]
    fn thread_started(&self) {
        let alive = self.alive.fetch_add(1, Ordering::Relaxed) + 1;
        raise_peak(&self.threads_high_water, alive);
        fence(Ordering::SeqCst);
        raise_peak(&self.window_threads_high_water, alive);
    }

    /// Recovers from the operating system refusing a thread whose reservation the caller holds.
    ///
    /// The reservation is given back first, so a later submission tries the spawn again rather
    /// than believing the pool is at capacity: leaving it reserved is what would let repeated
    /// refusals saturate the pool with threads that do not exist, after which nothing runs and
    /// every task waits forever.
    ///
    /// With no thread left running, a queued job has nobody to run it, so this thread takes one
    /// as a pool thread would and runs it. Blocking the caller is the point: the alternative is a
    /// task that never completes. The caller's own job is drained by whichever submission comes
    /// next, the same submission that retries the spawn. While any thread still runs, the queues
    /// are left to it.
    #[lore_macro::test_pub]
    fn run_without_worker(&self) {
        let previous = self.threads.fetch_sub(1, Ordering::AcqRel);
        self.spawn_refused.fetch_add(1, Ordering::Relaxed);
        if split_threads(previous).0 != 1 {
            return;
        }
        if let Some((queued, now)) = self.take() {
            let waited = now.saturating_sub(queued.submitted_at);
            self.started_elsewhere.fetch_add(1, Ordering::Relaxed);
            self.queue_wait_elsewhere_nanos
                .fetch_add(waited, Ordering::Relaxed);
            self.window_max_wait_elsewhere_nanos
                .fetch_max(waited, Ordering::Relaxed);
            // SAFETY: the job left its queue here, so nothing else runs it.
            unsafe { queued.job.run() };
        }
    }

    /// Jobs taken from the queues since the pool was created.
    fn started(&self) -> u64 {
        self.slots
            .iter()
            .map(|slot| slot.started.load(Ordering::Relaxed))
            .sum::<u64>()
            + self.started_elsewhere.load(Ordering::Relaxed)
    }
}

/// Starts a thread of `shared`, reporting refusal rather than panicking: a host that has already
/// exhausted its thread budget is exactly the environment this pool is sized for, and the caller
/// has a reservation to give back.
fn spawn_worker_thread(shared: Arc<Shared>) -> std::io::Result<()> {
    static THREAD_ID: AtomicUsize = AtomicUsize::new(0);
    let id = THREAD_ID.fetch_add(1, Ordering::Relaxed);
    std::thread::Builder::new()
        .name(format!("lore-io-{id}"))
        .spawn(move || worker_thread(&shared))
        .map(|_| ())
}

/// A pool thread: serves the queues from a slot until it ends, as the surplus of lending or at its
/// keep-alive. After a keep-alive it serves on where a job was queued as it gave its reservation
/// back ([`Shared::give_back_idle_reservation`]).
fn worker_thread(shared: &Shared) {
    shared.thread_started();
    let current = Arc::new(std::thread::current());
    let mut waited = false;
    loop {
        let slot = shared.claim_slot();
        shared.slots[slot].thread.store(Some(Arc::clone(&current)));
        let ended = serve(shared, slot, &mut waited);
        shared.slots[slot].thread.store(None);
        shared.release_slot(slot);
        match ended {
            Ended::Surplus => return,
            Ended::Idle => {
                if !shared.give_back_idle_reservation() {
                    return;
                }
            }
        }
    }
}

/// Runs jobs from the queues on the thread of `slot` until it ends. A thread with no work announces
/// itself idle, runs the begin hook once since its last job, checks the queues again and parks.
/// The first park after a job, or after a wake that found no work, reads the clock, and the
/// keep-alive counts from that time.
/// `waited` says whether the thread ran the begin hook since its last job, across calls.
fn serve(shared: &Shared, slot: usize, waited: &mut bool) -> Ended {
    let hooks = IDLE_HOOKS.get();
    let mut idle_since = None;
    loop {
        if shared.leave_if_surplus() {
            return Ended::Surplus;
        }
        if let Some((queued, now)) = shared.take() {
            if let Some(hooks) = hooks.filter(|_| *waited) {
                (hooks.end)();
            }
            idle_since = None;
            run_taken(shared, slot, queued, now);
            *waited = false;
            continue;
        }
        shared.announce_idle(slot);
        if let Some(hooks) = hooks.filter(|_| !*waited) {
            *waited = true;
            (hooks.begin)();
        }
        if let Some((queued, now)) = shared.take() {
            shared.withdraw_idle_for_work(slot);
            if let Some(hooks) = hooks.filter(|_| *waited) {
                (hooks.end)();
            }
            idle_since = None;
            run_taken(shared, slot, queued, now);
            *waited = false;
            continue;
        }
        if !shared.park_until_claimed(slot, &mut idle_since) && shared.queues_empty() {
            return Ended::Idle;
        }
    }
}

/// Counts a job taken at `now` on the thread of `slot`, and runs it.
fn run_taken(shared: &Shared, slot: usize, queued: Queued, now: u64) {
    shared.slots[slot].count_start(now.saturating_sub(queued.submitted_at));
    // SAFETY: the job left its queue on this thread, so nothing else runs it.
    unsafe { queued.job.run() };
}

/// Bounded pool of threads dedicated to running blocking syscalls, with a queue for each
/// [`Priority`].
///
/// Threads are spawned on demand up to the configured maximum and exit once a keep-alive period
/// has passed with no work, counted from their first park after their last job or after a wake
/// that found none.
/// Submitted work completes through a runtime-independent future. A thread takes a top-priority
/// job first, and between high and normal priority as [`takes_normal`] decides with the pool's
/// wait weight. No job takes a lock: the queues take none, though a take waits for a push that
/// has claimed a slot until that push writes it, and a push waits until another push installs the
/// queue's next block, each for as long as the pushing thread is descheduled. A thread with no
/// work parks after setting its bit in an idle mask, and a submitter claims a bit and unparks its
/// thread.
#[lore_macro::test_pub]
pub(crate) struct SyscallPool {
    shared: Arc<Shared>,
}

impl SyscallPool {
    /// A pool of `max_threads` threads with the [`DEFAULT_WAIT_WEIGHT`], for the tests and the
    /// benchmarks, which build pools of their own.
    #[cfg(feature = "test-util")]
    pub fn new(max_threads: usize) -> SyscallPool {
        SyscallPool::with_wait_weight(max_threads, DEFAULT_WAIT_WEIGHT)
    }

    /// A pool of `max_threads` threads whose wait rule weighs with `wait_weight`.
    #[lore_macro::test_pub]
    pub(crate) fn with_wait_weight(max_threads: usize, wait_weight: u64) -> SyscallPool {
        SyscallPool::build(max_threads, wait_weight, KEEP_ALIVE)
    }

    /// A pool of `max_threads` threads with the [`DEFAULT_WAIT_WEIGHT`], whose threads end after
    /// `keep_alive` without work, for the tests of the keep-alive.
    #[cfg(feature = "test-util")]
    pub fn with_keep_alive(max_threads: usize, keep_alive: Duration) -> SyscallPool {
        SyscallPool::build(max_threads, DEFAULT_WAIT_WEIGHT, keep_alive)
    }

    /// A pool of `max_threads` threads weighing with `wait_weight`, whose threads end after
    /// `keep_alive` without work.
    fn build(max_threads: usize, wait_weight: u64, keep_alive: Duration) -> SyscallPool {
        let slot_count = 2 * max_threads;
        let words = slot_count.div_ceil(64);
        SyscallPool {
            shared: Arc::new(Shared {
                queues: Priority::ALL.map(|_| Queue::new()),
                clock: CachePadded::new(AtomicU64::new(FRESH)),
                threads: CachePadded::new(AtomicU64::new(0)),
                idle: (0..words)
                    .map(|_| CachePadded::new(AtomicU64::new(0)))
                    .collect(),
                held: (0..words).map(|_| AtomicU64::new(0)).collect(),
                slots: (0..slot_count).map(|_| CachePadded::default()).collect(),
                alive: AtomicUsize::new(0),
                threads_high_water: AtomicUsize::new(0),
                window_threads_high_water: AtomicUsize::new(0),
                queue_high_water: AtomicUsize::new(0),
                window_queue_high_water: AtomicUsize::new(0),
                submitted: std::array::from_fn(|_| CachePadded::new(AtomicU64::new(0))),
                saturated: std::array::from_fn(|_| CachePadded::new(AtomicU64::new(0))),
                spawn_refused: AtomicU64::new(0),
                started_elsewhere: AtomicU64::new(0),
                queue_wait_elsewhere_nanos: AtomicU64::new(0),
                window_max_wait_elsewhere_nanos: AtomicU64::new(0),
                max_threads,
                wait_weight,
                keep_alive,
                epoch: Instant::now(),
            }),
        }
    }

    /// The process-wide pool, built on the first call with the cap [`configured_max_threads`]
    /// gives and the wait weight [`configured_wait_weight`] gives.
    pub(crate) fn global() -> &'static SyscallPool {
        static GLOBAL: OnceLock<SyscallPool> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            SyscallPool::with_wait_weight(configured_max_threads(), configured_wait_weight())
        })
    }

    /// Queues `work`, a read ([`READ_PRIORITY`]), as [`Self::submit_at_least`] does.
    #[lore_macro::test_pub]
    pub(crate) fn submit_read<T, F>(&self, work: F) -> SyscallTask<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.submit_at_least(Kind::Read, work)
    }

    /// Queues `work`, a write ([`WRITE_PRIORITY`]), as [`Self::submit_at_least`] does.
    #[lore_macro::test_pub]
    pub(crate) fn submit_write<T, F>(&self, work: F) -> SyscallTask<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.submit_at_least(Kind::Write, work)
    }

    /// Queues `work`, of `kind`, at the higher of its kind's default priority and the priority of
    /// the scope the calling thread is polling ([`scope::current_priority`]), or runs it before
    /// returning on a thread inside [`run_file_operations_on_this_thread`]. Either way the task
    /// answers with its result, and resumes a panic of the work on its awaiter.
    fn submit_at_least<T, F>(&self, kind: Kind, work: F) -> SyscallTask<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (job, task) = new_task(work);
        if runs_file_operations_on_this_thread() {
            // SAFETY: the job was never queued, so this is its only run.
            unsafe { job.run() };
            return task;
        }
        self.enqueue(kind, job);
        task
    }

    /// Queues `job`, of `kind`, at the higher of its kind's default priority and the calling
    /// thread's scope.
    fn enqueue(&self, kind: Kind, job: Arc<dyn Job>) {
        let priority = kind.default_priority().max(scope::current_priority());
        #[cfg(feature = "test-util")]
        crate::thread_points::count(|points| {
            let count = &points.queued[kind as usize][priority.index()];
            count.set(count.get() + 1);
        });
        self.shared.enqueue(priority, job);
    }

    /// Runs `work` on a thread of its own, outside the pool and its cap, for work that holds its
    /// thread for minutes and would hold a pool thread from every other file operation as long.
    /// The thread is named `name` and ends with the work. It counts against no pool cap: each call
    /// adds a thread for as long as its work runs. Where the system refuses the thread, the work
    /// goes to the pool as a write, as [`Self::submit_write`] queues it.
    #[lore_macro::test_pub]
    pub(crate) fn run_on_own_thread<T, F>(&self, name: &str, work: F) -> SyscallTask<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (job, task) = new_task(work);
        let runner = Arc::clone(&job);
        // SAFETY: a refused spawn drops the closure without running it, and only then is the job
        // queued, so it runs once.
        if std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || unsafe { runner.run() })
            .is_err()
        {
            self.enqueue(Kind::Write, job);
        }
        task
    }

    /// Lends up to `wanted` threads of the pool's cap to work that runs them itself, for as long
    /// as the [`Lent`] is held. The pool lends at most half its cap in all, and no thread busy with
    /// work; its idle threads past the cap end as they wake. So, once those have ended, the threads
    /// it runs and the threads lent stay within its cap, and at least half the cap stays for every
    /// other file operation. May lend none. The busy count is read from the idle bits and the
    /// reservation word one after the other, not as one snapshot.
    #[lore_macro::test_pub]
    pub(crate) fn lend(&self, wanted: usize) -> Lent<'_> {
        let shared = &self.shared;
        let idle = shared.idle_count();
        let mut word = shared.threads.load(Ordering::Acquire);
        let count = loop {
            let (running, lent) = split_threads(word);
            let busy = running.saturating_sub(idle);
            let lendable = (shared.max_threads / 2)
                .saturating_sub(lent)
                .min(shared.max_threads.saturating_sub(busy + lent));
            let count = wanted.min(lendable);
            if count == 0 {
                break 0;
            }
            match shared.threads.compare_exchange_weak(
                word,
                word + count as u64 * LENT_ONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break count,
                Err(current) => word = current,
            }
        };
        if count > 0 {
            shared.wake_all();
        }
        Lent { pool: self, count }
    }

    /// Gives `count` lent threads back, and starts a thread for each job queued that no idle
    /// thread will take, within the room given back, as [`Lent::give_back`] describes.
    ///
    /// The lent count falls before the queues are read, against a submitter that pushes before it
    /// reads the reservation word: either the submitter sees the room and starts a thread, or the
    /// read here sees its job. The threads to start are counted once, before the first starts,
    /// since a thread started here takes a job at once and leaves the queues shorter.
    #[lore_macro::test_pub]
    fn give_back_lent(&self, count: usize) {
        let shared = &self.shared;
        shared
            .threads
            .fetch_sub(count as u64 * LENT_ONE, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let wanted = shared.queued().saturating_sub(shared.idle_count());
        for _ in 0..wanted {
            if !shared.reserve_thread() {
                return;
            }
            if spawn_worker_thread(Arc::clone(shared)).is_err() {
                shared.run_without_worker();
                return;
            }
        }
    }

    /// A snapshot of the pool's occupancy, from counters read one after the other rather than
    /// under one lock, so the fields need not agree with each other.
    #[lore_macro::test_pub]
    pub(crate) fn stats(&self) -> PoolStats {
        let shared = &self.shared;
        let alive = shared.alive.load(Ordering::Relaxed);
        let queue_wait = shared
            .slots
            .iter()
            .map(|slot| slot.queue_wait_nanos.load(Ordering::Relaxed))
            .sum::<u64>()
            + shared.queue_wait_elsewhere_nanos.load(Ordering::Relaxed);
        let sum = |shards: &[CachePadded<AtomicU64>; COUNTER_SHARDS]| {
            shards
                .iter()
                .map(|shard| shard.load(Ordering::Relaxed))
                .sum()
        };
        PoolStats {
            queued: shared.queued(),
            executing: alive.saturating_sub(shared.idle_count()),
            threads: alive,
            threads_high_water: shared.threads_high_water.load(Ordering::Relaxed),
            queue_high_water: shared.queue_high_water.load(Ordering::Relaxed),
            max_threads: shared.max_threads,
            lent: split_threads(shared.threads.load(Ordering::Relaxed)).1,
            submitted: sum(&shared.submitted),
            started: shared.started(),
            saturated: sum(&shared.saturated),
            spawn_refused: shared.spawn_refused.load(Ordering::Relaxed),
            queue_wait: Duration::from_nanos(queue_wait),
        }
    }

    /// The deepest the queues have been, together, since the previous call, or since the pool was
    /// created. The next peak starts from the current depth, so a burst spanning two calls is
    /// reported by both. The peak is reset before the depth is read, so a push as it is taken
    /// counts in the next peak: through that read, or through the push's own raise, which the
    /// fence of [`Shared::enqueue`] orders after the push.
    #[lore_macro::test_pub]
    pub(crate) fn take_queue_high_water(&self) -> usize {
        let shared = &self.shared;
        let peak = shared.window_queue_high_water.swap(0, Ordering::SeqCst);
        raise_peak(&shared.window_queue_high_water, shared.queued());
        peak
    }

    /// The most threads alive at once since the previous call, or since the pool was created.
    /// The next peak starts from the threads alive now. The peak is reset before the threads
    /// alive are read, so a thread that starts as it is taken counts in the next peak: through
    /// that read, or through the start's own raise, which the fence of [`Shared::thread_started`]
    /// orders after the start's count.
    #[lore_macro::test_pub]
    pub(crate) fn take_threads_high_water(&self) -> usize {
        let shared = &self.shared;
        let peak = shared.window_threads_high_water.swap(0, Ordering::SeqCst);
        raise_peak(
            &shared.window_threads_high_water,
            shared.alive.load(Ordering::SeqCst),
        );
        peak
    }

    /// The longest any job has waited queued since the previous call, or since the pool was
    /// created. A job still queued counts with its wait so far, bounded from above per queue
    /// ([`Queue::oldest_submitted_at`]), so a pool whose threads are all blocked reports its
    /// oldest job's wait rather than nothing.
    #[lore_macro::test_pub]
    pub(crate) fn take_max_queue_wait(&self) -> Duration {
        let shared = &self.shared;
        let taken = shared
            .slots
            .iter()
            .map(|slot| slot.window_max_wait_nanos.swap(0, Ordering::Relaxed))
            .fold(
                shared
                    .window_max_wait_elsewhere_nanos
                    .swap(0, Ordering::Relaxed),
                u64::max,
            );
        let now = shared.now();
        let queued = shared
            .queues
            .iter()
            .filter(|queue| !queue.jobs.is_empty())
            .map(|queue| now.saturating_sub(queue.oldest_seen()))
            .max()
            .unwrap_or(0);
        Duration::from_nanos(taken.max(queued))
    }
}
