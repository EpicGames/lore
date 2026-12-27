// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The walk of the tree that cloning writes: [`WALKERS`] directory walkers take the earliest
//! directory not yet walked from one work list sorted by tree position ([`TreePosition`]), each
//! walking the directory's whole chain, and post its files and the directories to create to one
//! collector-writer task, which hands them out by the same position and starts a write task for
//! each ([`collector_writer`]). So each directory's files and creates are written together, in
//! depth-first tree order: on NTFS, a directory's files written together cost fewer writes of its
//! index than the same files written among those of other directories.

use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::VecDeque;
use std::collections::btree_map;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use tokio::sync::Notify;
use tokio::sync::OnceCell;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::TryAcquireError;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::CLONE_FILE_MAX;
use super::CloneContext;
use super::CloneError;
use super::CloneWorkItem;
use super::FileWriteContext;
use super::MountStates;
use super::clone_file;
use super::connect_link;
use super::ensure_directory;
use super::record_write;
use crate::errors::Cancelled;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_info;
use crate::node::*;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::runtime::no_cancel;
use crate::state;
use crate::state::State;
use crate::util::path::EntryPath;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;

/// The bits of a [`TreePosition`].
const POSITION_BITS: u32 = u128::BITS;

/// [`TreePosition::used`] of a position whose bits ran out: no level is appended below it.
const POSITION_FULL: u8 = u8::MAX;

/// A directory's place in depth-first tree order, as a 128-bit number compared as an integer.
///
/// The root's position is 0. A directory or link entered from the chain of directory `D` takes
/// `D`'s position with the code of its rank appended below `D`'s bits: its rank among the entries
/// of `D`'s chain the walk enters, counted from 0 in chain order. The code ([`rank_code`]) is
/// prefix-free, keeps the order of ranks, and has no code of zeros alone, so a directory's
/// position, zero below its own bits, is smaller than that of anything below it, the subtrees of
/// one directory follow in chain order, each whole before the next, and no two positions are
/// equal. A code fits only where it leaves at least one bit below it, so every position that fits
/// has a range below its own bits. A code that does not fit puts the directory at the top of its
/// parent's range, the parent's position with every bit below the parent's own set, and marks it
/// full. No position of a directory that fits is that high, as its lowest bit is clear, so the
/// directory sorts after its parent, and after every sibling that fits and its subtree, as its
/// rank does; no code of a higher rank fits either. Every directory below a full one shares its
/// position, so their order among themselves is lost, and they stay together between the subtrees
/// before and after them. A linked tree's root takes the position of its link.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::repository::clone) struct TreePosition {
    /// The high 64 bits of the position.
    high: u64,
    /// The low 64 bits of the position.
    low: u64,
    /// The bits the levels above use, from the top, or [`POSITION_FULL`].
    used: u8,
}

impl TreePosition {
    /// The position of the root of the tree the walk clones.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) const ROOT: Self = Self {
        high: 0,
        low: 0,
        used: 0,
    };

    /// Whether the position ran out of bits, so no level is appended below it.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn is_full(&self) -> bool {
        self.used == POSITION_FULL
    }

    /// The position as one number, which compares as tree order.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn value(&self) -> u128 {
        (u128::from(self.high) << 64) | u128::from(self.low)
    }

    /// The position of the entry of rank `rank` in this directory's chain: this position with the
    /// rank's code appended, or this position, full, where the code does not fit.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn child(&self, rank: u32) -> Self {
        if self.used == POSITION_FULL {
            return *self;
        }
        let (code, length) = rank_code(rank);
        if u32::from(self.used) + length >= POSITION_BITS {
            let top = self.value() | (u128::MAX >> self.used);
            return Self {
                high: (top >> 64) as u64,
                low: top as u64,
                used: POSITION_FULL,
            };
        }
        let used = u32::from(self.used) + length;
        let value = self.value() | (u128::from(code) << (POSITION_BITS - used));
        Self {
            high: (value >> 64) as u64,
            low: value as u64,
            used: used as u8,
        }
    }
}

/// The code of the rank `rank` in a [`TreePosition`] and its length in bits, at most 64: `01` for
/// 0, else `1` then the Elias gamma code of the rank with its length prefix in ones, that is
/// `L - 1` ones, a zero and the rank's low `L - 1` bits, for a rank of `L` bits. So ranks 0 and 1
/// take 2 bits, 2 and 3 take 4, 4 to 7 take 6, and each doubling of the rank 2 more. Read from the
/// top, the codes are prefix-free and in the order of the ranks, and none is zeros alone.
fn rank_code(rank: u32) -> (u64, u32) {
    if rank == 0 {
        return (0b01, 2);
    }
    let length = u32::BITS - rank.leading_zeros();
    let ones = ((1_u64 << (length - 1)) - 1) << length;
    let low = u64::from(rank) & ((1_u64 << (length - 1)) - 1);
    ((1_u64 << (2 * length - 1)) | ones | low, 2 * length)
}

/// Directory walkers of a walk.
const WALKERS: usize = 32;

/// Files and creates posted to the collector-writer and not handed out, at most. A walker waits
/// for permits before it posts, so the walk runs no further ahead of the writes.
const HELD_FILES: usize = 150_000;

/// Content bytes past which a file is a large file of the walk: held apart from its directory's
/// files, and handed out ahead of them where the large-file limits allow ([`Handout::next`]). A
/// file of at most this goes out among its directory's files in tree order, written at high
/// priority where it is stored as more than one fragment
/// ([`spans_fragments`](super::spans_fragments)).
#[lore_macro::test_pub]
const LARGE_FILE_BYTES: u64 = 4 << 20;

/// Bytes charged to the large files ([`LARGE_FILE_BYTES`]) being written, past which no large file
/// goes out ahead of its directory. Each is charged the smaller of its size and half of this
/// ([`WalkerLimits::large_charge`]). A large file the hand-out reached in tree order goes out with
/// its directory's files whatever the total, within the write slots alone
/// ([`WalkerLimits::slots`]), and its charge counts towards the total ([`Handout::next`]).
const LARGE_AHEAD_BYTES: u64 = 8 << 30;

/// Files and creates a walker posts at once: at the end of a directory's chain, and each time a
/// directory holds this many more. It is also how many hand-outs the collector-writer makes at
/// most before it gives the files' permits back.
const BATCH: usize = 512;

/// The unit large-file bytes are counted in.
const KIB: u64 = 1024;

/// The limits of a [`TreeWalk`].
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::repository::clone) struct WalkerLimits {
    /// Directory walkers, at least one ([`WALKERS`]).
    walkers: usize,
    /// Files and creates posted to the collector-writer and not handed out, at most
    /// ([`HELD_FILES`]).
    held: usize,
    /// KiB charged to the large files ([`LARGE_FILE_BYTES`]) being written, past which no large
    /// file goes out ahead of its directory ([`LARGE_AHEAD_BYTES`]). A large file is charged
    /// the smaller of its size and half of this.
    large_kib: usize,
    /// Write tasks of large files at once, past which no large file goes out ahead of its
    /// directory: half of [`CLONE_FILE_MAX`]. A large file going out with its directory's files
    /// takes only a write slot ([`Self::slots`]).
    large_slots: usize,
    /// Write tasks at once ([`CLONE_FILE_MAX`]).
    slots: usize,
    /// Files and creates posted at once, and hand-outs before permits go back ([`BATCH`]).
    batch: usize,
}

