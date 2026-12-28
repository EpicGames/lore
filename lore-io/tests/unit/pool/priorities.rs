// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The pool's priority queues, its wait rule, and the scopes that set a job's priority.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use lore_io::pool::scope::Priority;
use lore_io::pool::scope::current_priority;
use lore_io::pool::task::Job;
use lore_io::pool::task::SyscallTask;
use lore_io::pool::task::new_task;
use lore_io::pool::*;
use parking_lot::Mutex;

use super::occupy_the_only_thread;
use super::push;
use super::queued_job_at;

/// Submits `work` to `pool` as a write, which takes normal priority, from inside a scope of
/// `priority` where it is higher, as a caller polling that scope does. Returns its task unawaited,
/// so that the caller can queue jobs behind a held thread.
#[allow(clippy::async_yields_async)]
fn submit_at<T: Send + 'static>(
    pool: &SyscallPool,
    priority: Priority,
    work: impl FnOnce() -> T + Send + 'static,
) -> SyscallTask<T> {
    match priority {
        Priority::Normal => pool.submit_write(work),
        Priority::High => polled_once(high_priority(async { pool.submit_write(work) })),
        Priority::Top => polled_once(top_priority(async { pool.submit_write(work) })),
    }
}

/// How long [`held_within`] spins before it parks: long enough that a wait another processor
/// answers promptly ends within it, keeping the timing of a plain spin there, and short enough that
/// a wait on a thread queued behind the waiter for its processor costs little.
const SPIN_BEFORE_PARK: Duration = Duration::from_micros(50);

/// Waits on the calling thread until `done` holds, for at most `limit`, and says whether it held.
/// Spins for [`SPIN_BEFORE_PARK`], then parks between checks, so a wait on a thread that has no
/// processor gives its processor up rather than holding it, as a spin or a yield would where a
/// woken thread doesn't preempt a running one. The thread that makes `done` hold unparks the
/// waiting thread after it does. One `spin_loop` per check, so a wait answered promptly is
/// noticed as soon as it is answered.
fn held_within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() {
        let waited = start.elapsed();
        if waited >= limit {
            return false;
        }
        if waited < SPIN_BEFORE_PARK {
            std::hint::spin_loop();
        } else {
            std::thread::park_timeout(limit - waited);
        }
    }
    true
}

/// The output of `future`, which is ready at its first poll.
fn polled_once<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(output) => output,
        Poll::Pending => unreachable!("the submission does not wait"),
    }
}

