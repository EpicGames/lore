// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::BuildHasherDefault;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use arc_swap::ArcSwap;
use lore_base::error::Cancelled;
use lore_base::types::PassThroughHasher;
use parking_lot::RwLock;
use smallvec::SmallVec;

use crate::lore_debug;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeID;
use crate::node::PatchKind;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::state::ChainWalk;
use crate::state::State;
use crate::state::StateError;

/// Scan steps an unindexed [`State::find_subnode_in`] walk must take to count as a slow scan.
/// Keeps small directories out of the index and off the LRU.
const INDEX_STEP_THRESHOLD: u32 = 32;

/// Maximum directories kept indexed concurrently on one [`State`].
const MAX_INDEXED_DIRS: usize = 32;

/// Maximum child entries kept across all indexed directories on one [`State`].
const MAX_INDEXED_ENTRIES: usize = 262_144;

/// Maximum directories remembered as exceeding [`MAX_INDEXED_ENTRIES`] so lookups do not re-list
/// them repeatedly.
const MAX_TOO_WIDE_DIRS: usize = 16;

/// Ring size of directories seen in one slow scan before a second slow scan builds an index, so
/// one-off lookups on a cold wide directory do not list the whole chain.
const SEEN_SLOW_RING_LEN: usize = 32;

/// Maximum concurrent in-flight index builds on one [`State`], bounding peak transient memory.
const MAX_CONCURRENT_BUILDS: usize = 2;

/// Interval (in visited children) at which [`State::build_lookup_index`] polls
/// [`CancellationCheck`]. Power of two so the check is a bitmask test.
const BUILD_CANCEL_CHECK_MASK: usize = 0xff;

/// Initial capacity reserved for the listing `Vec` during an index build.
const BUILD_LIST_INITIAL_CAP: usize = 64;

type PassThroughHashMap<K, V> = HashMap<K, V, BuildHasherDefault<PassThroughHasher>>;

/// Matches for one `name_hash` inside an indexed directory, in sibling order (head first).
#[derive(Clone)]
enum HashBucket {
    One(NodeID),
    Many(SmallVec<[NodeID; 2]>),
}

impl HashBucket {
    fn push_back(&mut self, id: NodeID) {
        match self {
            Self::One(first) => {
                let mut ids = SmallVec::new();
                ids.push(*first);
                ids.push(id);
                *self = Self::Many(ids);
            }
            Self::Many(ids) => ids.push(id),
        }
    }

    fn prepend(&mut self, id: NodeID) {
        match self {
            Self::One(first) => {
                let mut ids = SmallVec::new();
                ids.push(id);
                ids.push(*first);
                *self = Self::Many(ids);
            }
            Self::Many(ids) => ids.insert(0, id),
        }
    }

    fn remove(&mut self, id: NodeID) -> Option<bool> {
        match self {
            Self::One(first) if *first == id => Some(true),
            Self::One(_) => None,
            Self::Many(ids) => {
                let pos = ids.iter().position(|&held| held == id)?;
                ids.remove(pos);
                if ids.is_empty() {
                    Some(true)
                } else {
                    if ids.len() == 1 {
                        *self = Self::One(ids[0]);
                    }
                    Some(false)
                }
            }
        }
    }

    fn copy_ids(&self) -> SmallVec<[NodeID; 2]> {
        match *self {
            Self::One(id) => SmallVec::from_elem(id, 1),
            Self::Many(ref ids) => ids.clone(),
        }
    }
}

struct DirectoryMap {
    /// Chain log sequence up to which `by_hash` reflects every change in `parent`'s chain.
    log_seq: u32,
    by_hash: PassThroughHashMap<u64, HashBucket>,
    entry_count: usize,
    /// Set once a patch failed to apply (e.g. log overflowed or an in-place rename collided with
    /// an occupied bucket); the next lookup evicts this entry.
    stale: bool,
}

impl DirectoryMap {
    fn from_children(log_seq: u32, children: Vec<(NodeID, u64)>) -> Self {
        let entry_count = children.len();
        // Reserve modest growth slack so batch adds right after indexing do not immediately rehash
        // under `IndexedDirectory::map.write()`.
        let cap = entry_count.saturating_add((entry_count / 4).max(16));
        let mut by_hash: PassThroughHashMap<u64, HashBucket> =
            HashMap::with_capacity_and_hasher(cap, BuildHasherDefault::default());
        for (child_id, name_hash) in children {
            match by_hash.entry(name_hash) {
                Entry::Vacant(slot) => {
                    slot.insert(HashBucket::One(child_id));
                }
                Entry::Occupied(mut slot) => {
                    slot.get_mut().push_back(child_id);
                }
            }
        }
        Self {
            log_seq,
            by_hash,
            entry_count,
            stale: false,
        }
    }

    fn remove_from_bucket(&mut self, name_hash: u64, node_id: NodeID) -> bool {
        match self.by_hash.entry(name_hash) {
            Entry::Occupied(mut slot) => match slot.get_mut().remove(node_id) {
                Some(true) => {
                    slot.remove();
                    self.entry_count = self.entry_count.saturating_sub(1);
                    true
                }
                Some(false) => {
                    self.entry_count = self.entry_count.saturating_sub(1);
                    true
                }
                None => false,
            },
            Entry::Vacant(_) => false,
        }
    }

    fn prepend_to_bucket(&mut self, name_hash: u64, node_id: NodeID) {
        match self.by_hash.entry(name_hash) {
            Entry::Vacant(slot) => {
                slot.insert(HashBucket::One(node_id));
            }
            Entry::Occupied(mut slot) => {
                slot.get_mut().prepend(node_id);
            }
        }
        self.entry_count += 1;
    }
}

