// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Probes a test reads and arms inside the library, points where it stops a branch write, and
//! fixtures tests build on, built with the `test-util` feature.

use std::cell::Cell;
use std::cell::OnceCell;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use lore_base::error::NoRemote;
use lore_base::types::Context;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::WriteOptions;
use lore_transport::ProtocolError;
use tokio::sync::Notify;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::fs::filesystem_provider::FsError;
use crate::instance;
use crate::instance::InstanceId;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::repository::DOT_LORE;
use crate::repository::INSTANCE;
use crate::repository::RemoteState;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryContextCreationArgs;
use crate::repository::RepositoryWriteToken;
use crate::state::State;
use crate::state::StateData;

/// A path-less context on fresh in-memory stores whose remote is in `state`, so everything but
/// the remote is valid.
pub async fn context_with_state(state: RemoteState) -> Arc<RepositoryContext> {
    context_built(state, |context| context).await
}

/// [`context_with_state`] with `build` applied, for a context set up through its builders.
pub async fn context_built(
    state: RemoteState,
    build: impl FnOnce(RepositoryContext) -> RepositoryContext,
) -> Arc<RepositoryContext> {
    let (immutable, mutable) = crate::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    Arc::new(build(RepositoryContext::new_with_state(
        None,
        immutable,
        mutable,
        crate::lore::RepositoryId::default(),
        crate::instance::InstanceId::default(),
        state,
        Arc::default(),
        None,
    )))
}

/// Registers a new instance of `repository` in the stores `immutable` and `mutable` at `dir`, with
/// `branch` and `revision` as its current branch and revision, and writes `<dir>/.lore/instance`
/// holding its id, so the registration reads as live. Returns the instance's id. The writes run
/// in the caller's execution context.
pub async fn register_live_instance(
    immutable: Arc<dyn ImmutableStore>,
    mutable: Arc<dyn MutableStore>,
    repository: RepositoryId,
    branch: BranchId,
    revision: Hash,
    dir: &Path,
) -> InstanceId {
    let instance_id = InstanceId::generate();
    let context = Arc::new(
        RepositoryContext::new(RepositoryContextCreationArgs {
            paths: None,
            immutable_store: immutable,
            mutable_store: mutable,
            id: repository,
            instance_id,
            remote: Err(ProtocolError::from(NoRemote)),
            filter: Arc::default(),
            filesystem_provider: None,
        })
        .with_write_token(RepositoryWriteToken::acquire(dir).await),
    );
    instance::register_instance(&context, instance_id, &dir.display().to_string())
        .await
        .expect("registers the instance");
    instance::store_current_anchor_branch(&context, branch)
        .await
        .expect("stores the current branch");
    instance::store_current_anchor(&context, revision)
        .await
        .expect("stores the current revision");
    let dot_lore = dir.join(DOT_LORE);
    lore_io::IoDriver::global()
        .create_dir_all(&dot_lore)
        .await
        .expect("creates the Lore directory");
    instance_id
        .write_to_file(dot_lore.join(INSTANCE))
        .await
        .expect("writes the instance file");
    instance_id
}

/// Writes through `repository` a revision numbered `number` whose self parent is `parent` and whose
/// metadata hash is `metadata`, and returns its hash.
pub async fn write_state_revision(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    number: u64,
    metadata: Hash,
) -> Hash {
    let token = repository
        .try_write_token()
        .expect("the context carries a write token");
    let state = State::new();
    state.set_parent_self(parent);
    state.set_revision_number(number);
    state.set_metadata_hash(metadata);
    state
        .serialize(repository.clone(), token)
        .await
        .expect("writes the revision state")
}

/// Writes through `repository` a blob of a revision state's size that is not a revision state:
/// zeroed, so its header lacks the state magic. Read as a state, it is a revision numbered 0
/// without parents. Returns its hash.
pub async fn write_not_a_state(repository: &Arc<RepositoryContext>) -> Hash {
    crate::immutable::write(
        repository.clone(),
        Context::default(),
        Bytes::from(vec![0u8; size_of::<StateData>()]),
        WriteOptions::default(),
    )
    .await
    .expect("writes the blob")
    .hash
}

