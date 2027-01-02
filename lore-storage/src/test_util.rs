// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Counters, served remote payloads and hooks the read and write paths consult under
//! `test-util`, so a test can count the decodes, hashes and fetches a read costs, answer a remote
//! fetch without a remote, order what concurrent reads, stores and compactions do, fail packfile
//! opens for good or transiently and act before such an open is tried again, fail packfile
//! writes, syncs and metadata reads, store directory stats and group directory stats or keep writes in flight,
//! interrupt a payload gate hold, hold a read's memory past the read, refuse the lock a file read
//! takes on its temporary file, see it wait for that lock or find the file moved, hold the rename
//! that finishes the file, count the tasks the store runs of its own accord, and hold the reads of
//! compaction resume points. A mutable store wrapper shows a test each call it
//! forwards, so the test can fail, record or follow up the call, and can answer zero for the keys
//! its store doesn't hold.
//! An immutable store wrapper shows a test each content call it forwards, so the test can fail or
//! record the call.

use std::cell::Cell;
use std::cell::OnceCell;
use std::cell::RefCell;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio::sync::Notify;

use crate::CallerBuffer;
use crate::FlushOptions;
use crate::ReadConsistency;
use crate::gc_event::GcEventSinkRef;
use crate::immutable_store::CopyBehavior;
use crate::immutable_store::CorrelationHold;
use crate::immutable_store::ImmutableStore;
use crate::immutable_store::StoreError;
use crate::local::store_lock::StoreGuard;
use crate::local::store_lock::StoreLock;
use crate::mutable_store::MutableStore;
use crate::store_types::KeyType;
use crate::store_types::KeyValueStream;
use crate::store_types::PayloadRead;
use crate::store_types::StoreGetData;
use crate::store_types::StoreMatch;
use crate::store_types::StoreMatchResult;
use crate::store_types::StoreObliterateStats;
use crate::types::Address;
use crate::types::Context;
use crate::types::Fragment;
use crate::types::Hash;
use crate::types::HealResult;
use crate::types::Partition;

/// The test points of one thread: what its tests armed and what it counted since they did.
#[derive(Default)]
struct ThreadPoints {
    decodes: Cell<usize>,
    hashes: Cell<usize>,
    fetches: Cell<usize>,
    remote: RefCell<Vec<(Address, Fragment, Bytes)>>,
    resolved: RefCell<Vec<(Hash, Hash, Fragment, Bytes)>>,
    gate: RefCell<Option<Arc<Notify>>>,
    followers: Cell<usize>,
    midpoint: RefCell<Option<Midpoint>>,
    upload_midpoint: RefCell<Option<UploadMidpoint>>,
    pauses: RefCell<Vec<(PausePoint, Arc<Pause>)>>,
    failed_writes: Cell<usize>,
    failed_syncs: Cell<usize>,
    failed_stats: Cell<usize>,
    failed_opens: Cell<usize>,
    failed_decoders: Cell<usize>,
    transiently_failed_opens: Cell<usize>,
    transient_open_failure_hook: RefCell<Option<Box<dyn FnOnce()>>>,
    failed_directory_stats: Cell<usize>,
    failed_group_directory_stats: Cell<usize>,
    packfile_in_flight: RefCell<Option<Arc<InFlight>>>,
    store_write_in_flight: RefCell<Option<Arc<InFlight>>>,
    hold_interrupt: RefCell<Option<Box<dyn FnOnce()>>>,
    packfile_size_limit: Cell<u64>,
}

thread_local! {
    /// This thread's test points, created by the first test call on the thread that arms or reads
    /// one, so that a thread no test armed holds an empty cell of thread-local storage for them
    /// all. The first check of the cell on a thread registers the cell's destructor, which in glibc
    /// allocates and takes a lock, once for the thread; a check after that allocates nothing and
    /// takes no lock.
    static POINTS: OnceCell<Box<ThreadPoints>> = const { OnceCell::new() };
}

/// Runs `read` on this thread's test points where a test created them, and answers `None` without
/// creating them where none did.
fn armed<R>(read: impl FnOnce(&ThreadPoints) -> R) -> Option<R> {
    POINTS
        .try_with(|points| points.get().map(|points| read(points)))
        .ok()
        .flatten()
}

/// Runs `arm` on this thread's test points, creating them first where no test has yet.
fn points<R>(arm: impl FnOnce(&ThreadPoints) -> R) -> R {
    POINTS.with(|points| arm(points.get_or_init(Box::default)))
}

/// What the running task's scopes armed: [`accepting_unvalidated_puts`], [`refusing_locks`],
/// [`noting_lock_waits`] and [`moving_temporary_files`].
#[derive(Clone, Default)]
struct TaskPoints {
    unvalidated_puts: bool,
    locks_refused: bool,
    lock_waits: Option<Arc<Notify>>,
    temporary_files_moved: bool,
}

tokio::task_local! {
    static TASK_POINTS: Arc<TaskPoints>;
}

/// Runs `future` with the running task's test points as they are, changed by `arm`, so that a
/// scope inside another keeps what the outer one armed.
async fn with_task_points<F: Future>(arm: impl FnOnce(&mut TaskPoints), future: F) -> F::Output {
    let mut task_points = TASK_POINTS
        .try_with(|task_points| TaskPoints::clone(task_points))
        .unwrap_or_default();
    arm(&mut task_points);
    TASK_POINTS.scope(Arc::new(task_points), future).await
}

/// Whether the running task's scopes armed what `armed` reads.
fn task_armed(armed: impl FnOnce(&TaskPoints) -> bool) -> bool {
    TASK_POINTS
        .try_with(|task_points| armed(task_points))
        .unwrap_or(false)
}

/// A point where [`pause_at`] holds a store, a store lock acquisition, a read, a list, a flush, a
/// compaction or a load of every bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausePoint {
    /// A packfile write has reserved its range and not yet written it.
    Reserved,
    /// A store has written its payload and not yet taken the bucket to insert its entry.
    Written,
    /// A read has its payload's location and has not yet loaded it.
    Located,
    /// Compaction has chosen the packfiles to rewrite and not yet stopped writes to them.
    Selected,
    /// Compaction has stopped writes to the packfiles it rewrites and not yet rewritten one.
    Stopped,
    /// A bucket write has taken the bucket's contents and not yet written its file.
    Serializing,
    /// A sync of every packfile of a packstore has begun and synced none yet.
    Syncing,
    /// A fan-out commit's `level.pending` is on disk, and the write has not yet returned to the
    /// commit.
    Committing,
    /// A size eviction is about to check for a stop or a fan-out and evict from its next bucket.
    Evicting,
    /// An acquisition has recreated a deleted store directory and not yet taken its flock.
    Recreated,
    /// An epoch advance has written the epoch and not yet recorded it as the directory's current
    /// one.
    Advanced,
    /// A flush is about to try a group's flush lock, under which it reads whether the group has
    /// anything to write.
    Scanning,
    /// A mutable store list has handed its stream back, and one of its producers, which read its
    /// group's buckets into memory before, has sent none of their keys yet, and holds no lock of
    /// its group.
    Listing,
    /// A mutable store list producer walking its group under the group's layout has sent the keys
    /// of a bucket and not yet read the next.
    Walking,
    /// A measurement of the packstores' size holds the claim it runs on and has measured none
    /// yet.
    Measuring,
    /// A put that verifies its writes has stored its entry and not yet found it again to read its
    /// payload back.
    Verifying,
    /// A verification of the immutable store holds a group's flush lock, has read the group's
    /// bucket count, and has checked none of its buckets.
    Checking,
    /// A load of every bucket is about to resume a group's packstore.
    Resuming,
}

/// A task the store runs of its own accord rather than for a caller, see [`count_store_tasks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreTask {
    /// A group's delayed flush in the immutable store.
    DelayedFlush,
    /// A group's delayed flush in the mutable store.
    MutableDelayedFlush,
    /// A pass of the periodic evictor.
    Evictor,
    /// A step of the periodic compactor.
    Compactor,
    /// An eviction then compaction pass run as one, as a load crossing a cap fires.
    GcPass,
}