/// One indexed directory, locked independently of other indexed directories so lookups, patch
/// drains, and hash-map growth in one directory never block operations on another.
struct IndexedDirectory {
    parent: NodeID,
    /// Directory's node block, held so its chain log stays resident while indexed.
    block: Arc<NodeBlock>,
    /// Reclaim count at which this entry was built.
    reclaims: u32,
    /// Monotonic stamp for LRU eviction.
    last_used: AtomicU64,
    /// Current entry count mirrored atomically for LRU budget bookkeeping.
    approx_entries: AtomicUsize,
    map: RwLock<DirectoryMap>,
}

enum DrainResult {
    /// Log is up to date (or drained cleanly); lookup may proceed against the map.
    Fresh {
        /// Net change in `entry_count` applied during this drain.
        entry_delta: isize,
        /// Optional bucket read under the same `entry.map.write()` guard when `catch_up` was
        /// called from `lookup_bucket`.
        lookup: Option<(u32, Option<HashBucket>)>,
    },
    /// Directory was discarded, is no longer a directory, its log overflowed/forgot, or an
    /// in-place rename collided with an occupied bucket. Caller must evict and fall back.
    Stale,
}

impl IndexedDirectory {
    fn new(
        parent: NodeID,
        block: Arc<NodeBlock>,
        reclaims: u32,
        log_seq: u32,
        children: Vec<(NodeID, u64)>,
        stamp: u64,
    ) -> Self {
        let count = children.len();
        Self {
            parent,
            block,
            reclaims,
            last_used: AtomicU64::new(stamp),
            approx_entries: AtomicUsize::new(count),
            map: RwLock::new(DirectoryMap::from_children(log_seq, children)),
        }
    }

    /// Replays any unseen patches from `parent`'s `ChainLog` into `self.map` in exact sequence
    /// order. Takes `self.map.write()` then `self.block.read()` briefly to copy patch headers; no
    /// block lock is held while mutating the hash map. When `query_hash` is `Some(h)`, reads `h`'s
    /// bucket before releasing `self.map.write()` to avoid a second lock acquisition.
    fn catch_up(&self, entry_cap: usize, query_hash: Option<u64>) -> DrainResult {
        let mut map = self.map.write();
        if map.stale {
            return DrainResult::Stale;
        }
        let parent_index = Node::index(self.parent);
        let mut pending: SmallVec<[(PatchKind, u64, NodeID); 8]> = SmallVec::new();
        let target_seq = {
            let reader = self.block.read();
            let parent_node = reader.node(parent_index);
            if parent_node.is_discarded() || !parent_node.is_directory() {
                map.stale = true;
                return DrainResult::Stale;
            }
            let Some(log) = reader.chain_log(parent_index) else {
                map.stale = true;
                return DrainResult::Stale;
            };
            let seq = log.seq();
            if seq == map.log_seq {
                let lookup = query_hash.map(|h| (map.log_seq, map.by_hash.get(&h).cloned()));
                return DrainResult::Fresh {
                    entry_delta: 0,
                    lookup,
                };
            }
            if !log.covers(map.log_seq) {
                map.stale = true;
                return DrainResult::Stale;
            }
            let mut cursor = map.log_seq;
            while cursor != seq {
                let Some(patch) = log.patch(cursor) else {
                    map.stale = true;
                    return DrainResult::Stale;
                };
                pending.push((patch.kind, patch.name_hash, patch.node));
                cursor = cursor.wrapping_add(1);
            }
            seq
        };

        let before = map.entry_count as isize;
        let mut i = 0;
        while i < pending.len() {
            let (kind, hash, node_id) = pending[i];
            // A rename in place writes `(Detached old_hash, node)` immediately followed by
            // `(Attached new_hash, node)` without moving `node` to the chain head. A same-parent
            // reattach also emits Detached then Attached for `node`, moving `node` to the head,
            // so when the target bucket is already occupied we conservatively mark stale instead
            // of guessing sibling order.
            if kind == PatchKind::Detached
                && let Some(&(PatchKind::Attached, new_hash, next_id)) = pending.get(i + 1)
                && next_id == node_id
            {
                if hash == new_hash {
                    // Respelling with the same hash: if there are duplicate hashes, a reattach
                    // re-prepends `node_id` to head while an in-place respell keeps its position;
                    // only a single-element bucket has identical order either way.
                    let single = matches!(map.by_hash.get(&hash), Some(HashBucket::One(id)) if *id == node_id);
                    if !single {
                        map.stale = true;
                        return DrainResult::Stale;
                    }
                    i += 2;
                    continue;
                }
                if map.by_hash.contains_key(&new_hash) {
                    map.stale = true;
                    return DrainResult::Stale;
                }
                if !map.remove_from_bucket(hash, node_id) {
                    map.stale = true;
                    return DrainResult::Stale;
                }
                map.by_hash.insert(new_hash, HashBucket::One(node_id));
                map.entry_count += 1;
                i += 2;
                continue;
            }
            match kind {
                PatchKind::Attached => {
                    if map.entry_count >= entry_cap {
                        map.stale = true;
                        return DrainResult::Stale;
                    }
                    map.prepend_to_bucket(hash, node_id);
                }
                PatchKind::Detached => {
                    if !map.remove_from_bucket(hash, node_id) {
                        map.stale = true;
                        return DrainResult::Stale;
                    }
                }
            }
            i += 1;
        }
        map.log_seq = target_seq;
        if map.entry_count == 0 {
            map.stale = true;
            return DrainResult::Stale;
        }
        let after = map.entry_count as isize;
        self.approx_entries
            .store(map.entry_count, Ordering::Relaxed);
        let lookup = query_hash.map(|h| (target_seq, map.by_hash.get(&h).cloned()));
        DrainResult::Fresh {
            entry_delta: after - before,
            lookup,
        }
    }
}

