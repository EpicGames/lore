// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The background warm-up a virtual clone starts once it has published: the paths of an access
//! recording, then the tree, fetched into the local store the mount reads.
//!
//! The task is the same for every provider that holds its state. A provider supplies what it
//! serves and how a recorded path resolves on its mount ([`PrefetchHost`]).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use dashmap::DashMap;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lore_base::lore_spawn;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_transport::StorageSession;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::task::JoinSet;

use crate::immutable;
use crate::immutable::CacheGets;
use crate::lore_info;
use crate::lore_warn;
use crate::repository::RepositoryContext;
use crate::repository::clone::warm_tree;
use crate::repository::prefetch::PrefetchPlan;
use crate::repository::prefetch::RecordedPath;
use crate::repository::prefetch::Recording;
use crate::repository::prefetch::StopWhen;
use crate::repository::prefetch::TreePrefetch;
use crate::repository::prefetch::WarmedBlocks;
use crate::repository::prefetch::warm_blocks;
use crate::state::State;

/// Recorded paths resolving at once, started in recorded order.
const RECORDING_RESOLVING: usize = 2048;

/// Resolved files whose contents are fetching at once.
const RECORDING_CONTENT_FETCHES: usize = 512;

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

    /// Whether a warm-up started by [`start`] is still running.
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
    /// A file whose content the provider fetched itself, as one another repository serves, with
    /// the payload bytes it fetched.
    Fetched(u64),
    /// Absent from the revision, excluded by the view, or of the other kind.
    Skipped,
    /// A read failed.
    Failed,
}

/// The provider a warm-up runs on.
pub trait PrefetchHost: Send + Sync + 'static {
    type Served: PrefetchServed;

    fn prefetch_tasks(&self) -> &PrefetchTasks;

    /// What the provider serves at the call.
    fn prefetch_served(&self) -> Arc<Self::Served>;

    /// Runs `work` under the execution context the provider's mount reads with.
    fn prefetch_scoped<F: Future + Send>(&self, work: F) -> impl Future<Output = F::Output> + Send;

    /// Resolves `recorded` as the mount serving `served` would on a lookup, reading what the
    /// lookup reads.
    fn resolve_recorded(
        &self,
        served: &Self::Served,
        recorded: &RecordedPath,
    ) -> impl Future<Output = Resolved> + Send;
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

#[derive(Default)]
struct RecordingWarmed {
    directories: u64,
    files: u64,
    /// Payload bytes fetched for the files' contents.
    content_bytes: u64,
    skipped: u64,
    /// Paths whose read failed, and files whose content failed to fetch.
    failed: u64,
    /// A swap published another revision before every path was resolved.
    superseded: bool,
}

/// Warms what `plan` names in one background task of `host` and returns at once: the recording's
/// paths first, in recorded order, then the tree. Each part logs one summary line.
/// [`PrefetchTasks::stop`] cancels the task.
pub fn start<H: PrefetchHost>(host: &Arc<H>, plan: PrefetchPlan) {
    let running = Running::start(host.clone());
    let id = running.id;
    let task = lore_base::runtime::outside_call(|| {
        lore_spawn!(async move {
            Box::pin(prefetch(&*running.host, plan)).await;
            drop(running);
        })
    });
    let tasks = host.prefetch_tasks();
    tasks.tasks.insert(id, task.abort_handle());
    if task.is_finished() {
        tasks.tasks.remove(&id);
    }
}

async fn prefetch<H: PrefetchHost>(host: &H, plan: PrefetchPlan) {
    let served = host.prefetch_served();
    if let Some(recording) = &plan.recording {
        host.prefetch_scoped(async {
            tokio::join!(
                Box::pin(prefetch_recorded_blocks(&served, recording)),
                Box::pin(prefetch_recording(host, &served, recording))
            )
        })
        .await;
    }
    if plan.tree != TreePrefetch::Off {
        Box::pin(host.prefetch_scoped(prefetch_tree(&served, plan.tree))).await;
    }
}