impl StoreTask {
    /// Every task, in the order [`count_store_tasks`] counts them, with its name.
    pub const ALL: [(StoreTask, &'static str); 5] = [
        (StoreTask::DelayedFlush, "delayed-flush"),
        (StoreTask::MutableDelayedFlush, "mutable-delayed-flush"),
        (StoreTask::Evictor, "evictor"),
        (StoreTask::Compactor, "compactor"),
        (StoreTask::GcPass, "gc-pass"),
    ];
}

static STORE_TASKS: OnceLock<&'static [AtomicUsize]> = OnceLock::new();

static EVICTOR_FLOOR: AtomicUsize = AtomicUsize::new(0);

/// Makes the periodic evictor enforce capacities down to `floor` fragments in this process,
/// rather than raising any capacity below its floor to the floor, so that a test's small stores
/// meet its passes.
pub fn lower_evictor_floor(floor: usize) {
    EVICTOR_FLOOR.store(floor.max(1), Ordering::Relaxed);
}

/// The floor the periodic evictor raises a capacity to: the one [`lower_evictor_floor`] set, or
/// `default`.
pub(crate) fn evictor_floor(default: usize) -> usize {
    match EVICTOR_FLOOR.load(Ordering::Relaxed) {
        0 => default,
        floor => floor,
    }
}

/// Lowers this process's store back-off ladder ([`crate::STORE_RETRY_ATTEMPTS`]) to one wait.
/// Panics where anything in the process has read or set the ladder already, so a test calls it first, in a
/// process of its own (`lore_base::own_process!`).
pub fn retry_store_calls_once() {
    crate::STORE_RETRY_ATTEMPTS.set(1).expect(
        "call retry_store_calls_once first in the test's own process, before any store call",
    );
}

/// Counts each [`StoreTask`] running in `counters`, one per task in the order of
/// [`StoreTask::ALL`], from now on in this process.
pub fn count_store_tasks(counters: &'static [AtomicUsize]) {
    let _ = STORE_TASKS.set(counters);
}

/// Counts `task` as running until the returned guard drops, where [`count_store_tasks`] asked.
pub(crate) fn store_task(task: StoreTask) -> Option<StoreTaskRunning> {
    let counter = STORE_TASKS.get()?.get(task as usize)?;
    counter.fetch_add(1, Ordering::Relaxed);
    Some(StoreTaskRunning(counter))
}

/// A [`StoreTask`] counted as running, until dropped.
pub(crate) struct StoreTaskRunning(&'static AtomicUsize);

impl Drop for StoreTaskRunning {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A hold armed at a [`PausePoint`]: `reached` is notified when a task arrives there, which then
/// waits for `resume`.
#[derive(Default)]
pub struct Pause {
    pub reached: Notify,
    pub resume: Notify,
}

/// Holds the next task on this thread to reach `point` there until the returned pause is resumed.
/// Only that one task is held. Pauses armed at one point are taken in the order they were armed.
pub fn pause_at(point: PausePoint) -> Arc<Pause> {
    let pause = Arc::new(Pause::default());
    points(|points| points.pauses.borrow_mut().push((point, pause.clone())));
    pause
}

/// Holds this task at `point` if [`pause_at`] armed it on this thread.
pub(crate) async fn pause_point(point: PausePoint) {
    let pause = armed(|points| {
        let mut pauses = points.pauses.borrow_mut();
        let position = pauses.iter().position(|(armed, _)| *armed == point)?;
        Some(pauses.remove(position).1)
    })
    .flatten();
    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }
}

/// Whether a [`CompactResumeReadsHeld`] holds the reads of compaction resume points in this process.
static RESUME_READS_HELD: AtomicBool = AtomicBool::new(false);

/// The resume-point reads that reached the hold since the first [`hold_compact_resume_reads`].
static RESUME_READS_REACHED: AtomicUsize = AtomicUsize::new(0);

/// Wakes the resume-point reads held once the hold ends.
static RESUME_READS_RELEASED: Notify = Notify::const_new();

/// Holds every read of a compaction resume point in this process, on any thread, before it reads,
/// until the returned guard drops. The process's rather than a thread's or a task's, since a
/// compactor reads in a task of its own. Panics where another guard lives.
pub fn hold_compact_resume_reads() -> CompactResumeReadsHeld {
    assert!(
        !RESUME_READS_HELD.swap(true, Ordering::SeqCst),
        "one hold of compaction resume reads at a time"
    );
    CompactResumeReadsHeld(())
}

/// The hold [`hold_compact_resume_reads`] took, which ends as it drops.
pub struct CompactResumeReadsHeld(());

impl CompactResumeReadsHeld {
    /// The reads that reached the hold so far in this process.
    pub fn reached(&self) -> usize {
        RESUME_READS_REACHED.load(Ordering::SeqCst)
    }
}

impl Drop for CompactResumeReadsHeld {
    fn drop(&mut self) {
        RESUME_READS_HELD.store(false, Ordering::SeqCst);
        RESUME_READS_RELEASED.notify_waiters();
    }
}

/// Waits while [`hold_compact_resume_reads`] holds the reads of compaction resume points. The wait
/// is made before the hold is read again, so that a hold ending in between still wakes it.
pub(crate) async fn compact_resume_read() {
    if !RESUME_READS_HELD.load(Ordering::Acquire) {
        return;
    }
    let released = RESUME_READS_RELEASED.notified();
    RESUME_READS_REACHED.fetch_add(1, Ordering::SeqCst);
    if RESUME_READS_HELD.load(Ordering::SeqCst) {
        released.await;
    }
}

/// Makes the next `count` packfile writes on this thread fail.
pub fn fail_packfile_writes(count: usize) {
    points(|points| points.failed_writes.set(count));
}

/// Whether this packfile write fails, as [`fail_packfile_writes`] asked.
pub(crate) fn take_packfile_write_failure() -> bool {
    take_failure(|points| &points.failed_writes)
}

/// Makes the next `count` packfile syncs on this thread fail, each once it has synced.
pub fn fail_packfile_syncs(count: usize) {
    points(|points| points.failed_syncs.set(count));
}

/// How many of the packfile syncs [`fail_packfile_syncs`] asked to fail on this thread have not
/// failed yet.
pub fn packfile_sync_failures_left() -> usize {
    points(|points| points.failed_syncs.get())
}

/// The result of this packfile sync, a failure if [`fail_packfile_syncs`] asked for one.
pub(crate) fn packfile_sync_result() -> std::io::Result<()> {
    if take_failure(|points| &points.failed_syncs) {
        return Err(std::io::Error::other("packfile sync failed as asked"));
    }
    Ok(())
}

/// Makes the next `count` reads of a packfile's metadata on this thread fail, as when the packfiles
/// load.
pub fn fail_packfile_stats(count: usize) {
    points(|points| points.failed_stats.set(count));
}

/// Whether this read of a packfile's metadata fails, as [`fail_packfile_stats`] asked.
pub(crate) fn take_packfile_stat_failure() -> bool {
    take_failure(|points| &points.failed_stats)
}

/// Makes the next `count` packfile opens on this thread fail, as when no descriptor is left.
pub fn fail_packfile_opens(count: usize) {
    points(|points| points.failed_opens.set(count));
}

/// Whether this packfile open fails, as [`fail_packfile_opens`] asked.
pub(crate) fn take_packfile_open_failure() -> bool {
    take_failure(|points| &points.failed_opens)
}

/// Makes the next `count` zstd decoders this thread takes unavailable, as when no memory is left for
/// one.
pub fn fail_decoders(count: usize) {
    points(|points| points.failed_decoders.set(count));
}

/// Whether this thread gets no zstd decoder, as [`fail_decoders`] asked.
pub(crate) fn take_decoder_failure() -> bool {
    take_failure(|points| &points.failed_decoders)
}

/// Makes the next `count` attempts on this thread at opening a packfile fail transiently, as on
/// Windows while another handle holds the file without sharing writes.
pub fn fail_packfile_opens_transiently(count: usize) {
    points(|points| points.transiently_failed_opens.set(count));
}

/// Whether this attempt at opening a packfile fails transiently, as
/// [`fail_packfile_opens_transiently`] asked.
pub(crate) fn take_transient_packfile_open_failure() -> bool {
    take_failure(|points| &points.transiently_failed_opens)
}

/// Runs `hook` once, after the first attempt at the next packfile open on this thread fails
/// transiently and before the open is tried again.
pub fn on_transient_packfile_open_failure(hook: impl FnOnce() + 'static) {
    points(|points| *points.transient_open_failure_hook.borrow_mut() = Some(Box::new(hook)));
}

/// Runs the hook [`on_transient_packfile_open_failure`] set on this thread, if any.
pub(crate) fn packfile_open_failed_transiently() {
    let hook = armed(|points| points.transient_open_failure_hook.borrow_mut().take()).flatten();
    if let Some(hook) = hook {
        hook();
    }
}

/// Makes the next `count` checks on this thread of whether a store directory exists fail, as
/// when a stat meets a transient I/O error.
pub fn fail_directory_stats(count: usize) {
    points(|points| points.failed_directory_stats.set(count));
}

/// Whether this check of a store directory fails, as [`fail_directory_stats`] asked.
pub(crate) fn take_directory_stat_failure() -> bool {
    take_failure(|points| &points.failed_directory_stats)
}

/// Makes the next `count` stats on this thread of a group directory, made where nothing is at the
/// packstore's directory below it, fail, as when a stat meets a transient I/O error.
pub fn fail_group_directory_stats(count: usize) {
    points(|points| points.failed_group_directory_stats.set(count));
}

/// Whether this stat of a group directory fails, as [`fail_group_directory_stats`] asked.
pub(crate) fn take_group_directory_stat_failure() -> bool {
    take_failure(|points| &points.failed_group_directory_stats)
}

/// Whether this operation fails, taking one of the failures `failures` counts.
fn take_failure(failures: impl FnOnce(&ThreadPoints) -> &Cell<usize>) -> bool {
    armed(|points| {
        let failed = failures(points);
        let count = failed.get();
        failed.set(count.saturating_sub(1));
        count > 0
    })
    .unwrap_or(false)
}

/// Makes packfile writes on this thread treat `limit` bytes as the size limit, so that a test
/// reaches the limit without writing gigabytes. 0 restores the real limit.
pub fn limit_packfile_size(limit: u64) {
    points(|points| points.packfile_size_limit.set(limit));
}

/// The size limit [`limit_packfile_size`] set on this thread, if any.
pub(crate) fn packfile_size_limit() -> Option<u64> {
    armed(|points| points.packfile_size_limit.get()).filter(|limit| *limit != 0)
}

/// A write [`hold_packfile_write`] or [`hold_store_write`] keeps in flight: it lands only at
/// [`InFlight::complete`], and until then what it was issued with, a packfile write's buffer or
/// another write's completion, is kept, as a driver keeps it until the kernel is done with the
/// write. A task still awaiting the write then goes on with it, as it would once the driver answers;
/// one dropped before it goes on leaves what was kept to be dropped once the write has landed, as
/// the driver drops it. `issued` is notified once the write is issued.
#[derive(Default)]
pub struct InFlight {
    pub issued: Notify,
    landed: Notify,
    parked: parking_lot::Mutex<Parked>,
}

/// What an [`InFlight`] write was issued with, and whether it has landed and is awaited, under one
/// lock, so that whichever of its landing and the drop of the task awaiting it comes second drops
/// what was kept.
#[derive(Default)]
struct Parked {
    kept: Option<Box<dyn std::any::Any + Send>>,
    landed: bool,
    awaited: bool,
}

impl InFlight {
    /// Lands the write: a task awaiting it goes on with what it was issued with, and with none,
    /// that is dropped as the driver drops it once the write completes.
    pub fn complete(&self) {
        let mut parked = self.parked.lock();
        parked.landed = true;
        if parked.awaited {
            self.landed.notify_one();
        } else {
            let kept = parked.kept.take();
            drop(parked);
            drop(kept);
        }
    }

    /// Keeps `kept` and parks the write until it lands, handing `kept` back if it is a `T`.
    async fn park<T: 'static>(&self, kept: Box<dyn std::any::Any + Send>) -> Option<T> {
        struct Awaiting<'a>(&'a parking_lot::Mutex<Parked>);
        impl Drop for Awaiting<'_> {
            fn drop(&mut self) {
                let mut parked = self.0.lock();
                parked.awaited = false;
                let kept = if parked.landed {
                    parked.kept.take()
                } else {
                    None
                };
                drop(parked);
                drop(kept);
            }
        }
        {
            let mut parked = self.parked.lock();
            parked.kept = Some(kept);
            parked.awaited = true;
        }
        let _awaiting = Awaiting(&self.parked);
        self.issued.notify_one();
        self.landed.notified().await;
        let kept = self.parked.lock().kept.take()?;
        kept.downcast().ok().map(|kept| *kept)
    }
}