impl Default for WalkerLimits {
    fn default() -> Self {
        Self {
            walkers: WALKERS,
            held: HELD_FILES,
            large_kib: (LARGE_AHEAD_BYTES / KIB) as usize,
            large_slots: CLONE_FILE_MAX / 2,
            slots: CLONE_FILE_MAX,
            batch: BATCH,
        }
    }
}

impl WalkerLimits {
    /// Files a walker posts at once: [`Self::batch`], at most [`Self::held`] and at least one.
    fn post_at(&self) -> usize {
        self.batch.min(self.held).max(1)
    }

    /// The KiB a large file of `size` bytes is charged: its size, rounded up, at most half of
    /// [`Self::large_kib`], so at least two large files are written at once whatever their size.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn large_charge(&self, size: u64) -> usize {
        let half = (self.large_kib / 2).max(1);
        usize::try_from(size.div_ceil(KIB)).map_or(half, |kib| kib.clamp(1, half))
    }
}

/// A tree the walk walks, the tree to clone or a linked tree, with the node blocks the walk loaded:
/// one slot per block the tree held as the walk began, each filled the first time a walker needs
/// the block and held while a walk entry of the tree holds the tree: until the last entry of the
/// tree is walked.
#[lore_macro::test_pub]
pub(in crate::repository::clone) struct WalkTree {
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    blocks: Box<[OnceCell<Arc<NodeBlock>>]>,
    /// Loads of a block the tree held as the walk began, counted where `watches_loads` is set.
    #[cfg(feature = "test-util")]
    pub loads: AtomicUsize,
    /// A test point: each load of a block the tree held as the walk began is counted in `loads`
    /// and yields once before it reads the block.
    #[cfg(feature = "test-util")]
    pub watches_loads: AtomicBool,
}

impl WalkTree {
    /// The tree of `state` in `repository`, no block loaded.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn new(
        repository: Arc<RepositoryContext>,
        state: Arc<State>,
    ) -> Arc<Self> {
        let blocks = (0..state.block_count()).map(|_| OnceCell::new()).collect();
        Arc::new(Self {
            repository,
            state,
            blocks,
            #[cfg(feature = "test-util")]
            loads: AtomicUsize::new(0),
            #[cfg(feature = "test-util")]
            watches_loads: AtomicBool::new(false),
        })
    }

    /// Node block `index` with its name table, loaded at the syscall pool's top priority where the
    /// walk has not loaded it yet. A call while another loads the block waits for that load and
    /// answers its block, or loads the block itself where that load failed. A block past those the
    /// tree held as the walk began is loaded each time.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) async fn block(
        &self,
        index: usize,
    ) -> Result<Arc<NodeBlock>, CloneError> {
        let Some(slot) = self.blocks.get(index) else {
            return self.load(index).await;
        };
        if let Some(block) = slot.get() {
            return Ok(block.clone());
        }
        slot.get_or_try_init(|| async {
            #[cfg(feature = "test-util")]
            if self.watches_loads.load(Ordering::Relaxed) {
                self.loads.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
            self.load(index).await
        })
        .await
        .cloned()
    }

    /// Node block `index` with its name table, read at the syscall pool's top priority.
    async fn load(&self, index: usize) -> Result<Arc<NodeBlock>, CloneError> {
        lore_io::top_priority(
            self.state
                .block_with_nametable(self.repository.clone(), index),
        )
        .await
        .forward::<CloneError>("Failed to deserialize revision state node block")
    }
}

/// A directory found and not yet walked.
struct WalkEntry {
    position: TreePosition,
    /// Orders entries of one position by when they entered the work list.
    sequence: u64,
    first_child: NodeID,
    directory: NodeID,
    path: RelativePath,
    /// The view filter's verdict for `path`.
    states: FilterStates,
    tree: Arc<WalkTree>,
}

impl WalkEntry {
    fn rank(&self) -> (u128, u64) {
        (self.position.value(), self.sequence)
    }
}

impl PartialEq for WalkEntry {
    fn eq(&self, other: &Self) -> bool {
        self.rank() == other.rank()
    }
}

impl Eq for WalkEntry {}

impl PartialOrd for WalkEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Reversed, so a [`BinaryHeap`] yields the earliest entry first.
impl Ord for WalkEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.rank().cmp(&self.rank())
    }
}

/// The directories found and not yet walked, and the walkers waiting for one.
#[derive(Default)]
struct WorkState {
    entries: BinaryHeap<WalkEntry>,
    next_sequence: u64,
    /// Walkers waiting for an entry, each registered with [`TreeWalk::work_added`].
    idle: usize,
    /// Directories and links found and not finished: a directory until its walker posted what
    /// it walked, a link until its tree's root is in the list.
    unfinished: usize,
}

/// What a walker posts in a directory's group, in chain order: a file to write, or a directory
/// the view creates for itself ([`crate::filter::Filter::creates_child_directory`]).
#[lore_macro::test_pub]
pub(in crate::repository::clone) enum Walked {
    File(CloneWorkItem),
    Create(RelativePath),
}

/// A walker's post of what it walked in one directory.
struct WalkedBatch {
    position: u128,
    items: Vec<Walked>,
    large: Vec<CloneWorkItem>,
}

/// What a [`TreeWalk`] counted, logged once as it ends.
#[lore_macro::test_pub]
#[derive(Default)]
pub(in crate::repository::clone) struct WalkCounts {
    /// The most files and creates the collector-writer held, received and not handed out.
    most_held: AtomicUsize,
    /// Posts that waited for held-file permits.
    permit_waits: AtomicU64,
    /// The most directories in the work list.
    most_listed: AtomicUsize,
    /// The most groups waiting to go out.
    most_groups: AtomicUsize,
    /// The most large files waiting to go out.
    most_large: AtomicUsize,
    /// Hand-outs of a large file held back as the earliest one's charge did not fit under
    /// [`WalkerLimits::large_kib`] with the KiB charged.
    held_by_bytes: AtomicU64,
    /// Hand-outs of a large file held back as large files held their share of the write slots.
    held_by_large_slots: AtomicU64,
    /// Large files handed out with their directory's files, whatever the KiB charged and the large
    /// files written.
    with_directory: AtomicU64,
    /// Waits of walkers for an entry.
    idle_waits: AtomicU64,
    /// Hand-outs from a group at a lower position than the group of the hand-out before.
    out_of_order: AtomicU64,
    /// Positions the walkers computed that ran out of bits ([`TreePosition::child`]).
    full_positions: AtomicU64,
    /// Directories handed out to create.
    creates: AtomicU64,
    /// The most write tasks the collector-writer held, running or ended and not reaped.
    most_tasks: AtomicUsize,
}

