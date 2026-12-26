// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The warm-up of a revision into a local store: the paths of an access recording, then the
//! tree. Cloning a virtual instance starts one in the background once the instance has published
//! ([`start_in_background`]), and a prefetch command runs one to its end ([`run`]).
//!
//! The task is the same for every host. A provider that holds its state supplies what it serves
//! and how a recorded path resolves on its mount ([`PrefetchHost`]), and [`Unmounted`] resolves a
//! recorded path in a revision's own tree, with no mount.

use std::any::Any;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use dashmap::DashMap;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::lore_context;
use lore_base::types::Address;
use lore_base::types::Hash;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::sync::OnceCell;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::task::JoinError;
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;

use crate::filter::FilterMode;
use crate::immutable;
use crate::immutable::CacheSession;
use crate::immutable::ImmutableError;
use crate::link::LinkedState;
use crate::lore::RepositoryId;
use crate::lore_info;
use crate::lore_warn;
use crate::repository::RepositoryContext;
use crate::repository::clone::CloneError;
use crate::repository::clone::WarmedTree;
use crate::repository::clone::warm_tree;
use crate::repository::prefetch::PrefetchPlan;
use crate::repository::prefetch::RecordedPath;
use crate::repository::prefetch::Recording;
use crate::repository::prefetch::StopWhen;
use crate::repository::prefetch::TreePrefetch;
use crate::repository::prefetch::WarmedBlocks;
use crate::repository::prefetch::command::Failed;
use crate::repository::prefetch::warm_blocks;
use crate::state::FoundNode;
use crate::state::HeldNode;
use crate::state::State;
use crate::state::StateError;
use crate::state::Stop;
use crate::state::block::Node;
use crate::state::block::NodeBlock;
use crate::state::block::NodeLink;
use crate::state::block::ROOT_NODE;
use crate::state::block::SiblingCycleGuard;
use crate::util::path::RelativePath;

/// Recorded paths resolving at once, started in recorded order.
const RECORDING_RESOLVING: usize = 2048;

/// Resolved files whose contents are fetching at once.
#[lore_macro::test_pub]
pub(crate) const RECORDING_CONTENT_FETCHES: usize = 512;

const MIB: f64 = (1u64 << 20) as f64;

/// The warm-ups running on one provider, their tasks by start, and a wake-up for when the last
/// one ends.
#[derive(Debug, Default)]
pub struct PrefetchTasks {
    running: AtomicU32,
    finished: Notify,
    tasks: DashMap<u64, AbortHandle>,
    started: AtomicU64,
}

impl PrefetchTasks {
    /// Cancels every warm-up running on the provider, as an unmount does.
    pub fn stop(&self) {
        self.tasks.retain(|_, task| {
            task.abort();
            false
        });
    }

    /// Whether a warm-up started by [`start_in_background`] is still running.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Acquire) > 0
    }

    /// Returns once no warm-up is running.
    pub async fn finished(&self) {
        loop {
            let finished = self.finished.notified();
            if self.running.load(Ordering::Acquire) == 0 {
                return;
            }
            finished.await;
        }
    }
}

/// What a provider serves while a warm-up runs: one revision's State, the repository it is read
/// under, and whether the provider has since published another.
pub trait PrefetchServed: Send + Sync + 'static {
    fn repository(&self) -> &Arc<RepositoryContext>;

    fn state(&self) -> &Arc<State>;

    /// Whether a later publish has replaced this one. A superseded warm-up starts no further
    /// work.
    fn superseded(&self) -> bool;

    /// The revision the State stands at.
    fn revision(&self) -> Hash {
        self.state().revision()
    }
}

/// What resolving one recorded path found.
pub enum Resolved {
    /// A directory the mount serves.
    Directory,
    /// A file, with its content address, for the task to fetch through the served repository.
    File(Address),
    /// A file another repository serves, as one a link mounts, with its content address, for the
    /// task to fetch through that repository.
    Linked(Arc<RepositoryContext>, Address),
    /// A file whose content the provider fetched itself, as one another repository serves, with
    /// the payload bytes it fetched.
    Fetched(u64),
    /// Absent from the revision, excluded by the view, or of the other kind.
    Skipped,
    /// A read failed.
    Failed(Box<StateError>),
    /// The path enters the link mounted at `link`, whose tree failed to load. The first path to
    /// enter the link resolves so, and the failure is the link's.
    FailedLink {
        link: RelativePath,
        error: Box<StateError>,
    },
    /// Below a link whose tree failed to load for an earlier path, which resolved as
    /// [`Self::FailedLink`] with the cause.
    FailedBelowLink,
    /// The provider's own fetch of the file's content failed.
    FetchFailed(Box<ImmutableError>),
}