/// Checks whether `node` still belongs to `(parent, name_hash)`.
#[inline]
fn matches_bucket(node: &Node, parent: NodeID, name_hash: u64) -> bool {
    node.parent == parent && node.name_hash == name_hash
}

/// Updates the preferred deleted candidate in `LIVE` mode (dirty-delete beats staged-delete,
/// preserving sibling order on ties).
#[inline]
fn record_deleted_candidate(deleted: &mut Option<(NodeID, bool)>, id: NodeID, node: &Node) {
    let staged_delete = node.is_staged_delete();
    if deleted.is_none() || matches!(*deleted, Some((_, true))) && !staged_delete {
        *deleted = Some((id, staged_delete));
    }
}

/// Result of the synchronous fast probe on [`LookupIndex`].
pub(in crate::state) enum FastProbe {
    /// Answered without any await: `None` means absent, `Some((id, staged_delete))` means found.
    Resolved(Option<(NodeID, bool)>),
    /// Indexed directory needs an async block load for a non-resident candidate.
    NeedsSlow,
    /// Directory is not indexed or its entry was stale.
    Miss,
}

enum BucketLookup {
    Hit { log_seq: u32, bucket: HashBucket },
    Absent,
    Stale,
}

enum CandidateResolution {
    Resolved(Option<(NodeID, bool)>),
    Stale,
}

enum BuildStop {
    TooWide,
    Cancelled,
}

/// Clears a directory's in-progress build marker on drop, including cancellation or error.
struct BuildGuard<'a> {
    index: &'a LookupIndex,
    parent: NodeID,
}

impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        self.index.finish_build(self.parent);
    }
}

/// Immutable snapshot of currently indexed directories published via [`ArcSwap`] so every lookup
/// probe resolves `parent -> Arc<IndexedDirectory>` without taking any State-wide lock.
struct IndexedSnapshot {
    reclaims: u32,
    dirs: Box<[Arc<IndexedDirectory>]>,
}

/// Bounded per-directory `name_hash -> NodeID` index held lazily on a [`State`].
///
/// Each indexed directory owns an independent `Arc<IndexedDirectory>` with its own `RwLock`, fed
/// lazily from the directory's [`NodeBlock`] `ChainLog` on lookup rather than from write-side
/// hooks. Probes read the active directory list lock-free through [`ArcSwap`]; the table lock is
/// taken only on cold metadata transitions (first slow scan, build begin/finish/insert, eviction,
/// or reclaim clear).
pub(in crate::state) struct LookupIndex {
    /// Lock-free snapshot of indexed directories for probes.
    snapshot: ArcSwap<IndexedSnapshot>,
    /// Number of currently indexed directories; 0 skips loading `snapshot`.
    dir_count: AtomicUsize,
    /// Approximate total entries across indexed directories, updated atomically on drain so
    /// ordinary drains never take `table.write()` unless the budget is exceeded. A post-eviction
    /// delta can transiently inflate this counter, which self-corrects via `table.sum_entries()`
    /// on the next cap check, eviction, or insert.
    total_entries: AtomicUsize,
    /// Monotonic stamp for LRU eviction under read locks.
    use_clock: AtomicU64,
    /// Cold metadata lock (first slow scan, build coordination, insert, evict, clear).
    table: RwLock<LookupTable>,
}

struct LookupTable {
    dirs: Vec<Arc<IndexedDirectory>>,
    /// Directories whose listing exceeded the entry budget in this reclaim count; cleared on
    /// reclaim so a directory wider than the cap is not re-listed on every find.
    too_wide: Vec<NodeID>,
    /// Directories currently being listed by a `build_lookup_index` task, bounded by
    /// [`MAX_CONCURRENT_BUILDS`].
    building: Vec<NodeID>,
    /// Directories that have crossed [`INDEX_STEP_THRESHOLD`] once; a second slow scan builds an
    /// index so one-off lookups never list a wide directory.
    seen_slow: [Option<NodeID>; SEEN_SLOW_RING_LEN],
    seen_next: usize,
    reclaims: u32,
}

impl LookupTable {
    fn is_ineligible_to_build(&self, parent: NodeID) -> bool {
        self.too_wide.contains(&parent)
            || self.building.contains(&parent)
            || self.building.len() >= MAX_CONCURRENT_BUILDS
            || self.dirs.iter().any(|e| e.parent == parent)
    }

    fn sum_entries(&self) -> usize {
        self.dirs
            .iter()
            .map(|e| e.approx_entries.load(Ordering::Relaxed))
            .sum()
    }
}