/// The tasks one walk spawns: counts those live, for a test to read the peak, holds each one
/// before its work until released, so a test can see the tasks pile up, fails a listing where a
/// test arms it, and sizes the walk's task budget. A walk holds one in a `static`, shared by the
/// whole process, so the tests using one run alone in their binary, one after another.
pub struct TaskProbe {
    live: AtomicUsize,
    peak: AtomicUsize,
    spawned: AtomicUsize,
    held: AtomicBool,
    released: Notify,
    fail_after: AtomicUsize,
    budget: AtomicUsize,
}

impl TaskProbe {
    /// A probe with nothing counted, held or armed.
    pub(crate) const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            spawned: AtomicUsize::new(0),
            held: AtomicBool::new(false),
            released: Notify::const_new(),
            fail_after: AtomicUsize::new(usize::MAX),
            budget: AtomicUsize::new(crate::MAX_CONCURRENT_TREE_TASKS),
        }
    }

    /// Zeroes the counts, disarms the failure, restores the budget and releases a hold.
    pub fn reset(&self) {
        self.live.store(0, Ordering::Relaxed);
        self.peak.store(0, Ordering::Relaxed);
        self.spawned.store(0, Ordering::Release);
        self.fail_after.store(usize::MAX, Ordering::Release);
        self.budget
            .store(crate::MAX_CONCURRENT_TREE_TASKS, Ordering::Relaxed);
        self.release();
    }

    /// Sizes the budget the walk's next run spawns under, so a test can exceed it with a small
    /// tree. [`crate::MAX_CONCURRENT_TREE_TASKS`] until set.
    pub fn set_budget(&self, permits: usize) {
        self.budget.store(permits, Ordering::Relaxed);
    }

    /// The permits the walk's budget holds.
    pub(crate) fn budget(&self) -> usize {
        self.budget.load(Ordering::Relaxed)
    }

    /// Fails the first entry the walk lists once `spawned` tasks have been spawned, as an entry
    /// the listing cannot read fails.
    pub fn fail_entry_after(&self, spawned: usize) {
        self.fail_after.store(spawned, Ordering::Release);
    }

    /// `entry`, or the failure [`Self::fail_entry_after`] armed in its place, which it answers
    /// once.
    pub(crate) fn entry<T>(&self, entry: Result<T, FsError>) -> Result<T, FsError> {
        let armed = self.fail_after.load(Ordering::Acquire);
        if self.spawned.load(Ordering::Acquire) >= armed
            && self
                .fail_after
                .compare_exchange(armed, usize::MAX, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return Err(FsError::internal("The listing failed"));
        }
        entry
    }

    /// Stops each task about to do its work until [`Self::release`] is called.
    pub fn hold(&self) {
        self.held.store(true, Ordering::Release);
    }

    /// Lets the tasks [`Self::hold`] stopped go on.
    pub fn release(&self) {
        self.held.store(false, Ordering::Release);
        self.released.notify_waiters();
    }

    /// Waits while a hold is on; returns at once where none is. While one is, the wakeup is
    /// registered before the flag is read again, so a release between the two is not missed.
    pub(crate) async fn wait_if_held(&self) {
        if !self.held.load(Ordering::Acquire) {
            return;
        }
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self.held.load(Ordering::Acquire) {
                return;
            }
            released.await;
        }
    }

    /// The tasks live now.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// The most tasks live at once since the last reset.
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// The tasks spawned since the last reset.
    pub fn spawned(&self) -> usize {
        self.spawned.load(Ordering::Acquire)
    }

    /// Counts a task as spawned, and as live until the guard is dropped.
    pub(crate) fn enter(&self) -> Live<'_> {
        self.spawned.fetch_add(1, Ordering::AcqRel);
        let live = self.live.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(live, Ordering::AcqRel);
        Live(self)
    }
}

/// A task [`TaskProbe::enter`] counts as live until this is dropped.
pub(crate) struct Live<'a>(&'a TaskProbe);

impl Drop for Live<'_> {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The permits of a semaphore a task is about to wait on, taken where a test armed it and held
/// until the test releases them, so the test acts while the task waits. The code that waits holds
/// one in a `static`, shared by the whole process, so a test using one runs alone in its process.
pub struct PermitHold {
    armed: AtomicBool,
    held: parking_lot::Mutex<Option<OwnedSemaphorePermit>>,
    taken: Notify,
}