/// What a caller that waits for a warm-up hears of it while it runs.
#[derive(Clone)]
pub struct Watch {
    /// Receives each recorded path the warm-up fails to fetch, as it fails.
    pub failures: mpsc::Sender<Failed>,
    /// Counts each recorded file once its content is in the store.
    pub files: Arc<AtomicU64>,
}

/// The provider a warm-up runs on.
pub trait PrefetchHost: Send + Sync + 'static {
    type Served: PrefetchServed;

    fn prefetch_tasks(&self) -> &PrefetchTasks;

    /// What the provider serves at the call.
    fn prefetch_served(&self) -> Arc<Self::Served>;

    /// The execution context the provider's mount reads with, which the warm-up's reads run
    /// under.
    fn read_context(&self) -> ReadContext<'_>;
}

/// The execution context a warm-up runs its reads under ([`PrefetchHost::read_context`]).
#[derive(Clone, Copy)]
pub enum ReadContext<'a> {
    /// This context, in place of the one the warm-up's task has.
    Replacing(&'a Arc<dyn Any + Send + Sync>),
    /// This context where the warm-up's task has none, and the task's own otherwise: a task with
    /// no context and no context here reads under none.
    WhereNone(Option<&'a Arc<dyn Any + Send + Sync>>),
}

/// Runs `work` under the execution context `context` names.
fn scoped<F: Future>(context: ReadContext<'_>, work: F) -> impl Future<Output = F::Output> {
    crate::runtime::scope_or_run(
        match context {
            ReadContext::Replacing(context) => Some(context),
            ReadContext::WhereNone(context) => crate::runtime::unless_current(context),
        },
        work,
    )
}

/// A function that resolves a recorded path as the mount of a host `H` serving what it served
/// when the warm-up started would on a lookup, reading what the lookup reads:
/// `FuseFilesystem::resolve_recorded`, `SwfsPrefetch::resolve_recorded` or
/// [`UnmountedPrefetch::resolve_recorded`]. Each such function is a type of its own, so a warm-up
/// holds only the futures of the resolves its host makes. The resolve's future is named, and
/// `Send` by this bound, so that the warm-up's future is `Send` from the bound.
pub trait ResolveRecorded<'a, H: PrefetchHost>: Copy + Send + Sync + 'static {
    /// The future of [`Self::resolve`].
    type Resolving: Future<Output = Resolved> + Send + 'a;

    /// Resolves `recorded` on `host`, which serves `served`.
    fn resolve(
        self,
        host: &'a H,
        served: &'a H::Served,
        recorded: &'a RecordedPath,
    ) -> Self::Resolving;
}

impl<'a, H, F, R> ResolveRecorded<'a, H> for F
where
    H: PrefetchHost,
    F: Fn(&'a H, &'a H::Served, &'a RecordedPath) -> R + Copy + Send + Sync + 'static,
    R: Future<Output = Resolved> + Send + 'a,
{
    type Resolving = R;

    fn resolve(self, host: &'a H, served: &'a H::Served, recorded: &'a RecordedPath) -> R {
        self(host, served, recorded)
    }
}

/// Counts one running warm-up for as long as it lives, however its task ends.
struct Running<H: PrefetchHost> {
    host: Arc<H>,
    id: u64,
}

impl<H: PrefetchHost> Running<H> {
    fn start(host: Arc<H>) -> Self {
        let tasks = host.prefetch_tasks();
        tasks.running.fetch_add(1, Ordering::AcqRel);
        let id = tasks.started.fetch_add(1, Ordering::Relaxed);
        Self { host, id }
    }
}

impl<H: PrefetchHost> Drop for Running<H> {
    fn drop(&mut self) {
        let tasks = self.host.prefetch_tasks();
        tasks.tasks.remove(&self.id);
        if tasks.running.fetch_sub(1, Ordering::AcqRel) == 1 {
            tasks.finished.notify_waiters();
        }
    }
}

/// What a warm-up fetched for a recording's paths.
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordingWarmed {
    pub directories: u64,
    pub files: u64,
    /// Payload bytes fetched for the files' contents.
    pub content_bytes: u64,
    pub skipped: u64,
    /// Paths whose read failed, and files whose content failed to fetch.
    pub failed: u64,
    /// The warm-up stopped before every path was resolved: a swap published another revision.
    pub stopped: bool,
}

/// A part of a warm-up that ended before its work did.
pub enum PartFailure {
    /// The fetch of node blocks.
    Blocks(StateError),
    /// The walk of the tree.
    Tree(CloneError),
}

/// What a warm-up fetched.
#[derive(Default)]
pub struct Warmed {
    pub recording: RecordingWarmed,
    /// The node blocks a recording names and those of the tree part, with what each brought.
    pub blocks: WarmedBlocks,
    pub tree: WarmedTree,
    /// Each part that ended before its work did.
    pub failures: Vec<PartFailure>,
}

/// Where a warm-up writes its log lines: to the execution context of a caller that waits for
/// it, or, with none, to the one its host reads under, as a warm-up in the background does.
#[derive(Clone, Default)]
struct Logs(Option<Arc<dyn Any + Send + Sync>>);

impl Logs {
    fn write(&self, line: impl FnOnce()) {
        match &self.0 {
            Some(caller) => LORE_CONTEXT.sync_scope(caller.clone(), line),
            None => line(),
        }
    }
}

/// Warms what `plan` names in one background task of `host` and returns at once: the recording's
/// paths first, in recorded order, then the tree. Each part logs one summary line, under the
/// execution context the host reads under. [`PrefetchTasks::stop`] cancels the task.
pub fn start_in_background<H: PrefetchHost>(
    host: &Arc<H>,
    plan: PrefetchPlan,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) {
    // Outside the call that starts it: the warm-up belongs to the mount, so it takes neither the
    // call's cancellation nor holds its completion back.
    lore_base::runtime::outside_call(|| {
        let (running, work) = task(host, plan, None, Logs::default(), resolve);
        track(host, running, &lore_spawn!(work));
    });
}

/// Warms what `plan` names in one task of `host`, as [`start_in_background`] does, and returns
/// what it warmed once the task ends. `watch` counts each recorded file as its content lands in
/// the store, and receives each recorded path the task fails to fetch as it fails. Each part's
/// summary line is logged under the caller's execution context and not the one the host reads
/// under, so that it reaches the caller.
///
/// The task is aborted where the caller stops waiting and where [`PrefetchTasks::stop`] stops
/// it, with the content fetches it has in flight. The store then holds what those fetches had
/// written, as after a crash, and a later warm-up fetches the rest.
///
/// # Errors
///
/// The task's [`JoinError`]: cancelled where [`PrefetchTasks::stop`] cancelled it.
pub async fn run<H: PrefetchHost>(
    host: &Arc<H>,
    plan: PrefetchPlan,
    watch: Watch,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> Result<Warmed, JoinError> {
    let logs = Logs(Some(lore_context()));
    let (running, work) = task(host, plan, Some(watch), logs, resolve);
    let warming = lore_spawn!(work);
    track(host, running, &warming);
    AbortOnDropHandle::new(warming).await
}

/// The work of one warm-up of `host`, for its caller to spawn, and the id the warm-up runs
/// under. The caller spawns it, so that the task takes the context its caller means it to have:
/// outside the call for [`start_in_background`], and the call's for [`run`].
fn task<H: PrefetchHost>(
    host: &Arc<H>,
    plan: PrefetchPlan,
    watch: Option<Watch>,
    logs: Logs,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> (u64, impl Future<Output = Warmed> + Send + 'static) {
    let running = Running::start(host.clone());
    let id = running.id;
    let work = async move {
        let warmed = Box::pin(prefetch(
            &*running.host,
            plan,
            watch.as_ref(),
            &logs,
            resolve,
        ))
        .await;
        drop(running);
        warmed
    };
    (id, work)
}

/// Records the task `warming` of the warm-up `running` with `host`, for
/// [`PrefetchTasks::stop`] to cancel.
fn track<H: PrefetchHost>(host: &Arc<H>, running: u64, warming: &tokio::task::JoinHandle<Warmed>) {
    let tasks = host.prefetch_tasks();
    tasks.tasks.insert(running, warming.abort_handle());
    if warming.is_finished() {
        tasks.tasks.remove(&running);
    }
}

async fn prefetch<H: PrefetchHost>(
    host: &H,
    plan: PrefetchPlan,
    watch: Option<&Watch>,
    logs: &Logs,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> Warmed {
    let served = host.prefetch_served();
    let mut warmed = Warmed::default();
    if let Some(recording) = &plan.recording {
        let (blocks, paths) = scoped(host.read_context(), async {
            tokio::join!(
                Box::pin(prefetch_recorded_blocks(&served, recording, logs)),
                Box::pin(prefetch_recording(
                    host, &served, recording, watch, logs, resolve
                ))
            )
        })
        .await;
        warmed.recording = paths;
        match blocks {
            Ok(blocks) => warmed.blocks += blocks,
            Err(error) => warmed.failures.push(PartFailure::Blocks(error)),
        }
    }
    if plan.tree != TreePrefetch::Off {
        match Box::pin(scoped(
            host.read_context(),
            prefetch_tree(&served, plan.tree, logs),
        ))
        .await
        {
            Ok((blocks, tree)) => {
                warmed.blocks += blocks;
                warmed.tree = tree;
            }
            Err(failure) => warmed.failures.push(failure),
        }
    }
    warmed
}

async fn prefetch_recording<H: PrefetchHost>(
    host: &H,
    served: &H::Served,
    recording: &Recording,
    watch: Option<&Watch>,
    logs: &Logs,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> RecordingWarmed {
    let started = Instant::now();
    let fetched = lore_storage::remote_fetch_bytes();
    let warmed = warm_recording(host, served, &recording.paths, watch, logs, resolve).await;
    logs.write(|| {
        lore_info!(
            "Prefetch of {} recorded paths from {} for revision {}{}: {} directories and {} files \
         warmed ({:.1} MiB of content), {} skipped, {} failed, {:.1} MiB fetched in {:.2} s",
            recording.paths.len(),
            recording.source.display(),
            served.revision(),
            if warmed.stopped {
                ", stopped by a swap"
            } else {
                ""
            },
            warmed.directories,
            warmed.files,
            mib(warmed.content_bytes),
            warmed.skipped,
            warmed.failed,
            fetched_since(fetched),
            started.elapsed().as_secs_f64()
        );
    });
    warmed
}

/// Resolves every recorded path as a lookup on the mount would, and fetches every recorded
/// file's content. Paths start resolving in recorded order, [`RECORDING_RESOLVING`] at a time,
/// so that one slow listing holds up no other; each resolved file's content is cached through
/// the session of the repository that serves it, in the order the files resolve
/// ([`ContentFetches`]). Where a repository has no session, the content of each of its files
/// counts as failed. It starts no path once the provider publishes over `served`. `watch` counts
/// each file whose content lands and receives each path that fails to fetch.
async fn warm_recording<H: PrefetchHost>(
    host: &H,
    served: &H::Served,
    paths: &[RecordedPath],
    watch: Option<&Watch>,
    logs: &Logs,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> RecordingWarmed {
    let mut warmed = RecordingWarmed::default();
    let mut contents: ContentFetches<usize> = ContentFetches::default();
    // Each resolved file, with the repository that serves it.
    let mut resolved: VecDeque<(usize, Arc<RepositoryContext>, Address)> = VecDeque::new();
    let mut resolving = FuturesUnordered::new();
    let mut pending = paths.iter().enumerate();
    let landed = || {
        if let Some(watch) = watch {
            watch.files.fetch_add(1, Ordering::Relaxed);
        }
    };
    loop {
        while resolving.len() < RECORDING_RESOLVING && !served.superseded() {
            let Some((index, recorded)) = pending.next() else {
                break;
            };
            resolving.push(futures::FutureExt::map(
                resolve.resolve(host, served, recorded),
                move |outcome| (index, outcome),
            ));
        }
        while !contents.full()
            && let Some((index, repository, address)) = resolved.pop_front()
        {
            let Err((index, cause)) = contents.start(&repository, address, index).await else {
                continue;
            };
            warmed.failed += 1;
            match cause {
                Some(error) => {
                    logs.write(|| lore_warn!("Prefetch of recorded file contents: {error}"));
                    report(watch, paths.get(index), |path| Failed::content(path, error)).await;
                }
                None => report(watch, paths.get(index), Failed::repeated).await,
            }
        }
        tokio::select! {
            Some((index, outcome)) = resolving.next() => match outcome {
                Resolved::Directory => warmed.directories += 1,
                Resolved::File(address) => {
                    warmed.files += 1;
                    resolved.push_back((index, served.repository().clone(), address));
                }
                Resolved::Linked(repository, address) => {
                    warmed.files += 1;
                    resolved.push_back((index, repository, address));
                }
                Resolved::Fetched(bytes) => {
                    warmed.files += 1;
                    warmed.content_bytes += bytes;
                    landed();
                }
                Resolved::Skipped => warmed.skipped += 1,
                Resolved::Failed(error) => {
                    warmed.failed += 1;
                    report(watch, paths.get(index), |path| Failed::lookup(path, *error)).await;
                }
                Resolved::FailedLink { link, error } => {
                    warmed.failed += 1;
                    // The link is what failed: the report names it, not the path below it.
                    report(watch, None, |_| Failed::lookup(link, *error)).await;
                }
                Resolved::FailedBelowLink => {
                    warmed.failed += 1;
                    report(watch, paths.get(index), Failed::repeated).await;
                }
                Resolved::FetchFailed(error) => {
                    warmed.failed += 1;
                    report(watch, paths.get(index), |path| Failed::content(path, *error)).await;
                }
            },
            Some(fetched) = contents.next() => match fetched {
                Ok(fetched) => {
                    warmed.content_bytes += fetched.bytes;
                    match fetched.failure {
                        Some(failure) => {
                            warmed.failed += 1;
                            report(watch, paths.get(fetched.item), |path| {
                                Failed::content(path, *failure)
                            })
                            .await;
                        }
                        None => landed(),
                    }
                }
                Err(error) => {
                    warmed.failed += 1;
                    report(watch, None, |_| Failed::task("a content fetch", &error)).await;
                }
            },
            else => break,
        }
    }
    warmed.stopped = pending.len() > 0;
    warmed
}

/// Sends `watch` the failure `failed` makes of the path `recorded` names, or of no path where
/// the failure has none. A warm-up nobody watches makes none.
async fn report(
    watch: Option<&Watch>,
    recorded: Option<&RecordedPath>,
    failed: impl FnOnce(RelativePath) -> Failed,
) {
    let Some(watch) = watch else {
        return;
    };
    let path = recorded.map(|recorded| recorded.path.clone());
    // A receiver that has gone belongs to a caller that has stopped waiting for failures.
    watch
        .failures
        .send(failed(path.unwrap_or_default()))
        .await
        .ok();
}

/// What one content fetch of a warm-up came to, for the `item` it was started for.
pub(crate) struct ContentFetched<Item> {
    pub item: Item,
    /// Payload bytes fetched.
    pub bytes: u64,
    pub failure: Option<Box<ImmutableError>>,
}

/// The content fetches of a warm-up in flight, [`RECORDING_CONTENT_FETCHES`] at a time across
/// every repository, each through the session of the repository that serves its file. A
/// repository's session is taken once, with the first file it serves.
pub(crate) struct ContentFetches<Item> {
    /// The session of each repository asked for one; `None` where it has none.
    sessions: HashMap<RepositoryId, Option<CacheSession>>,
    fetching: JoinSet<ContentFetched<Item>>,
}

impl<Item> Default for ContentFetches<Item> {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
            fetching: JoinSet::new(),
        }
    }
}

impl<Item: Send + 'static> ContentFetches<Item> {
    /// Whether as many fetches are in flight as may be. The caller waits for [`Self::next`]
    /// before it starts another.
    pub fn full(&self) -> bool {
        self.fetching.len() >= RECORDING_CONTENT_FETCHES
    }

    /// The session of `repository`, taken here where no file of it came before.
    ///
    /// # Errors
    ///
    /// Why `repository` has no session, the first time it is asked for, and `None` each time
    /// after.
    async fn session(
        &mut self,
        repository: &Arc<RepositoryContext>,
    ) -> Result<&CacheSession, Option<ImmutableError>> {
        match self.sessions.entry(repository.id) {
            Entry::Occupied(session) => session.into_mut().as_ref().ok_or(None),
            Entry::Vacant(session) => match Box::pin(immutable::cache_session(repository)).await {
                Ok(taken) => session.insert(Some(taken)).as_ref().ok_or(None),
                Err(error) => {
                    session.insert(None);
                    Err(Some(error))
                }
            },
        }
    }

    /// Caches the content at `address` through the session of `repository`, which serves it,
    /// in a task that answers what the fetch came to for `item` ([`Self::next`]).
    ///
    /// # Errors
    ///
    /// `item` back where `repository` has no session: with why, for the first of its files,
    /// and with `None` for each one after, whose cause the first carried.
    pub async fn start(
        &mut self,
        repository: &Arc<RepositoryContext>,
        address: Address,
        item: Item,
    ) -> Result<(), (Item, Option<ImmutableError>)> {
        let session = match self.session(repository).await {
            Ok(session) => session.clone(),
            Err(cause) => return Err((item, cause)),
        };
        let cached =
            immutable::cache_through(repository.clone(), Some(session), vec![address], true);
        let fetching = &mut self.fetching;
        lore_spawn!(
            fetching,
            futures::FutureExt::map(cached, move |cached| {
                let cached = cached.unwrap_or_else(immutable::Cached::failed);
                ContentFetched {
                    item,
                    bytes: cached.bytes,
                    failure: cached.failure,
                }
            })
        );
        Ok(())
    }

    /// What the next fetch to end came to. `None` once none is in flight.
    pub async fn next(&mut self) -> Option<Result<ContentFetched<Item>, JoinError>> {
        self.fetching.join_next().await
    }
}

/// Stops a warm-up of `served` once the provider publishes over it.
fn stop_when_superseded<S: PrefetchServed>(served: &Arc<S>) -> StopWhen {
    let watched = served.clone();
    Arc::new(move || watched.superseded())
}

/// Fetches the node blocks `recording` names, in its order, as [`warm_blocks`] does, and logs
/// one summary line.
async fn prefetch_recorded_blocks<S: PrefetchServed>(
    served: &Arc<S>,
    recording: &Recording,
    logs: &Logs,
) -> Result<WarmedBlocks, StateError> {
    if recording.blocks.is_empty() {
        return Ok(WarmedBlocks::default());
    }
    let started = Instant::now();
    let warmed = warm_blocks(
        served.repository().clone(),
        served.state().clone(),
        Some(&recording.blocks),
        stop_when_superseded(served),
    )
    .await;
    logs.write(|| match &warmed {
        Ok(warmed) => lore_info!(
            "Prefetch of {} recorded blocks from {} for revision {}: {} in {:.2} s",
            recording.blocks.len(),
            recording.source.display(),
            served.revision(),
            warmed_blocks(warmed),
            started.elapsed().as_secs_f64()
        ),
        Err(error) => lore_warn!(
            "Prefetch of recorded blocks for revision {} stopped after {:.2} s: {error}",
            served.revision(),
            started.elapsed().as_secs_f64()
        ),
    });
    warmed
}

async fn prefetch_tree<S: PrefetchServed>(
    served: &Arc<S>,
    tree: TreePrefetch,
    logs: &Logs,
) -> Result<(WarmedBlocks, WarmedTree), PartFailure> {
    let started = Instant::now();
    let fetched = lore_storage::remote_fetch_bytes();
    let repository = served.repository().clone();
    let state = served.state().clone();
    let stop = stop_when_superseded(served);
    let levels = match tree {
        TreePrefetch::Off => return Ok(Default::default()),
        TreePrefetch::Levels(levels) => levels.get(),
        TreePrefetch::View => u32::MAX,
        TreePrefetch::Blocks => {
            let warmed = warm_blocks(repository, state, None, stop).await;
            logs.write(|| match &warmed {
                Ok(warmed) => lore_info!(
                    "Tree prefetch of every block for revision {}: {}, {:.1} MiB fetched in \
                     {:.2} s",
                    served.revision(),
                    warmed_blocks(warmed),
                    fetched_since(fetched),
                    started.elapsed().as_secs_f64()
                ),
                Err(error) => lore_warn!(
                    "Tree prefetch of every block for revision {} stopped after {:.2} s: {error}",
                    served.revision(),
                    started.elapsed().as_secs_f64()
                ),
            });
            return warmed
                .map(|blocks| (blocks, WarmedTree::default()))
                .map_err(PartFailure::Blocks);
        }
    };
    let depth = if levels == u32::MAX {
        "the whole view".to_string()
    } else {
        format!("depth {levels}")
    };
    let warmed = warm_tree(repository, state, levels, stop).await;
    logs.write(|| match &warmed {
        Ok(warmed) => lore_info!(
            "Tree prefetch to {depth} for revision {}: {} directories, {} blocks, {:.1} MiB \
             fetched in {:.2} s",
            served.revision(),
            warmed.directories,
            warmed.blocks,
            fetched_since(fetched),
            started.elapsed().as_secs_f64()
        ),
        Err(error) => lore_warn!(
            "Tree prefetch to {depth} for revision {} stopped after {:.2} s: {error}",
            served.revision(),
            started.elapsed().as_secs_f64()
        ),
    });
    warmed
        .map(|tree| (WarmedBlocks::default(), tree))
        .map_err(PartFailure::Tree)
}

/// One revision's tree as its repository holds it, served by no mount, and the warm-ups running
/// on it.
pub struct Unmounted {
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    /// The tree each link a recorded path entered mounts, by the repository and revision the
    /// link names, loaded once, so that every path below a link reads one copy of its tree.
    /// `None` for a link whose tree failed to load.
    links: Mutex<HashMap<(RepositoryId, Hash), LinkedTree>>,
    tasks: PrefetchTasks,
}

/// The tree a link mounts, loaded once by the first path to enter the link. `None` where it failed
/// to load.
type LinkedTree = Arc<OnceCell<Option<LinkedState>>>;

impl From<StateError> for Resolved {
    fn from(error: StateError) -> Self {
        Self::Failed(Box::new(error))
    }
}

/// The node a recorded path names, in the tree that numbers it.
pub struct RecordedNode {
    /// The node with the repository and state that number it.
    pub held: HeldNode,
    pub node: Node,
    /// Whether the path entered a link to reach the node.
    pub linked: bool,
}

impl Unmounted {
    /// The tree of `state`, read under `repository`, whose filter is the view a warm-up keeps
    /// to.
    pub fn new(repository: Arc<RepositoryContext>, state: Arc<State>) -> Arc<Self> {
        Arc::new(Self {
            repository,
            state,
            links: Mutex::default(),
            tasks: PrefetchTasks::default(),
        })
    }

    /// The node `recorded` names, across the links the path enters: `None` where the view
    /// excludes the path, which reads nothing, where the revision holds nothing at the path or
    /// holds the other kind there, and where the path enters a link the repository may not read.
    ///
    /// # Errors
    ///
    /// What the path resolves as where it fails: [`Resolved::Failed`] where a read fails,
    /// [`Resolved::FailedLink`] where the tree of a link the path enters fails to load, and
    /// [`Resolved::FailedBelowLink`] where that tree failed to load for an earlier path.
    pub async fn recorded_node(
        &self,
        recorded: &RecordedPath,
    ) -> Result<Option<RecordedNode>, Resolved> {
        if !recorded.path.is_empty()
            && self.repository.filter.excludes_tree(
                &recorded.path,
                recorded.directory,
                FilterMode::View,
            )
        {
            return Ok(None);
        }
        let mut tree = (self.repository.clone(), self.state.clone());
        let mut root = ROOT_NODE;
        let mut rest = recorded.path.as_str();
        let mut linked = false;
        // The walk stops at each link on the path, one the path ends at too, which names the
        // directory the link mounts, and goes on in the tree the link mounts.
        let found = loop {
            let stop = tree
                .1
                .find_to_link::<true>(&tree.0, root, rest, true)
                .await?;
            let link = match stop.at {
                Stop::End => break stop.node,
                Stop::Missing => return Ok(None),
                Stop::Link(link) => link,
            };
            if !tree.0.can_read_link(link.repository) {
                return Ok(None);
            }
            tree = match self.linked_tree(&tree.0, link).await {
                Ok(tree) => tree,
                Err(Some(error)) => {
                    // `rest` is the end of the recorded path, and the link is `stop.length` into it.
                    let entered = recorded.path.as_str().len() - rest.len() + stop.length;
                    let link = recorded.path.as_str().get(..entered).unwrap_or_default();
                    let link = RelativePath::new_from_initial_path(link).unwrap_or_default();
                    let error = Box::new(error);
                    return Err(Resolved::FailedLink { link, error });
                }
                Err(None) => return Err(Resolved::FailedBelowLink),
            };
            root = link.node;
            rest = rest.get(stop.length + 1..).unwrap_or_default();
            linked = true;
        };
        let held = FoundNode::own(found, &tree.0, &tree.1).held(tree);
        let node = held.read().await?;
        let kept = if recorded.directory {
            node.is_directory()
        } else {
            node.is_file()
        };
        Ok(kept.then_some(RecordedNode { held, node, linked }))
    }

    /// The repository and state `link` mounts, reached from `holder`, the repository whose tree
    /// holds the link. Loaded once: paths resolving at once that enter a link none has loaded
    /// wait for the first to load it, and all read the one tree. A tree that fails to load is
    /// not loaded again.
    ///
    /// # Errors
    ///
    /// The cause for the path that loaded the tree, and `None` for every other path that enters
    /// the link.
    async fn linked_tree(
        &self,
        holder: &RepositoryContext,
        link: NodeLink,
    ) -> Result<LinkedState, Option<StateError>> {
        let tree = self
            .links
            .lock()
            .entry((link.repository, link.revision))
            .or_default()
            .clone();
        let mut failure = None;
        let loaded = tree
            .get_or_init(|| async {
                let repository = holder.to_link_context(link.repository).await;
                match State::deserialize(repository.clone(), link.revision).await {
                    Ok(state) => Some((repository, state)),
                    Err(error) => {
                        failure = Some(error);
                        None
                    }
                }
            })
            .await;
        match (loaded, failure) {
            (Some(tree), _) => Ok(tree.clone()),
            (None, failure) => Err(failure),
        }
    }

    /// Loads every node block that holds an entry of the directory `recorded`, each with its
    /// name table, as a listing of the directory reads them.
    async fn list(recorded: &RecordedNode) -> Result<(), StateError> {
        let Some(mut child) = recorded.node.child() else {
            return Ok(());
        };
        let id_of_directory = recorded.held.id();
        let mut cycle = SiblingCycleGuard::new(child);
        loop {
            let block = recorded
                .held
                .state()
                .block_with_nametable(recorded.held.repository().clone(), NodeBlock::index(child))
                .await?;
            let node = *block.read().node(Node::index(child));
            node.walk_step(child, id_of_directory, &mut cycle)?;
            match node.sibling() {
                Some(sibling) => child = sibling,
                None => return Ok(()),
            }
        }
    }
}

impl PrefetchServed for Unmounted {
    fn repository(&self) -> &Arc<RepositoryContext> {
        &self.repository
    }

    fn state(&self) -> &Arc<State> {
        &self.state
    }

    /// No mount publishes over a tree that none serves.
    fn superseded(&self) -> bool {
        false
    }
}

/// A warm-up of a revision's tree that no mount serves.
pub struct UnmountedPrefetch(pub Arc<Unmounted>);

impl PrefetchHost for UnmountedPrefetch {
    type Served = Unmounted;

    fn prefetch_tasks(&self) -> &PrefetchTasks {
        &self.0.tasks
    }

    fn prefetch_served(&self) -> Arc<Unmounted> {
        self.0.clone()
    }

    fn read_context(&self) -> ReadContext<'_> {
        ReadContext::WhereNone(None)
    }
}

impl UnmountedPrefetch {
    /// Resolves the path in the revision's tree, across the links it enters, and loads what a
    /// listing of a recorded directory reads. A file a link serves resolves with the repository
    /// that serves it, for the task to fetch its content through.
    pub async fn resolve_recorded(&self, served: &Unmounted, recorded: &RecordedPath) -> Resolved {
        let found = match served.recorded_node(recorded).await {
            Ok(Some(found)) => found,
            Ok(None) => return Resolved::Skipped,
            Err(failed) => return failed,
        };
        if !recorded.directory {
            if !found.linked {
                return Resolved::File(found.node.address);
            }
            return Resolved::Linked(found.held.repository().clone(), found.node.address);
        }
        match Unmounted::list(&found).await {
            Ok(()) => Resolved::Directory,
            Err(error) => Resolved::Failed(Box::new(error)),
        }
    }
}

/// `warmed` as a summary line spells it: each kind's count and payload MiB.
fn warmed_blocks(warmed: &WarmedBlocks) -> String {
    format!(
        "{} node blocks ({:.1} MiB read), {} name tables ({:.1} MiB fetched), {} file-metadata \
         blocks ({:.1} MiB fetched), {} failed",
        warmed.blocks,
        mib(warmed.block_bytes),
        warmed.name_tables,
        mib(warmed.name_table_bytes),
        warmed.file_metadata,
        mib(warmed.file_metadata_bytes),
        warmed.failures
    )
}

/// MiB the process has fetched from remotes since the count stood at `before`.
fn fetched_since(before: u64) -> f64 {
    mib(lore_storage::remote_fetch_bytes().saturating_sub(before))
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB
}