impl LookupIndex {
    pub(in crate::state) fn new(reclaims: u32) -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(IndexedSnapshot {
                reclaims,
                dirs: Box::new([]),
            }),
            dir_count: AtomicUsize::new(0),
            total_entries: AtomicUsize::new(0),
            use_clock: AtomicU64::new(0),
            table: RwLock::new(LookupTable {
                dirs: Vec::new(),
                too_wide: Vec::new(),
                building: Vec::new(),
                seen_slow: [None; SEEN_SLOW_RING_LEN],
                seen_next: 0,
                reclaims,
            }),
        }
    }

    fn next_stamp(&self) -> u64 {
        self.use_clock.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Updates `entry.last_used` only when another directory has bumped `use_clock` since
    /// `entry`'s last touch, avoiding a shared `fetch_add` on every hit when lookups stay on the
    /// same hottest directory.
    #[inline]
    fn touch_lru(&self, entry: &IndexedDirectory) {
        let clock = self.use_clock.load(Ordering::Relaxed);
        if entry.last_used.load(Ordering::Relaxed) < clock {
            let next = self.use_clock.fetch_add(1, Ordering::Relaxed) + 1;
            entry.last_used.store(next, Ordering::Relaxed);
        }
    }

    /// Lock-free check whether `parent` is currently indexed in the published snapshot.
    #[cfg(feature = "state-hooks")]
    #[inline]
    pub(in crate::state) fn may_have_dir(&self, parent: NodeID) -> bool {
        if self.dir_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.snapshot
            .load()
            .dirs
            .iter()
            .any(|entry| entry.parent == parent)
    }

    fn publish_snapshot_locked(&self, table: &LookupTable) {
        let next = Arc::new(IndexedSnapshot {
            reclaims: table.reclaims,
            dirs: table.dirs.clone().into_boxed_slice(),
        });
        self.snapshot.store(next);
        self.dir_count.store(table.dirs.len(), Ordering::Release);
    }

    /// Fetches the `Arc<IndexedDirectory>` for `parent` lock-free from `snapshot`, clearing the
    /// table if `reclaims` moved.
    fn lookup_entry(&self, state: &State, parent: NodeID) -> Option<(Arc<IndexedDirectory>, bool)> {
        if self.dir_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let snap = self.snapshot.load();
        let reclaims = state.reclaims();
        if snap.reclaims != reclaims {
            drop(snap);
            self.clear(state);
            return None;
        }
        let entry = snap.dirs.iter().find(|e| e.parent == parent)?.clone();
        let multiple = snap.dirs.len() > 1;
        Some((entry, multiple))
    }

    /// Ensures `entry` is caught up to its directory's `ChainLog` and returns `true` if fresh.
    /// On staleness, evicts `entry` from the table and returns `false`.
    fn ensure_fresh(&self, entry: &Arc<IndexedDirectory>, entry_cap: usize) -> bool {
        let parent_index = Node::index(entry.parent);
        let needs_drain = {
            let map = entry.map.read();
            if map.stale {
                true
            } else {
                let reader = entry.block.read();
                let parent_node = reader.node(parent_index);
                if parent_node.is_discarded() || !parent_node.is_directory() {
                    true
                } else {
                    reader
                        .chain_log(parent_index)
                        .is_none_or(|log| log.seq() != map.log_seq)
                }
            }
        };
        if !needs_drain {
            return true;
        }
        match entry.catch_up(entry_cap, None) {
            DrainResult::Fresh { entry_delta, .. } => {
                if entry_delta != 0 {
                    self.adjust_total_entries(entry.parent, entry_delta, entry_cap);
                }
                true
            }
            DrainResult::Stale => {
                self.evict_arc(entry);
                false
            }
        }
    }

    /// Reads `name_hash`'s bucket under a single `entry.map.read()` when the directory's
    /// `ChainLog` is already up to date, falling back to `catch_up` (which reads the bucket before
    /// releasing `entry.map.write()`) only when patches arrived.
    fn lookup_bucket(
        &self,
        entry: &Arc<IndexedDirectory>,
        name_hash: u64,
        entry_cap: usize,
    ) -> BucketLookup {
        let parent_index = Node::index(entry.parent);
        {
            let map = entry.map.read();
            if !map.stale {
                let reader = entry.block.read();
                let parent_node = reader.node(parent_index);
                if !parent_node.is_discarded()
                    && parent_node.is_directory()
                    && reader
                        .chain_log(parent_index)
                        .is_some_and(|log| log.seq() == map.log_seq)
                {
                    drop(reader);
                    return match map.by_hash.get(&name_hash).cloned() {
                        Some(bucket) => BucketLookup::Hit {
                            log_seq: map.log_seq,
                            bucket,
                        },
                        None => BucketLookup::Absent,
                    };
                }
            }
        }
        match entry.catch_up(entry_cap, Some(name_hash)) {
            DrainResult::Fresh {
                entry_delta,
                lookup,
            } => {
                if entry_delta != 0 {
                    self.adjust_total_entries(entry.parent, entry_delta, entry_cap);
                }
                match lookup {
                    Some((log_seq, Some(bucket))) => BucketLookup::Hit { log_seq, bucket },
                    Some((_, None)) => BucketLookup::Absent,
                    None => BucketLookup::Stale,
                }
            }
            DrainResult::Stale => {
                self.evict_arc(entry);
                BucketLookup::Stale
            }
        }
    }

    fn adjust_total_entries(&self, keep_parent: NodeID, delta: isize, entry_cap: usize) {
        let total = if delta > 0 {
            self.total_entries
                .fetch_add(delta as usize, Ordering::Relaxed)
                .saturating_add(delta as usize)
        } else {
            let sub = delta.unsigned_abs();
            let _ = self
                .total_entries
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(sub))
                });
            return;
        };
        if total <= entry_cap {
            return;
        }
        let mut evicted: SmallVec<[Arc<IndexedDirectory>; 2]> = SmallVec::new();
        {
            let mut table = self.table.write();
            let mut exact = table.sum_entries();
            while exact > entry_cap {
                let victim = table
                    .dirs
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.parent != keep_parent)
                    .min_by_key(|(_, e)| e.last_used.load(Ordering::Relaxed))
                    .map(|(idx, _)| idx);
                let Some(victim) = victim else {
                    break;
                };
                let removed = table.dirs.remove(victim);
                exact = exact.saturating_sub(removed.approx_entries.load(Ordering::Relaxed));
                evicted.push(removed);
            }
            self.total_entries.store(exact, Ordering::Relaxed);
            if !evicted.is_empty() {
                self.publish_snapshot_locked(&table);
            }
        }
        drop(evicted);
    }

    /// Checks that `entry`'s directory is still live and its `ChainLog` has not advanced since
    /// `log_seq`, and that `state`'s reclaim count still matches `entry.reclaims`.
    #[inline]
    fn entry_still_at_seq(
        state: &State,
        entry: &IndexedDirectory,
        parent: NodeID,
        log_seq: u32,
    ) -> bool {
        if entry.reclaims != state.reclaims() {
            return false;
        }
        let reader = entry.block.read();
        let parent_index = Node::index(parent);
        !reader.node(parent_index).is_discarded()
            && reader
                .chain_log(parent_index)
                .is_some_and(|log| log.seq() == log_seq)
    }

    /// Synchronous probe that answers under shared locks when `parent` is indexed and the matched
    /// node block(s) are resident (or the hash is absent).
    pub(in crate::state) fn probe_fast<const LIVE: bool>(
        &self,
        state: &State,
        parent: NodeID,
        name_hash: u64,
    ) -> FastProbe {
        let Some((entry, multiple)) = self.lookup_entry(state, parent) else {
            return FastProbe::Miss;
        };
        let (log_seq, bucket) = match self.lookup_bucket(&entry, name_hash, MAX_INDEXED_ENTRIES) {
            BucketLookup::Hit { log_seq, bucket } => {
                if multiple {
                    self.touch_lru(&entry);
                }
                (log_seq, bucket)
            }
            BucketLookup::Absent => {
                if multiple {
                    self.touch_lru(&entry);
                }
                return FastProbe::Resolved(None);
            }
            BucketLookup::Stale => return FastProbe::Miss,
        };
        match bucket {
            HashBucket::One(id) => {
                let Some(block) = state.resident_block(NodeBlock::index(id)) else {
                    return FastProbe::NeedsSlow;
                };
                let node = block.node(Node::index(id));
                if node.is_discarded() || !matches_bucket(&node, parent, name_hash) {
                    return FastProbe::NeedsSlow;
                }
                if LIVE && node.is_deleted() {
                    // A concurrent move/reattach could have inserted a live holder before `id`
                    // was marked deleted; confirm the chain log did not advance before answering
                    // with a deleted node.
                    if !Self::entry_still_at_seq(state, &entry, parent, log_seq) {
                        return FastProbe::NeedsSlow;
                    }
                    return FastProbe::Resolved(Some((id, node.is_staged_delete())));
                }
                FastProbe::Resolved(Some((id, false)))
            }
            HashBucket::Many(ids) => {
                if !LIVE {
                    let Some(&id) = ids.first() else {
                        return FastProbe::NeedsSlow;
                    };
                    let Some(block) = state.resident_block(NodeBlock::index(id)) else {
                        return FastProbe::NeedsSlow;
                    };
                    let node = block.node(Node::index(id));
                    if node.is_discarded() || !matches_bucket(&node, parent, name_hash) {
                        return FastProbe::NeedsSlow;
                    }
                    return FastProbe::Resolved(Some((id, false)));
                }
                let mut deleted: Option<(NodeID, bool)> = None;
                for &id in &ids {
                    let Some(block) = state.resident_block(NodeBlock::index(id)) else {
                        return FastProbe::NeedsSlow;
                    };
                    let node = block.node(Node::index(id));
                    if node.is_discarded() || !matches_bucket(&node, parent, name_hash) {
                        return FastProbe::NeedsSlow;
                    }
                    if !node.is_deleted() {
                        return FastProbe::Resolved(Some((id, false)));
                    }
                    record_deleted_candidate(&mut deleted, id, &node);
                }
                match deleted {
                    Some(found) => {
                        if !Self::entry_still_at_seq(state, &entry, parent, log_seq) {
                            return FastProbe::NeedsSlow;
                        }
                        FastProbe::Resolved(Some(found))
                    }
                    None => FastProbe::NeedsSlow,
                }
            }
        }
    }

    fn evict_arc(&self, target: &Arc<IndexedDirectory>) {
        if self.dir_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let evicted = {
            let mut table = self.table.write();
            table
                .dirs
                .iter()
                .position(|entry| Arc::ptr_eq(entry, target))
                .map(|pos| self.remove_at_locked(&mut table, pos))
        };
        drop(evicted);
    }

    pub(in crate::state) fn clear(&self, state: &State) {
        let dropped = {
            let mut table = self.table.write();
            let reclaims = state.reclaims();
            self.clear_locked(&mut table, reclaims)
        };
        drop(dropped);
    }

    fn sync_reclaims_locked(
        &self,
        table: &mut LookupTable,
        reclaims: u32,
    ) -> Vec<Arc<IndexedDirectory>> {
        if table.reclaims != reclaims {
            self.clear_locked(table, reclaims)
        } else {
            Vec::new()
        }
    }

    /// Records a slow scan of `parent` and answers whether `parent` is now eligible for building
    /// an index: requires a second slow scan of `parent` and skips directories already indexed,
    /// marked too wide, currently being built, or when [`MAX_CONCURRENT_BUILDS`] are in flight.
    /// Runs synchronously so callers avoid boxing `build_lookup_index` when ineligible.
    fn record_slow_and_should_build(&self, state: &State, parent: NodeID) -> bool {
        let reclaims = state.reclaims();
        {
            let table = self.table.read();
            if table.reclaims == reclaims {
                if table.is_ineligible_to_build(parent) {
                    return false;
                }
                if table.seen_slow.contains(&Some(parent)) {
                    return true;
                }
            }
        }
        let dropped = {
            let mut table = self.table.write();
            let dropped = self.sync_reclaims_locked(&mut table, reclaims);
            if table.is_ineligible_to_build(parent) {
                drop(table);
                drop(dropped);
                return false;
            }
            if table.seen_slow.contains(&Some(parent)) {
                drop(table);
                drop(dropped);
                return true;
            }
            let slot = table.seen_next;
            table.seen_slow[slot] = Some(parent);
            table.seen_next = (slot + 1) % SEEN_SLOW_RING_LEN;
            dropped
        };
        drop(dropped);
        false
    }

    /// Claims the right to build an index for `parent`, returning `None` if `parent` is already
    /// indexed, marked too wide in this reclaim count, being built by another task, or if
    /// [`MAX_CONCURRENT_BUILDS`] builds are already in flight.
    fn try_begin_build(&self, state: &State, parent: NodeID) -> Option<BuildGuard<'_>> {
        let (claimed, dropped) = {
            let mut table = self.table.write();
            let reclaims = state.reclaims();
            let dropped = self.sync_reclaims_locked(&mut table, reclaims);
            if table.is_ineligible_to_build(parent) {
                (false, dropped)
            } else {
                table.building.push(parent);
                (true, dropped)
            }
        };
        drop(dropped);
        claimed.then_some(BuildGuard {
            index: self,
            parent,
        })
    }

    fn finish_build(&self, parent: NodeID) {
        let mut table = self.table.write();
        if let Some(pos) = table.building.iter().position(|&id| id == parent) {
            table.building.swap_remove(pos);
        }
    }

    /// Removes `parent` from `seen_slow` after a build was rejected due to concurrent mutations,
    /// so the next slow scan backs off by one lookup instead of re-listing immediately.
    fn forget_seen_slow(&self, parent: NodeID) {
        let mut table = self.table.write();
        for slot in &mut table.seen_slow {
            if *slot == Some(parent) {
                *slot = None;
            }
        }
    }

    fn note_too_wide(&self, state: &State, parent: NodeID, expected_reclaims: u32) {
        let dropped = {
            let mut table = self.table.write();
            let reclaims = state.reclaims();
            let dropped = self.sync_reclaims_locked(&mut table, reclaims);
            if reclaims == expected_reclaims && !table.too_wide.contains(&parent) {
                if table.too_wide.len() >= MAX_TOO_WIDE_DIRS {
                    table.too_wide.remove(0);
                }
                table.too_wide.push(parent);
            }
            dropped
        };
        drop(dropped);
    }

    fn insert(&self, state: &State, indexed: Arc<IndexedDirectory>, entry_cap: usize) {
        let entry_count = indexed.approx_entries.load(Ordering::Relaxed);
        if entry_count > entry_cap || entry_count == 0 {
            return;
        }
        let mut evicted: Vec<Arc<IndexedDirectory>> = Vec::new();
        {
            let mut table = self.table.write();
            let reclaims = state.reclaims();
            evicted.extend(self.sync_reclaims_locked(&mut table, reclaims));
            if !state.uses_lookup_index() || indexed.reclaims != reclaims {
                drop(table);
                drop(evicted);
                return;
            }
            table.too_wide.retain(|&id| id != indexed.parent);
            if let Some(pos) = table
                .dirs
                .iter()
                .position(|entry| entry.parent == indexed.parent)
            {
                evicted.push(table.dirs.remove(pos));
            }
            let mut exact = table.sum_entries();
            while !table.dirs.is_empty()
                && (table.dirs.len() >= MAX_INDEXED_DIRS || exact + entry_count > entry_cap)
            {
                let victim = table
                    .dirs
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, entry)| entry.last_used.load(Ordering::Relaxed))
                    .map_or(0, |(idx, _)| idx);
                let removed = table.dirs.remove(victim);
                exact = exact.saturating_sub(removed.approx_entries.load(Ordering::Relaxed));
                evicted.push(removed);
            }
            table.dirs.push(indexed);
            self.total_entries
                .store(exact + entry_count, Ordering::Relaxed);
            self.publish_snapshot_locked(&table);
        }
        drop(evicted);
    }

    fn clear_locked(&self, table: &mut LookupTable, reclaims: u32) -> Vec<Arc<IndexedDirectory>> {
        let dropped = std::mem::take(&mut table.dirs);
        table.too_wide.clear();
        table.seen_slow = [None; SEEN_SLOW_RING_LEN];
        table.seen_next = 0;
        table.reclaims = reclaims;
        self.total_entries.store(0, Ordering::Relaxed);
        self.publish_snapshot_locked(table);
        dropped
    }

    fn remove_at_locked(&self, table: &mut LookupTable, pos: usize) -> Arc<IndexedDirectory> {
        let removed = table.dirs.remove(pos);
        self.total_entries
            .store(table.sum_entries(), Ordering::Relaxed);
        self.publish_snapshot_locked(table);
        removed
    }

    #[cfg(feature = "test-util")]
    pub(in crate::state) fn indexed_dir_count(&self) -> usize {
        self.table.read().dirs.len()
    }

    #[cfg(feature = "test-util")]
    pub(in crate::state) fn is_dir_indexed(&self, parent: NodeID) -> bool {
        self.table
            .read()
            .dirs
            .iter()
            .any(|entry| entry.parent == parent)
    }

    #[cfg(feature = "test-util")]
    pub(in crate::state) fn is_dir_too_wide(&self, parent: NodeID) -> bool {
        self.table.read().too_wide.contains(&parent)
    }

    #[cfg(feature = "test-util")]
    pub(in crate::state) fn indexed_entry_count(&self) -> usize {
        self.table.read().sum_entries()
    }
}