/// Raises `most` to `value`. Written by one task, or under a lock, so it reads and stores.
fn raise(most: &AtomicUsize, value: usize) {
    if value > most.load(Ordering::Relaxed) {
        most.store(value, Ordering::Relaxed);
    }
}

/// Records the path `path` gives among those the walk handed out, where the walk records them.
#[cfg(feature = "test-util")]
fn note_handed_out(walk: &TreeWalk, path: impl FnOnce() -> String) {
    if walk.recording.load(Ordering::Relaxed) {
        walk.handed_out.lock().push(path());
    }
}

/// Adds one to a count written by one task alone.
fn bump(count: &AtomicU64) {
    count.store(count.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
}

/// The walk of the tree to clone: the work list, its walkers' limits, and how it stops.
#[lore_macro::test_pub]
pub(in crate::repository::clone) struct TreeWalk {
    ctx: CloneContext,
    /// What every write of the walk shares ([`clone_file`]).
    writes: Arc<FileWriteContext>,
    limits: WalkerLimits,
    work: parking_lot::Mutex<WorkState>,
    /// Wakes the walkers waiting for an entry, one per entry added, or all as the walk ends.
    work_added: Notify,
    /// Permits for files and creates posted and not handed out ([`WalkerLimits::held`]). Closed
    /// as the walk stops.
    held: Semaphore,
    /// KiB charged to the large files being written ([`LargeCharge`]), which can exceed
    /// [`WalkerLimits::large_kib`]. Only the collector-writer adds to it.
    large_charged: AtomicUsize,
    /// Write tasks of large files at once.
    large_running: AtomicUsize,
    /// Wakes the collector-writer as the write task of a large file ends.
    large_ended: Notify,
    stopped: AtomicBool,
    /// The error that stopped the walk, the first one.
    error: parking_lot::Mutex<Option<CloneError>>,
    /// The cancellation of the call the walk serves, which its walkers, its link tasks and its
    /// collector-writer check.
    cancellation: CancellationCheck,
    counts: WalkCounts,
    /// The paths handed out, in order, a create's ending in `/`, where `recording` is set.
    #[cfg(feature = "test-util")]
    handed_out: parking_lot::Mutex<Vec<String>>,
    /// Whether the walk records the paths it hands out and counts the links it resolves
    /// ([`TreeWalk::recording`]).
    #[cfg(feature = "test-util")]
    recording: AtomicBool,
    /// A test point: after a write slot is refused, the collector-writer waits until every write
    /// task ended before it reaps them.
    #[cfg(feature = "test-util")]
    pub reaps_after_refusal: AtomicBool,
    /// A test point: after each hand-out, the collector-writer waits until every write task
    /// ended, so it is never refused a write slot.
    #[cfg(feature = "test-util")]
    pub writes_end_before_each_hand_out: AtomicBool,
    /// A test point: each link task waits until the walk stopped before it goes on.
    #[cfg(feature = "test-util")]
    pub links_wait_for_stop: AtomicBool,
    /// Links the link tasks began to resolve, counted where `recording` is set.
    #[cfg(feature = "test-util")]
    pub links_resolved: AtomicUsize,
    /// A test point: the root's load fails with an internal error.
    #[cfg(feature = "test-util")]
    pub root_load_fails: AtomicBool,
}

/// Writes the tree of `ctx.state` with a walk within the default limits ([`TreeWalk::run`]).
pub(in crate::repository::clone) async fn clone_walking(
    ctx: CloneContext,
) -> Result<(), CloneError> {
    TreeWalk::new(ctx, WalkerLimits::default()).run().await
}

impl TreeWalk {
    /// The walk of `ctx.state` within `limits`.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn new(ctx: CloneContext, limits: WalkerLimits) -> Arc<Self> {
        Arc::new(Self {
            writes: FileWriteContext::of(&ctx),
            ctx,
            limits,
            work: parking_lot::Mutex::new(WorkState::default()),
            work_added: Notify::new(),
            held: Semaphore::new(limits.held),
            large_charged: AtomicUsize::new(0),
            large_running: AtomicUsize::new(0),
            large_ended: Notify::new(),
            stopped: AtomicBool::new(false),
            error: parking_lot::Mutex::new(None),
            cancellation: CancellationCheck::current(),
            counts: WalkCounts::default(),
            #[cfg(feature = "test-util")]
            handed_out: parking_lot::Mutex::new(Vec::new()),
            #[cfg(feature = "test-util")]
            recording: AtomicBool::new(false),
            #[cfg(feature = "test-util")]
            reaps_after_refusal: AtomicBool::new(false),
            #[cfg(feature = "test-util")]
            writes_end_before_each_hand_out: AtomicBool::new(false),
            #[cfg(feature = "test-util")]
            links_wait_for_stop: AtomicBool::new(false),
            #[cfg(feature = "test-util")]
            links_resolved: AtomicUsize::new(0),
            #[cfg(feature = "test-util")]
            root_load_fails: AtomicBool::new(false),
        })
    }

    /// What the walk counted.
    #[cfg(feature = "test-util")]
    pub fn counts(&self) -> &WalkCounts {
        &self.counts
    }

    /// The walk of `ctx.state` within `limits` that records the paths it hands out and counts
    /// the links it resolves (`links_resolved`).
    #[cfg(feature = "test-util")]
    pub fn recording(ctx: CloneContext, limits: WalkerLimits) -> Arc<Self> {
        let walk = Self::new(ctx, limits);
        walk.recording.store(true, Ordering::Relaxed);
        walk
    }

    /// The paths a [`TreeWalk::recording`] handed out so far, in order, a create's ending in `/`.
    #[cfg(feature = "test-util")]
    pub fn handed_out(&self) -> Vec<String> {
        self.handed_out.lock().clone()
    }

    /// Walks the tree from its root with the walk's walkers and writes what the view keeps through
    /// [`collector_writer`]. Joins the walkers, each of which joins its link tasks, then the
    /// collector-writer, before it returns. Marks discovery complete once every walker ended, or
    /// once the root's load failed. The first write failure is reported ahead of the error that
    /// stopped the walk. Loads the root at the syscall pool's top priority, as the walkers load
    /// every block. Dropped before it ends, it aborts the walkers and the collector-writer, and
    /// with them their tasks.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) async fn run(self: &Arc<Self>) -> Result<(), CloneError> {
        let loaded =
            lore_io::top_priority(self.ctx.state.node(self.ctx.repository.clone(), ROOT_NODE))
                .await
                .forward::<CloneError>("Failed to deserialize revision state node block");
        #[cfg(feature = "test-util")]
        let loaded = if self.root_load_fails.load(Ordering::Relaxed) {
            Err(CloneError::internal(
                "The root's load fails at a test point",
            ))
        } else {
            loaded
        };
        let root = match loaded {
            Ok(root) => root,
            Err(err) => {
                self.mark_discovery_complete();
                return Err(err);
            }
        };
        let (batches, received) = mpsc::unbounded_channel();
        let mut collector = JoinSet::new();
        lore_spawn!(collector, collector_writer(self.clone(), received));
        if let Some(first_child) = root.child() {
            let tree = WalkTree::new(self.ctx.repository.clone(), self.ctx.state.clone());
            let mut work = self.work.lock();
            work.unfinished = 1;
            work.entries.push(WalkEntry {
                position: TreePosition::ROOT,
                sequence: 0,
                first_child,
                directory: ROOT_NODE,
                path: RelativePath::new(),
                states: FilterStates::ROOT,
                tree,
            });
        }
        let mut walkers = JoinSet::new();
        for _ in 0..self.limits.walkers.max(1) {
            lore_spawn!(walkers, walker(self.clone(), batches.clone()));
        }
        drop(batches);
        while let Some(joined) = walkers.join_next().await {
            if let Err(err) = joined {
                self.stop(CloneError::internal_with_context(
                    err,
                    "A directory walker failed",
                ));
            }
        }
        self.mark_discovery_complete();
        let written = match collector.join_next().await {
            Some(joined) => joined
                .map_err(|err| {
                    CloneError::internal_with_context(err, "The collector-writer failed")
                })
                .and_then(|written| written),
            None => Ok(()),
        };
        self.log_counts();
        written?;
        match self.error.lock().take() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Marks discovery complete, and sends a progress event saying so.
    fn mark_discovery_complete(&self) {
        let stats = &self.ctx.stats;
        stats.discovery.complete.store(true, Ordering::Relaxed);
        stats.send_progress();
    }

    /// Stops the walk with `error`, unless it stopped already: wakes every walker waiting for an
    /// entry or for held-file permits, and the collector-writer hands nothing more out.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn stop(&self, error: CloneError) {
        {
            let mut stopped_with = self.error.lock();
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
            *stopped_with = Some(error);
        }
        self.held.close();
        self.work_added.notify_waiters();
        self.large_ended.notify_one();
    }

    /// Whether the walk stopped.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Whether the walk stopped, stopping it with `Cancelled` first where the call it serves was
    /// cancelled.
    #[cfg_attr(feature = "test-util", track_caller)]
    fn stopped_or_cancelled(&self) -> bool {
        if let Err(cancelled) = self.cancellation.check() {
            self.stop(cancelled.into());
        }
        self.is_stopped()
    }

    /// The earliest entry of the work list, waiting while it is empty and other walkers are
    /// walking; `None` once the walk ended or stopped. The wait registers with
    /// [`Self::work_added`] only where the list is empty, under the list's lock, so a take that
    /// finds an entry touches the `Notify` not at all; a `notify_waiters` since the wait was made
    /// still reaches it.
    async fn take(&self) -> Option<WalkEntry> {
        loop {
            let mut added = pin!(self.work_added.notified());
            {
                let mut work = self.work.lock();
                if self.is_stopped() {
                    return None;
                }
                if let Some(entry) = work.entries.pop() {
                    return Some(entry);
                }
                if work.unfinished == 0 {
                    return None;
                }
                added.as_mut().enable();
                work.idle += 1;
                self.counts.idle_waits.fetch_add(1, Ordering::Relaxed);
            }
            added.await;
        }
    }

    /// Adds `found` to the work list and `links` to the unfinished count, and lowers it for the
    /// directory or link finished, in one lock hold. Wakes one idle walker per entry added, or
    /// every walker where the walk ended.
    fn add(&self, found: &mut Vec<WalkEntry>, links: usize) {
        let (wake, ended) = {
            let mut work = self.work.lock();
            let added = found.len();
            for mut entry in found.drain(..) {
                entry.sequence = work.next_sequence;
                work.next_sequence += 1;
                work.entries.push(entry);
            }
            work.unfinished = work.unfinished + added + links - 1;
            raise(&self.counts.most_listed, work.entries.len());
            let wake = added.min(work.idle);
            work.idle -= wake;
            (wake, work.unfinished == 0)
        };
        if ended {
            self.work_added.notify_waiters();
        } else {
            for _ in 0..wake {
                self.work_added.notify_one();
            }
        }
    }

    /// Logs what the walk counted.
    fn log_counts(&self) {
        let counts = &self.counts;
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        let most = |count: &AtomicUsize| count.load(Ordering::Relaxed);
        lore_debug!(
            "Directory walk: holding at most {} files, {} posts waited for permits, at most {} directories listed, {} groups and {} large files waiting; {} hand-outs held back by bytes and {} by the large-file slots; {} large files with their directory; {} idle waits; {} hand-outs out of order; {} full positions; {} creates; at most {} write tasks held",
            most(&counts.most_held),
            load(&counts.permit_waits),
            most(&counts.most_listed),
            most(&counts.most_groups),
            most(&counts.most_large),
            load(&counts.held_by_bytes),
            load(&counts.held_by_large_slots),
            load(&counts.with_directory),
            load(&counts.idle_waits),
            load(&counts.out_of_order),
            load(&counts.full_positions),
            load(&counts.creates),
            most(&counts.most_tasks),
        );
    }
}