/// Keeps the next packfile write on this thread in flight, see [`InFlight`].
pub fn hold_packfile_write() -> Arc<InFlight> {
    hold_write(|points| &points.packfile_in_flight)
}

/// Keeps the next bucket, level file, truncate or epoch write on this thread in flight, see
/// [`InFlight`].
pub fn hold_store_write() -> Arc<InFlight> {
    hold_write(|points| &points.store_write_in_flight)
}

/// Arms `held` on this thread with a new [`InFlight`].
fn hold_write(
    held: impl FnOnce(&ThreadPoints) -> &RefCell<Option<Arc<InFlight>>>,
) -> Arc<InFlight> {
    let in_flight = Arc::new(InFlight::default());
    points(|points| *held(points).borrow_mut() = Some(in_flight.clone()));
    in_flight
}

/// Parks this packfile write until it lands, keeping a copy of `buffer` in the [`InFlight`] that
/// [`hold_packfile_write`] armed on this thread, if any.
pub(crate) async fn park_packfile_write<B: Clone + Send + 'static>(buffer: &B) {
    if let Some(in_flight) = armed(|points| points.packfile_in_flight.borrow_mut().take()).flatten()
    {
        in_flight.park::<()>(Box::new(buffer.clone())).await;
    }
}

/// Parks this write until it lands, keeping `completion` in the [`InFlight`] that
/// [`hold_store_write`] armed on this thread, if any, and hands it back.
pub(crate) async fn park_store_write<C: Send + 'static>(completion: C) -> C {
    match armed(|points| points.store_write_in_flight.borrow_mut().take()).flatten() {
        Some(in_flight) => in_flight
            .park(Box::new(completion))
            .await
            .expect("a landed write's completion is handed back"),
        None => completion,
    }
}

/// Runs `puts`, letting the puts it makes store fragments that pass only the size checks, for
/// tests of the paths that read such data. The allowance is the future's, whichever thread polls
/// it, and ends with it.
pub async fn accepting_unvalidated_puts<F: Future>(puts: F) -> F::Output {
    with_task_points(|armed| armed.unvalidated_puts = true, puts).await
}

/// Whether the running task is inside [`accepting_unvalidated_puts`].
pub(crate) fn unvalidated_puts_accepted() -> bool {
    task_armed(|armed| armed.unvalidated_puts)
}

/// Runs `read`, each attempt it makes to lock its temporary file failing as on a file system that
/// refuses advisory locks. The refusal is the future's, whichever thread polls it.
pub async fn refusing_locks<F: Future>(read: F) -> F::Output {
    with_task_points(|armed| armed.locks_refused = true, read).await
}

/// Whether the running task is inside [`refusing_locks`].
pub(crate) fn locks_refused() -> bool {
    task_armed(|armed| armed.locks_refused)
}

/// Runs `read`, notifying `waiting` each time it finds the lock of its temporary file held by
/// another read and waits to try again.
pub async fn noting_lock_waits<F: Future>(waiting: Arc<Notify>, read: F) -> F::Output {
    with_task_points(|armed| armed.lock_waits = Some(waiting), read).await
}

/// Notifies the waiter [`noting_lock_waits`] runs the task with, if any, that it waits for a lock.
pub(crate) fn note_lock_wait() {
    let _ = TASK_POINTS.try_with(|armed| {
        if let Some(waiting) = &armed.lock_waits {
            waiting.notify_one();
        }
    });
}

/// Runs `read`, each temporary file it locks found moved from its path once locked, as where other
/// reads keep renaming the files they wrote into place.
pub async fn moving_temporary_files<F: Future>(read: F) -> F::Output {
    with_task_points(|armed| armed.temporary_files_moved = true, read).await
}

/// Whether the running task is inside [`moving_temporary_files`].
pub(crate) fn temporary_files_moved() -> bool {
    task_armed(|armed| armed.temporary_files_moved)
}