impl State {
    /// Whether this State may use its internal directory lookup index. Served states use the VFS
    /// listing cache.
    #[inline]
    pub(in crate::state) fn uses_lookup_index(&self) -> bool {
        !self.is_served()
    }

    /// Cold path: resolves a lookup that could not finish synchronously in `probe_fast` because a
    /// candidate node block was not resident or a candidate's record disagreed with the bucket.
    /// Returns `None` if the index became stale and the caller must fall back to walking the chain.
    #[cold]
    #[inline(never)]
    pub(in crate::state) async fn resolve_lookup_index_slow<const LIVE: bool>(
        &self,
        repository: Arc<RepositoryContext>,
        parent_node: NodeID,
        name_hash: u64,
    ) -> Result<Option<Option<(NodeID, bool)>>, StateError> {
        let Some(index) = self.lookup_index.get() else {
            return Ok(None);
        };
        let Some((entry, multiple)) = index.lookup_entry(self, parent_node) else {
            return Ok(None);
        };
        if !index.ensure_fresh(&entry, MAX_INDEXED_ENTRIES) {
            return Ok(None);
        }
        if multiple {
            index.touch_lru(&entry);
        }
        let (log_seq, candidates) = {
            let map = entry.map.read();
            if map.stale {
                drop(map);
                index.evict_arc(&entry);
                return Ok(None);
            }
            (
                map.log_seq,
                map.by_hash
                    .get(&name_hash)
                    .map_or_else(SmallVec::new, HashBucket::copy_ids),
            )
        };
        let resolved = self
            .resolve_indexed_candidates::<LIVE>(&repository, parent_node, name_hash, &candidates)
            .await?;
        #[cfg(feature = "state-hooks")]
        crate::state::node::hooks::reached(crate::state::node::hooks::Point::LookupIndex).await;
        if !LookupIndex::entry_still_at_seq(self, &entry, parent_node, log_seq) {
            return Ok(None);
        }
        match resolved {
            CandidateResolution::Resolved(found) => Ok(Some(found)),
            CandidateResolution::Stale => {
                index.evict_arc(&entry);
                Ok(None)
            }
        }
    }