/// Entries the found-directory and link vectors of a walker keep room for between directories.
const WALKER_BUFFER_ENTRIES: usize = 16;

/// What a walker found in the directory it walks and has not handed on: the group's files and
/// creates and its large files not yet posted, with the files and content bytes among them, and
/// the directories and links it noted.
#[derive(Default)]
struct Found {
    items: Vec<Walked>,
    large: Vec<CloneWorkItem>,
    files: u64,
    bytes: u64,
    directories: Vec<WalkEntry>,
    links: Vec<FoundLink>,
}

/// A link a walker found, for its link task ([`walk_link`]).
struct FoundLink {
    node: Node,
    path: RelativePath,
    position: TreePosition,
    mount_states: MountStates,
}

/// What a walker reuses from directory to directory.
#[derive(Default)]
struct WalkerBuffers {
    found: Found,
    /// The path of the directory walked, with the entry looked at appended.
    path: RelativePathBuf,
}

impl WalkerBuffers {
    /// Shrinks the found-directory and link vectors, empty once their directory is finished, back
    /// to [`WALKER_BUFFER_ENTRIES`] where one holds room for more than [`BATCH`] entries.
    fn trim(&mut self) {
        if self.found.directories.capacity() > BATCH {
            self.found.directories.shrink_to(WALKER_BUFFER_ENTRIES);
        }
        if self.found.links.capacity() > BATCH {
            self.found.links.shrink_to(WALKER_BUFFER_ENTRIES);
        }
    }
}

/// A directory walker: walks the earliest entry of the work list until the walk ends or stops,
/// stopping the walk where a directory's walk fails, and with `Cancelled` where the call the walk
/// serves is cancelled, which it checks before each directory. Joins the link tasks it spawned
/// ([`walk_link`]) before it returns, those that ended after each directory. Spends a unit of the
/// runtime's cooperative budget per directory, as [`post`] does per post, so a walker whose blocks
/// are loaded and whose permits are free still yields to the collector-writer.
async fn walker(walk: Arc<TreeWalk>, batches: mpsc::UnboundedSender<WalkedBatch>) {
    let mut buffers = WalkerBuffers::default();
    let mut links = JoinSet::new();
    while let Some(entry) = walk.take().await {
        if walk.stopped_or_cancelled() {
            break;
        }
        tokio::task::consume_budget().await;
        if let Err(err) = walk_directory(&walk, &batches, entry, &mut buffers, &mut links).await {
            walk.stop(err);
            break;
        }
        buffers.trim();
        while let Some(joined) = links.try_join_next() {
            stop_where_link_task_failed(&walk, joined);
        }
    }
    while let Some(joined) = links.join_next().await {
        stop_where_link_task_failed(&walk, joined);
    }
}