impl PermitHold {
    /// A hold not armed, holding nothing.
    pub(crate) const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            held: parking_lot::Mutex::new(None),
            taken: Notify::const_new(),
        }
    }

    /// Has the next `take_free` take the free permits, once.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Takes and holds every permit `semaphore` has free, where armed, which disarms it.
    pub(crate) fn take_free(&self, semaphore: &Arc<Semaphore>) {
        if !self.armed.load(Ordering::Acquire) || !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        let free = u32::try_from(semaphore.available_permits()).expect("a semaphore's permits");
        let taken = Arc::clone(semaphore)
            .try_acquire_many_owned(free)
            .expect("the free permits");
        *self.held.lock() = Some(taken);
        self.taken.notify_waiters();
    }

    /// Waits until the permits are taken. The wakeup is registered before the permits are read,
    /// so a take between the two is not missed.
    pub async fn wait_taken(&self) {
        loop {
            let taken = self.taken.notified();
            tokio::pin!(taken);
            taken.as_mut().enable();
            if self.held.lock().is_some() {
                return;
            }
            taken.await;
        }
    }

    /// Gives back the permits taken.
    pub fn release(&self) {
        drop(self.held.lock().take());
    }
}

/// A point between two writes or reads of a create, restore, archive or protect of a branch, or of
/// a create, restore, rename or archive of a scope, where a task run under [`step_branch_writes`]
/// stops. A scope's rename stops where its restore does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchStep {
    /// A create has found no metadata to restore and read the mapping of its name, and not yet
    /// checked a branch's parent or swapped in a scope's metadata.
    CreateNameRead,
    /// A create has found no metadata to restore and not yet swapped in the branch's metadata.
    CreateUnrestored,
    /// A create has swapped in the branch's metadata and not yet claimed its name.
    CreateMetadataStored,
    /// A create has claimed its name and not yet stored a branch's latest revision, or answered a
    /// scope.
    CreateNameClaimed,
    /// A restore has read the record's metadata and not yet made its checks.
    RestoreMetadataRead,
    /// A restore has made its checks and not yet recorded itself in the metadata.
    RestoreChecked,
    /// A restore has recorded the name it claims in the metadata and not yet claimed it.
    RestoreRecorded,
    /// A restore has claimed its name and not yet made its final swap.
    RestoreNameClaimed,
    /// A restore, an archive or a name lookup that caches the remote's metadata has swapped a
    /// pending restore's record out of the metadata and not yet released the name it named.
    PendingRestoreSettled,
    /// An archive has read the branch's metadata and not yet looked up its name.
    ArchiveMetadataRead,
    /// An archive has looked up the branch's name, or found a scope live, and not yet swapped the
    /// metadata.
    ArchiveLookedUp,
    /// An archive has swapped the metadata and not yet released the name.
    ArchiveReleasing,
    /// A scope's removal, or a purge's mark of a scope, has read the scope's metadata and not yet
    /// settled, released or swapped anything.
    ArchivedMetadataRead,
    /// A protect without a remote has read the branch's metadata and not yet swapped it.
    ProtectMetadataRead,
    /// A rename of a scope has swapped in the metadata that names it under its new name, and not
    /// yet released its old name.
    RenameReleasing,
    /// A release of a scope's name has read the scope's metadata and not yet swapped the name's
    /// mapping.
    ReleaseChecked,
}

/// The counts a thread keeps for tests, made on the thread when a test first arms or reads one
/// of them there. A count's point on a thread without them counts nothing.
#[derive(Default)]
pub(crate) struct ThreadPoints {
    /// The reads of each kind [`read_counting`](crate::state::read_counting) counts.
    pub(crate) reads: [Cell<u64>; crate::state::read_counting::KINDS],
    /// The chain steps finds by name took.
    pub(crate) chain_steps: Cell<u64>,
    /// The steps children walks took.
    pub(crate) walk_steps: Cell<u64>,
    /// The rewrites of a FUSE deletion list whose drain waited for an append.
    #[cfg(target_os = "linux")]
    pub(crate) drains_waited: Cell<usize>,
    /// The mounts probed for whether they answer.
    #[cfg(target_os = "linux")]
    pub(crate) probes: Cell<usize>,
}

thread_local! {
    static THREAD_POINTS: OnceCell<Box<ThreadPoints>> = const { OnceCell::new() };
}

/// Runs `count` on this thread's points where they are made. Otherwise, and while the thread's
/// storage is torn down, it does nothing, and allocates nothing once the thread's first check has
/// registered the cell's destructor, which in glibc allocates and takes a lock, once for the
/// thread.
#[inline]
pub(crate) fn count_where_made(count: impl FnOnce(&ThreadPoints)) {
    let _ = THREAD_POINTS.try_with(|points| {
        if let Some(points) = points.get() {
            count(points);
        }
    });
}