/// Polls `condition` until it holds, failing the test after `limit`.
async fn wait_until(limit: Duration, what: &str, condition: impl Fn() -> bool) {
    tokio::time::timeout(limit, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

/// Jobs a `record` closure labels, in the order they ran.
type Order = Arc<Mutex<Vec<&'static str>>>;

fn recorder(order: &Order, label: &'static str) -> impl FnOnce() + Send + 'static {
    let order = Arc::clone(order);
    move || order.lock().push(label)
}

/// Jobs queued at top priority run before every other queued job, whatever the order they were
/// submitted in, and each priority runs its jobs in submission order.
#[tokio::test]
async fn top_priority_jobs_are_taken_before_others() {
    let pool = SyscallPool::new(1);
    let order = Order::default();
    let (release, blocker) = occupy_the_only_thread(&pool);
    let tasks = vec![
        submit_at(&pool, Priority::Normal, recorder(&order, "normal-1")),
        submit_at(&pool, Priority::High, recorder(&order, "high-1")),
        submit_at(&pool, Priority::Top, recorder(&order, "top-1")),
        submit_at(&pool, Priority::Normal, recorder(&order, "normal-2")),
        submit_at(&pool, Priority::Top, recorder(&order, "top-2")),
        submit_at(&pool, Priority::High, recorder(&order, "high-2")),
    ];
    release.open();
    blocker.await;
    for task in tasks {
        task.await;
    }

    let order = order.lock();
    assert_eq!(order[..2], ["top-1", "top-2"]);
    let position = |label| order.iter().position(|ran| *ran == label);
    assert!(position("normal-1") < position("normal-2"));
    assert!(position("high-1") < position("high-2"));
}

/// The wait rule takes normal priority only once its oldest job has waited more than the weight's
/// times as long as the oldest high-priority job.
#[test]
fn the_wait_rule_takes_normal_priority_only_past_the_weight() {
    let waits = |high, normal| Waits { high, normal };
    assert!(!takes_normal(waits(1_000, 24_000), 24), "at the weight");
    assert!(takes_normal(waits(1_000, 24_001), 24), "past the weight");
    assert!(!takes_normal(waits(1_000, 23_999), 24), "below the weight");
    assert!(takes_normal(waits(0, 1), 24), "a fresh high-priority job");
    assert!(!takes_normal(waits(0, 0), 24), "two fresh jobs");
    assert!(
        !takes_normal(waits(u64::MAX / 2, u64::MAX), MAX_WAIT_WEIGHT),
        "a product past the word does not wrap"
    );
}

/// A pool with no thread, whose queues the test fills and takes from by hand at the times it
/// sets.
fn pool_without_threads() -> SyscallPool {
    SyscallPool::new(0)
}

/// A job of `priority` submitted at `at` that records `label` when run.
fn push_labelled(
    pool: &SyscallPool,
    priority: Priority,
    at: u64,
    order: &Order,
    label: &'static str,
) {
    push(pool, priority, queued_job_at(at, recorder(order, label)));
}

/// Takes the next job of `pool` at `now` and runs it, failing where none is queued.
fn take_and_run(pool: &SyscallPool, now: u64) {
    let (queued, _now) = pool.shared.take_at(now).expect("a job is queued");
    // SAFETY: the job left its queue here, so nothing else runs it.
    unsafe { queued.job.run() };
}

/// A take weighs the waits of the oldest high- and normal-priority jobs, counted from their
/// submission times to the time of the take, and takes high priority at the weight and normal
/// priority past it.
#[test]
fn a_take_picks_by_the_wait_rule_at_the_boundary_of_the_weight() {
    for (normal_at, expected) in [(1_000, "high"), (999, "normal")] {
        let pool = SyscallPool::with_wait_weight(0, 24);
        let order = Order::default();
        push_labelled(&pool, Priority::High, 24_000, &order, "high");
        push_labelled(&pool, Priority::Normal, normal_at, &order, "normal");
        pool.shared.queues[Priority::High.index()]
            .since
            .store(24_000, Ordering::SeqCst);
        pool.shared.queues[Priority::Normal.index()]
            .since
            .store(normal_at, Ordering::SeqCst);
        take_and_run(&pool, 25_000);

        assert_eq!(
            *order.lock(),
            [expected],
            "high waited 1000, normal {}",
            25_000 - normal_at
        );
    }
}

/// A pool built with another weight weighs with it.
#[test]
fn a_take_weighs_with_the_pool_wait_weight() {
    let pool = SyscallPool::with_wait_weight(0, 2);
    let order = Order::default();
    push_labelled(&pool, Priority::High, 9_000, &order, "high");
    push_labelled(&pool, Priority::Normal, 7_000, &order, "normal");
    pool.shared.queues[Priority::High.index()]
        .since
        .store(9_000, Ordering::SeqCst);
    pool.shared.queues[Priority::Normal.index()]
        .since
        .store(7_000, Ordering::SeqCst);
    take_and_run(&pool, 10_000);

    assert_eq!(*order.lock(), ["normal"], "3000 is more than 2 x 1000");
}

/// The oldest queued job's wait counts from the submission of the job taken last from its queue,
/// as no job older than that one is still queued.
#[test]
fn the_estimated_wait_counts_from_the_job_taken_last() {
    let pool = pool_without_threads();
    let order = Order::default();
    push_labelled(&pool, Priority::High, 1_000, &order, "high-1");
    push_labelled(&pool, Priority::High, 5_000, &order, "high-2");
    assert_eq!(pool.shared.waits(6_000).high, 6_000, "nothing taken yet");

    take_and_run(&pool, 6_000);

    assert_eq!(pool.shared.waits(6_000).high, 5_000);
}

/// A submission is stamped with the pool's clock, the time of the latest take, and a submission
/// into an empty queue starts the wait of that queue at its stamp, whatever was taken from it
/// long before.
#[test]
fn a_submission_into_an_empty_queue_starts_its_wait() {
    let pool = pool_without_threads();
    let order = Order::default();
    push_labelled(&pool, Priority::Normal, 1_000, &order, "old");
    take_and_run(&pool, 2_000);
    pool.shared.clock.store(50_000, Ordering::SeqCst);

    drop(submit_at(&pool, Priority::Normal, || ()));

    let normal = &pool.shared.queues[Priority::Normal.index()];
    assert_eq!(normal.since.load(Ordering::SeqCst), 50_000);
    assert_eq!(pool.shared.waits(60_000).normal, 10_000);
    let (queued, _now) = pool.shared.take_at(60_000).expect("the submission");
    assert_eq!(queued.submitted_at, 50_000);
    assert_eq!(pool.stats().saturated, 1, "a pool without threads");
}

/// A job submitted while a thread is idle counts no wait, as that thread takes it at once, and
/// the take moves the pool's clock to its own time, which the next submission is stamped with.
#[test]
fn a_job_submitted_while_a_thread_is_idle_counts_no_wait() {
    let pool = pool_without_threads();
    assert_eq!(pool.shared.clock.load(Ordering::SeqCst), FRESH);
    drop(submit_at(&pool, Priority::High, || ()));
    drop(submit_at(&pool, Priority::High, || ()));

    let (queued, now) = pool.shared.take().expect("the first submission");
    assert_eq!(queued.submitted_at, now, "counted from the take");
    assert_eq!(pool.shared.clock.load(Ordering::SeqCst), now);
    assert_eq!(
        pool.shared.waits(now + 5_000).high,
        5_000,
        "the job left counts from the take"
    );

    let (queued, _later) = pool.shared.take().expect("the second submission");
    assert_eq!(queued.submitted_at, now, "counted from the first take");
    drop(submit_at(&pool, Priority::High, || ()));
    let (queued, _later) = pool.shared.take().expect("the third submission");
    assert!(
        queued.submitted_at >= now && queued.submitted_at != FRESH,
        "stamped with the time of a take"
    );
}

/// A queue whose first job is submitted while a thread is idle starts counting its wait at the
/// first take that weighs it, so a backlog of the other priority, refilled as it is taken, does
/// not hold that job back for longer than the weight allows.
#[test]
fn a_queue_first_filled_while_a_thread_is_idle_is_not_starved() {
    let pool = pool_without_threads();
    let order = Order::default();
    drop(submit_at(&pool, Priority::High, recorder(&order, "high")));
    drop(submit_at(
        &pool,
        Priority::Normal,
        recorder(&order, "normal"),
    ));
    let step = 1_000;
    let mut takes = 0;
    for index in 1..=1_000 {
        if order.lock().contains(&"normal") {
            break;
        }
        let now = index * step;
        drop(submit_at(&pool, Priority::High, recorder(&order, "high")));
        take_and_run(&pool, now);
        pool.shared.clock.store(now, Ordering::SeqCst);
        takes += 1;
    }
    assert!(order.lock().contains(&"normal"), "the normal job never ran");
    let bound = 4 * DEFAULT_WAIT_WEIGHT;
    assert!(takes <= bound, "taken after {takes} takes, past {bound}");
}

/// Jobs submitted together while a thread is idle each count their wait from the first take that
/// weighs their queue, so the second of two normal-priority jobs behind a refilled high-priority
/// backlog is taken within one more turn of the rule after the first, whose own take lengthens
/// the backlog by one job, rather than after a wait counted afresh from the first one's take.
#[test]
fn a_burst_submitted_while_a_thread_is_idle_keeps_its_wait() {
    let pool = pool_without_threads();
    let order = Order::default();
    drop(submit_at(
        &pool,
        Priority::Normal,
        recorder(&order, "normal-1"),
    ));
    drop(submit_at(
        &pool,
        Priority::Normal,
        recorder(&order, "normal-2"),
    ));
    drop(submit_at(&pool, Priority::High, recorder(&order, "high")));
    let step = 1_000;
    let taken_at = |label| order.lock().iter().position(|ran| *ran == label);
    for index in 1..=1_000 {
        if taken_at("normal-2").is_some() {
            break;
        }
        let now = index * step;
        drop(submit_at(&pool, Priority::High, recorder(&order, "high")));
        take_and_run(&pool, now);
        pool.shared.clock.store(now, Ordering::SeqCst);
    }
    let (first, second) = (
        taken_at("normal-1").expect("the first normal job ran"),
        taken_at("normal-2").expect("the second normal job ran"),
    );
    let bound = 2 * DEFAULT_WAIT_WEIGHT as usize;
    assert!(
        second - first <= bound,
        "taken {} takes after the first, past {bound}",
        second - first
    );
}

/// Which priority each take took, until the first take of the other priority or `steps`, with
/// `backlog` jobs of `refilled` kept queued and one job of the other priority submitted after
/// them. A job of `refilled` is submitted and one job taken each step of a microsecond.
fn takes_with_a_backlog(refilled: Priority, backlog: u64, steps: u64) -> Vec<Priority> {
    let pool = SyscallPool::with_wait_weight(0, DEFAULT_WAIT_WEIGHT);
    let other = match refilled {
        Priority::High => Priority::Normal,
        Priority::Normal | Priority::Top => Priority::High,
    };
    let order = Order::default();
    let step = 1_000;
    for index in 0..backlog {
        push_labelled(&pool, refilled, index * step, &order, "refilled");
    }
    let other_at = backlog * step;
    push_labelled(&pool, other, other_at, &order, "other");
    pool.shared.queues[other.index()]
        .since
        .store(other_at, Ordering::SeqCst);
    let mut taken = Vec::new();
    for index in backlog..backlog + steps {
        let now = index * step;
        push_labelled(&pool, refilled, now, &order, "refilled");
        let before = order.lock().len();
        take_and_run(&pool, now);
        let took = match order.lock()[before] {
            "other" => other,
            _ => refilled,
        };
        taken.push(took);
        if took == other {
            break;
        }
    }
    taken
}

/// A normal-priority job is taken behind a backlog of high-priority jobs that never drains, once
/// it has waited more than the weight's times as long as the backlog's jobs wait, which is the
/// backlog and the job submitted each step.
#[test]
fn normal_priority_does_not_starve_under_a_high_priority_backlog() {
    let backlog = 10;
    let taken = takes_with_a_backlog(Priority::High, backlog, 1_000);
    assert_eq!(taken.last(), Some(&Priority::Normal), "the normal job ran");
    let bound = DEFAULT_WAIT_WEIGHT * (backlog + 1) + 2;
    assert!(
        taken.len() as u64 <= bound,
        "taken after {} takes, past {bound}",
        taken.len()
    );
}

/// A high-priority job is taken behind a backlog of normal-priority jobs that never drains, as
/// soon as the weight's times its wait reaches theirs.
#[test]
fn high_priority_does_not_starve_under_a_normal_priority_backlog() {
    let backlog = 100;
    let taken = takes_with_a_backlog(Priority::Normal, backlog, 1_000);
    assert_eq!(taken.last(), Some(&Priority::High), "the high job ran");
    let bound = backlog / DEFAULT_WAIT_WEIGHT + 3;
    assert!(
        taken.len() as u64 <= bound,
        "taken after {} takes, past {bound}",
        taken.len()
    );
}

/// A top-priority job is taken before a high- or normal-priority job that has waited however
/// long.
#[test]
fn a_take_prefers_top_priority_over_any_wait() {
    let pool = pool_without_threads();
    let order = Order::default();
    push_labelled(&pool, Priority::Normal, 0, &order, "normal");
    push_labelled(&pool, Priority::High, 0, &order, "high");
    push_labelled(&pool, Priority::Top, 1_000_000_000, &order, "top");

    take_and_run(&pool, 1_000_000_000);

    assert_eq!(*order.lock(), ["top"]);
}

/// Where only one of high and normal priority holds jobs, a take takes from it whatever its wait.
#[test]
fn a_take_takes_the_only_priority_holding_jobs() {
    for (priority, label) in [(Priority::High, "high"), (Priority::Normal, "normal")] {
        let pool = pool_without_threads();
        let order = Order::default();
        push_labelled(&pool, priority, 5_000, &order, label);
        take_and_run(&pool, 5_000);
        assert_eq!(*order.lock(), [label]);
        assert!(pool.shared.take_at(5_000).is_none(), "nothing is left");
    }
}

/// A write takes normal priority and a read high priority outside every scope. Inside a scope a
/// job takes the higher of its default and the scope's priority, and nested scopes keep the higher
/// of the two, so nothing lowers a priority. The scope ends with each poll.
#[tokio::test]
async fn a_job_takes_the_higher_of_its_default_and_its_scope() {
    let pool = SyscallPool::new(2);
    let before = queued_on_this_thread();

    assert_eq!(pool.submit_write(|| 1).await, 1);
    assert_eq!(pool.submit_read(|| 2).await, 2);
    assert_eq!(
        high_priority(async { pool.submit_write(|| 3).await }).await,
        3
    );
    assert_eq!(
        high_priority(async { pool.submit_read(|| 4).await }).await,
        4
    );
    assert_eq!(
        top_priority(async { pool.submit_read(|| 5).await }).await,
        5
    );
    assert_eq!(current_priority(), Priority::Normal, "the scope ended");
    let nested = top_priority(high_priority(async { pool.submit_write(|| 6).await }));
    assert_eq!(nested.await, 6);
    let inner_higher = high_priority(top_priority(async { pool.submit_write(|| 7).await }));
    assert_eq!(inner_higher.await, 7);

    let queued = queued_on_this_thread().since(before);
    assert_eq!(queued.writes, [1, 1, 2], "writes at normal, high, top");
    assert_eq!(queued.reads, [0, 2, 1], "reads at normal, high, top");
}

/// Whether a file operation queues as a read or as a write.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Read,
    Write,
}

/// One job queued at the default priority of `kind`, high for a read and normal for a write.
fn one_job_of(kind: Kind) -> QueuedJobs {
    let mut queued = QueuedJobs::default();
    match kind {
        Kind::Read => queued.reads[READ_PRIORITY.index()] = 1,
        Kind::Write => queued.writes[WRITE_PRIORITY.index()] = 1,
    }
    queued
}

/// Each operation of the psync driver that queues work on the process's pool queues one job, as a
/// read where it only looks and as a write where it changes something, at that kind's default
/// priority. Each runs outside every scope, in turn, on the test's thread.
#[tokio::test]
async fn each_psync_operation_queues_as_its_kind() {
    use std::pin::Pin;

    use bytes::Bytes;
    use lore_io::BackendKind;
    use lore_io::DataCursor;
    use lore_io::IoDriver;
    use lore_io::OpenOptions;

    let dir = lore_base::test_util::TempDir::new("lore-io-operation-kind-");
    let path = |name: &str| dir.path().join(name);
    std::fs::write(path("file"), [7u8; 64]).expect("write the file");
    std::fs::create_dir(path("kept")).expect("create a directory to remove");
    let permissions = std::fs::metadata(path("file"))
        .expect("the file's metadata")
        .permissions();
    let driver = IoDriver::new(BackendKind::Psync).expect("the psync driver");
    let file = driver
        .open(path("file"), &OpenOptions::new().read(true).write(true))
        .await
        .expect("open the file");
    #[cfg(target_family = "windows")]
    let unbuffered = driver
        .open(
            path("unbuffered-padded"),
            &OpenOptions::new().write(true).create(true).unbuffered(true),
        )
        .await
        .expect("open a file unbuffered");

    type Operation<'a> = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + 'a>> + 'a>;
    /// The operation `start` starts, whose outcome the test does not read. Some operations
    /// submit as they are called rather than when first polled, so each starts in its turn.
    fn run<'a, F: Future + 'a>(start: impl FnOnce() -> F + 'a) -> Operation<'a> {
        Box::new(move || {
            Box::pin(async move {
                let _ = start().await;
            })
        })
    }
    let read_options = OpenOptions::new().read(true);
    let create_options = OpenOptions::new().write(true).create(true).truncate(true);
    let truncate_options = OpenOptions::new().write(true).truncate(true);
    let mut operations: Vec<(&str, Kind, Operation<'_>)> = vec![
        (
            "an open to read",
            Kind::Read,
            run(|| driver.open(path("file"), &read_options)),
        ),
        (
            "an open to create",
            Kind::Write,
            run(|| driver.open(path("created"), &create_options)),
        ),
        (
            "an open to truncate",
            Kind::Write,
            run(|| driver.open(path("created"), &truncate_options)),
        ),
        (
            "a head read",
            Kind::Read,
            run(|| driver.open_read_head(path("file"), &read_options, 16)),
        ),
        (
            "a whole-file read",
            Kind::Read,
            run(|| driver.read_file_bytes(path("file"))),
        ),
        (
            "a metadata read",
            Kind::Read,
            run(|| driver.metadata(path("file"))),
        ),
        ("a stat", Kind::Read, run(|| driver.stat(path("file")))),
        (
            "a stat of a link",
            Kind::Read,
            run(|| driver.symlink_stat(path("file"))),
        ),
        (
            "a check of a name",
            Kind::Read,
            run(|| driver.holds_name_exactly(path("file"))),
        ),
        (
            "a check of two names",
            Kind::Read,
            run(|| driver.names_one_entry(path("file"), path("file"))),
        ),
        (
            "a stat of two names",
            Kind::Read,
            run(|| async {
                let file = path("file");
                driver.symlink_stat_pair(&file, &file).await
            }),
        ),
        (
            "a comparison of links",
            Kind::Read,
            run(|| driver.compare_symlinks(path("file"), path("file"))),
        ),
        (
            "a directory listing",
            Kind::Read,
            run(|| driver.read_dir(dir.path())),
        ),
        ("a positional read", Kind::Read, run(|| file.read_at(16, 0))),
        (
            "an exact positional read",
            Kind::Read,
            run(|| file.read_exact_at(16, 0)),
        ),
        (
            "a vectored read",
            Kind::Read,
            run(|| file.read_exact_vectored_at(vec![vec![0u8; 8], vec![0u8; 8]], 0)),
        ),
        (
            "a read of an open file's metadata",
            Kind::Read,
            run(|| file.metadata()),
        ),
        (
            "a check of an open file's path",
            Kind::Read,
            run(|| file.is_at(path("file"))),
        ),
        (
            "a search for data",
            Kind::Read,
            run(|| file.next_data(0, DataCursor::default())),
        ),
        (
            "a positional write",
            Kind::Write,
            run(|| file.write_at(vec![1u8; 8], 0)),
        ),
        (
            "a whole positional write",
            Kind::Write,
            run(|| file.write_all_at(vec![1u8; 8], 8)),
        ),
        (
            "a vectored write",
            Kind::Write,
            run(|| file.write_all_vectored_at(vec![vec![2u8; 8], vec![3u8; 8]], 16)),
        ),
        ("a data sync", Kind::Write, run(|| file.sync_data())),
        ("a sync", Kind::Write, run(|| file.sync_all())),
        ("a length set", Kind::Write, run(|| file.set_len(64, ()))),
        (
            "a sparse length set",
            Kind::Write,
            run(|| file.set_len_sparse(64)),
        ),
        ("an emptying", Kind::Write, run(|| file.empty(64))),
        (
            "a whole-file write",
            Kind::Write,
            run(|| driver.write_file_bytes(path("whole"), Bytes::from_static(b"whole"), false)),
        ),
        (
            "an unbuffered whole-file write",
            Kind::Write,
            run(|| {
                driver.write_file_bytes_unbuffered(
                    path("unbuffered"),
                    Bytes::from_static(b"unbuffered"),
                    false,
                )
            }),
        ),
        (
            "a stamped whole-file write",
            Kind::Write,
            run(|| {
                driver.write_file_bytes_stamped(
                    path("stamped"),
                    Bytes::from_static(b"stamped"),
                    false,
                )
            }),
        ),
        (
            "a stamped unbuffered whole-file write",
            Kind::Write,
            run(|| {
                driver.write_file_bytes_unbuffered_stamped(
                    path("unbuffered-stamped"),
                    Bytes::from_static(b"unbuffered stamped"),
                    false,
                )
            }),
        ),
        (
            "a segmented write",
            Kind::Write,
            run(|| {
                driver.write_file_segments(
                    path("segments"),
                    &create_options,
                    vec![vec![4u8; 8]],
                    false,
                    (),
                )
            }),
        ),
        (
            "an atomic segmented write",
            Kind::Write,
            run(|| {
                driver.write_file_segments_atomic(
                    path("atomic.tmp"),
                    path("atomic"),
                    &create_options,
                    vec![vec![5u8; 8]],
                    false,
                    (),
                )
            }),
        ),
        (
            "a rename",
            Kind::Write,
            run(|| driver.rename(path("whole"), path("renamed"))),
        ),
        (
            "a removal",
            Kind::Write,
            run(|| driver.remove_file(path("renamed"))),
        ),
        (
            "a permissions change",
            Kind::Write,
            run(|| driver.set_permissions(path("file"), permissions)),
        ),
        (
            "a change to owner-writable",
            Kind::Write,
            run(|| driver.make_owner_writable(path("file"))),
        ),
        (
            "a directory create",
            Kind::Write,
            run(|| driver.create_dir_all(path("sub/deeper"))),
        ),
        (
            "a directory removal",
            Kind::Write,
            run(|| driver.remove_dir(path("sub/deeper"))),
        ),
        (
            "a copy",
            Kind::Write,
            run(|| driver.copy(path("file"), path("copy"))),
        ),
        (
            "a tree removal",
            Kind::Write,
            run(|| driver.remove_dir_all(path("sub"))),
        ),
        (
            "a tree removal that keeps reserved names",
            Kind::Write,
            run(|| driver.remove_dir_all_keeping(path("kept"), ".lore", |_| false)),
        ),
    ];
    #[cfg(target_vendor = "apple")]
    operations.extend([
        ("a check for holes", Kind::Read, run(|| file.holds_holes())),
        (
            "a hole punch",
            Kind::Write,
            run(|| file.punch_holes(vec![0..64])),
        ),
    ]);
    #[cfg(target_family = "windows")]
    operations.extend([
        (
            "a padded write",
            Kind::Write,
            run(|| unbuffered.write_padded_at(vec![vec![6u8; 8]], 0)),
        ),
        (
            "a read of the file system's name",
            Kind::Read,
            run(|| driver.filesystem_of(path("file"))),
        ),
    ]);

    for (what, kind, operation) in operations.drain(..) {
        let before = queued_on_this_thread();
        operation().await;
        assert_eq!(
            queued_on_this_thread().since(before),
            one_job_of(kind),
            "{what} queues one job as a {kind:?}"
        );
    }
}

/// A scope whose future panics ends for the thread, which submits at normal priority again.
#[test]
fn a_panic_inside_a_scope_ends_it() {
    let panicked = std::panic::catch_unwind(|| {
        let mut future = std::pin::pin!(top_priority(async { panic!("deliberate") }));
        let _ = future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()));
    });
    assert!(panicked.is_err());
    assert_eq!(current_priority(), Priority::Normal);
}

/// A task built inside a scope carries the scope's priority to whatever polls it, and so does one
/// it builds the same way. Built outside every scope, it leaves the priority to the scope that
/// polls it. Each task is returned unawaited, to be polled elsewhere, as a spawned task is.
#[tokio::test]
#[allow(clippy::async_yields_async)]
async fn a_task_built_inside_a_scope_carries_its_priority() {
    let carried = high_priority(async {
        carry_priority(async {
            let nested = carry_priority(async { current_priority() });
            (current_priority(), nested)
        })
    })
    .await;
    let (outer, nested) = carried.await;
    assert_eq!(outer, Priority::High);
    assert_eq!(nested.await, Priority::High, "carried a second time");

    let from_top = top_priority(async { carry_priority(async { current_priority() }) }).await;
    assert_eq!(from_top.await, Priority::Top);
    let unscoped = carry_priority(async { current_priority() });
    assert_eq!(
        top_priority(unscoped).await,
        Priority::Top,
        "left as polled"
    );
    assert_eq!(
        carry_priority(async { current_priority() }).await,
        Priority::Normal
    );
}

/// A thread with nothing to do ends at its keep-alive, counted from when its last job ended, however
/// long that job ran, and gives its reservation back, so a later submission starts a thread again.
/// The job leaves an unpark token on its thread, so the thread's first park returns at once, as a
/// park may.
#[tokio::test]
async fn an_idle_thread_ends_at_its_keep_alive() {
    let keep_alive = Duration::from_secs(1);
    let pool = SyscallPool::with_keep_alive(1, keep_alive);
    let job = keep_alive * 3 / 2;
    let ended = pool
        .submit_write(move || {
            std::thread::sleep(job);
            std::thread::current().unpark();
            std::time::Instant::now()
        })
        .await;

    wait_until(Duration::from_secs(10), "the idle thread ended", || {
        pool.stats().threads == 0
    })
    .await;
    let idle = ended.elapsed();
    let early = Duration::from_millis(50);
    assert!(
        idle + early >= keep_alive,
        "ended {idle:?} after a job of {job:?}, before its keep-alive of {keep_alive:?}"
    );

    let again = tokio::time::timeout(Duration::from_secs(5), pool.submit_write(|| 2)).await;
    assert_eq!(again, Ok(2), "a thread starts again");
    assert_eq!(pool.stats().spawn_refused, 0);
}

/// A job whose future is dropped before the job starts still runs to its end.
#[tokio::test]
async fn a_dropped_task_still_runs_its_work_to_completion() {
    let pool = SyscallPool::new(1);
    let (release, blocker) = occupy_the_only_thread(&pool);
    let finished = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    drop(submit_at(&pool, Priority::High, move || {
        std::thread::sleep(Duration::from_millis(20));
        flag.store(true, Ordering::SeqCst);
    }));
    release.open();
    blocker.await;

    wait_until(Duration::from_secs(5), "the dropped job finished", || {
        finished.load(Ordering::SeqCst)
    })
    .await;
}

/// A panic of a job at any priority resumes on its awaiter.
#[tokio::test]
async fn a_panic_at_any_priority_resumes_on_the_awaiter() {
    let pool = Arc::new(SyscallPool::new(1));
    for priority in Priority::ALL {
        let task = submit_at(&pool, priority, || -> () { panic!("deliberate") });
        let awaited = lore_base::lore_spawn!(task).await;
        assert!(
            awaited.is_err_and(|error| error.is_panic()),
            "{priority:?} did not resume its panic"
        );
    }
}

/// Counts its wakes, and unparks `thread` after each.
struct CountingWake {
    wakes: AtomicUsize,
    thread: std::thread::Thread,
}

impl CountingWake {
    /// A waker that has counted no wakes and unparks the calling thread after each wake.
    fn new() -> Self {
        Self {
            wakes: AtomicUsize::new(0),
            thread: std::thread::current(),
        }
    }
}

impl std::task::Wake for CountingWake {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.thread.unpark();
    }
}