    async fn resolve_indexed_candidates<const LIVE: bool>(
        &self,
        repository: &Arc<RepositoryContext>,
        parent_node: NodeID,
        name_hash: u64,
        candidates: &SmallVec<[NodeID; 2]>,
    ) -> Result<CandidateResolution, StateError> {
        if !LIVE {
            for &child in candidates {
                let node = self.node(repository.clone(), child).await?;
                if !matches_bucket(&node, parent_node, name_hash) {
                    return Ok(CandidateResolution::Stale);
                }
                if !node.is_discarded() {
                    return Ok(CandidateResolution::Resolved(Some((child, false))));
                }
            }
            return Ok(CandidateResolution::Resolved(None));
        }
        let mut deleted = None;
        for &child in candidates {
            let node = self.node(repository.clone(), child).await?;
            if !matches_bucket(&node, parent_node, name_hash) {
                return Ok(CandidateResolution::Stale);
            }
            if node.is_discarded() {
                continue;
            }
            if !node.is_deleted() {
                return Ok(CandidateResolution::Resolved(Some((child, false))));
            }
            record_deleted_candidate(&mut deleted, child, &node);
        }
        Ok(CandidateResolution::Resolved(deleted))
    }

    /// Synchronous gate called after an unindexed find walks `steps` siblings. Records the first
    /// slow scan of `parent` and returns `true` only on a subsequent slow scan when `parent` is
    /// eligible to build, avoiding boxing `build_lookup_index` for one-off or too-wide lookups.
    #[inline]
    pub(in crate::state) fn should_build_lookup_index(&self, parent: NodeID, steps: u32) -> bool {
        if steps < INDEX_STEP_THRESHOLD || !self.uses_lookup_index() {
            return false;
        }
        let index = self
            .lookup_index
            .get_or_init(|| Box::new(LookupIndex::new(self.reclaims())));
        index.record_slow_and_should_build(self, parent)
    }