/// Runs `with` on this thread's points, made first where they are not.
pub(crate) fn thread_points<R>(with: impl FnOnce(&ThreadPoints) -> R) -> R {
    THREAD_POINTS.with(|points| with(points.get_or_init(Box::default)))
}

/// Where a held task reports each point it reaches, and what it waits for to go on.
#[derive(Clone)]
struct Hold<T> {
    reached: tokio::sync::mpsc::UnboundedSender<T>,
    resume: Arc<Notify>,
}

/// The test points a task runs under, all in one task-local. Each helper that runs a future
/// under a point copies the points of the task that calls it and sets its own, so a future run
/// under one point inside another's runs under both.
#[derive(Clone, Default)]
struct TaskPoints {
    branch_writes: Option<Hold<BranchStep>>,
    discovery: Option<Hold<DiscoveryStep>>,
    moves: Option<MoveStepped>,
    #[cfg(target_os = "linux")]
    unmount_drains: Option<Hold<()>>,
    in_memory_store_misses: Option<Hold<()>>,
    identity_lookups: Option<Hold<()>>,
    connected_opens: bool,
}

tokio::task_local! {
    static TASK_POINTS: Box<TaskPoints>;
}

/// Runs `future` under the points of the task that first polls it, with the change `set` makes.
async fn run_under<F: Future>(set: impl FnOnce(&mut TaskPoints), future: F) -> F::Output {
    let mut points = TASK_POINTS
        .try_with(|points| TaskPoints::clone(points))
        .unwrap_or_default();
    set(&mut points);
    TASK_POINTS.scope(Box::new(points), future).await
}

/// The point `point` picks of this task's points, where the task runs under it.
fn task_point<P: Clone>(point: fn(&TaskPoints) -> &Option<P>) -> Option<P> {
    TASK_POINTS
        .try_with(|points| point(points).clone())
        .ok()
        .flatten()
}

/// Stops this task at `point`, where it runs held by the hold `hold` picks of its points: `point`
/// is sent on the hold's `reached`, and the task waits for a notification of its `resume` before
/// it goes on.
async fn stop_where_held<T: Clone>(hold: fn(&TaskPoints) -> &Option<Hold<T>>, point: T) {
    let Some(hold) = task_point(hold) else {
        return;
    };
    if hold.reached.send(point).is_ok() {
        hold.resume.notified().await;
    }
}

/// Runs `future`, stopping at each [`BranchStep`] it reaches: the step is sent on `reached`, and
/// the task waits for a notification of `resume` before it goes on. Tasks `future` spawns don't
/// stop.
pub fn step_branch_writes<F: Future>(
    reached: tokio::sync::mpsc::UnboundedSender<BranchStep>,
    resume: Arc<Notify>,
    future: F,
) -> impl Future<Output = F::Output> {
    run_under(
        |points| points.branch_writes = Some(Hold { reached, resume }),
        future,
    )
}

/// Stops this task at `step`, where it runs under [`step_branch_writes`].
pub(crate) async fn branch_step(step: BranchStep) {
    stop_where_held(|points| &points.branch_writes, step).await;
}

/// A point of a clone's discovery where a task run under [`step_discovery`] stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryStep {
    /// The walk has ended and discovery is not yet marked complete.
    Walked,
}

/// Runs `future`, stopping at each [`DiscoveryStep`] it reaches: the step is sent on `reached`,
/// and the task waits for a notification of `resume` before it goes on. Tasks `future` spawns don't
/// stop.
pub fn step_discovery<F: Future>(
    reached: tokio::sync::mpsc::UnboundedSender<DiscoveryStep>,
    resume: Arc<Notify>,
    future: F,
) -> impl Future<Output = F::Output> {
    run_under(
        |points| points.discovery = Some(Hold { reached, resume }),
        future,
    )
}

/// Stops this task at `step`, where it runs under [`step_discovery`].
pub(crate) async fn discovery_step(step: DiscoveryStep) {
    stop_where_held(|points| &points.discovery, step).await;
}