/// The renames [`hold_rename_of`] holds, by the temporary file each moves. The process's rather
/// than a thread's or a task's, since the task that renames runs apart from the read.
static RENAME_HOLDS: parking_lot::Mutex<Vec<(PathBuf, Arc<Pause>)>> =
    parking_lot::Mutex::new(Vec::new());

/// How many renames [`RENAME_HOLDS`] holds, read without its lock.
static RENAME_HOLD_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Holds the next resuming read to finish the temporary file `temporary` before it renames the
/// file into place, until the returned pause is resumed. `reached` is notified once the task
/// finishing the file has removed its resume record, still holding the file's lock. The hold is the
/// process's, so `temporary` must be a path of the test's own.
pub fn hold_rename_of(temporary: PathBuf) -> Arc<Pause> {
    let pause = Arc::new(Pause::default());
    let mut holds = RENAME_HOLDS.lock();
    holds.push((temporary, pause.clone()));
    RENAME_HOLD_COUNT.fetch_add(1, Ordering::Release);
    drop(holds);
    pause
}

/// Holds the task finishing `temporary` before its rename if [`hold_rename_of`] armed it; returns
/// at once where no rename is held.
pub(crate) async fn rename_point(temporary: &Path) {
    if RENAME_HOLD_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let pause = {
        let mut holds = RENAME_HOLDS.lock();
        let position = holds.iter().position(|(armed, _)| armed == temporary);
        position.map(|position| {
            RENAME_HOLD_COUNT.fetch_sub(1, Ordering::Release);
            holds.remove(position).1
        })
    };
    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }
}

/// The directories [`count_bucket_opens_in`] counts the bucket file opens below, each with its
/// count. The process's rather than a thread's or a task's, since a store loads its buckets in
/// tasks of its own.
static BUCKET_OPEN_COUNTS: parking_lot::Mutex<Vec<(PathBuf, Arc<AtomicUsize>)>> =
    parking_lot::Mutex::new(Vec::new());

/// How many directories [`BUCKET_OPEN_COUNTS`] counts below, read without its lock.
static BUCKET_OPEN_COUNT_DIRS: AtomicUsize = AtomicUsize::new(0);

/// The bucket file opens [`count_bucket_opens_in`] counts below a directory, until dropped.
pub struct BucketOpens {
    count: Arc<AtomicUsize>,
}

impl BucketOpens {
    /// The bucket files opened, or tried, below the directory so far.
    pub fn opened(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }
}

impl Drop for BucketOpens {
    fn drop(&mut self) {
        let mut counts = BUCKET_OPEN_COUNTS.lock();
        counts.retain(|(_, count)| !Arc::ptr_eq(count, &self.count));
        BUCKET_OPEN_COUNT_DIRS.store(counts.len(), Ordering::Release);
    }
}

/// Counts each immutable-store bucket file a bucket load opens, or tries to, below `dir`, which
/// must be a directory of the test's own, until the returned count drops.
pub fn count_bucket_opens_in(dir: PathBuf) -> BucketOpens {
    let count = Arc::new(AtomicUsize::new(0));
    let mut counts = BUCKET_OPEN_COUNTS.lock();
    counts.push((dir, count.clone()));
    BUCKET_OPEN_COUNT_DIRS.store(counts.len(), Ordering::Release);
    BucketOpens { count }
}