    /// Cold path: installs or grows `parent`'s `ChainLog`, lists `parent`'s children up to the
    /// entry cap, and inserts a fresh `IndexedDirectory` into `self.lookup_index`. Directories
    /// wider than the cap abort the walk early and are remembered for this reclaim count so later
    /// lookups do not re-list them. Polls [`CancellationCheck`] to stop listing early when
    /// cancelled without discarding the caller's already-computed find answer.
    #[cold]
    #[inline(never)]
    pub(in crate::state) async fn build_lookup_index(
        &self,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
    ) {
        self.build_lookup_index_with_cap(repository, parent, MAX_INDEXED_ENTRIES)
            .await;
    }

    async fn build_lookup_index_with_cap(
        &self,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        cap: usize,
    ) {
        if !self.uses_lookup_index() {
            return;
        }
        let Some(index) = self.lookup_index.get() else {
            return;
        };
        let Some(_guard) = index.try_begin_build(self, parent) else {
            return;
        };
        #[cfg(feature = "state-hooks")]
        crate::state::node::hooks::reached(crate::state::node::hooks::Point::LookupIndex).await;
        if let Err(err) = self
            .build_lookup_index_inner(index, repository, parent, cap)
            .await
            && !err.is_cancelled()
        {
            index.forget_seen_slow(parent);
            lore_debug!("Skipping lookup index for directory {parent}: {err}");
        }
    }