/// A point of a move of the external root where a task run under [`step_moves`] stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveStep {
    /// The move has recorded this phase and not yet run its step.
    Phase(crate::global::external_dir::record::MovePhase),
    /// An undo has not yet run this step.
    Undo(crate::global::external_dir::recovery::UndoStep),
    /// A leftover's removal has deleted its marker and not yet removed its contents.
    LeftoverUnmarked,
    /// A takeover has listed what it gives up and not yet replaced the move record.
    TakeoverListed,
    /// A takeover has taken the store locks of its final switch and not yet written anything. It
    /// goes on however the test answers.
    TakeoverLocked,
    /// A move has taken the store locks of its final switch and not yet begun it.
    SwitchLocked,
    /// An attempt at a store's lock, as a move, a takeover or recovery takes the store locks, has
    /// taken the lock and not yet ended.
    LockTaken,
    /// A move's final switch has failed and let go of the store locks, and its recovery has not
    /// yet begun.
    SwitchFailed,
    /// Recovery in the background is about to wait before its next attempt. It waits where the test
    /// answers `true`, and makes the attempt at once where it answers `false`.
    Retry,
}

/// Where a task run under [`step_moves`] reports each step it reaches, with the sender a test
/// answers on: `true` to go on, `false` to fail the step, unless the step's documentation says
/// otherwise. A dropped sender goes on.
pub type MoveStepped =
    tokio::sync::mpsc::UnboundedSender<(MoveStep, tokio::sync::oneshot::Sender<bool>)>;

/// Runs `future`, stopping at each [`MoveStep`] it reaches until the test answers it on the
/// sender sent with the step on `reached`. Tasks `future` spawns don't stop.
pub fn step_moves<F: Future>(reached: MoveStepped, future: F) -> impl Future<Output = F::Output> {
    run_under(|points| points.moves = Some(reached), future)
}

/// Stops this task at `step`, where it runs under [`step_moves`], and answers whether the step
/// goes on.
pub(crate) async fn move_step(step: MoveStep) -> bool {
    let Some(reached) = task_point(|points| &points.moves) else {
        return true;
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    if reached.send((step, answer)).is_err() {
        return true;
    }
    answered.await.unwrap_or(true)
}

/// What a test makes the moves of the external root of one global data directory read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveOverride {
    /// Every move copies, as a move between two volumes does, whatever the volumes are.
    Copy,
    /// Every move copies, and the target's volume reads as having no free space.
    CopyToFullVolume,
    /// Every move copies, and the copy, once it has copied an entry, waits until it is stopped.
    CopyHeld,
}

/// The global data directories whose moves tests override, with how.
static MOVE_OVERRIDES: std::sync::Mutex<Vec<(std::path::PathBuf, MoveOverride)>> =
    std::sync::Mutex::new(Vec::new());

/// How many [`MoveOverridden`] guards are alive, read without the lock of [`MOVE_OVERRIDES`].
static MOVE_OVERRIDES_ALIVE: AtomicUsize = AtomicUsize::new(0);

/// Makes the moves of the external root of `global` read as `how` says until the guard drops.
/// Keyed by the global data directory, so tests with directories of their own don't see each
/// other's.
#[must_use]
pub fn override_moves(global: &Path, how: MoveOverride) -> MoveOverridden {
    let global = global.to_path_buf();
    MOVE_OVERRIDES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((global.clone(), how));
    MOVE_OVERRIDES_ALIVE.fetch_add(1, Ordering::Release);
    MoveOverridden(global)
}

/// Ends an [`override_moves`] when dropped.
pub struct MoveOverridden(std::path::PathBuf);

impl Drop for MoveOverridden {
    fn drop(&mut self) {
        MOVE_OVERRIDES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(global, _)| *global != self.0);
        MOVE_OVERRIDES_ALIVE.fetch_sub(1, Ordering::Release);
    }
}

/// How a test overrides the moves of the external root of `global`, if it does; `None` at once
/// where no test overrides any.
pub(crate) fn move_override(global: &Path) -> Option<MoveOverride> {
    if MOVE_OVERRIDES_ALIVE.load(Ordering::Relaxed) == 0 {
        return None;
    }
    MOVE_OVERRIDES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(overridden, _)| overridden == global)
        .map(|&(_, how)| how)
}

/// A pause a test arms: once armed, the next [`pass`](Self::pass) stops, whichever task makes it,
/// until it is resumed.
#[derive(Default)]
pub struct ArmedPause {
    armed: AtomicBool,
    paused: AtomicBool,
    reached: Notify,
    resume: Notify,
}