async fn prefetch_recording<H: PrefetchHost>(host: &H, served: &H::Served, recording: &Recording) {
    let started = Instant::now();
    let fetched = lore_storage::remote_fetch_bytes();
    let warmed = warm_recording(host, served, &recording.paths).await;
    lore_info!(
        "Prefetch of {} recorded paths from {} for revision {}{}: {} directories and {} files \
         warmed ({:.1} MiB of content), {} skipped, {} failed, {:.1} MiB fetched in {:.2} s",
        recording.paths.len(),
        recording.source.display(),
        served.revision(),
        if warmed.superseded {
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
}

/// Resolves every recorded path as a lookup on the mount would, and fetches every recorded
/// file's content. Paths start resolving in recorded order, [`RECORDING_RESOLVING`] at a time,
/// so that one slow listing holds up no other; each resolved file's content is cached through
/// one session, taken once, in the order the files resolve, [`RECORDING_CONTENT_FETCHES`] files
/// at a time. With no session, every file's content counts as failed.
async fn warm_recording<H: PrefetchHost>(
    host: &H,
    served: &H::Served,
    paths: &[RecordedPath],
) -> RecordingWarmed {
    let mut warmed = RecordingWarmed::default();
    let session = immutable::cache_session(served.repository())
        .await
        .inspect_err(|error| lore_warn!("Prefetch of recorded file contents: {error}"))
        .ok();
    let mut contents: JoinSet<(u64, bool)> = JoinSet::new();
    let mut resolved: VecDeque<Address> = VecDeque::new();
    let mut resolving = FuturesUnordered::new();
    let mut pending = paths.iter();
    loop {
        while resolving.len() < RECORDING_RESOLVING && !served.superseded() {
            let Some(recorded) = pending.next() else {
                break;
            };
            resolving.push(host.resolve_recorded(served, recorded));
        }
        while contents.len() < RECORDING_CONTENT_FETCHES
            && let Some(address) = resolved.pop_front()
        {
            match &session {
                Some(session) => {
                    fetch_content(&mut contents, served.repository(), session, address);
                }
                None => warmed.failed += 1,
            }
        }
        tokio::select! {
            Some(outcome) = resolving.next() => match outcome {
                Resolved::Directory => warmed.directories += 1,
                Resolved::File(address) => {
                    warmed.files += 1;
                    resolved.push_back(address);
                }
                Resolved::Fetched(bytes) => {
                    warmed.files += 1;
                    warmed.content_bytes += bytes;
                }
                Resolved::Skipped => warmed.skipped += 1,
                Resolved::Failed => warmed.failed += 1,
            },
            Some(fetched) = contents.join_next() => {
                let (bytes, failed) = fetched.unwrap_or((0, true));
                warmed.content_bytes += bytes;
                warmed.failed += u64::from(failed);
            }
            else => break,
        }
    }
    warmed.superseded = pending.len() > 0;
    warmed
}

/// Caches the content at `address` through `session` in a task of `contents`, which answers the
/// payload bytes fetched and whether the fetch failed.
fn fetch_content(
    contents: &mut JoinSet<(u64, bool)>,
    repository: &Arc<RepositoryContext>,
    (session, permits): &(Arc<StorageSession>, CacheGets),
    address: Address,
) {
    let cached = immutable::cache_through(
        repository.clone(),
        session.clone(),
        permits.clone(),
        vec![address],
        true,
    );
    lore_spawn!(
        contents,
        futures::FutureExt::map(cached, |cached| (cached.bytes, cached.failure.is_some()))
    );
}

/// Stops a warm-up of `served` once the provider publishes over it.
fn stop_when_superseded<S: PrefetchServed>(served: &Arc<S>) -> StopWhen {
    let watched = served.clone();
    Arc::new(move || watched.superseded())
}

/// Fetches the node blocks `recording` names, in its order, as [`warm_blocks`] does, and logs
/// one summary line.
async fn prefetch_recorded_blocks<S: PrefetchServed>(served: &Arc<S>, recording: &Recording) {
    if recording.blocks.is_empty() {
        return;
    }
    let started = Instant::now();
    let warmed = warm_blocks(
        served.repository().clone(),
        served.state().clone(),
        Some(&recording.blocks),
        stop_when_superseded(served),
    )
    .await;
    match warmed {
        Ok(warmed) => lore_info!(
            "Prefetch of {} recorded blocks from {} for revision {}: {} in {:.2} s",
            recording.blocks.len(),
            recording.source.display(),
            served.revision(),
            warmed_blocks(&warmed),
            started.elapsed().as_secs_f64()
        ),
        Err(error) => lore_warn!(
            "Prefetch of recorded blocks for revision {} stopped after {:.2} s: {error}",
            served.revision(),
            started.elapsed().as_secs_f64()
        ),
    }
}

async fn prefetch_tree<S: PrefetchServed>(served: &Arc<S>, tree: TreePrefetch) {
    let started = Instant::now();
    let fetched = lore_storage::remote_fetch_bytes();
    let repository = served.repository().clone();
    let state = served.state().clone();
    let stop = stop_when_superseded(served);
    let levels = match tree {
        TreePrefetch::Off => return,
        TreePrefetch::Levels(levels) => levels.get(),
        TreePrefetch::View => u32::MAX,
        TreePrefetch::Blocks => {
            match warm_blocks(repository, state, None, stop).await {
                Ok(warmed) => lore_info!(
                    "Tree prefetch of every block for revision {}: {}, {:.1} MiB fetched in \
                     {:.2} s",
                    served.revision(),
                    warmed_blocks(&warmed),
                    fetched_since(fetched),
                    started.elapsed().as_secs_f64()
                ),
                Err(error) => lore_warn!(
                    "Tree prefetch of every block for revision {} stopped after {:.2} s: {error}",
                    served.revision(),
                    started.elapsed().as_secs_f64()
                ),
            }
            return;
        }
    };
    let depth = if levels == u32::MAX {
        "the whole view".to_string()
    } else {
        format!("depth {levels}")
    };
    match warm_tree(repository, state, levels, stop).await {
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