/// Counts an open of the bucket file `path` in each count of [`count_bucket_opens_in`] whose
/// directory holds it; returns at once where none counts.
pub(crate) fn bucket_open_point(path: &Path) {
    if BUCKET_OPEN_COUNT_DIRS.load(Ordering::Relaxed) == 0 {
        return;
    }
    for (dir, count) in BUCKET_OPEN_COUNTS.lock().iter() {
        if path.starts_with(dir) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Runs `hook` once, in the next payload gate hold taken on this thread, after the hold reads the
/// epoch and before it counts itself.
pub fn interrupt_next_hold(hook: impl FnOnce() + 'static) {
    points(|points| *points.hold_interrupt.borrow_mut() = Some(Box::new(hook)));
}

/// Runs the hook [`interrupt_next_hold`] set on this thread, if any.
pub(crate) fn hold_interrupted() {
    let hook = armed(|points| points.hold_interrupt.borrow_mut().take()).flatten();
    if let Some(hook) = hook {
        hook();
    }
}

type Midpoint = Box<dyn Fn(Address, bool)>;

type UploadMidpoint = Box<dyn Fn(bool)>;

/// Records one payload decode on this thread, once a test there has armed or read a test point.
pub fn count_decode() {
    armed(|points| points.decodes.set(points.decodes.get() + 1));
}

/// Records one content hash on this thread, once a test there has armed or read a test point.
pub fn count_hash() {
    armed(|points| points.hashes.set(points.hashes.get() + 1));
}

/// Remote fetches, decodes, and hashes recorded on this thread since the last [`reset_counts`], or
/// since a test there first armed or read a test point. A test that reads them calls
/// [`reset_counts`] before the work it counts.
pub fn counts() -> (usize, usize, usize) {
    points(|points| {
        (
            points.fetches.get(),
            points.decodes.get(),
            points.hashes.get(),
        )
    })
}

/// Zeroes the counts [`counts`] reports on this thread.
pub fn reset_counts() {
    points(|points| {
        points.fetches.set(0);
        points.decodes.set(0);
        points.hashes.set(0);
    });
}

/// Makes a remote fetch of `address` on this thread answer with `fragment` and `payload`.
pub fn serve_remote(address: Address, fragment: Fragment, payload: Bytes) {
    points(|points| {
        points
            .remote
            .borrow_mut()
            .push((address, fragment, payload));
    });
}

/// What [`serve_remote`] last set up for `address` on this thread, counted as one remote fetch
/// once a test there has armed or read a test point.
pub fn remote_payload(address: Address) -> Option<(Fragment, Bytes)> {
    armed(|points| {
        points.fetches.set(points.fetches.get() + 1);
        points
            .remote
            .borrow()
            .iter()
            .rfind(|(served, _, _)| *served == address)
            .map(|(_, fragment, payload)| (*fragment, payload.clone()))
    })
    .flatten()
}

/// The fragment [`serve_remote`] last set up for `address` on this thread, as a metadata read
/// answers it: not a fetch, so not counted as one.
pub fn remote_metadata(address: Address) -> Option<Fragment> {
    armed(|points| {
        points
            .remote
            .borrow()
            .iter()
            .rfind(|(served, _, _)| *served == address)
            .map(|(_, fragment, _)| *fragment)
    })
    .flatten()
}

/// Makes every served remote fetch on this thread wait for one notification of `gate` before it
/// answers.
pub fn hold_remote_fetches(gate: Arc<Notify>) {
    points(|points| *points.gate.borrow_mut() = Some(gate));
}

/// Waits for the gate [`hold_remote_fetches`] set on this thread, if any.
pub(crate) async fn remote_gate() {
    let gate = armed(|points| points.gate.borrow().clone()).flatten();
    if let Some(gate) = gate {
        gate.notified().await;
    }
}

/// Records one caller joining a read flight as a follower on this thread, once a test there has
/// armed or read a test point.
pub(crate) fn count_follower() {
    armed(|points| points.followers.set(points.followers.get() + 1));
}

/// Callers that joined a read flight as followers on this thread since a test there first armed or
/// read a test point. A test that reads them reads them, or calls [`reset_counts`], before the work
/// it counts.
pub fn followers() -> usize {
    points(|points| points.followers.get())
}

/// How many writes waited in `stored_in_flight` for a store write of an address in flight, by
/// address, in the whole process, for each address [`count_write_followers_of`] names.
static WRITE_FOLLOWERS: parking_lot::Mutex<std::collections::BTreeMap<Address, usize>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());
/// Whether [`count_write_followers_of`] has named an address, so that a process that names none
/// counts nothing.
static COUNTING_WRITE_FOLLOWERS: AtomicBool = AtomicBool::new(false);

/// Counts the writes of `address` that wait for a store write of it in flight from now on.
pub fn count_write_followers_of(address: Address) {
    WRITE_FOLLOWERS.lock().entry(address).or_default();
    COUNTING_WRITE_FOLLOWERS.store(true, Ordering::Release);
}

/// Records one write of `address` waiting in `stored_in_flight` for a store write of it in flight,
/// where [`count_write_followers_of`] named `address`.
pub(crate) fn count_write_follower(address: Address) {
    if !COUNTING_WRITE_FOLLOWERS.load(Ordering::Relaxed) {
        return;
    }
    if let Some(count) = WRITE_FOLLOWERS.lock().get_mut(&address) {
        *count += 1;
    }
}

/// The writes of `address` that waited in `stored_in_flight` for a store write of it in flight,
/// counted as they start waiting, in the whole process, since [`count_write_followers_of`] named
/// it.
pub fn write_followers(address: Address) -> usize {
    WRITE_FOLLOWERS.lock().get(&address).copied().unwrap_or(0)
}

/// Runs `hook` inside every store in-flight guard this thread drops, between its landed count and
/// the removal of its entry, with the guard's address and whether its entry is still in flight,
/// until [`clear_guard_midpoint`].
pub fn set_guard_midpoint(hook: impl Fn(Address, bool) + 'static) {
    points(|points| *points.midpoint.borrow_mut() = Some(Box::new(hook)));
}

/// Stops running the hook [`set_guard_midpoint`] set on this thread.
pub fn clear_guard_midpoint() {
    points(|points| *points.midpoint.borrow_mut() = None);
}

/// Runs the hook [`set_guard_midpoint`] set on this thread for a guard of `address`, telling it
/// whether the entry is still in flight as `in_flight` answers.
pub(crate) fn guard_midpoint(address: Address, in_flight: impl FnOnce() -> bool) {
    armed(|points| {
        if let Some(hook) = points.midpoint.borrow().as_ref() {
            hook(address, in_flight());
        }
    });
}

/// Runs `hook` inside every upload guard this thread drops, between the removal of its entry and
/// its outcome going out, with whether its entry is still in flight, until
/// [`clear_upload_midpoint`].
pub fn set_upload_midpoint(hook: impl Fn(bool) + 'static) {
    points(|points| *points.upload_midpoint.borrow_mut() = Some(Box::new(hook)));
}

/// Stops running the hook [`set_upload_midpoint`] set on this thread.
pub fn clear_upload_midpoint() {
    points(|points| *points.upload_midpoint.borrow_mut() = None);
}

/// Runs the hook [`set_upload_midpoint`] set on this thread, telling it whether the upload's entry
/// is still in flight as `in_flight` answers.
pub(crate) fn upload_midpoint(in_flight: impl FnOnce() -> bool) {
    armed(|points| {
        if let Some(hook) = points.upload_midpoint.borrow().as_ref() {
            hook(in_flight());
        }
    });
}

/// Makes a remote resolve of `key` on this thread answer with `resolved` and its root.
pub fn serve_remote_resolved(key: Hash, resolved: Hash, fragment: Fragment, payload: Bytes) {
    points(|points| {
        points
            .resolved
            .borrow_mut()
            .push((key, resolved, fragment, payload));
    });
}

/// What [`serve_remote_resolved`] last set up for `key` on this thread, counted as one remote
/// fetch once a test there has armed or read a test point.
pub fn remote_resolved(key: Hash) -> Option<(Hash, Fragment, Bytes)> {
    armed(|points| {
        points.fetches.set(points.fetches.get() + 1);
        points
            .resolved
            .borrow()
            .iter()
            .rfind(|(served, ..)| *served == key)
            .map(|(_, resolved, fragment, payload)| (*resolved, *fragment, payload.clone()))
    })
    .flatten()
}

/// How a [`HoldingStore`] answers a `get_into` whose memory it holds.
#[derive(Clone, Copy)]
pub enum HeldAnswer {
    /// Never, as a read dropped while an operation it started is in flight never sees it end.
    Never,
    /// That it placed the payload, leaving the holder of the memory to write it.
    Placed,
}

/// Delegating store that holds the memory of every `get_into` of one address past the read's
/// future, as an I/O operation does, and holds every `put` of that address open. The memory and
/// the puts go to the [`Holds`] [`HoldingStore::wrap`] returns, and the read is answered as its
/// [`HeldAnswer`] says.
pub struct HoldingStore {
    inner: Arc<dyn crate::immutable_store::ImmutableStore>,
    address: Address,
    answer: HeldAnswer,
    held: tokio::sync::mpsc::UnboundedSender<crate::CallerBuffer>,
    puts: tokio::sync::mpsc::UnboundedSender<HeldPut>,
}

/// What a [`HoldingStore`] holds: the memory of its reads, and its puts.
pub struct Holds {
    /// The memory of each `get_into` of the address.
    pub buffers: tokio::sync::mpsc::UnboundedReceiver<crate::CallerBuffer>,
    /// Each `put` of the address.
    pub puts: tokio::sync::mpsc::UnboundedReceiver<HeldPut>,
}

/// A `put` a [`HoldingStore`] holds open, with its payload. The put goes on to the store the holder
/// wraps once this is dropped. A put whose [`Holds::puts`] is dropped goes on at once.
pub struct HeldPut {
    /// The payload the put was given.
    pub payload: Option<Bytes>,
    _release: tokio::sync::oneshot::Sender<()>,
}

impl HoldingStore {
    /// `inner`, holding the memory of every `get_into` of `address` and every `put` of it, and
    /// where they go.
    pub fn wrap(
        inner: Arc<dyn crate::immutable_store::ImmutableStore>,
        address: Address,
        answer: HeldAnswer,
    ) -> (Arc<dyn crate::immutable_store::ImmutableStore>, Holds) {
        let (held, buffers) = tokio::sync::mpsc::unbounded_channel();
        let (puts, held_puts) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(HoldingStore {
            inner,
            address,
            answer,
            held,
            puts,
        });
        (
            store,
            Holds {
                buffers,
                puts: held_puts,
            },
        )
    }
}

#[async_trait::async_trait]
impl crate::immutable_store::ImmutableStore for HoldingStore {
    /// Joins the claim of the store this one wraps.
    async fn hold_for_command(
        self: Arc<Self>,
    ) -> Result<Option<crate::local::store_lock::StoreGuard>, crate::immutable_store::StoreError>
    {
        self.inner.clone().hold_for_command().await
    }

    fn store_lock(&self) -> Option<Arc<crate::local::store_lock::StoreLock>> {
        self.inner.store_lock()
    }

    /// Joins the task claim of the store this one wraps.
    async fn hold_for_task(
        self: Arc<Self>,
    ) -> Result<Option<crate::local::store_lock::StoreGuard>, crate::immutable_store::StoreError>
    {
        self.inner.clone().hold_for_task().await
    }

    async fn get(
        self: Arc<Self>,
        partition: crate::types::Partition,
        address: Address,
    ) -> Result<crate::store_types::StoreGetData, crate::immutable_store::StoreError> {
        self.inner.clone().get(partition, address).await
    }

    async fn get_into(
        self: Arc<Self>,
        partition: crate::types::Partition,
        address: Address,
        dst: &mut crate::CallerBuffer,
    ) -> Result<(Fragment, crate::store_types::PayloadRead), crate::immutable_store::StoreError>
    {
        if address != self.address {
            return self.inner.clone().get_into(partition, address, dst).await;
        }
        match self.answer {
            HeldAnswer::Never => {
                let _ = self.held.send(dst.split_off(0));
                std::future::pending().await
            }
            HeldAnswer::Placed => {
                let stored = self.inner.clone().get_metadata(partition, address).await?;
                let _ = self.held.send(dst.split_off(0));
                Ok((stored.fragment, crate::store_types::PayloadRead::IntoBuffer))
            }
        }
    }

    fn is_local(&self) -> bool {
        self.inner.is_local()
    }

    async fn get_metadata(
        self: Arc<Self>,
        partition: crate::types::Partition,
        address: Address,
    ) -> Result<crate::store_types::StoreGetData, crate::immutable_store::StoreError> {
        self.inner.clone().get_metadata(partition, address).await
    }

    async fn query(
        self: Arc<Self>,
        partition: crate::types::Partition,
        addresses: &[Address],
        results: &mut [crate::store_types::StoreMatchResult],
    ) -> Result<(), crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .query(partition, addresses, results)
            .await
    }

    async fn put(
        self: Arc<Self>,
        partition: crate::types::Partition,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
        force: bool,
    ) -> Result<(), crate::immutable_store::StoreError> {
        if address == self.address {
            let (release, released) = tokio::sync::oneshot::channel();
            let _ = self.puts.send(HeldPut {
                payload: payload.clone(),
                _release: release,
            });
            let _ = released.await;
        }
        self.inner
            .clone()
            .put(partition, address, fragment, payload, force)
            .await
    }

    async fn obliterate(
        self: Arc<Self>,
        partition: crate::types::Partition,
        address: Address,
        stats: Arc<crate::store_types::StoreObliterateStats>,
    ) -> Result<(), crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .obliterate(partition, address, stats)
            .await
    }

    async fn evict(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<crate::gc_event::GcEventSinkRef>,
    ) -> Result<usize, crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .evict(max_capacity, sync_data, sink)
            .await
    }

    async fn compact(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<crate::gc_event::GcEventSinkRef>,
    ) -> Result<Option<usize>, crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .compact(max_size, at, sync_data, sink)
            .await
    }

    async fn evict_waiting_for_store(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<crate::gc_event::GcEventSinkRef>,
    ) -> Result<usize, crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .evict_waiting_for_store(max_capacity, sync_data, sink)
            .await
    }

    async fn compact_waiting_for_store(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<crate::gc_event::GcEventSinkRef>,
    ) -> Result<Option<usize>, crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .compact_waiting_for_store(max_size, at, sync_data, sink)
            .await
    }

    fn compact_resume_file(&self) -> Option<PathBuf> {
        self.inner.compact_resume_file()
    }

    fn max_query_batch(&self) -> Option<usize> {
        self.inner.max_query_batch()
    }

    async fn flush(
        self: Arc<Self>,
        options: FlushOptions,
    ) -> Result<(), crate::immutable_store::StoreError> {
        self.inner.clone().flush(options).await
    }

    async fn verify(self: Arc<Self>, heal: bool) -> Result<(), crate::immutable_store::StoreError> {
        self.inner.clone().verify(heal).await
    }

    async fn copy(
        self: Arc<Self>,
        source_partition: crate::types::Partition,
        source_address: Address,
        destination_partition: crate::types::Partition,
        destination_context: crate::types::Context,
        behavior: crate::immutable_store::CopyBehavior,
    ) -> Result<(), crate::immutable_store::StoreError> {
        self.inner
            .clone()
            .copy(
                source_partition,
                source_address,
                destination_partition,
                destination_context,
                behavior,
            )
            .await
    }
}