impl ArmedPause {
    /// Stops the next pass.
    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Waits until the armed pass stops.
    pub async fn reached(&self) {
        self.reached.notified().await;
    }

    /// Lets the stopped pass go on.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
        self.resume.notify_waiters();
    }

    /// Arms the pause until the guard it answers drops, which disarms it and lets a stopped pass go
    /// on, so that a test that fails leaves no pass stopped and none armed for the next test.
    pub fn arm_while_held(&self) -> ArmedPauseGuard<'_> {
        self.arm();
        ArmedPauseGuard(self)
    }

    /// Stops here where the pause is armed. Unarmed, it reads the flag and writes nothing.
    pub async fn pass(&self) {
        if !self.armed.load(Ordering::Acquire) || !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.paused.store(true, Ordering::SeqCst);
        self.reached.notify_one();
        loop {
            let mut resumed = std::pin::pin!(self.resume.notified());
            resumed.as_mut().enable();
            if !self.paused.load(Ordering::SeqCst) {
                return;
            }
            resumed.await;
        }
    }
}

/// The hold [`ArmedPause::arm_while_held`] answers.
pub struct ArmedPauseGuard<'a>(&'a ArmedPause);

impl Drop for ArmedPauseGuard<'_> {
    fn drop(&mut self) {
        self.0.armed.store(false, Ordering::SeqCst);
        self.0.resume();
    }
}

/// Runs `future`, each open of an instance it makes waiting for its connect to the remote, and for
/// the revision service of the connection, before it goes on, so the call's later waits for either
/// are ready when first polled. Tasks `future` spawns don't wait.
pub fn open_connected<F: Future>(future: F) -> impl Future<Output = F::Output> {
    run_under(|points| points.connected_opens = true, future)
}

/// Waits for `remote`, an open's connect, and for its connection's revision service, where the open
/// runs under [`open_connected`].
pub(crate) async fn opening_connected(
    remote: &Result<crate::protocol::RemoteFuture, ProtocolError>,
) {
    if !TASK_POINTS
        .try_with(|points| points.connected_opens)
        .unwrap_or(false)
    {
        return;
    }
    if let Ok(connect) = remote
        && let Ok(connection) = connect.clone().await
    {
        let _ = connection.ensure_revision_connected().await;
    }
}

/// Runs `future`, stopping each FUSE unmount's drain it runs wherever the drain finds the inode
/// table counting no lookups, before it waits for the count to settle: a `()` is sent on
/// `reached`, and the drain waits for a notification of `resume` before it goes on. Tasks
/// `future` spawns don't stop.
#[cfg(target_os = "linux")]
pub fn hold_unmount_drains<F: Future>(
    reached: tokio::sync::mpsc::UnboundedSender<()>,
    resume: Arc<Notify>,
    future: F,
) -> impl Future<Output = F::Output> {
    run_under(
        |points| points.unmount_drains = Some(Hold { reached, resume }),
        future,
    )
}

/// Stops this task where a FUSE unmount's drain has found the inode table counting no lookups,
/// where it runs under [`hold_unmount_drains`].
#[cfg(target_os = "linux")]
pub(crate) async fn unmount_drain_emptied() {
    stop_where_held(|points| &points.unmount_drains, ()).await;
}

/// Runs `future`, stopping each open of an instance with in-memory stores it makes that finds none
/// of the instance's stores cached, before it looks for them again and creates them where none are
/// cached: a `()` is sent on `reached`, and the open waits for a notification of `resume` before it
/// goes on. Tasks `future` spawns don't stop.
pub fn hold_in_memory_store_misses<F: Future>(
    reached: tokio::sync::mpsc::UnboundedSender<()>,
    resume: Arc<Notify>,
    future: F,
) -> impl Future<Output = F::Output> {
    run_under(
        |points| points.in_memory_store_misses = Some(Hold { reached, resume }),
        future,
    )
}

/// Stops this task where an open of an instance with in-memory stores has found none of its stores
/// cached, where it runs under [`hold_in_memory_store_misses`].
pub(crate) async fn in_memory_stores_missed() {
    stop_where_held(|points| &points.in_memory_store_misses, ()).await;
}

/// Runs `future`, stopping each open of an instance it makes where the open looks up the identity
/// it runs as, before it does: a `()` is sent on `reached`, and the open waits for a notification
/// of `resume` before it goes on. Tasks `future` spawns don't stop.
pub fn hold_identity_lookups<F: Future>(
    reached: tokio::sync::mpsc::UnboundedSender<()>,
    resume: Arc<Notify>,
    future: F,
) -> impl Future<Output = F::Output> {
    run_under(
        |points| points.identity_lookups = Some(Hold { reached, resume }),
        future,
    )
}