/// A poll that finds the job still running leaves its waker for the completion to wake. A poll
/// with the same waker keeps it, and one with another waker replaces it, so the completion wakes
/// only the waker of the last poll.
#[test]
fn completion_wakes_the_waker_the_last_poll_left() {
    let pool = SyscallPool::new(1);
    let (release, blocker) = occupy_the_only_thread(&pool);
    let first = Arc::new(CountingWake::new());
    let last = Arc::new(CountingWake::new());
    let first_waker = Waker::from(Arc::clone(&first));
    let last_waker = Waker::from(Arc::clone(&last));
    let mut task = std::pin::pin!(pool.submit_write(|| 5));
    for waker in [&first_waker, &first_waker, &last_waker, &last_waker] {
        assert!(
            task.as_mut()
                .poll(&mut Context::from_waker(waker))
                .is_pending()
        );
    }
    release.open();
    drop(blocker);

    for _ in 0..2000 {
        if last.wakes.load(Ordering::SeqCst) > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(last.wakes.load(Ordering::SeqCst), 1, "the last waker, once");
    assert_eq!(
        first.wakes.load(Ordering::SeqCst),
        0,
        "not the replaced one"
    );
    assert_eq!(
        task.as_mut().poll(&mut Context::from_waker(&last_waker)),
        Poll::Ready(5)
    );
}

/// An awaiter whose poll races its job's completion on a pool thread either ends with the job's
/// result or is woken, however the poll's registration falls against the completion: after every
/// pending poll, a wake comes, as an executor needs before it polls again.
#[test]
fn polls_racing_the_completion_end_with_the_result() {
    let pool = SyscallPool::new(2);
    let wake = Arc::new(CountingWake::new());
    let waker = Waker::from(Arc::clone(&wake));
    let limit = Duration::from_secs(2);
    for round in 0..20_000_usize {
        let mut task = std::pin::pin!(pool.submit_write(move || round));
        loop {
            let wakes = wake.wakes.load(Ordering::SeqCst);
            if let Poll::Ready(value) = task.as_mut().poll(&mut Context::from_waker(&waker)) {
                assert_eq!(value, round);
                break;
            }
            assert!(
                held_within(limit, || wake.wakes.load(Ordering::SeqCst) != wakes),
                "round {round} was left pending without a wake for {limit:?}"
            );
        }
    }
}

/// A pool of one thread whose thread count reads as full, so that no submission starts a thread,
/// with the slot of its one thread free to announce idle by hand.
fn pool_with_its_thread_reserved() -> SyscallPool {
    let pool = SyscallPool::new(1);
    pool.shared.threads.store(1, Ordering::SeqCst);
    pool
}

/// A job that does nothing, as a submission queues it, whose result nobody reads.
fn empty_job() -> Arc<dyn Job> {
    new_task(|| ()).0
}

/// A submission that finds a thread announced idle claims its idle bit, the hand-off that wakes
/// it, rather than counting the pool saturated.
#[test]
fn a_submission_claims_the_bit_of_a_thread_announced_idle() {
    let pool = pool_with_its_thread_reserved();
    pool.shared.announce_idle(0);
    assert!(pool.shared.is_idle(0));

    pool.shared.enqueue(Priority::High, empty_job());

    assert!(!pool.shared.is_idle(0), "the submission claimed the bit");
    assert_eq!(pool.stats().saturated, 0);
}

/// A job a submission queued before a thread announced itself idle is taken by that thread's check
/// of the queues after its announcement, so it is not left behind the park.
#[test]
fn a_job_queued_before_the_announcement_is_taken_after_it() {
    let pool = pool_with_its_thread_reserved();
    pool.shared.enqueue(Priority::Normal, empty_job());
    assert_eq!(pool.stats().saturated, 1, "no thread was idle to claim");

    pool.shared.announce_idle(0);

    assert!(pool.shared.take().is_some(), "the job is taken after it");
}

/// A thread that finds work after announcing itself idle, and finds its bit claimed by a submitter
/// that woke no other thread, wakes another idle thread for the work still queued.
#[test]
fn a_thread_whose_bit_was_claimed_wakes_another_for_the_work_left() {
    let pool = pool_with_its_thread_reserved();
    pool.shared.idle[0].fetch_or(0b11, Ordering::SeqCst);
    for _ in 0..2 {
        push(&pool, Priority::High, super::queued_job(|| ()));
    }
    pool.shared.idle[0].fetch_and(!0b01, Ordering::SeqCst);

    pool.shared.withdraw_idle_for_work(0);

    assert!(!pool.shared.is_idle(1), "the other idle thread was woken");
}

/// A thread that leaves as the surplus of lending, as it wakes for a submitter that claimed its
/// idle bit, wakes another idle thread for the work still queued, which no other thread was woken
/// for.
#[test]
fn a_thread_leaving_as_surplus_wakes_another_for_the_work_left() {
    let pool = SyscallPool::new(1);
    pool.shared.threads.store(2, Ordering::SeqCst);
    pool.shared.idle[0].fetch_or(0b10, Ordering::SeqCst);
    push(&pool, Priority::High, super::queued_job(|| ()));

    assert!(
        pool.shared.leave_if_surplus(),
        "two threads run under a cap of one"
    );

    assert!(!pool.shared.is_idle(1), "the other idle thread was woken");
}

/// A thread woken for a job that another thread takes first counts its keep-alive again from its
/// next park, so a park that returns at once doesn't end it before a whole keep-alive from the
/// wake. Its last job ended a keep-alive before the wake.
#[test]
fn a_wake_that_finds_no_work_restarts_the_keep_alive() {
    let keep_alive = Duration::from_millis(200);
    let pool = SyscallPool::with_keep_alive(1, keep_alive);
    pool.shared.threads.store(1, Ordering::SeqCst);
    pool.shared.slots[0]
        .thread
        .store(Some(Arc::new(std::thread::current())));
    let mut idle_since = Some(0);
    std::thread::sleep(keep_alive);
    pool.shared.announce_idle(0);
    pool.shared.enqueue(Priority::High, empty_job());
    assert!(pool.shared.take().is_some(), "another thread takes the job");
    assert!(pool.shared.park_until_claimed(0, &mut idle_since));
    let woken = std::time::Instant::now();

    pool.shared.announce_idle(0);
    std::thread::current().unpark();
    assert!(!pool.shared.park_until_claimed(0, &mut idle_since));

    let idle = woken.elapsed();
    assert!(
        idle >= keep_alive,
        "ended {idle:?} after the wake, before its keep-alive of {keep_alive:?}"
    );
}

/// A submitter can claim the bit of a thread whose keep-alive has passed between the thread
/// seeing its bit still set and withdrawing it. That claim restarts the keep-alive as any other
/// does, so the thread's next park, which the claim's unpark returns at once, doesn't end it. A
/// second thread claims the bit after a delay that varies from round to round, so some claims
/// land between the two steps.
#[test]
fn a_claim_racing_the_keep_alive_restarts_the_keep_alive() {
    let pool = SyscallPool::with_keep_alive(1, Duration::from_nanos(1));
    pool.shared.slots[0]
        .thread
        .store(Some(Arc::new(std::thread::current())));
    let stop = AtomicBool::new(false);
    let limit = Duration::from_secs(2);
    let stale = std::thread::scope(|scope| {
        let claimer = scope.spawn(|| {
            let mut delay = 0_u32;
            while !stop.load(Ordering::Relaxed) {
                if !pool.shared.is_idle(0) {
                    let _ = held_within(limit, || {
                        pool.shared.is_idle(0) || stop.load(Ordering::Relaxed)
                    });
                    continue;
                }
                for _ in 0..delay {
                    std::hint::spin_loop();
                }
                delay = (delay + 7) % 4096;
                pool.shared.wake_one();
            }
        });
        let stale = (0..20_000)
            .filter(|_| {
                let mut idle_since = Some(0);
                pool.shared.announce_idle(0);
                claimer.thread().unpark();
                pool.shared.park_until_claimed(0, &mut idle_since) && idle_since.is_some()
            })
            .count();
        stop.store(true, Ordering::Relaxed);
        claimer.thread().unpark();
        stale
    });
    assert_eq!(stale, 0, "claims that left the old idle start behind");
}

/// A thread ending at its keep-alive that finds a job queued as it gives its reservation back
/// reserves itself again to serve it, so the job is not left until the next submission.
#[test]
fn a_thread_ending_idle_reserves_itself_again_for_work_queued_meanwhile() {
    let pool = pool_with_its_thread_reserved();
    pool.shared.alive.store(1, Ordering::SeqCst);
    push(&pool, Priority::Normal, super::queued_job(|| ()));

    assert!(
        pool.shared.give_back_idle_reservation(),
        "the job is served"
    );

    assert_eq!(
        pool.shared.threads.load(Ordering::SeqCst),
        1,
        "the thread is reserved again"
    );
    assert_eq!(pool.stats().threads, 1, "the thread counts as alive again");
}

/// A thread ending at its keep-alive with nothing queued gives its reservation back and ends.
#[test]
fn a_thread_ending_idle_with_nothing_queued_gives_its_reservation_back() {
    let pool = pool_with_its_thread_reserved();
    pool.shared.alive.store(1, Ordering::SeqCst);

    assert!(!pool.shared.give_back_idle_reservation(), "the thread ends");

    assert_eq!(
        pool.shared.threads.load(Ordering::SeqCst),
        0,
        "no thread is reserved"
    );
    assert_eq!(pool.stats().threads, 0, "no thread counts as alive");
}

/// A thread that finds nothing queued and parks is woken by the next submission, wherever that
/// submission falls against the thread's last check of the queues, its announcement and its park.
/// Each job sets a flag and then holds its thread for a delay that grows by round, and the
/// submitter submits the next job as soon as it sees the flag where the flag comes within
/// [`SPIN_BEFORE_PARK`], so the thread's check and announcement sweep across the submission. A
/// lost wake leaves the job queued behind a parked thread until its keep-alive, past the limit.
#[test]
fn no_wake_is_lost_as_threads_park_and_work_arrives() {
    let pool = SyscallPool::new(1);
    let finished = Arc::new(AtomicUsize::new(0));
    let limit = Duration::from_secs(2);
    let submitter = std::thread::current();
    for round in 1..=30_000_usize {
        let flag = Arc::clone(&finished);
        let submitter = submitter.clone();
        let work = move || {
            flag.store(round, Ordering::SeqCst);
            submitter.unpark();
            let mut held = 0;
            while held < round % 3_000 {
                held = std::hint::black_box(held + 1);
            }
        };
        drop(submit_at(&pool, Priority::ALL[round % 3], work));
        assert!(
            held_within(limit, || finished.load(Ordering::SeqCst) == round),
            "round {round} was not run within {limit:?}"
        );
    }
}

/// Many submitters at every priority, awaiting their jobs on a pool of a few threads, all
/// complete, with threads parking and waking throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_submitters_complete_as_threads_park_and_wake() {
    let pool = Arc::new(SyscallPool::new(2));
    let limit = Duration::from_secs(2);
    let submitters: Vec<_> = (0..9)
        .map(|submitter| {
            let pool = Arc::clone(&pool);
            lore_base::lore_spawn!(async move {
                for round in 0..300_usize {
                    let task = submit_at(&pool, Priority::ALL[submitter % 3], move || {
                        round + submitter
                    });
                    let ran = tokio::time::timeout(limit, task).await.unwrap_or_else(|_| {
                        panic!("submitter {submitter} round {round} was not run within {limit:?}")
                    });
                    assert_eq!(ran, round + submitter);
                }
            })
        })
        .collect();
    for submitter in submitters {
        submitter.await.expect("a submitter");
    }
}