/// Stops `walk` with an internal error where the link task `joined` answers failed.
fn stop_where_link_task_failed(walk: &TreeWalk, joined: Result<(), tokio::task::JoinError>) {
    if let Err(err) = joined {
        walk.stop(CloneError::internal_with_context(err, "A link task failed"));
    }
}

/// The directory a walker walks: its tree, its position, the view filter's verdict for it, the
/// rank the next entry the walk enters takes, and the positions computed that ran out of bits.
struct DirectoryWalk<'a> {
    tree: &'a Arc<WalkTree>,
    position: TreePosition,
    states: FilterStates,
    rank: u32,
    full_positions: u64,
}

impl DirectoryWalk<'_> {
    /// Files the entry `node`, the node `node_id` at `entry`, into `found` where the view keeps
    /// it: a file into the group, or among the large files ([`LARGE_FILE_BYTES`]), counted with
    /// its content bytes; a directory with entries among the directories, and a link among the
    /// links, each at the position of the next rank; and a directory the view creates for itself
    /// ([`crate::filter::Filter::creates_child_directory`]) into the group as a create.
    fn classify_entry(
        &mut self,
        node_id: NodeID,
        node: Node,
        entry: &EntryPath<'_>,
        found: &mut Found,
    ) {
        let filter = &self.tree.repository.filter;
        let (node_states, excluded) = filter.child_emit_excludes(
            self.states,
            entry.path(),
            node.is_directory_or_link(),
            FilterMode::View,
        );
        if excluded {
            return;
        }
        if node.is_file() {
            found.files += 1;
            found.bytes += node.size;
            let file = CloneWorkItem {
                repository: self.tree.repository.clone(),
                node,
                repository_path: entry.to_path(),
            };
            if node.size > LARGE_FILE_BYTES {
                found.large.push(file);
            } else {
                found.items.push(Walked::File(file));
            }
        } else if node.is_link() {
            let position = self.next_position();
            found.links.push(FoundLink {
                node,
                path: entry.to_path(),
                position,
                mount_states: MountStates {
                    parent: self.states,
                    mount: node_states,
                },
            });
        } else if node.is_directory() {
            let created = filter
                .creates_child_directory(
                    self.states,
                    node_states,
                    entry.path(),
                    node.child().is_none(),
                )
                .then(|| entry.to_path());
            if let Some(first) = node.child() {
                let child = self.next_position();
                found.directories.push(WalkEntry {
                    position: child,
                    sequence: 0,
                    first_child: first,
                    directory: node_id,
                    path: created.clone().unwrap_or_else(|| entry.to_path()),
                    states: node_states,
                    tree: self.tree.clone(),
                });
            }
            if let Some(path) = created {
                found.items.push(Walked::Create(path));
            }
        }
    }

    /// The position of the next entry the walk enters, which takes the next rank.
    fn next_position(&mut self) -> TreePosition {
        let child = self.position.child(self.rank);
        self.full_positions += u64::from(child.is_full());
        self.rank += 1;
        child
    }
}

/// Walks the whole chain of `entry`'s directory, crossing node blocks through its tree's block
/// table, and files each entry ([`DirectoryWalk::classify_entry`]). Before each block it crosses
/// into, it ends where the walk stopped, stopping it first with `Cancelled` where the call the walk
/// serves is cancelled. The group is posted at the end of the chain and each time it holds
/// [`WalkerLimits::batch`] items ([`post`]). Once the group is posted, adds the directories it
/// noted to the work list and marks the directory finished in one lock hold, then spawns a task per
/// link it noted into `links` ([`walk_link`]).
/// So a wide directory whose chain spans many node blocks is walked by one walker while the
/// others wait for work.
///
/// A directory the view creates for itself, where it keeps it and the revision holds it empty or
/// the view names it ([`crate::filter::Filter::creates_child_directory`]), joins the group as a
/// create where the walk reaches it, whatever it holds. Any other directory is created only as an
/// ancestor of what is written below it, by the write of the first file below it, which creates
/// the file's parent and each directory above it before writing it ([`ensure_directory`]), with
/// one exception: a link's mount directory the view creates for itself ([`MountStates::creates`])
/// is created by its link task ([`enter_link`]), outside the write slots and tree order. So a
/// chain of directories is created in one call, with the first file written below it, and a
/// directory holding nothing the view keeps or names is not created.
async fn walk_directory(
    walk: &Arc<TreeWalk>,
    batches: &mpsc::UnboundedSender<WalkedBatch>,
    entry: WalkEntry,
    buffers: &mut WalkerBuffers,
    links: &mut JoinSet<()>,
) -> Result<(), CloneError> {
    let WalkEntry {
        position,
        first_child,
        directory,
        path: directory_path,
        states,
        tree,
        ..
    } = entry;
    let WalkerBuffers { found, path } = buffers;
    path.assign(&directory_path);
    let post_at = walk.limits.post_at();
    let mut walking = DirectoryWalk {
        tree: &tree,
        position,
        states,
        rank: 0,
        full_positions: 0,
    };
    let mut cycle = SiblingCycleGuard::new(directory);
    let mut node_id = first_child;
    let mut block_index = NodeBlock::index(node_id);
    let mut block = tree.block(block_index).await?;
    loop {
        let (node, entry) = read_walked_node(&block, node_id, directory, &mut cycle, path)?;
        if let Some(entry) = entry {
            walking.classify_entry(node_id, node, &entry, found);
        }
        if found.items.len() + found.large.len() >= post_at
            && !post(walk, batches, position, found).await?
        {
            return Ok(());
        }
        let Some(sibling) = node.sibling() else {
            break;
        };
        node_id = sibling;
        if NodeBlock::index(sibling) != block_index {
            if walk.stopped_or_cancelled() {
                return Ok(());
            }
            block_index = NodeBlock::index(sibling);
            block = tree.block(block_index).await?;
        }
    }
    drop(block);
    if !post(walk, batches, position, found).await? {
        return Ok(());
    }
    if walking.full_positions > 0 {
        walk.counts
            .full_positions
            .fetch_add(walking.full_positions, Ordering::Relaxed);
    }
    walk.add(&mut found.directories, found.links.len());
    for link in found.links.drain(..) {
        lore_spawn!(
            links,
            walk_link(walk.clone(), tree.repository.clone(), link)
        );
    }
    Ok(())
}