/// A call a [`HookedStore`] shows its hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreCall {
    Load,
    Store,
    CompareAndSwap,
    List,
    /// The end of a listing, once every pair the wrapped store listed has been forwarded.
    ListEnd,
}

/// Runs before a [`HookedStore`] forwards a call, with the key and key type the call names, and a
/// zero key for a list. An error fails the call, which then reaches no store. Runs again with
/// [`StoreCall::ListEnd`] at the end of a listing that ended without an error, where an error ends
/// the listing with it, after the pairs it listed.
type Hook = Box<dyn Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync>;

/// Awaited after a [`HookedStore`] forwards a load, store or compare-and-swap that the store
/// answers without an error, with the store it wraps, the partition, and the key and key type the
/// call names. An error fails the call in place of the store's answer.
pub type Answered = Box<
    dyn Fn(
            Arc<dyn MutableStore>,
            Partition,
            StoreCall,
            Hash,
            KeyType,
        ) -> BoxFuture<'static, Result<(), StoreError>>
        + Send
        + Sync,
>;

/// Run after a [`HookedStore`] forwards a flush that the store answers without an error.
type Flushed = Box<dyn Fn() + Send + Sync>;

/// A mutable store that forwards every call to `inner`, after its hook sees each load, store,
/// compare-and-swap and list, and the end of each listing, and before its `answered` hook, if
/// any, sees each load, store and compare-and-swap the store answers without an error, and its
/// `flushed` hook, if any, each flush. One that keeps zero keys answers a load of a key `inner`
/// holds no value for with zero, where `inner` answers `AddressNotFound`, as a store that keeps a
/// key set to zero answers. One that gives up listings ends each listing of its key type with
/// [`SlowDown`](lore_base::error::SlowDown) after its count of pairs.
pub struct HookedStore {
    inner: Arc<dyn MutableStore>,
    hook: Hook,
    answered: Option<Answered>,
    flushed: Option<Flushed>,
    keeps_zero_keys: bool,
    /// The key type whose listings give up, and after how many pairs.
    gives_up: Option<(KeyType, usize)>,
}

impl HookedStore {
    /// `inner`, with `hook` run before each load, store, compare-and-swap and list it forwards and
    /// at the end of each listing, and `answered`, if any, after each load, store and
    /// compare-and-swap the store answers without an error.
    pub fn wrap(
        inner: Arc<dyn MutableStore>,
        hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
        answered: Option<Answered>,
    ) -> Arc<Self> {
        Self::hooked(inner, Box::new(hook), answered, None)
    }

    /// [`wrap`](Self::wrap), with `flushed` also run after each flush the store answers without an
    /// error.
    pub fn wrap_flushing(
        inner: Arc<dyn MutableStore>,
        hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
        answered: Option<Answered>,
        flushed: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::hooked(inner, Box::new(hook), answered, Some(Box::new(flushed)))
    }

    fn hooked(
        inner: Arc<dyn MutableStore>,
        hook: Hook,
        answered: Option<Answered>,
        flushed: Option<Flushed>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook,
            answered,
            flushed,
            keeps_zero_keys: false,
            gives_up: None,
        })
    }

    /// `inner`, keeping zero keys: a load of a key `inner` holds no value for answers zero.
    pub fn keeping_zero_keys(inner: Arc<dyn MutableStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook: Box::new(|_, _, _| Ok(())),
            answered: None,
            flushed: None,
            keeps_zero_keys: true,
            gives_up: None,
        })
    }

    /// `inner`, giving up each listing of `key_type`: the listing ends with
    /// [`SlowDown`](lore_base::error::SlowDown) after every pair `inner` lists.
    pub fn giving_up_listing(inner: Arc<dyn MutableStore>, key_type: KeyType) -> Arc<Self> {
        Self::giving_up_listing_after(inner, key_type, usize::MAX)
    }

    /// `inner`, giving up each listing of `key_type` after its first `pairs` pairs, or after every
    /// pair `inner` lists where it lists fewer: the listing ends there with
    /// [`SlowDown`](lore_base::error::SlowDown).
    pub fn giving_up_listing_after(
        inner: Arc<dyn MutableStore>,
        key_type: KeyType,
        pairs: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook: Box::new(|_, _, _| Ok(())),
            answered: None,
            flushed: None,
            keeps_zero_keys: false,
            gives_up: Some((key_type, pairs)),
        })
    }

    /// Runs the `answered` hook, if any, on a call the store answered without an error.
    async fn answered(
        &self,
        partition: Partition,
        call: StoreCall,
        key: Hash,
        key_type: KeyType,
    ) -> Result<(), StoreError> {
        match &self.answered {
            Some(answered) => answered(self.inner.clone(), partition, call, key, key_type).await,
            None => Ok(()),
        }
    }
}

/// An `answered` hook for [`HookedStore::wrap`] that awaits the future `hook` returns.
pub fn answered<Answer>(
    hook: impl Fn(Arc<dyn MutableStore>, Partition, StoreCall, Hash, KeyType) -> Answer
    + Send
    + Sync
    + 'static,
) -> Option<Answered>
where
    Answer: Future<Output = Result<(), StoreError>> + Send + 'static,
{
    Some(Box::new(
        move |inner: Arc<dyn MutableStore>,
              partition: Partition,
              call: StoreCall,
              key: Hash,
              key_type: KeyType|
              -> BoxFuture<'static, Result<(), StoreError>> {
            Box::pin(hook(inner, partition, call, key, key_type))
        },
    ))
}

#[async_trait::async_trait]
impl MutableStore for HookedStore {
    async fn hold_for_command(self: Arc<Self>) -> Result<Option<StoreGuard>, StoreError> {
        self.inner.clone().hold_for_command().await
    }

    fn stored_typed_key(&self, key: Hash, key_type: KeyType) -> Hash {
        self.inner.stored_typed_key(key, key_type)
    }

    fn try_join_claim(&self) -> Option<StoreGuard> {
        self.inner.try_join_claim()
    }