/// The time a job waited counts from its submission to its take, at every priority, and so does a
/// job still queued, in the window's longest wait.
#[tokio::test]
async fn the_wait_of_a_job_counts_at_every_priority() {
    for priority in Priority::ALL {
        let pool = SyscallPool::new(1);
        let (release, blocker) = occupy_the_only_thread(&pool);
        let queued = submit_at(&pool, priority, || ());
        std::thread::sleep(Duration::from_millis(20));
        let still_queued = pool.take_max_queue_wait();
        release.open();
        blocker.await;
        queued.await;

        assert!(
            still_queued >= Duration::from_millis(20),
            "{priority:?}: {still_queued:?} while queued"
        );
        let stats = pool.stats();
        assert!(
            stats.queue_wait >= Duration::from_millis(20),
            "{priority:?}: {:?} in total",
            stats.queue_wait
        );
    }
}

/// The wait weight override is taken as written, within its range.
#[test]
fn a_wait_weight_override_is_taken_as_written() {
    assert_eq!(wait_weight_from_value("24").expect("24 is usable"), 24);
    assert_eq!(
        wait_weight_from_value(" 16\n").expect("surrounding space"),
        16
    );
    assert_eq!(wait_weight_from_value("1").expect("the floor is usable"), 1);
    assert_eq!(MAX_WAIT_WEIGHT, 100);
    assert_eq!(
        wait_weight_from_value("100").expect("the ceiling is usable"),
        100
    );
}

/// An unusable wait weight override is rejected rather than reaching the pool.
#[test]
fn an_unusable_wait_weight_override_is_rejected() {
    for value in ["0", "-1", "2.5", "many", "", "101"] {
        let error = wait_weight_from_value(value)
            .expect_err("an unusable override must not reach the pool");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{value:?}");
    }
}

/// Without the override, or with an unusable one, the pool weighs with the default, and with a
/// usable one, with that.
#[test]
fn without_a_usable_override_the_pool_weighs_with_the_default() {
    assert_eq!(wait_weight_or_default(None), DEFAULT_WAIT_WEIGHT);
    assert_eq!(wait_weight_or_default(Some("0")), DEFAULT_WAIT_WEIGHT);
    assert_eq!(wait_weight_or_default(Some("many")), DEFAULT_WAIT_WEIGHT);
    assert_eq!(wait_weight_or_default(Some("16")), 16);
}