/// Reads the node `node_id` of `block`, and steps the walk to it, checking that its parent is
/// `expected_parent` and that its chain has no cycle so far (`cycle`). The node's name is appended
/// to `path` while the answered entry lives. A node whose name the read path refuses is skipped
/// with a warning, and answered with no entry ([`skip_refused_name`]). The node and its name are
/// read under one read guard of the block, released before the warning is logged and before it
/// returns.
fn read_walked_node<'p>(
    block: &NodeBlock,
    node_id: NodeID,
    expected_parent: NodeID,
    cycle: &mut SiblingCycleGuard,
    path: &'p mut RelativePathBuf,
) -> Result<(Node, Option<EntryPath<'p>>), CloneError> {
    let (node, named) = block.read_node_names(node_id, move |node, names| {
        node.walk_step(node_id, expected_parent, cycle)
            .forward::<CloneError>("invalid node hierarchy in revision state")?;
        let node = *node;
        Ok::<_, CloneError>((
            node,
            names
                .name_of()
                .map(|name| (name.is_empty(), EntryPath::enter(path, name))),
        ))
    })?;
    let Some((empty, entry)) = skip_refused_name(named, node_id)
        .forward::<CloneError>("Failed to deserialize node name")?
    else {
        return Ok((node, None));
    };
    if empty {
        return Err(CloneError::internal("Failed to deserialize node name"));
    }
    Ok((node, Some(entry)))
}

/// Posts the group's items and large files `found` holds, what was walked at `position`, to the
/// collector-writer, once it holds a held-file permit for each, taken in one acquire, which waits
/// while it lacks them, and adds the files and bytes among them to the totals of `walk`'s
/// statistics before it sends them. A full batch, of [`WalkerLimits::post_at`] or more, leaves
/// room for the next in the group's vector. Then spends a unit of the runtime's cooperative
/// budget. Answers false where the walk stopped meanwhile, leaving `found` as it is, and fails
/// where the collector-writer ended.
async fn post(
    walk: &TreeWalk,
    batches: &mpsc::UnboundedSender<WalkedBatch>,
    position: TreePosition,
    found: &mut Found,
) -> Result<bool, CloneError> {
    let count = found.items.len() + found.large.len();
    if count == 0 {
        return Ok(true);
    }
    let permits = u32::try_from(count).internal("Counting the files of a post")?;
    match walk.held.try_acquire_many(permits) {
        Ok(permit) => permit.forget(),
        Err(TryAcquireError::Closed) => return Ok(false),
        Err(TryAcquireError::NoPermits) => {
            walk.counts.permit_waits.fetch_add(1, Ordering::Relaxed);
            match walk.held.acquire_many(permits).await {
                Ok(permit) => permit.forget(),
                Err(_closed) => return Ok(false),
            }
        }
    }
    if found.files > 0 {
        let discovery = &walk.ctx.stats.discovery;
        discovery
            .total_files
            .fetch_add(std::mem::take(&mut found.files), Ordering::Relaxed);
        discovery
            .total_bytes
            .fetch_add(std::mem::take(&mut found.bytes), Ordering::Relaxed);
    }
    let post_at = walk.limits.post_at();
    let room = if count >= post_at { post_at } else { 0 };
    let batch = WalkedBatch {
        position: position.value(),
        items: std::mem::replace(&mut found.items, Vec::with_capacity(room)),
        large: std::mem::take(&mut found.large),
    };
    if batches.send(batch).is_err() {
        return Err(CloneError::internal(
            "The collector-writer ended before the walk",
        ));
    }
    tokio::task::consume_budget().await;
    Ok(true)
}

/// Resolves the link `link` found in a tree of `repository` ([`enter_link`]), adds its tree's root
/// to the work list at the link's position where it can be entered, and marks the link finished.
/// Where the walk stopped, or the call it serves is cancelled, which stops the walk with
/// `Cancelled`, it resolves nothing. A failure stops the walk.
async fn walk_link(walk: Arc<TreeWalk>, repository: Arc<RepositoryContext>, link: FoundLink) {
    #[cfg(feature = "test-util")]
    while walk.links_wait_for_stop.load(Ordering::Relaxed) && !walk.is_stopped() {
        tokio::task::yield_now().await;
    }
    let mut found = Vec::new();
    if !walk.stopped_or_cancelled() {
        match enter_link(&walk, &repository, link).await {
            Ok(Some(entry)) => found.push(entry),
            Ok(None) => {}
            Err(err) => walk.stop(err),
        }
    }
    walk.add(&mut found, 0);
}

/// The entry of the root of the tree the link `found` mounts, where its remote can be reached
/// ([`connect_link`]) and the root has entries, after creating the link's directory where
/// [`MountStates::creates`] says, unless the walk stopped meanwhile. Loads the linked tree with
/// [`load_linked_tree`].
async fn enter_link(
    walk: &TreeWalk,
    repository: &RepositoryContext,
    found: FoundLink,
) -> Result<Option<WalkEntry>, CloneError> {
    let FoundLink {
        node,
        path: link_path,
        position,
        mount_states,
    } = found;
    #[cfg(feature = "test-util")]
    if walk.recording.load(Ordering::Relaxed) {
        walk.links_resolved.fetch_add(1, Ordering::Relaxed);
    }
    let link = node.linked_node();
    let Some((linked_repository, _session)) = connect_link(repository, &link).await else {
        return Ok(None);
    };
    let (link_state, creates, first_child) =
        load_linked_tree(linked_repository.clone(), link.revision, link.node)
            .await
            .map(|(state, root)| {
                let creates = mount_states.creates(repository, &link_path, &root);
                (state, creates, root.child())
            })?;
    if walk.is_stopped() {
        return Ok(None);
    }
    lore_info!("Clone link {} in {}", linked_repository.id, link_path);
    if creates {
        let dry_run = execution_context().globals().dry_run();
        ensure_directory(&link_path, &walk.ctx.operation, &walk.ctx.stats, dry_run).await?;
    }
    let Some(first_child) = first_child else {
        return Ok(None);
    };
    Ok(Some(WalkEntry {
        position,
        sequence: 0,
        first_child,
        directory: link.node,
        path: link_path,
        states: mount_states.mount,
        tree: WalkTree::new(linked_repository, link_state),
    }))
}

/// The state of the revision `signature` of the linked repository `repository`, and the node
/// `root` its link mounts, both loaded at the syscall pool's top priority, as the walkers load
/// every block ([`WalkTree::block`]).
#[lore_macro::test_pub]
pub(in crate::repository::clone) fn load_linked_tree(
    repository: Arc<RepositoryContext>,
    signature: Hash,
    root: NodeID,
) -> impl Future<Output = Result<(Arc<State>, Node), CloneError>> {
    lore_io::top_priority(async move {
        let state = State::deserialize(repository.clone(), signature)
            .await
            .forward::<CloneError>("Failed to load revision state")?;
        let root = state
            .node(repository, root)
            .await
            .forward::<CloneError>("Failed to deserialize revision state node block")?;
        Ok((state, root))
    })
}

/// What was posted to the collector-writer and not handed out: groups of files and creates by
/// their directory's position, a later post of a position appended to its group, and large files
/// ([`LARGE_FILE_BYTES`]) by position, in the order they were posted within one; and the furthest
/// position a group item was handed out at, or every position once the walk posted everything.
#[lore_macro::test_pub]
#[derive(Default)]
pub(in crate::repository::clone) struct Handout {
    groups: BTreeMap<u128, VecDeque<Walked>>,
    large: BTreeMap<(u128, u64), CloneWorkItem>,
    next_large: u64,
    held: usize,
    front: u128,
}