/// Stops this task where an open of an instance looks up its identity, where it runs under
/// [`hold_identity_lookups`].
pub(crate) async fn looking_up_identity() {
    stop_where_held(|points| &points.identity_lookups, ()).await;
}

/// A point of a read of a repository's files where a read held by [`hold_reads`] stops.
#[derive(Clone, Debug)]
pub enum ReadStep {
    /// A commit has found the file at this path in the working tree and not yet read it.
    CommitFileFound(crate::util::path::RelativePath),
    /// A patch has not yet read the side of its file that stands at this path.
    PatchSide(crate::util::path::RelativePath),
}

/// Where a read held by [`hold_reads`] reports each step it reaches, with the sender a test answers
/// on to let it go on. A dropped sender lets it go on.
pub type ReadStepped =
    tokio::sync::mpsc::UnboundedSender<(ReadStep, tokio::sync::oneshot::Sender<()>)>;

/// The holds of reads tests make, each with its key, the repository it holds and where it reports.
static READ_HOLDS: std::sync::Mutex<Vec<(usize, RepositoryId, ReadStepped)>> =
    std::sync::Mutex::new(Vec::new());

/// How many holds [`READ_HOLDS`] holds, read before the lock is taken.
static READ_HOLDS_LIVE: AtomicUsize = AtomicUsize::new(0);

/// The key of the next hold [`hold_reads`] makes.
static READ_HOLD_KEYS: AtomicUsize = AtomicUsize::new(0);

/// Stops each read of the files of `repository` at every [`ReadStep`] it reaches, in any of its
/// tasks, while the guard it answers lives: the step is sent on `reached` with a sender, on which
/// the test answers to let the read go on. Keyed by the repository, so tests with repositories of
/// their own don't see each other's. Where several holds name one repository, the first one made
/// gets the steps.
#[must_use]
pub fn hold_reads(repository: RepositoryId, reached: ReadStepped) -> ReadsHeld {
    let key = READ_HOLD_KEYS.fetch_add(1, Ordering::Relaxed);
    READ_HOLDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((key, repository, reached));
    READ_HOLDS_LIVE.fetch_add(1, Ordering::AcqRel);
    ReadsHeld(key)
}

/// Ends a [`hold_reads`] when dropped.
pub struct ReadsHeld(usize);