    async fn load(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        key_type: KeyType,
    ) -> Result<Hash, StoreError> {
        (self.hook)(StoreCall::Load, key, key_type)?;
        let value = match self.inner.clone().load(partition, key, key_type).await {
            Err(err) if self.keeps_zero_keys && err.is_address_not_found() => Hash::default(),
            loaded => loaded?,
        };
        self.answered(partition, StoreCall::Load, key, key_type)
            .await?;
        Ok(value)
    }

    async fn store(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<(), StoreError> {
        (self.hook)(StoreCall::Store, key, key_type)?;
        self.inner
            .clone()
            .store(partition, key, value, key_type)
            .await?;
        self.answered(partition, StoreCall::Store, key, key_type)
            .await
    }

    async fn compare_and_swap(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        expected: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<Hash, StoreError> {
        (self.hook)(StoreCall::CompareAndSwap, key, key_type)?;
        let held = self
            .inner
            .clone()
            .compare_and_swap(partition, key, expected, value, key_type)
            .await?;
        self.answered(partition, StoreCall::CompareAndSwap, key, key_type)
            .await?;
        Ok(held)
    }

    async fn list(
        self: Arc<Self>,
        partition: Partition,
        key_type: KeyType,
        consistency: ReadConsistency,
    ) -> Result<KeyValueStream, StoreError> {
        (self.hook)(StoreCall::List, Hash::default(), key_type)?;
        let mut listed = self
            .inner
            .clone()
            .list(partition, key_type, consistency)
            .await?;
        let gives_up_after = match self.gives_up {
            Some((listed_type, pairs)) if listed_type == key_type => Some(pairs),
            _ => None,
        };
        Ok(KeyValueStream::spawn(move |sender| async move {
            let mut sent = 0;
            loop {
                if gives_up_after == Some(sent) {
                    return Err(StoreError::from(lore_base::error::SlowDown));
                }
                let Some(pair) = listed.next().await else {
                    break;
                };
                if sender.send(pair?).is_err() {
                    return Ok(());
                }
                sent += 1;
            }
            if gives_up_after.is_some() {
                return Err(StoreError::from(lore_base::error::SlowDown));
            }
            (self.hook)(StoreCall::ListEnd, Hash::default(), key_type)
        }))
    }

    async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), StoreError> {
        self.inner.clone().flush(options).await?;
        if let Some(flushed) = &self.flushed {
            flushed();
        }
        Ok(())
    }
}

/// What a store answers a read of one content address in a test of failing reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadFault {
    /// The read fails with an internal error.
    Failed,
    /// Every try of the read answers `SlowDown`.
    Throttled,
    /// The store holds a payload a byte shorter than the content its fragment claims.
    Damaged,
    /// The store doesn't hold the content.
    Absent,
}

impl ReadFault {
    /// `store`, its reads of `address` in `partition` answering as `self` says. Damaged content is
    /// written over the content `store` holds there.
    pub async fn apply(
        self,
        store: Arc<dyn ImmutableStore>,
        partition: Partition,
        address: Address,
    ) -> Arc<dyn ImmutableStore> {
        let failure = match self {
            Self::Failed => StoreError::internal("a read the test fails"),
            Self::Throttled => StoreError::from(lore_base::error::SlowDown),
            Self::Absent => StoreError::from(lore_base::error::AddressNotFound::from(address)),
            Self::Damaged => {
                let held = store
                    .clone()
                    .get(partition, address)
                    .await
                    .expect("the store holds the content to damage");
                let size_content = held.fragment.size_content;
                let short = Bytes::from(vec![0xff; size_content as usize - 1]);
                let claiming_more = Fragment {
                    flags: 0,
                    size_payload: short.len() as u32,
                    size_content,
                };
                accepting_unvalidated_puts(store.clone().put(
                    partition,
                    address,
                    claiming_more,
                    Some(short),
                    true,
                ))
                .await
                .expect("writing the damaged payload");
                return store;
            }
        };
        HookedImmutableStore::wrap(store, move |call, read_partition, read| {
            if call == ImmutableCall::Get && (read_partition, read) == (partition, address) {
                return Err(failure.clone());
            }
            Ok(())
        })
    }
}

/// A content call a [`HookedImmutableStore`] shows its hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImmutableCall {
    /// A payload read, through `get` or `get_into`.
    Get,
    GetMetadata,
    /// A query, shown once for each address it names.
    Query,
    Put,
    /// A copy, shown with its source partition and address.
    Copy,
    Obliterate,
    Heal,
}

/// Runs before a [`HookedImmutableStore`] forwards a content call, with the call and the partition
/// and address it names. An error fails the call, which then reaches no store.
type ImmutableHook =
    Box<dyn Fn(ImmutableCall, Partition, Address) -> Result<(), StoreError> + Send + Sync>;

/// Changes the description a [`HookedImmutableStore`] answers for an address, after its inner store
/// answers it.
type DescribeHook = Box<dyn Fn(Address, &mut StoreGetData) + Send + Sync>;

/// Which content calls a [`CallGate`] holds: a call and an address it names.
type GatePredicate = Box<dyn Fn(ImmutableCall, Address) -> bool + Send + Sync>;

/// Holds each read, description or query a [`HookedImmutableStore`] forwards that its predicate
/// takes, until [`CallGate::open`], and counts the calls it holds.
pub struct CallGate {
    holds: GatePredicate,
    held: std::sync::atomic::AtomicUsize,
    opened: tokio::sync::watch::Sender<bool>,
}

impl CallGate {
    /// A gate holding each call whose kind and one of whose addresses `holds` takes.
    pub fn new(
        holds: impl Fn(ImmutableCall, Address) -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            holds: Box::new(holds),
            held: std::sync::atomic::AtomicUsize::new(0),
            opened: tokio::sync::watch::Sender::new(false),
        })
    }

    /// How many calls the gate holds.
    pub fn held(&self) -> usize {
        self.held.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Lets each call held, and each later call, through.
    pub fn open(&self) {
        self.opened.send_replace(true);
    }

    /// Waits until the gate opens where it holds `call` of one of `addresses`.
    async fn pass(&self, call: ImmutableCall, addresses: &[Address]) {
        let mut opened = self.opened.subscribe();
        if *opened.borrow() || !addresses.iter().any(|address| (self.holds)(call, *address)) {
            return;
        }
        self.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = opened.wait_for(|opened| *opened).await;
        self.held.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// An immutable store that forwards every call to `inner`, after its hook sees each content call
/// ([`ImmutableCall`]) and its gate, if any, lets it through, and answers each description as its
/// description hook, if any, changes it.
pub struct HookedImmutableStore {
    inner: Arc<dyn ImmutableStore>,
    hook: ImmutableHook,
    max_query_batch: Option<usize>,
    gate: Option<Arc<CallGate>>,
    describe: Option<DescribeHook>,
}

impl HookedImmutableStore {
    /// `inner`, with `hook` run before each content call it forwards.
    pub fn wrap(
        inner: Arc<dyn ImmutableStore>,
        hook: impl Fn(ImmutableCall, Partition, Address) -> Result<(), StoreError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Self::wrap_with_query_batch(inner, None, hook)
    }

    /// [`Self::wrap`], reporting `max_query_batch` as its largest query and refusing a larger one
    /// with `Oversized`, where it is set.
    pub fn wrap_with_query_batch(
        inner: Arc<dyn ImmutableStore>,
        max_query_batch: Option<usize>,
        hook: impl Fn(ImmutableCall, Partition, Address) -> Result<(), StoreError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Self::wrap_gated(inner, max_query_batch, None, hook)
    }

    /// [`Self::wrap_with_query_batch`], each read, description and query also passing `gate`, where
    /// it is set.
    pub fn wrap_gated(
        inner: Arc<dyn ImmutableStore>,
        max_query_batch: Option<usize>,
        gate: Option<Arc<CallGate>>,
        hook: impl Fn(ImmutableCall, Partition, Address) -> Result<(), StoreError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook: Box::new(hook),
            max_query_batch,
            gate,
            describe: None,
        })
    }

    /// [`Self::wrap_gated`], each description `inner` answers changed by `describe` before it is
    /// answered.
    pub fn wrap_describing(
        inner: Arc<dyn ImmutableStore>,
        max_query_batch: Option<usize>,
        gate: Option<Arc<CallGate>>,
        hook: impl Fn(ImmutableCall, Partition, Address) -> Result<(), StoreError>
        + Send
        + Sync
        + 'static,
        describe: impl Fn(Address, &mut StoreGetData) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hook: Box::new(hook),
            max_query_batch,
            gate,
            describe: Some(Box::new(describe)),
        })
    }

    /// Waits for the gate, if any, to let `call` of `addresses` through.
    async fn pass(&self, call: ImmutableCall, addresses: &[Address]) {
        if let Some(gate) = &self.gate {
            gate.pass(call, addresses).await;
        }
    }
}