/// What [`Handout::next`] hands out.
#[lore_macro::test_pub]
pub(in crate::repository::clone) enum Picked {
    /// The next item of the earliest group, the group's position, and whether the group is now
    /// empty.
    Group(Walked, u128, bool),
    /// A large file, handed out with its directory's files or ahead of its directory, and the KiB
    /// it is charged ([`WalkerLimits::large_charge`]).
    Large(CloneWorkItem, usize),
}

impl Handout {
    /// Files and creates the hand-out holds.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn len(&self) -> usize {
        self.held
    }

    /// Whether the hand-out holds nothing.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn is_empty(&self) -> bool {
        self.held == 0
    }

    /// Files `items` into the group of `position`, and the large files of `large`.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn file(
        &mut self,
        position: u128,
        items: Vec<Walked>,
        large: Vec<CloneWorkItem>,
    ) {
        self.held += items.len() + large.len();
        if !items.is_empty() {
            match self.groups.entry(position) {
                btree_map::Entry::Vacant(group) => {
                    group.insert(VecDeque::from(items));
                }
                btree_map::Entry::Occupied(mut group) => group.get_mut().extend(items),
            }
        }
        for file in large {
            self.large.insert((position, self.next_large), file);
            self.next_large += 1;
        }
    }

    /// The next item to hand out: the earliest large file where the hand-out reached its position,
    /// whatever the KiB the large files being written are charged (`charged`) and however many
    /// are written (`large_running`); else the earliest large file where its charge fits under
    /// [`WalkerLimits::large_kib`] with `charged` and fewer than [`WalkerLimits::large_slots`]
    /// large files are written; else the next item of the earliest group. The hand-out reached
    /// the earliest group's position, so that a group handed out ahead of tree order does not pass
    /// the groups still held; where no group is held, it reached the furthest position a group
    /// item was handed out at, or every position once the walk posted everything
    /// ([`Self::posted_all`]). A large file that cannot go out holds back every large file behind
    /// it. Counts in `counts` a large file handed out with its directory, and one held back by the
    /// bytes or the slots.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn next(
        &mut self,
        limits: &WalkerLimits,
        charged: usize,
        large_running: usize,
        counts: &WalkCounts,
    ) -> Option<Picked> {
        let group = self.groups.first_entry();
        if let Some(first) = self.large.first_entry() {
            let kib = limits.large_charge(first.get().node.size);
            let reached = group
                .as_ref()
                .map_or(self.front, |earliest| *earliest.key());
            let goes_out = if first.key().0 <= reached {
                bump(&counts.with_directory);
                true
            } else if large_running >= limits.large_slots {
                bump(&counts.held_by_large_slots);
                false
            } else if kib > limits.large_kib.saturating_sub(charged) {
                bump(&counts.held_by_bytes);
                false
            } else {
                true
            };
            if goes_out {
                self.held -= 1;
                return Some(Picked::Large(first.remove(), kib));
            }
        }
        let mut group = group?;
        let position = *group.key();
        let item = group.get_mut().pop_front()?;
        let emptied = group.get().is_empty();
        if emptied {
            group.remove();
        }
        self.held -= 1;
        self.front = self.front.max(position);
        Some(Picked::Group(item, position, emptied))
    }

    /// Records that the walk posted everything, so that once no group is held, the hand-out has
    /// reached every position.
    #[lore_macro::test_pub]
    pub(in crate::repository::clone) fn posted_all(&mut self) {
        self.front = u128::MAX;
    }

    /// Groups and large files waiting.
    fn waiting(&self) -> (usize, usize) {
        (self.groups.len(), self.large.len())
    }

    /// Drops everything the hand-out holds.
    fn clear(&mut self) {
        self.groups.clear();
        self.large.clear();
        self.held = 0;
    }
}

/// The large-file KiB and slot a write task holds, taken as the task is spawned and given back as
/// it ends, waking the collector-writer.
struct LargeCharge {
    walk: Arc<TreeWalk>,
    kib: usize,
}

impl LargeCharge {
    /// Charges `kib` and a large-file slot to `walk`.
    fn take(walk: &Arc<TreeWalk>, kib: usize) -> Self {
        walk.large_charged.fetch_add(kib, Ordering::AcqRel);
        walk.large_running.fetch_add(1, Ordering::AcqRel);
        Self {
            walk: walk.clone(),
            kib,
        }
    }
}

impl Drop for LargeCharge {
    fn drop(&mut self) {
        self.walk
            .large_charged
            .fetch_sub(self.kib, Ordering::AcqRel);
        self.walk.large_running.fetch_sub(1, Ordering::AcqRel);
        self.walk.large_ended.notify_one();
    }
}

/// What a write task of the collector-writer answers: the modified-time entry of a file written.
type Written = Result<Option<state::ModifiedTimeEntry>, CloneError>;

/// Creates `directory` and its ancestors as [`ensure_directory`] does, holding the write `slot`
/// until it ends. Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn create_walked_directory(
    walk: Arc<TreeWalk>,
    directory: RelativePath,
    slot: OwnedSemaphorePermit,
) -> impl Future<Output = Written> {
    async move {
        let dry_run = execution_context().globals().dry_run();
        let created =
            ensure_directory(&directory, &walk.ctx.operation, &walk.ctx.stats, dry_run).await;
        drop(slot);
        created.map(|()| None)
    }
}