impl Drop for ReadsHeld {
    fn drop(&mut self) {
        let mut holds = READ_HOLDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = holds.len();
        holds.retain(|(key, _, _)| *key != self.0);
        if holds.len() != held {
            READ_HOLDS_LIVE.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Stops this task at the step `step` builds, of a read of the files of `repository`, where a test
/// holds its reads with [`hold_reads`], until the test answers. The step is built only for a held
/// repository.
pub(crate) async fn read_step(repository: RepositoryId, step: impl FnOnce() -> ReadStep) {
    if READ_HOLDS_LIVE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let reached = READ_HOLDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(_, held, _)| *held == repository)
        .map(|(_, _, reached)| reached.clone());
    let Some(reached) = reached else {
        return;
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    if reached.send((step(), answer)).is_ok() {
        let _ = answered.await;
    }
}

/// The arguments of a path-less context on `immutable_store` and `mutable_store`, of a new
/// repository and instance, without a remote.
pub fn default_repository_creation_args(
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
) -> RepositoryContextCreationArgs {
    RepositoryContextCreationArgs {
        paths: None,
        immutable_store,
        mutable_store,
        id: Context::from(uuid::Uuid::now_v7()).into(),
        instance_id: InstanceId::generate(),
        remote: Err(ProtocolError::from(NoRemote)),
        filter: Arc::default(),
        filesystem_provider: None,
    }
}

/// Revisions built in memory and committed through the write token [`in_memory::token`].
pub mod in_memory {
    use std::sync::Arc;

    use lore_base::types::Address;
    use lore_base::types::BranchId;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_storage::ImmutableStore;
    use lore_storage::MutableStore;
    use lore_storage::hash::hash_string;

    use crate::commit::commit_in_memory_revision;
    use crate::lore::RepositoryId;
    use crate::metadata::Metadata;
    use crate::node::Node;
    use crate::node::NodeFlags;
    use crate::node::NodeID;
    use crate::node::ROOT_NODE;
    use crate::repository::InMemoryContext;
    use crate::repository::RepositoryContext;
    use crate::repository::RepositoryContextCreationArgs;
    use crate::repository::RepositoryWriteToken;
    use crate::state::Mark;
    use crate::state::State;

    struct Marker;
    impl InMemoryContext for Marker {}
    const MARKER: Marker = Marker;

    /// The write token of the revisions built in memory.
    pub fn token() -> RepositoryWriteToken {
        RepositoryWriteToken::in_memory(&MARKER)
    }

    /// A path-less context on the stores as a new instance of the repository `id`, writing through
    /// [`token`].
    pub fn repository_in(
        immutable: Arc<dyn ImmutableStore>,
        mutable: Arc<dyn MutableStore>,
        id: RepositoryId,
    ) -> Arc<RepositoryContext> {
        Arc::new(
            RepositoryContext::new(RepositoryContextCreationArgs {
                id,
                ..super::default_repository_creation_args(immutable, mutable)
            })
            .with_write_token(token()),
        )
    }

    /// A file named `name` of ten bytes, with a file id of its own.
    pub fn file(name: &str) -> Node {
        Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 10,
            address: Address {
                hash: Hash::from_u64(0x5a),
                context: Context::from(uuid::Uuid::now_v7()),
            },
            name_hash: hash_string(name),
            ..Default::default()
        }
    }

    /// A new branch id.
    pub fn branch_id() -> BranchId {
        Context::from(uuid::Uuid::now_v7())
    }

    /// A link named `name` to the root of the revision `pin` of `link_repository`.
    pub fn link_node(name: &str, link_repository: RepositoryId, pin: Hash) -> Node {
        Node {
            flags: NodeFlags::Link.bits(),
            mode: 0o755,
            name_hash: hash_string(name),
            child: ROOT_NODE,
            address: Address {
                hash: pin,
                context: Context::from(link_repository),
            },
            ..Default::default()
        }
    }

    /// A revision of the repository `link_repository` holding a file at each of `names`.
    pub async fn linked_revision_holding(
        repository: &Arc<RepositoryContext>,
        link_repository: RepositoryId,
        names: &[&str],
    ) -> Hash {
        let linked = repository.to_link_context(link_repository).await;
        let state = State::new();
        for name in names {
            add(&state, linked.clone(), ROOT_NODE, file(name), name).await;
        }
        commit(&linked, &state, Hash::default(), branch_id()).await
    }

    /// Adds `node` as `name` under `parent`, staged as an add. Every write verb marks its staged
    /// action and dirties the ancestors, which is what the freeze walks; `node_add` alone leaves
    /// neither.
    pub async fn add(
        state: &State,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        node: Node,
        name: &str,
    ) -> NodeID {
        add_staged(state, repository, parent, node, name, NodeFlags::StagedAdd).await
    }

    /// Adds `node` as `name` under `parent`, staged with `staged`, such as an add a merge takes
    /// from its other side.
    pub async fn add_staged(
        state: &State,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        node: Node,
        name: &str,
        staged: NodeFlags,
    ) -> NodeID {
        let node_id = state
            .node_add(repository.clone(), parent, node, name)
            .await
            .expect("adding the node must succeed");
        state
            .node_mark(
                &repository,
                node_id,
                Mark::staged_and_dirty(staged, NodeFlags::DirtyAdd),
            )
            .await
            .expect("marking the addition must succeed");
        node_id
    }

    /// Revision metadata naming `branch`.
    pub fn metadata_on(branch: BranchId) -> Metadata {
        let mut metadata = Metadata::new();
        metadata
            .set_branch(branch)
            .expect("setting the branch must succeed");
        metadata
    }

    /// Commits `state` on top of `current` on `branch`.
    pub async fn commit(
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
        current: Hash,
        branch: BranchId,
    ) -> Hash {
        commit_in_memory_revision(
            repository.clone(),
            &token(),
            state.clone(),
            metadata_on(branch),
            current,
            Hash::default(),
            branch,
        )
        .await
        .expect("committing the revision must succeed")
    }

    /// The state of `revision`.
    pub async fn revision_state(repository: &Arc<RepositoryContext>, revision: Hash) -> Arc<State> {
        State::deserialize(repository.clone(), revision)
            .await
            .expect("deserializing the revision must succeed")
    }
}