    /// Indexes the children of `parent` from one walk of its chain, where it holds at least
    /// `INDEX_STEP_THRESHOLD` and at most `cap` children and neither its chain log nor the reclaim
    /// count moved meanwhile; notes it too wide above `cap`. The walk starts from the parent record, chain-change count
    /// and log sequence read under one lock, so its head and count are read together (the
    /// contract's Walks).
    async fn build_lookup_index_inner(
        &self,
        index: &LookupIndex,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        cap: usize,
    ) -> Result<(), StateError> {
        let cancellation = CancellationCheck::current();
        cancellation.check()?;
        let block = self
            .block(repository.clone(), NodeBlock::index(parent))
            .await?;
        let reclaims = self.reclaims();
        let parent_index = Node::index(parent);
        let _ = block.watch_chain(parent_index, None);
        let (parent_node, changes, Some(log_seq)) = block.node_with_chain_log(parent_index) else {
            return Ok(());
        };
        if parent_node.is_discarded() || !parent_node.is_directory() {
            return Ok(());
        }
        let head = parent_node.child();
        let mut children: Vec<(NodeID, u64)> = Vec::with_capacity(BUILD_LIST_INITIAL_CAP.min(cap));
        let walked = self
            .walk_children(
                repository,
                head,
                ChainWalk::new(parent, block.clone(), changes),
                None,
                |child_id, child| {
                    if (children.len() & BUILD_CANCEL_CHECK_MASK) == 0
                        && cancellation.check().is_err()
                    {
                        return Some(BuildStop::Cancelled);
                    }
                    if children.len() >= cap {
                        return Some(BuildStop::TooWide);
                    }
                    children.push((child_id, child.name_hash));
                    None
                },
            )
            .await?;
        if matches!(walked.answer, Some(BuildStop::Cancelled)) {
            return Err(Cancelled.into());
        }
        cancellation.check()?;
        if walked.may_repeat {
            index.forget_seen_slow(parent);
            return Ok(());
        }
        if matches!(walked.answer, Some(BuildStop::TooWide)) {
            index.note_too_wide(self, parent, reclaims);
            return Ok(());
        }
        if children.len() < INDEX_STEP_THRESHOLD as usize {
            index.forget_seen_slow(parent);
            return Ok(());
        }
        // Check staleness before building the HashMap: if the log moved during the listing, drop
        // the snapshot and back off `seen_slow` rather than allocating a map only to discard it.
        let unchanged = {
            let reader = block.read();
            !reader.node(parent_index).is_discarded()
                && reader
                    .chain_log(parent_index)
                    .is_some_and(|log| log.seq() == log_seq)
        };
        if !unchanged || self.reclaims() != reclaims {
            index.forget_seen_slow(parent);
            return Ok(());
        }
        let stamp = index.next_stamp();
        let entry = Arc::new(IndexedDirectory::new(
            parent, block, reclaims, log_seq, children, stamp,
        ));
        #[cfg(feature = "state-hooks")]
        crate::state::node::hooks::reached(crate::state::node::hooks::Point::LookupIndex).await;
        index.insert(self, entry, cap);
        Ok(())
    }

    #[inline]
    pub(in crate::state) fn clear_lookup_index(&self) {
        if let Some(index) = self.lookup_index.get() {
            index.clear(self);
        }
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use super::*;

    /// Number of directories currently indexed on `state`.
    pub fn indexed_dir_count(state: &State) -> usize {
        state
            .lookup_index
            .get()
            .map_or(0, |index| index.indexed_dir_count())
    }

    /// Whether `parent` currently has an entry in `state`'s lookup index.
    pub fn is_dir_indexed(state: &State, parent: NodeID) -> bool {
        state
            .lookup_index
            .get()
            .is_some_and(|index| index.is_dir_indexed(parent))
    }

    /// Whether `parent` is recorded as exceeding the entry cap in the current reclaim count.
    pub fn is_dir_too_wide(state: &State, parent: NodeID) -> bool {
        state
            .lookup_index
            .get()
            .is_some_and(|index| index.is_dir_too_wide(parent))
    }

    /// Total child entries currently held across all indexed directories on `state`.
    pub fn indexed_entry_count(state: &State) -> usize {
        state
            .lookup_index
            .get()
            .map_or(0, |index| index.indexed_entry_count())
    }

    /// Builds an index for `parent` using a custom entry cap, for testing cap and too-wide logic
    /// without allocating 262,144 nodes.
    pub async fn build_lookup_index_with_cap_for_tests(
        state: &State,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        cap: usize,
    ) {
        let _ = state
            .lookup_index
            .get_or_init(|| Box::new(LookupIndex::new(state.reclaims())));
        state
            .build_lookup_index_with_cap(repository, parent, cap)
            .await;
    }

    /// Size in bytes of the unboxed `State::build_lookup_index` future.
    pub fn build_lookup_index_future_size_for_tests(
        state: &State,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
    ) -> usize {
        std::mem::size_of_val(&state.build_lookup_index(repository, parent))
    }

    /// Size in bytes of the unboxed `State::resolve_lookup_index_slow` future.
    pub fn resolve_lookup_index_slow_future_size_for_tests(
        state: &State,
        repository: Arc<RepositoryContext>,
        parent: NodeID,
        name_hash: u64,
    ) -> usize {
        std::mem::size_of_val(
            &state.resolve_lookup_index_slow::<true>(repository, parent, name_hash),
        )
    }

    /// Maximum entries kept indexed across one `State`.
    pub const MAX_ENTRIES: usize = MAX_INDEXED_ENTRIES;
    /// Maximum directories kept indexed on one `State`.
    pub const MAX_DIRS: usize = MAX_INDEXED_DIRS;
    /// Minimum sibling scan steps for a slow scan.
    pub const STEP_THRESHOLD: u32 = INDEX_STEP_THRESHOLD;
    /// Maximum directories remembered as exceeding `MAX_ENTRIES`.
    pub const MAX_TOO_WIDE: usize = MAX_TOO_WIDE_DIRS;
    /// Ring length of directories remembered after one slow scan.
    pub const SEEN_SLOW_LEN: usize = SEEN_SLOW_RING_LEN;
    /// Maximum concurrent in-flight index builds on one `State`.
    pub const MAX_BUILDS: usize = MAX_CONCURRENT_BUILDS;

    /// Claims a build slot for `parent` and returns a guard that releases it on drop, for testing
    /// `MAX_CONCURRENT_BUILDS`.
    pub fn hold_build_slot_for_tests(state: &State, parent: NodeID) -> Option<impl Drop + '_> {
        let index = state
            .lookup_index
            .get_or_init(|| Box::new(LookupIndex::new(state.reclaims())));
        index.try_begin_build(state, parent)
    }

    /// Whether `parent` is currently recorded in `seen_slow`.
    pub fn is_dir_seen_slow(state: &State, parent: NodeID) -> bool {
        state
            .lookup_index
            .get()
            .is_some_and(|index| index.table.read().seen_slow.contains(&Some(parent)))
    }
}