/// The task that takes the walkers' posts and writes what they hold: one write task per file
/// ([`clone_file`]) or create ([`create_walked_directory`]), each holding a permit of
/// [`CloneStats::file_inflight`](super::CloneStats), raised or lowered to
/// [`WalkerLimits::slots`], and a large file also its [`LargeCharge`].
///
/// Each turn it files every waiting post, hands items out while a slot is free
/// ([`Handout::next`]), and gives back the held-file permits of the items handed out where a group
/// emptied, at each large file, every [`WalkerLimits::batch`] items, and once nothing waits. It
/// reaps the write tasks that ended at the end of each turn, and within a turn once it holds
/// [`WalkerLimits::slots`] and one [`WalkerLimits::batch`] of them: a write ends and frees its
/// slot before it is reaped, so a turn whose writes end as fast as it hands them out, as in a dry
/// run, holds no more ended tasks than that. Then it waits for a write task to end where it was
/// refused a slot, else for a post, or for a large file to end where only large files wait. Only
/// this task adds large-file charges, so a charge that fits still fits as it is added. It stops the
/// walk where a write it reaps failed with `Cancelled`, and with `Cancelled` where the call the
/// walk serves is cancelled, which it checks before each hand-out. Once the walk stops, it hands
/// nothing more out, within a turn too, and lets the started writes end. Ends once every walker
/// ended, nothing waits and every write task is joined, storing the files' modified times, in a
/// stretch that takes no cancel and grows with the files written, and answering the first write
/// failure ([`record_write`]); every failure but `Cancelled` is logged, and after it the other
/// items are still written. It is the one task that hands writes out, so the rate of hand-outs is
/// bound to one core.
async fn collector_writer(
    walk: Arc<TreeWalk>,
    mut received: mpsc::UnboundedReceiver<WalkedBatch>,
) -> Result<(), CloneError> {
    let limits = walk.limits;
    let stats = walk.ctx.stats.clone();
    let slots = stats.file_inflight.available_permits();
    if slots < limits.slots {
        stats.file_inflight.add_permits(limits.slots - slots);
    } else {
        stats.file_inflight.forget_permits(slots - limits.slots);
    }
    let mut handout = Handout::default();
    let mut tasks: JoinSet<Written> = JoinSet::new();
    #[cfg(feature = "test-util")]
    let mut armed_tasks = Vec::new();
    let mut failure = None;
    let mut open = true;
    let mut unreturned = 0;
    let mut last_position = 0;
    loop {
        while open {
            match received.try_recv() {
                Ok(batch) => handout.file(batch.position, batch.items, batch.large),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    open = false;
                    handout.posted_all();
                }
            }
        }
        let (groups, large) = handout.waiting();
        raise(&walk.counts.most_groups, groups);
        raise(&walk.counts.most_large, large);
        raise(&walk.counts.most_held, handout.len());

        let mut waits_for_slot = false;
        let mut waits_for_large = false;
        while !handout.is_empty() && !walk.stopped_or_cancelled() {
            let Ok(slot) = stats.file_inflight.clone().try_acquire_owned() else {
                waits_for_slot = true;
                break;
            };
            let picked = handout.next(
                &limits,
                walk.large_charged.load(Ordering::Acquire),
                walk.large_running.load(Ordering::Acquire),
                &walk.counts,
            );
            let (_task, gives_back) = match picked {
                Some(Picked::Group(item, position, emptied)) => {
                    if position < last_position {
                        bump(&walk.counts.out_of_order);
                    }
                    last_position = position;
                    (spawn_item(&walk, &mut tasks, item, slot), emptied)
                }
                Some(Picked::Large(file, kib)) => {
                    (spawn_large(&walk, &mut tasks, file, kib, slot), true)
                }
                None => {
                    waits_for_large = true;
                    break;
                }
            };
            #[cfg(feature = "test-util")]
            if walk.reaps_after_refusal.load(Ordering::Relaxed) {
                armed_tasks.push(_task);
            }
            if tasks.len() >= limits.slots + limits.batch {
                reap_ended(&mut tasks, &walk, &mut failure);
            }
            #[cfg(feature = "test-util")]
            if walk.writes_end_before_each_hand_out.load(Ordering::Relaxed) {
                while stats.file_inflight.available_permits() < limits.slots {
                    tokio::task::yield_now().await;
                }
            }
            unreturned += 1;
            if gives_back || unreturned >= limits.batch {
                walk.held.add_permits(unreturned);
                unreturned = 0;
            }
        }
        let stopped = walk.is_stopped();
        if stopped {
            handout.clear();
        }
        if unreturned > 0 && handout.is_empty() {
            walk.held.add_permits(unreturned);
            unreturned = 0;
        }

        #[cfg(feature = "test-util")]
        if waits_for_slot && walk.reaps_after_refusal.load(Ordering::Relaxed) {
            while !armed_tasks
                .iter()
                .all(tokio::task::AbortHandle::is_finished)
            {
                tokio::task::yield_now().await;
            }
            armed_tasks.clear();
        }
        reap_ended(&mut tasks, &walk, &mut failure);
        let drained = !open && handout.is_empty();
        if drained && tasks.is_empty() {
            break;
        }
        tokio::select! {
            batch = received.recv(), if open && !waits_for_slot => match batch {
                Some(batch) if !stopped => handout.file(batch.position, batch.items, batch.large),
                Some(_) => {}
                None => {
                    open = false;
                    handout.posted_all();
                }
            },
            joined = tasks.join_next(), if waits_for_slot || drained => {
                if let Some(joined) = joined {
                    record_walk_write(&walk, joined, &mut failure);
                }
            }
            () = walk.large_ended.notified(), if waits_for_large => {}
        }
    }
    let _recording = no_cancel();
    walk.ctx
        .modified_times
        .store(walk.ctx.repository.clone())
        .await;
    failure.map_or(Ok(()), Err)
}

/// The write of `file` ([`clone_file`]), holding `slot`.
fn write_file(
    walk: &TreeWalk,
    file: CloneWorkItem,
    slot: OwnedSemaphorePermit,
) -> impl Future<Output = Written> + use<> {
    clone_file(
        walk.writes.clone(),
        file.repository,
        file.node,
        file.repository_path,
        slot,
    )
}

/// Spawns the write task of the group item `item` into `tasks`, holding `slot`, and answers the
/// task's handle.
fn spawn_item(
    walk: &Arc<TreeWalk>,
    tasks: &mut JoinSet<Written>,
    item: Walked,
    slot: OwnedSemaphorePermit,
) -> tokio::task::AbortHandle {
    match item {
        Walked::File(file) => {
            #[cfg(feature = "test-util")]
            note_handed_out(walk, || file.repository_path.to_string());
            lore_spawn!(tasks, write_file(walk, file, slot))
        }
        Walked::Create(directory) => {
            bump(&walk.counts.creates);
            #[cfg(feature = "test-util")]
            note_handed_out(walk, || format!("{directory}/"));
            lore_spawn!(
                tasks,
                create_walked_directory(walk.clone(), directory, slot)
            )
        }
    }
}

/// Spawns the write task of the large file `file` into `tasks`, holding `slot` and the
/// [`LargeCharge`] of `kib`, and answers the task's handle.
fn spawn_large(
    walk: &Arc<TreeWalk>,
    tasks: &mut JoinSet<Written>,
    file: CloneWorkItem,
    kib: usize,
    slot: OwnedSemaphorePermit,
) -> tokio::task::AbortHandle {
    let charge = LargeCharge::take(walk, kib);
    #[cfg(feature = "test-util")]
    note_handed_out(walk, || file.repository_path.to_string());
    lore_spawn!(
        tasks,
        write_file(walk, file, slot).map(move |written| {
            drop(charge);
            written
        })
    )
}

/// Reaps the write tasks of `tasks` that ended ([`record_walk_write`]), after counting every task
/// `tasks` holds in [`WalkCounts::most_tasks`]: `tasks` grows only between reaps.
fn reap_ended(tasks: &mut JoinSet<Written>, walk: &TreeWalk, failure: &mut Option<CloneError>) {
    raise(&walk.counts.most_tasks, tasks.len());
    while let Some(joined) = tasks.try_join_next() {
        record_walk_write(walk, joined, failure);
    }
}

/// Records the outcome of the write task `joined` ([`record_write`]), and stops `walk` where the
/// write failed with `Cancelled`, so that nothing more is handed out.
fn record_walk_write(
    walk: &TreeWalk,
    joined: Result<Written, tokio::task::JoinError>,
    failure: &mut Option<CloneError>,
) {
    if record_write(joined, &walk.ctx.modified_times, failure) {
        walk.stop(Cancelled.into());
    }
}