#[async_trait::async_trait]
impl ImmutableStore for HookedImmutableStore {
    fn is_local(&self) -> bool {
        self.inner.is_local()
    }

    async fn hold_for_command(self: Arc<Self>) -> Result<Option<StoreGuard>, StoreError> {
        self.inner.clone().hold_for_command().await
    }

    fn try_join_claim(&self) -> Option<StoreGuard> {
        self.inner.try_join_claim()
    }

    fn store_lock(&self) -> Option<Arc<StoreLock>> {
        self.inner.store_lock()
    }

    fn hold_correlation(&self, correlation_id: &str) -> Option<CorrelationHold> {
        self.inner.hold_correlation(correlation_id)
    }

    async fn hold_for_task(self: Arc<Self>) -> Result<Option<StoreGuard>, StoreError> {
        self.inner.clone().hold_for_task().await
    }

    fn isolates_partitions(&self) -> bool {
        self.inner.isolates_partitions()
    }

    fn read_scope(&self) -> StoreMatch {
        self.inner.read_scope()
    }

    fn query_scope(&self) -> StoreMatch {
        self.inner.query_scope()
    }

    async fn get(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        (self.hook)(ImmutableCall::Get, partition, address)?;
        self.pass(ImmutableCall::Get, &[address]).await;
        self.inner.clone().get(partition, address).await
    }

    async fn get_into(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
        dst: &mut CallerBuffer,
    ) -> Result<(Fragment, PayloadRead), StoreError> {
        (self.hook)(ImmutableCall::Get, partition, address)?;
        self.pass(ImmutableCall::Get, &[address]).await;
        self.inner.clone().get_into(partition, address, dst).await
    }

    async fn is_available(self: Arc<Self>, timeout: Duration) -> bool {
        self.inner.clone().is_available(timeout).await
    }

    async fn query(
        self: Arc<Self>,
        partition: Partition,
        addresses: &[Address],
        results: &mut [StoreMatchResult],
    ) -> Result<(), StoreError> {
        if let Some(max) = self.max_query_batch
            && addresses.len() > max
        {
            return Err(StoreError::from(crate::errors::Oversized {
                context: format!("a query of {} addresses, over {max}", addresses.len()),
            }));
        }
        for address in addresses {
            (self.hook)(ImmutableCall::Query, partition, *address)?;
        }
        self.pass(ImmutableCall::Query, addresses).await;
        self.inner
            .clone()
            .query(partition, addresses, results)
            .await
    }

    async fn get_metadata(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        (self.hook)(ImmutableCall::GetMetadata, partition, address)?;
        self.pass(ImmutableCall::GetMetadata, &[address]).await;
        let mut described = self.inner.clone().get_metadata(partition, address).await?;
        if let Some(describe) = &self.describe {
            describe(address, &mut described);
        }
        Ok(described)
    }

    async fn put(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
        force: bool,
    ) -> Result<(), StoreError> {
        (self.hook)(ImmutableCall::Put, partition, address)?;
        self.inner
            .clone()
            .put(partition, address, fragment, payload, force)
            .await
    }

    async fn obliterate(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
        stats: Arc<StoreObliterateStats>,
    ) -> Result<(), StoreError> {
        (self.hook)(ImmutableCall::Obliterate, partition, address)?;
        self.inner
            .clone()
            .obliterate(partition, address, stats)
            .await
    }

    async fn evict(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<GcEventSinkRef>,
    ) -> Result<usize, StoreError> {
        self.inner
            .clone()
            .evict(max_capacity, sync_data, sink)
            .await
    }

    async fn compact(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<GcEventSinkRef>,
    ) -> Result<Option<usize>, StoreError> {
        self.inner
            .clone()
            .compact(max_size, at, sync_data, sink)
            .await
    }

    async fn evict_waiting_for_store(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<GcEventSinkRef>,
    ) -> Result<usize, StoreError> {
        self.inner
            .clone()
            .evict_waiting_for_store(max_capacity, sync_data, sink)
            .await
    }

    async fn compact_waiting_for_store(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<GcEventSinkRef>,
    ) -> Result<Option<usize>, StoreError> {
        self.inner
            .clone()
            .compact_waiting_for_store(max_size, at, sync_data, sink)
            .await
    }

    fn compact_resume_file(&self) -> Option<PathBuf> {
        self.inner.compact_resume_file()
    }

    async fn load_index(self: Arc<Self>) -> Result<(), StoreError> {
        self.inner.clone().load_index().await
    }

    async fn stop_gc(self: Arc<Self>, terminate: bool) {
        self.inner.clone().stop_gc(terminate).await;
    }

    fn max_query_batch(&self) -> Option<usize> {
        self.max_query_batch
            .or_else(|| self.inner.max_query_batch())
    }

    async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), StoreError> {
        self.inner.clone().flush(options).await
    }

    async fn fragment_count(self: Arc<Self>) -> Option<usize> {
        self.inner.clone().fragment_count().await
    }

    async fn verify(self: Arc<Self>, heal: bool) -> Result<(), StoreError> {
        self.inner.clone().verify(heal).await
    }

    async fn heal(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
    ) -> Result<HealResult, StoreError> {
        (self.hook)(ImmutableCall::Heal, partition, address)?;
        self.inner.clone().heal(partition, address).await
    }

    async fn settle(self: Arc<Self>, partition: Partition, address: Address) {
        self.inner.clone().settle(partition, address).await;
    }

    async fn copy(
        self: Arc<Self>,
        source_partition: Partition,
        source_address: Address,
        destination_partition: Partition,
        destination_context: Context,
        behavior: CopyBehavior,
    ) -> Result<(), StoreError> {
        (self.hook)(ImmutableCall::Copy, source_partition, source_address)?;
        self.inner
            .clone()
            .copy(
                source_partition,
                source_address,
                destination_partition,
                destination_context,
                behavior,
            )
            .await
    }
}

/// The size of a leaf [`put_leaf`] stores.
pub const LEAF_SIZE: u64 = 100;

/// Stores `payload` in `partition` of `store` as a fragment with `flags` declaring `size_content`
/// bytes, at the address of its hash, and returns the address.
pub async fn put_fragment(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    payload: Vec<u8>,
    flags: u32,
    size_content: u64,
) -> Address {
    let address = Address::zero_context_hash(crate::hash::hash_slice(&payload));
    store
        .clone()
        .put(
            partition,
            address,
            Fragment {
                flags,
                size_payload: payload.len() as u32,
                size_content,
            },
            Some(Bytes::from(payload)),
            false,
        )
        .await
        .expect("store a fragment");
    address
}

/// The hash of a leaf of [`LEAF_SIZE`] bytes that `seed` makes distinct, stored in `partition` of
/// `store` where `stored` is set.
pub async fn put_leaf(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    seed: u64,
    stored: bool,
) -> Hash {
    let mut payload = vec![0u8; LEAF_SIZE as usize];
    payload[..8].copy_from_slice(&seed.to_le_bytes());
    if !stored {
        return crate::hash::hash_slice(&payload);
    }
    put_fragment(store, partition, payload, 0, LEAF_SIZE)
        .await
        .hash
}

/// Stores in `partition` of `store` a fragment list of `entries`, each a hash and its offset,
/// declaring `size_content` bytes, and returns its address.
pub async fn put_list(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    entries: &[(Hash, u64)],
    size_content: u64,
) -> Address {
    use zerocopy::IntoBytes;

    let references: Vec<crate::types::FragmentReference> = entries
        .iter()
        .map(|&(hash, offset_content)| crate::types::FragmentReference {
            hash,
            offset_content,
        })
        .collect();
    put_fragment(
        store,
        partition,
        references.as_bytes().to_vec(),
        crate::fragment_flags::FragmentFlags::PayloadFragmented.bits(),
        size_content,
    )
    .await
}
