// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cmp::PartialEq;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use lore_base::allocator::GrowVec;
use lore_error_set::prelude::*;
use tokio::sync::Mutex;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::RwLock;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::error::SendError;
use tokio::task::JoinSet;
use zerocopy::FromBytes;
use zerocopy::FromZeros;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::Address;
use crate::FlushOptions;
use crate::Hash;
use crate::Partition;
use crate::ReadConsistency;
use crate::errors::AddressNotFound;
use crate::errors::Cancelled;
use crate::immutable_store::ImmutableStore;
use crate::immutable_store::StoreError;
use crate::local::fan_out::BucketGroup;
use crate::local::fan_out::GroupLevel;
use crate::local::immutable_store::SerializeFailureGuard;
use crate::local::immutable_store::format_bucket_path;
use crate::local::store_lock::Claim;
use crate::local::store_lock::Intent;
use crate::local::store_lock::LockedStore;
use crate::local::store_lock::ReleasingOpeningClaim;
use crate::local::store_lock::StoreGuard;
use crate::local::store_lock::StoreLock;
use crate::store_types::KeyType;
use crate::store_types::KeyValueStream;

#[error_set]
pub enum LocalMutableStoreError {
    Cancelled,
}

pub const GROUP_COUNT: usize = 256;
pub const BUCKET_COUNT: usize = 256;

pub const DEFAULT_FLUSH_DELAY_SECONDS: u64 = 0;

/// Configuration for `LocalMutableStore`. Defaults are client-favoring (level 1, threshold 1000),
/// matching `ImmutableStoreSettings::default()`. Server processes that want today's flat 256-bucket
/// layout should set `initial_fan_out_level = 256` explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MutableStoreSettings {
    /// Background flush delay; `0` means flush immediately.
    pub flush_delay_seconds: u64,
    /// Number of buckets per group at store creation. Must be a value from
    /// `lore_storage::local::fan_out::LEVEL_LADDER`. Existing on-disk stores ignore this and load
    /// at whatever level their marker files indicate (or 256 for legacy stores with no marker).
    pub initial_fan_out_level: usize,
    /// Per-bucket entry threshold that triggers fan-out at the next serialize. Default is `1000`.
    pub fan_out_threshold: usize,
    /// Source of truth (server) rather than a cache. When `true`, a corrupt bucket is a hard
    /// error; when `false`, it is reset to empty since its entries repopulate on next sync.
    pub authoritative: bool,
    /// Reuse the in-memory state across holds of the store's flock when its epoch is
    /// unchanged, rather than reloading at the first claim after a release. Default is `false`.
    pub reuse_state_across_holds: bool,
    /// Most delayed group flushes in flight at once, or `None` for no cap. It limits only how
    /// many groups write at once: delayed flushes run either way. A group past the cap waits for
    /// its turn after its delay, in the order the groups became due. Explicit flushes are not
    /// capped. The default is `None`.
    pub max_parallel_background_flushes: Option<std::num::NonZeroUsize>,
}

impl Default for MutableStoreSettings {
    fn default() -> Self {
        Self {
            flush_delay_seconds: DEFAULT_FLUSH_DELAY_SECONDS,
            initial_fan_out_level: 1,
            fan_out_threshold: crate::local::fan_out::FAN_OUT_THRESHOLD_DEFAULT,
            authoritative: false,
            reuse_state_across_holds: false,
            max_parallel_background_flushes: None,
        }
    }
}

// 32 u32 makes the u32 growvec chunks 256 bytes in size
const CHUNK_SIZE_U32: usize = 32;

// 8 entries makes the MutableStoreEntry growvec chunks 640 bytes in size
const CHUNK_SIZE_ENTRY: usize = 8;

struct Key(Hash);

impl Key {
    fn make_typed(mut hash: Hash, key: KeyType) -> Key {
        hash.data_mut()[2] = key as u8;
        Key(hash)
    }

    fn hash(&self) -> Hash {
        self.0
    }

    fn group_index(&self) -> usize {
        self.0.data()[0] as usize
    }

    fn key_type_from_hash(other: &Hash) -> u8 {
        other.data()[2]
    }
}

#[repr(C)]
#[derive(Debug, Default, Copy, Clone, IntoBytes, FromBytes, Immutable)]
pub struct MutableStoreEntry {
    /// Partition for which the key-value tuple is associated
    pub partition: Partition,
    /// Key, where on newer serialized versions of the store it is a `Key`
    pub key: Hash,
    /// Value, usually a data blob hash, but can be anything 32 bytes or less
    pub value: Hash,
}

#[derive(Default)]
pub struct MutableStoreBucket {
    pub entry: GrowVec<MutableStoreEntry, CHUNK_SIZE_ENTRY>,
    pub sorted_index: GrowVec<u32, CHUNK_SIZE_U32>,
    deserialized: bool,
    pub version: u32,
    serialize_lock: Arc<Mutex<()>>,
}

/// One group's bucket levels, as a survey read them.
#[derive(Clone, Copy)]
struct GroupLevels {
    /// Active buckets in the group: slots `[0..count]` are addressable.
    count: usize,
    /// Bucket count the on-disk `level` marker records; `0` when there is no marker.
    committed: usize,
}

/// What a survey of the store directory found.
///
/// The store-wide version and the per-group levels travel together because the
/// version depends on whether *any* group has a marker.
struct GroupSurvey {
    /// Version to write into bucket file headers, the same for every group.
    serialize_version: u32,
    /// One entry per group, in group order, always [`GROUP_COUNT`] long.
    levels: Vec<GroupLevels>,
}

pub struct MutableStoreGroup {
    /// Per-slot lazily-initialized bucket. Empty `OnceLock` at construction; first
    /// `bucket()` call materializes the `Arc<RwLock<MutableStoreBucket>>`. Use
    /// `try_bucket()` for paths that must be a no-op when the slot has never been
    /// touched (flush of a clean slot, dirty-only scans).
    pub bucket: [OnceLock<Arc<RwLock<MutableStoreBucket>>>; BUCKET_COUNT],
    /// Dirty flag per bucket, kept outside the bucket's `RwLock` so `flush_all`
    /// can scan for work with lock-free atomic loads.
    pub dirty: [AtomicBool; BUCKET_COUNT],
    /// Number of active buckets in this group. Slots `[0..bucket_count]` are addressable;
    /// `[bucket_count..BUCKET_COUNT]` are pre-allocated but unused (always empty, never dirty,
    /// never serialized). Loaded with `Relaxed` ordering — synchronization between fan-out and
    /// concurrent reads/writes comes from the per-bucket `RwLock`, not this atomic.
    pub bucket_count: std::sync::atomic::AtomicUsize,
    /// Version to write into bucket file headers on serialize. `LazyFanOut` (v3) for fan-out-aware
    /// stores; `TypedItems` (v2) for legacy stores untouched by fan-out-aware code (preserves
    /// backward compatibility with older clients). Set once at store construction; same value for
    /// every group in the same store. `Relaxed` ordering — only read by serialize.
    pub serialize_version: std::sync::atomic::AtomicU32,
    /// Per-bucket entry threshold that triggers a fan-out at the next serialize. Mirrored from
    /// `MutableStoreSettings::fan_out_threshold` so the per-group serialize task has access
    /// without holding a store reference. Same value across all groups in a store.
    pub fan_out_threshold: usize,
    /// Bucket count recorded by the on-disk `level` marker, or `0` while the group has none.
    /// Below the top level, the first write of a bucket file records the marker first, see
    /// [`crate::local::fan_out::commit_if_initial_level`]. Any other difference from
    /// `bucket_count` is a level transition that the next flush makes through the two-phase
    /// commit, which updates this once the level is recorded.
    pub committed_level: std::sync::atomic::AtomicUsize,
    /// The level a fan-out commit names in the `level.pending` it wrote, until the commit completes
    /// or a flush rolls it forward, or `0`. The commit holds the flush lock throughout, so under it
    /// this is non-zero only after a commit that failed past that point. Recovery takes that commit
    /// as made, and the bucket files on disk are partly at its layout, so no bucket is written
    /// until a flush, explicit or delayed, rolls it forward.
    pub pending_level: std::sync::atomic::AtomicUsize,
    /// Makes the whole-group flushes serial: both `flush_all` and the delayed per-bucket
    /// flush hold it, so at most one flusher per group is ever in flight.
    ///
    /// Without it, two overlapping flushes each read `committed_level` before either
    /// has finished and can take *different* paths — one the two-phase commit (write
    /// `index_<bb>.new`, then rename it over the live file), the other the regular
    /// write. The rename then publishes its older `.new` snapshot over the newer
    /// regular write, silently discarding it: the losing write still returns
    /// `Ok`, and the clobbered file even inherits the `.new` file's older mtime.
    /// Note that locking the rename alone would not be enough — the
    /// published snapshot is taken before the rename, so the two paths have to be
    /// prevented from interleaving at all.
    ///
    /// Contention is per group, and only between concurrent flushes of the *same*
    /// group; the 256 groups still flush in parallel.
    pub flush_lock: Arc<Mutex<()>>,
    /// The group's layout: held for write while a fan-out moves the group's entries between
    /// buckets and sets `bucket_count`, under [`Self::flush_lock`], and for read while a `list`
    /// producer walks the group, which therefore reads one layout throughout.
    pub layout: RwLock<()>,
    /// The writes in flight in this group, which taking [`Self::flush_lock`] waits for, see
    /// [`crate::local::fan_out::GroupWrites`].
    pub writes: Arc<crate::local::fan_out::GroupWrites>,
    /// The delayed flush for this group, if one is pending.
    ///
    /// One task per group that sweeps every dirty bucket, which is the shape the
    /// immutable store uses. Kept on the group rather than on a bucket: a reload resets
    /// buckets, and a handle reset with one would detach its task rather than end it,
    /// leaving the next write free to schedule a second sweep beside it.
    ///
    /// The set is also its own reaping: `try_join_next` clears finished tasks, where
    /// an `Option<JoinHandle>` needs an `is_finished` poll to do the same job.
    pub flush: Mutex<JoinSet<()>>,
    /// Whether a delayed flush is due for this group and has not yet begun its sweep.
    ///
    /// A writer that flags a bucket schedules a sweep only when it is the one to set this,
    /// and a sweep clears it as it wakes, before it reads a single flag. A bucket flagged
    /// while a sweep runs — after the sweep has passed it — therefore schedules the next
    /// sweep rather than being left to the one already past it, where it would keep the
    /// store claimed with nothing coming to write it.
    pub scheduled: AtomicBool,
}

impl MutableStoreBucket {
    /// Drops everything this bucket holds from disk, keeping what identifies it.
    ///
    /// For a store discarding state another process invalidated. Deliberately not
    /// `*self = Self::default()`: that would replace `serialize_lock` with a fresh
    /// one, leaving any task holding a clone of the old `Arc` excluding against a
    /// lock nobody else takes.
    fn reset_content(&mut self) {
        self.entry = GrowVec::default();
        self.sorted_index = GrowVec::default();
        self.deserialized = false;
        self.version = 0;
    }
}

impl MutableStoreGroup {
    /// Builds an empty group at `level` in its `Arc` allocation, one field at a time. Built as a
    /// whole, it can be assembled on the stack and copied into the allocation. The exhaustive pattern
    /// stops this compiling when the group gains a field the pattern does not name, and each field
    /// the pattern names is written below.
    fn new_shared(
        level: GroupLevels,
        serialize_version: u32,
        fan_out_threshold: usize,
    ) -> Arc<Self> {
        let _ = |group: &Self| {
            let Self {
                bucket: _,
                dirty: _,
                bucket_count: _,
                serialize_version: _,
                fan_out_threshold: _,
                committed_level: _,
                pending_level: _,
                flush_lock: _,
                layout: _,
                writes: _,
                flush: _,
                scheduled: _,
            } = group;
        };
        let group = Arc::<Self>::new_uninit();
        let fields = Arc::as_ptr(&group).cast::<Self>().cast_mut();
        // SAFETY: `group` has no other owner yet, so nothing can observe the fields before they
        // are written, and every field is written before `assume_init`.
        unsafe {
            lore_base::allocator::write_each(&raw mut (*fields).bucket, OnceLock::new);
            lore_base::allocator::write_each(&raw mut (*fields).dirty, || AtomicBool::new(false));
            (&raw mut (*fields).bucket_count).write(AtomicUsize::new(level.count));
            (&raw mut (*fields).serialize_version).write(atomic::AtomicU32::new(serialize_version));
            (&raw mut (*fields).fan_out_threshold).write(fan_out_threshold);
            (&raw mut (*fields).committed_level).write(AtomicUsize::new(level.committed));
            (&raw mut (*fields).pending_level).write(AtomicUsize::new(0));
            (&raw mut (*fields).flush_lock).write(Arc::new(Mutex::new(())));
            (&raw mut (*fields).layout).write(RwLock::new(()));
            (&raw mut (*fields).writes).write(Arc::default());
            (&raw mut (*fields).flush).write(Mutex::new(JoinSet::new()));
            (&raw mut (*fields).scheduled).write(AtomicBool::new(false));
            group.assume_init()
        }
    }

    /// Drop everything this group has cached from disk, and take the levels a fresh
    /// survey read.
    ///
    /// The mutable counterpart of [`crate::local::immutable_store::ImmutableStoreGroup::invalidate`],
    /// and smaller: with no packstore here, a group is its buckets and the counters
    /// its level marker carries.
    ///
    /// A materialized bucket is reset through its own `RwLock`, the one every read and
    /// write already takes, so this adds no synchronization to any path; untouched
    /// slots are not locked, and the dirty flags are cleared for every slot. A fan-out commit
    /// left pending is forgotten: the reload's survey has rolled it forward on disk. Does no
    /// I/O and cannot fail.
    ///
    /// # Requirements
    ///
    /// As for [`crate::local::immutable_store::ImmutableStoreGroup::invalidate`]: the caller must
    /// hold the store's flock with nothing else in flight on this store.
    pub async fn invalidate(&self, count: usize, committed: usize, serialize_version: u32) {
        for slot in 0..BUCKET_COUNT {
            if let Some(bucket) = self.try_bucket(slot) {
                bucket.write().await.reset_content();
            }
            self.dirty[slot].store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.bucket_count
            .store(count, std::sync::atomic::Ordering::Relaxed);
        self.committed_level
            .store(committed, std::sync::atomic::Ordering::Relaxed);
        self.pending_level
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.serialize_version
            .store(serialize_version, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resolve a bucket slot, creating its `Arc<RwLock<MutableStoreBucket>>` on
    /// first touch.
    #[inline]
    pub fn bucket(&self, idx: usize) -> &Arc<RwLock<MutableStoreBucket>> {
        self.bucket[idx].get_or_init(|| Arc::new(RwLock::new(MutableStoreBucket::default())))
    }

    /// Return the bucket at `idx` only if it has been initialized. Never
    /// triggers materialization.
    #[inline]
    pub fn try_bucket(&self, idx: usize) -> Option<&Arc<RwLock<MutableStoreBucket>>> {
        self.bucket[idx].get()
    }

    /// Whether the group's buckets can only be written by a flush of the whole group. It fanned
    /// out to a layout no commit recorded on disk, and writing a bucket as it is in memory would
    /// mix two layouts, or a commit failed after writing its `level.pending`, and completing it
    /// renames the commit's `.new` files over any bucket file written meanwhile. Read under the
    /// flush lock, which every change to the levels holds.
    fn fan_out_uncommitted(&self) -> bool {
        let committed = self.committed_level.load(atomic::Ordering::Relaxed);
        self.pending_level.load(atomic::Ordering::Relaxed) != 0
            || (committed != 0 && committed != self.bucket_count.load(atomic::Ordering::Relaxed))
    }

    /// Whether a flush can skip the group: no bucket is flagged and no fan-out awaits its commit.
    /// Read under the flush lock, under which every bucket write claims a bucket's flag and flags it
    /// again when the write fails or is dropped, see [`SerializeFailureGuard`]; read without the
    /// lock, a group whose write is failing reads as clean.
    fn nothing_to_flush(&self) -> bool {
        !self.fan_out_uncommitted()
            && !self
                .dirty
                .iter()
                .any(|flag| flag.load(atomic::Ordering::Relaxed))
    }
}

impl BucketGroup for MutableStoreGroup {
    type Bucket = MutableStoreBucket;

    fn bucket_count(&self) -> &AtomicUsize {
        &self.bucket_count
    }

    fn bucket(&self, index: usize) -> &Arc<RwLock<MutableStoreBucket>> {
        MutableStoreGroup::bucket(self, index)
    }
}

#[lore_macro::test_pub]
pub struct LocalMutableStore {
    pub path: Option<Arc<PathBuf>>,
    /// The groups, one per leading key byte.
    ///
    /// A plain vector for the reason the immutable store's is: it is indexed on every
    /// operation, and a lock here would sit in front of the bucket lock those paths
    /// already take. [`GROUP_COUNT`] is a constant and the length never changes, so a
    /// reload invalidates the groups where they stand — see
    /// [`MutableStoreGroup::invalidate`].
    pub group: Vec<Arc<MutableStoreGroup>>,
    pub flush_delay_seconds: u64,
    pub needs_upgrade: AtomicBool,
    pub authoritative: bool,
    background_flushes: crate::local::background_flush::BackgroundFlushes,

    /// This store's cross-process lock, or `None` for an in-memory store.
    ///
    /// Held for a span of use rather than for the store's lifetime, so a store kept
    /// alive between spans holds no flock of its own — see [`crate::local::store_lock`].
    /// Nested in the lock of the immutable store this store was opened beside, where that
    /// store has one: a command claims the immutable store first, and a path reaching this
    /// store first takes the two flocks in the same order.
    lock: Option<Arc<StoreLock>>,
    /// The on-disk format version this store was opened at, which a reload needs
    /// in order to rebuild its groups the same way.
    version: MutableStoreVersion,
    /// The settings the groups were built from, kept for the same reason.
    settings: MutableStoreSettings,
}

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MutableStoreVersion {
    /// Initial version
    Initial = 1,
    /// Typed items
    TypedItems = 2,
    /// Lazy fan-out: bucket count per group is variable (see `local::fan_out`); marker file may
    /// be present in the group directory recording the current bucket count. Bucket file format
    /// itself is unchanged from `TypedItems`; this version is purely a forward-compatibility
    /// sentinel that prevents older binaries from misinterpreting `index_<bb>` filenames.
    LazyFanOut = 3,
}

#[lore_macro::test_pub]
#[repr(C)]
#[derive(Default, IntoBytes, FromBytes, Immutable)]
struct MutableStoreHeader {
    version: u32,
    _unused: u32,
    count: u32,
    _unused_two: u32,
    // Following the index store is
    // Sorted index of entries
    // sorted_index: [u32; count]
    // All entries
    // entry[MutableStoreEntry; count]
}

/// Classification of a failed bucket parse. A `FutureVersion` file must propagate untouched;
/// deleting it would destroy data written by a newer binary. A `Corrupt` file is safe to reset.
/// An `Unreadable` file is left as it is.
enum DeserializeFileError {
    FutureVersion(u32),
    Corrupt(String),
    Unreadable(io::Error),
}

/// The error for a failed read of a bucket file's contents: a file shorter than its header says
/// is corrupt, and any other failure, such as a transient I/O error, leaves the file unread.
fn bucket_read_error(err: io::Error, what: &str) -> DeserializeFileError {
    if err.kind() == ErrorKind::UnexpectedEof {
        DeserializeFileError::Corrupt(format!("{what}: {err}"))
    } else {
        DeserializeFileError::Unreadable(err)
    }
}

/// Final-destination segments for a bucket read: one vectored operation
/// scatters the on-disk sorted-index and entry regions straight into the
/// bucket's chunk allocations, with no staging buffer.
struct MutableBucketSegments {
    sorted_index: GrowVec<u32, CHUNK_SIZE_U32>,
    entry: GrowVec<MutableStoreEntry, CHUNK_SIZE_ENTRY>,
}

impl lore_io::StableBufListMut for MutableBucketSegments {
    fn byte_segments_mut(&mut self) -> impl Iterator<Item = &mut [u8]> {
        self.sorted_index
            .byte_segments_mut()
            .chain(self.entry.byte_segments_mut())
    }
}

/// Gather segments for a bucket write: the serialized header plus the
/// bucket's sorted-index and entry chunks, written with one vectored
/// operation and no staging copy. Owning the bucket's read guard keeps the
/// chunk memory alive and unmodified for the operation's whole kernel
/// flight, which is the stability contract vectored writes require.
struct MutableBucketWriteSegments {
    /// The serialized header, in a fixed-size allocation rather than a `Vec`: its length is a
    /// compile-time constant. It stays behind a pointer because [`lore_io::StableBufList`]
    /// requires a segment to keep its address when the value moves, and the ring backend moves
    /// the segment list into its operation entry after taking the pointers.
    header: Box<[u8; size_of::<MutableStoreHeader>()]>,
    bucket: OwnedRwLockReadGuard<MutableStoreBucket, MutableStoreBucket>,
}

impl lore_io::StableBufList for MutableBucketWriteSegments {
    fn byte_segments(&self) -> impl Iterator<Item = &[u8]> {
        std::iter::once(self.header.as_ref().as_slice())
            .chain(self.bucket.sorted_index.byte_segments())
            .chain(self.bucket.entry.byte_segments())
    }
}

impl MutableStoreBucket {
    #[lore_macro::test_pub]
    async fn deserialize_files(
        path: PathBuf,
        authoritative: bool,
    ) -> Result<
        (
            GrowVec<u32, CHUNK_SIZE_U32>,
            GrowVec<MutableStoreEntry, CHUNK_SIZE_ENTRY>,
            u32,
        ),
        LocalMutableStoreError,
    > {
        let latest_version = MutableStoreVersion::LazyFanOut as u32;

        let (file, metadata, head) = match lore_io::IoDriver::global()
            .open_read_head(
                &path,
                &lore_io::OpenOptions::new().read(true),
                crate::local::immutable_store::BUCKET_HEAD_READ,
            )
            .await
        {
            Ok(parts) => parts,
            Err(err) => {
                if err.kind() == ErrorKind::NotFound {
                    return Ok((GrowVec::new(), GrowVec::new(), latest_version));
                }
                return Err(LocalMutableStoreError::internal_with_context(
                    err,
                    "opening mutable store bucket file",
                ));
            }
        };

        match Self::deserialize_file_content(&file, metadata.len() as usize, &head, latest_version)
            .await
        {
            Ok(result) => Ok(result),
            Err(DeserializeFileError::FutureVersion(_version)) => {
                Err(LocalMutableStoreError::internal_with_context(
                    io::Error::other(
                        "Incompatible store version encountered, please update your client to the latest version",
                    ),
                    "Failed to deserialize storage bucket",
                ))
            }
            // Authoritative store: the bucket is the only copy, so fail loud and keep the file.
            Err(DeserializeFileError::Corrupt(reason)) if authoritative => {
                Err(LocalMutableStoreError::internal(format!(
                    "corrupt mutable store bucket {}: {reason}",
                    path.display()
                )))
            }
            Err(DeserializeFileError::Corrupt(reason)) => {
                Self::recover_corrupt_bucket(&path, reason, latest_version).await
            }
            Err(DeserializeFileError::Unreadable(err)) => Err(
                LocalMutableStoreError::internal_with_context(err, "reading mutable store bucket"),
            ),
        }
    }

    /// Buckets that fit inside the composite open's head bytes — the common
    /// case — parse straight from the head with no further dispatch. Larger
    /// buckets do one vectored read scattering the sorted index and entries
    /// straight into their final chunk allocations.
    async fn deserialize_file_content(
        file: &lore_io::IoFile,
        file_size: usize,
        head: &[u8],
        latest_version: u32,
    ) -> Result<
        (
            GrowVec<u32, CHUNK_SIZE_U32>,
            GrowVec<MutableStoreEntry, CHUNK_SIZE_ENTRY>,
            u32,
        ),
        DeserializeFileError,
    > {
        // Guard against underflow before the count subtraction below. The head covers the whole
        // file when it is smaller than the head length, so a head too short for the header is a
        // file too short for one.
        let header_size = size_of::<MutableStoreHeader>();
        if head.len() < header_size {
            return Err(DeserializeFileError::Corrupt(format!(
                "file size {file_size} smaller than header size {header_size}"
            )));
        }
        let expected_count =
            (file_size - header_size) / (size_of::<u32>() + size_of::<MutableStoreEntry>());
        if expected_count == 0 {
            return Ok((GrowVec::new(), GrowVec::new(), latest_version));
        }

        let mut header = MutableStoreHeader::new_zeroed();
        header.as_mut_bytes().copy_from_slice(&head[..header_size]);

        if (header.version > latest_version) && (header.version < 0xFFFF) {
            return Err(DeserializeFileError::FutureVersion(header.version));
        }

        if header.count != expected_count as u32 {
            return Err(DeserializeFileError::Corrupt(format!(
                "mutable store bucket header has invalid count {} when expecting {expected_count}",
                header.count,
            )));
        }

        if file_size <= head.len() {
            let mut reader = &head[header_size..];
            let sorted_index = GrowVec::read_from(&mut reader, expected_count).map_err(|err| {
                DeserializeFileError::Corrupt(format!("read sorted index: {err}"))
            })?;
            let entry = GrowVec::read_from(&mut reader, expected_count)
                .map_err(|err| DeserializeFileError::Corrupt(format!("read entries: {err}")))?;
            return Ok((sorted_index, entry, header.version));
        }

        let segments = MutableBucketSegments {
            // SAFETY: the scatter below fills every byte of both vectors or fails, and a
            // failure drops them here rather than returning them.
            sorted_index: unsafe { GrowVec::new_unzeroed_with_size(expected_count) },
            entry: unsafe { GrowVec::new_unzeroed_with_size(expected_count) },
        };
        let segments = file
            .read_exact_vectored_at(segments, header_size as u64)
            .await
            .map_err(|err| bucket_read_error(err, "read bucket data"))?;

        Ok((segments.sorted_index, segments.entry, header.version))
    }

    /// Drop the corrupt file and return an empty bucket. The lost entries repopulate from the
    /// immutable store or remote on the next sync.
    async fn recover_corrupt_bucket(
        path: &Path,
        reason: String,
        latest_version: u32,
    ) -> Result<
        (
            GrowVec<u32, CHUNK_SIZE_U32>,
            GrowVec<MutableStoreEntry, CHUNK_SIZE_ENTRY>,
            u32,
        ),
        LocalMutableStoreError,
    > {
        lore_base::lore_warn!(
            "Resetting corrupt mutable bucket {} after deserialize failure: {reason}. Bucket lookup state lost; entries repopulate from the immutable store / remote on next sync.",
            path.display()
        );
        if let Err(err) = lore_io::IoDriver::global().remove_file(path).await
            && err.kind() != ErrorKind::NotFound
        {
            return Err(LocalMutableStoreError::internal_with_context(
                err,
                "Failed to remove corrupt mutable store bucket",
            ));
        }
        Ok((GrowVec::new(), GrowVec::new(), latest_version))
    }

    /// Loads the bucket from its file under `path`, once. This is an index load of the store:
    /// every lookup and store of a key the bucket holds waits on it, so its file operations run at
    /// the syscall pool's top priority ([`lore_io::top_priority`]).
    pub fn deserialize(
        &mut self,
        path: &Path,
        group_index: usize,
        bucket_index: usize,
        epoch_reset: bool,
        authoritative: bool,
    ) -> impl Future<Output = Result<(), LocalMutableStoreError>> {
        bodies::deserialize(
            self,
            path,
            group_index,
            bucket_index,
            epoch_reset,
            authoritative,
        )
    }

    /// Write the bucket to `path` as `options` asks, see
    /// [`crate::local::fan_out::write_bucket_file`].
    async fn serialize_files(
        bucket: OwnedRwLockReadGuard<MutableStoreBucket, MutableStoreBucket>,
        group: &MutableStoreGroup,
        bucket_index: usize,
        path: PathBuf,
        options: FlushOptions,
    ) -> Result<(), LocalMutableStoreError> {
        let mut failure_guard = SerializeFailureGuard::new(&group.dirty[bucket_index]);

        if let Some(parent_path) = path.parent()
            && !parent_path.exists()
        {
            let _ = lore_io::IoDriver::global()
                .create_dir_all(parent_path)
                .await;
        }

        let count = bucket.entry.len();
        if bucket.sorted_index.len() != count {
            return Err(LocalMutableStoreError::internal(
                "mutable store bucket entry and index count mismatch",
            ));
        }

        let mut header = MutableStoreHeader::new_zeroed();
        header.version = group.serialize_version.load(atomic::Ordering::Relaxed);
        header.count = count as u32;

        let segments = MutableBucketWriteSegments {
            header: {
                let mut bytes = Box::new([0u8; size_of::<MutableStoreHeader>()]);
                bytes.copy_from_slice(header.as_bytes());
                bytes
            },
            bucket,
        };

        let file_options = lore_io::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true);
        #[cfg(feature = "test-util")]
        crate::test_util::pause_point(crate::test_util::PausePoint::Serializing).await;
        let completion = crate::local::fan_out::write_share(&group.writes);
        #[cfg(feature = "test-util")]
        let completion = crate::test_util::park_store_write(completion).await;
        crate::local::fan_out::write_bucket_file(
            path,
            &file_options,
            segments,
            options,
            completion,
        )
        .await
        .internal("writing mutable store bucket")?;
        failure_guard.success();

        Ok(())
    }

    /// Writes bucket `bucket_index` of group `group_index` to its file under `path` when it is
    /// flagged, and clears its flag. A bucket a removal emptied is written as a file of no entries,
    /// over the file that holds what it removed.
    ///
    /// A flagged bucket must hold its whole content, as one read from its file, redistributed by
    /// a fan-out or built by a migration does: the file written replaces the bucket's file.
    pub fn serialize(
        bucket: OwnedRwLockReadGuard<MutableStoreBucket, MutableStoreBucket>,
        group: Arc<MutableStoreGroup>,
        path: &Path,
        group_index: usize,
        bucket_index: usize,
        options: FlushOptions,
    ) -> impl Future<Output = Result<(), LocalMutableStoreError>> {
        let mut bucket = Some(bucket);
        async move {
            bodies::serialize(
                &mut bucket,
                &group,
                path,
                group_index,
                bucket_index,
                options,
            )
            .await
        }
    }

    /// Serialize the bucket to its `.new` twin during a fan-out commit. Differs from the regular
    /// `serialize` path in two ways: (1) bypasses the `dirty.swap(false) → skip-if-was-false`
    /// short-circuit, because every `[0..committed_level]` bucket must be rewritten at the new
    /// layout to overwrite stale level-N files even if it's clean and empty post-redistribute;
    /// (2) always clears dirty after claiming ownership. The clear is
    /// safe because the caller holds the bucket's read lock — no concurrent writer can set
    /// dirty=true while we hold it, so any post-release write will correctly re-set dirty and
    /// be picked up by the next flush, matching the regular `serialize` path's semantics.
    ///
    /// Reuses `serialize_files` internally, so the bucket goes to `index_<bb>.new.tmp` and is
    /// renamed to `index_<bb>.new`, or with `options.fast_flush` goes to `index_<bb>.new` directly.
    pub async fn serialize_to_new(
        bucket: OwnedRwLockReadGuard<MutableStoreBucket, MutableStoreBucket>,
        group: Arc<MutableStoreGroup>,
        path: &Path,
        group_index: usize,
        bucket_index: usize,
        options: FlushOptions,
    ) -> Result<(), LocalMutableStoreError> {
        let _lock = bucket.serialize_lock.clone().lock_owned().await;

        // Claim ownership of the bucket's current content. We hold the bucket's read lock so no concurrent writer can have set dirty between the time we decided to serialize and now.
        group.dirty[bucket_index].swap(false, atomic::Ordering::Relaxed);

        let final_path = format_bucket_path(path, group_index, bucket_index);
        let new_path = {
            let mut p = final_path.into_os_string();
            p.push(crate::local::fan_out::BUCKET_NEW_SUFFIX);
            PathBuf::from(p)
        };

        Self::serialize_files(bucket, &group, bucket_index, new_path, options).await
    }

    /// Finds the entry of `key` in `partition`. Answers the value it holds, `true` and its sorted
    /// slot, or zero, `false` and the sorted slot an entry for the key is inserted at.
    pub fn lookup(&self, partition: Partition, key: Hash) -> (Hash, bool, usize) {
        let count = self.entry.len();
        let mut start = 0;
        let mut end = count;

        // Binary search the bucket
        while start < end {
            let slot = (start + end) / 2;
            let entry_index = self.sorted_index[slot] as usize;
            let entry = &self.entry[entry_index];
            // This two step memory compare performs a full compare of the combined
            // hash-partition doublet data as well as keeping track of the best matching slot
            let mut order = key.cmp(&entry.key);
            if order == std::cmp::Ordering::Equal {
                order = partition.cmp(&entry.partition);
                if order == std::cmp::Ordering::Equal {
                    return (entry.value, true, slot);
                }
            }

            if order == std::cmp::Ordering::Less {
                end = slot;
            } else {
                start = slot + 1;
            }
        }

        (Hash::default(), false, start)
    }

    /// Binary search the sorted index range `[lo, hi)` for any entry whose key has
    /// `data()[2] == key_type as u8`. Sound only when the entries in `[lo, hi)` share
    /// `data()[0]` AND `data()[1]` so the full-hash sort order collapses to a `data()[2..]`
    /// sort within the range; callers must restrict the range accordingly (e.g. via
    /// `upper_bound_bucket_byte`). Returns `(true, slot)` on a match or `(false, start)` if no
    /// entry in the range has the requested key type.
    pub fn lookup_any_with_key_type_in_range(
        &self,
        key_type: KeyType,
        lo: usize,
        hi: usize,
    ) -> (bool, usize) {
        let mut start = lo;
        let mut end = hi;

        let key_type_byte = key_type as u8;
        while start < end {
            let slot = (start + end) / 2;
            let entry_index = self.sorted_index[slot] as usize;
            let entry = &self.entry[entry_index];

            let order = key_type_byte.cmp(&Key::key_type_from_hash(&entry.key));
            match order {
                std::cmp::Ordering::Less => end = slot,
                std::cmp::Ordering::Greater => start = slot + 1,
                std::cmp::Ordering::Equal => return (true, slot),
            }
        }

        (false, start)
    }

    /// Binary-search the sorted index range `[lo, hi)` for the first slot whose entry has a
    /// bucket byte greater than `bucket_byte`. The bucket byte is the second hash byte
    /// (`data()[1]`); its top `log2(N)` bits select the bucket at fan-out level `N`, and at
    /// level 256 the full byte equals the bucket index. Within a single bucket at lower
    /// fan-out levels, `sorted_index` orders entries by this byte primarily and key-type
    /// secondarily, so this function carves the bucket's `sorted_index` into one slice
    /// per distinct bucket-byte value — exactly the slices on which
    /// `lookup_any_with_key_type_in_range` is sound.
    pub fn upper_bound_bucket_byte(&self, lo: usize, hi: usize, bucket_byte: u8) -> usize {
        let mut start = lo;
        let mut end = hi;
        while start < end {
            let mid = (start + end) / 2;
            let entry_index = self.sorted_index[mid] as usize;
            let entry = &self.entry[entry_index];
            if entry.key.data()[1] <= bucket_byte {
                start = mid + 1;
            } else {
                end = mid;
            }
        }
        start
    }

    /// Sends this bucket's keys of `key_type` under `partition`, or under every partition for the
    /// zero one, down `stream`, the bucket being bucket `bucket_index` of a group at
    /// `active_buckets` buckets. Fails at the first key `stream` refuses. An entry holding zero
    /// isn't sent.
    ///
    /// The bucket holds the entries whose bucket byte, `data[1]`, falls in
    /// `[bucket_index * stride, (bucket_index + 1) * stride)`, where `stride = 256 /
    /// active_buckets`. `sorted_index` orders them by bucket byte, then by key-type byte, `data[2]`,
    /// so entries of one key type are contiguous within one bucket byte only. Each bucket byte's
    /// slice is searched with `lookup_any_with_key_type_in_range`, and its neighbours within the
    /// slice are walked. At full fan-out, `stride == 1`, the whole bucket is one slice.
    fn send_keys(
        &self,
        bucket_index: usize,
        active_buckets: usize,
        key_type: KeyType,
        partition: Partition,
        stream: &UnboundedSender<(Hash, Hash)>,
    ) -> Result<(), SendError<(Hash, Hash)>> {
        let take_slot = |slot: usize| {
            let index = self.sorted_index[slot];
            let entry = self.entry[index as usize];
            if Key::key_type_from_hash(&entry.key) != key_type as u8 {
                return Ok(false);
            }
            if (partition.is_zero() || entry.partition == partition) && !entry.value.is_zero() {
                stream.send((entry.key, entry.value))?;
            }
            Ok(true)
        };
        let bucket_len = self.sorted_index.len();
        if bucket_len == 0 {
            return Ok(());
        }
        let stride = 256 / active_buckets;
        let start_bucket_byte = bucket_index * stride;
        let mut cursor = 0usize;
        for byte_offset in 0..stride {
            if cursor >= bucket_len {
                break;
            }
            let hi = if stride == 1 {
                bucket_len
            } else {
                let bucket_byte = (start_bucket_byte + byte_offset) as u8;
                self.upper_bound_bucket_byte(cursor, bucket_len, bucket_byte)
            };
            if cursor < hi {
                let (found, slot) = self.lookup_any_with_key_type_in_range(key_type, cursor, hi);
                if found {
                    take_slot(slot)?;
                    let mut loop_slot = slot;
                    while loop_slot > cursor {
                        loop_slot -= 1;
                        if !take_slot(loop_slot)? {
                            break;
                        }
                    }
                    let mut loop_slot = slot + 1;
                    while loop_slot < hi {
                        if !take_slot(loop_slot)? {
                            break;
                        }
                        loop_slot += 1;
                    }
                }
            }
            cursor = hi;
        }
        Ok(())
    }

    /// Sets the entry of `key` in `partition` to `value`, and removes it for a zero `value`, where
    /// `looked_up` is what [`Self::lookup`] answered for the key. Answers whether the bucket
    /// changed: an entry holding `value` already, and a zero `value` for a key with no entry,
    /// leave it as it is. An entry holding zero is removed as any other is.
    fn set(
        &mut self,
        partition: Partition,
        key: Hash,
        value: Hash,
        looked_up: (Hash, bool, usize),
    ) -> bool {
        let (held, found, slot) = looked_up;
        if !found {
            if value.is_zero() {
                return false;
            }
            let count = self.entry.len();
            self.sorted_index.insert(slot, count as u32);
            self.entry.push(MutableStoreEntry {
                key,
                partition,
                value,
            });
            return true;
        }
        if value.is_zero() {
            self.remove_at(slot);
            return true;
        }
        if held == value {
            return false;
        }
        let entry_index = self.sorted_index[slot] as usize;
        self.entry[entry_index].value = value;
        true
    }

    /// Removes the entry at sorted slot `slot`. The last entry moves into the removed entry's
    /// place and the slot naming it is renamed, so no other entry moves, and the sorted slots
    /// after `slot` move down one. Allocates nothing.
    ///
    /// The slot naming the last entry is found by the index it holds, not by a search on the
    /// entry's key, so it is found whatever order the slots are in, and no slot is left naming
    /// past the entries, even in a bucket read from a file whose slots are out of order. The scan
    /// is one pass over the slots, as the shift that removes `slot` is.
    fn remove_at(&mut self, slot: usize) {
        let entry_index = self.sorted_index[slot] as usize;
        let last = self.entry.len() - 1;
        if entry_index != last
            && let Some(moved_slot) = self
                .sorted_index
                .iter()
                .position(|&index| index as usize == last)
        {
            self.sorted_index[moved_slot] = entry_index as u32;
        }
        self.sorted_index.remove(slot);
        self.entry.swap_remove(entry_index);
    }
}

impl LocalMutableStore {
    /// Reads every group's level marker and decides the store's serialize version.
    ///
    /// Shared by [`Self::build_groups`] and [`Self::refresh`], which need the same
    /// answer and must not disagree about it. It is also the whole of the fallible
    /// part of a refresh, which is what lets that do all its I/O before it touches a
    /// group.
    ///
    /// One name-only listing of `index/` says which groups have a directory, and only those are
    /// read; a group it found is read without a stat, and one removed since reads as having no
    /// marker and no bucket files, unwritten. Where the listing gives no answer, every group is
    /// stat'd first.
    ///
    /// # Errors
    ///
    /// [`LocalMutableStoreError`] if a group's pending level transition cannot be
    /// recovered or its marker cannot be read.
    async fn survey_groups(
        mutable_path: Option<&Arc<PathBuf>>,
        settings: &MutableStoreSettings,
        version: MutableStoreVersion,
    ) -> Result<GroupSurvey, LocalMutableStoreError> {
        let index_existed = mutable_path.is_some_and(|path| path.join("index").exists());
        let mut group_levels = vec![GroupLevel::Unwritten; GROUP_COUNT];
        if let Some(path) = mutable_path.as_ref() {
            let index_path = path.join("index");
            // One listing says which groups exist, so only those are read; the rest stay
            // unwritten. Without one, every group is probed.
            let existing =
                crate::local::fan_out::existing_group_dirs(&index_path, GROUP_COUNT).await;
            let listed = existing.is_some();
            let mut tasks = JoinSet::new();
            for group_index in 0..GROUP_COUNT {
                if existing
                    .as_ref()
                    .is_some_and(|existing| !existing[group_index])
                {
                    continue;
                }
                let group_path = crate::local::fan_out::group_dir_path(&index_path, group_index);
                lore_base::lore_spawn!(tasks, async move {
                    // A group directory that cannot be read fails the open: taken for one never
                    // written, the group would be laid out at the initial level, where lookups
                    // miss its bucket files, and a write would commit that level over them.
                    if !listed {
                        match crate::fs_util::exists(&group_path).await {
                            Ok(true) => {}
                            Ok(false) => return (group_index, Ok(GroupLevel::Unwritten)),
                            Err(err) => {
                                return (
                                    group_index,
                                    Err(LocalMutableStoreError::internal_with_context(
                                        err,
                                        "Failed to read group directory",
                                    )),
                                );
                            }
                        }
                    }
                    // Roll forward any pending fan-out commit before reading the marker. After this returns the marker reflects the post-recovery state.
                    if let Err(err) =
                        crate::local::fan_out::recover_level_transition(&group_path, false, None)
                            .await
                    {
                        return (
                            group_index,
                            Err(LocalMutableStoreError::internal_with_context(
                                err,
                                "Failed to recover pending level transition for group",
                            )),
                        );
                    }

                    let level = crate::local::fan_out::read_group_level(&group_path)
                        .await
                        .map_err(|err| {
                            LocalMutableStoreError::internal_with_context(
                                err,
                                "Failed to read level marker for group",
                            )
                        });
                    (group_index, level)
                });
            }

            // Drained to the end rather than returned from at the first failure, for the
            // reason the immutable store's survey gives.
            let mut failure = None;
            while let Some(joined) = tasks.join_next().await {
                let surveyed = joined
                    .map_err(|err| {
                        LocalMutableStoreError::internal_with_context(err, "level marker task")
                    })
                    .and_then(|(group_index, level)| Ok((group_index, level?)));
                match surveyed {
                    Ok((group_index, level)) => group_levels[group_index] = level,
                    Err(err) => {
                        if failure.is_none() {
                            failure = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = failure {
                return Err(err);
            }
        }

        let any_marker_seen = group_levels
            .iter()
            .any(|level| matches!(level, GroupLevel::Marked(_)));

        // Determine serialize_version per Decision 8. Fresh stores and stores with markers / older
        // versions becoming fan-out-aware all go to LazyFanOut. Existing TypedItems stores with no
        // markers stay at TypedItems for backward compatibility.
        let serialize_version: u32 =
            if !index_existed || any_marker_seen || version != MutableStoreVersion::TypedItems {
                MutableStoreVersion::LazyFanOut as u32
            } else {
                MutableStoreVersion::TypedItems as u32
            };

        let unwritten_level = crate::local::fan_out::unwritten_group_level(
            serialize_version == MutableStoreVersion::LazyFanOut as u32,
            settings.initial_fan_out_level,
        );

        let levels = group_levels
            .into_iter()
            .map(|level| match level {
                GroupLevel::Marked(level) => GroupLevels {
                    count: level,
                    committed: level,
                },
                GroupLevel::PreFanOut => GroupLevels {
                    count: BUCKET_COUNT,
                    committed: 0,
                },
                GroupLevel::Unwritten => GroupLevels {
                    count: unwritten_level,
                    committed: 0,
                },
            })
            .collect();
        Ok(GroupSurvey {
            serialize_version,
            levels,
        })
    }

    /// Discards what the groups cache and re-reads the store from disk.
    ///
    /// Invalidates the groups where they stand, which is what leaves
    /// [`Self::group`] reachable without a lock. The survey does every fallible thing
    /// first and touches nothing, so a failure leaves the store exactly as it was;
    /// applying it does no I/O and cannot fail.
    ///
    /// # Errors
    ///
    /// [`LocalMutableStoreError`] if the store's groups cannot be surveyed.
    async fn refresh(&self) -> Result<(), LocalMutableStoreError> {
        let survey = Self::survey_groups(self.path.as_ref(), &self.settings, self.version).await?;
        for (group, level) in self.group.iter().zip(survey.levels.iter()) {
            group
                .invalidate(level.count, level.committed, survey.serialize_version)
                .await;
        }
        Ok(())
    }

    /// Builds one group per bucket group. Used by [`Self::new`] only; a reload applies
    /// a fresh survey to the groups that already exist.
    ///
    /// # Errors
    ///
    /// [`LocalMutableStoreError`] if the survey fails.
    async fn build_groups(
        mutable_path: Option<&Arc<PathBuf>>,
        settings: &MutableStoreSettings,
        version: MutableStoreVersion,
    ) -> Result<Vec<Arc<MutableStoreGroup>>, LocalMutableStoreError> {
        let survey = Self::survey_groups(mutable_path, settings, version).await?;
        let mut group = Vec::with_capacity(GROUP_COUNT);
        for level in survey.levels {
            group.push(MutableStoreGroup::new_shared(
                level,
                survey.serialize_version,
                settings.fan_out_threshold,
            ));
        }
        Ok(group)
    }

    /// Opens the store under `path`, or an in-memory one for `None`, releasing the claim it was
    /// read under: a caller that claims the store next opens it with [`Self::new_claimed`].
    pub fn new(
        path: Option<impl AsRef<Path>>,
        settings: MutableStoreSettings,
        immutable_store: Arc<dyn ImmutableStore>,
    ) -> impl Future<Output = Result<Self, LocalMutableStoreError>> {
        ReleasingOpeningClaim(Self::new_claimed(path, settings, immutable_store))
    }

    /// Opens the store as [`Self::new`] does, and returns with it the claim it was read
    /// under, `None` for an in-memory store. A caller that claims the store next keeps this
    /// one until its own claim has joined it, as
    /// [`crate::local::immutable_store::LocalImmutableStore::new_claimed`] describes.
    ///
    /// # Errors
    ///
    /// [`LocalMutableStoreError`] if the store cannot be claimed, read or stamped, `Cancelled`
    /// where the call the current task serves is cancelled while it waits for the claim, see
    /// [`StoreLock::acquire_unless_cancelled`].
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub fn new_claimed(
        path: Option<impl AsRef<Path>>,
        settings: MutableStoreSettings,
        immutable_store: Arc<dyn ImmutableStore>,
    ) -> impl Future<Output = Result<(Self, Option<StoreGuard>), LocalMutableStoreError>> {
        async move {
            bodies::new_claimed(
                path.as_ref().map(AsRef::as_ref),
                &settings,
                &immutable_store,
            )
            .await
        }
    }

    pub fn needs_upgrade(&self) -> bool {
        self.needs_upgrade.load(atomic::Ordering::Relaxed)
    }

    /// A store view over `path` with groups the caller has already built.
    ///
    /// For the initial-to-typed migration, which reads an old layout that
    /// [`Self::new`] cannot describe.
    ///
    /// # Requirements
    ///
    /// It holds **no** store lock, so it takes no claim and advances no epoch of its
    /// own. **The caller must hold a write claim on this directory across the whole
    /// migration** — otherwise the rewrite is invisible to every other process, which
    /// goes on serving the state it had before and can flush that back over the
    /// migrated files.
    #[must_use]
    pub fn for_migration(path: PathBuf, groups: Vec<Arc<MutableStoreGroup>>) -> Self {
        Self {
            path: Some(Arc::new(path)),
            lock: None,
            group: groups,
            flush_delay_seconds: 0,
            needs_upgrade: AtomicBool::new(false),
            // Authoritative: a corrupt bucket must fail the upgrade, not be
            // silently dropped.
            authoritative: true,
            background_flushes: crate::local::background_flush::BackgroundFlushes::new(
                None,
                &crate::local::background_flush::MUTABLE,
            ),
            version: MutableStoreVersion::LazyFanOut,
            settings: MutableStoreSettings::default(),
        }
    }

    /// Claims this store's cross-process lock for an operation, reloading first if
    /// another process changed the store while this one held nothing.
    ///
    /// Inside a span this takes no lock and answers `None`, or in test builds a [`Claim`]
    /// counting the operation. Methods that touch the store's files hold what this returns for
    /// as long as that work runs; work handed to a task that can outlive the method takes a
    /// counted guard from [`Self::claim`] instead.
    ///
    /// # Errors
    ///
    /// [`crate::mutable_store::StoreError`] if the lock cannot be taken, or the
    /// reload a stale acquisition demands cannot read the store.
    pub fn hold(
        self: &Arc<Self>,
        intent: Intent,
    ) -> impl Future<Output = Result<Option<Claim>, crate::immutable_store::StoreError>> + '_ {
        bodies::hold(self, intent)
    }

    /// Claims this store to rewrite its files wholesale — the version migration — with a
    /// write claim that advances the epoch before anything is rewritten. Nothing such a
    /// rewrite writes goes through a bucket, so nothing keeps the store claimed once the
    /// guard is dropped.
    ///
    /// # Errors
    ///
    /// As [`Self::hold`].
    pub fn hold_to_rewrite(
        self: &Arc<Self>,
    ) -> impl Future<Output = Result<Option<Claim>, crate::immutable_store::StoreError>> + '_ {
        bodies::hold(self, Intent::Write)
    }

    /// Claims this store for a span of use, as
    /// [`crate::mutable_store::MutableStore::hold_for_command`] describes. Always a
    /// counted guard, where [`Self::hold`] answers `None` inside a span. Claims as
    /// [`Self::claim`] does with read intent, unless the call the current task serves is
    /// cancelled while it waits, see [`StoreLock::acquire_unless_cancelled`].
    ///
    /// # Errors
    ///
    /// As [`Self::hold`], and `Cancelled` at a cancel.
    async fn hold_span(
        self: &Arc<Self>,
    ) -> Result<Option<StoreGuard>, crate::immutable_store::StoreError> {
        Ok(self
            .claim_with(|lock| {
                lock.acquire_unless_cancelled(Intent::Read).map(|acquired| {
                    acquired
                        .forward::<StoreError>("Failed to claim the mutable store for a command")
                })
            })
            .await?
            .map(StoreGuard::into_span))
    }

    /// Takes a counted guard with `intent`, reloading first if another process changed the
    /// store, whether or not a span covers it: for work whose guard has to keep the flock however
    /// long it runs.
    ///
    /// # Errors
    ///
    /// As [`Self::hold`].
    fn claim(
        self: &Arc<Self>,
        intent: Intent,
    ) -> impl Future<Output = Result<Option<StoreGuard>, crate::immutable_store::StoreError>> + '_
    {
        self.claim_with(move |lock| {
            lock.acquire(intent)
                .map(|acquired| Ok(acquired.internal("Failed to acquire store lock")?))
        })
    }

    /// Takes a counted guard with `acquire`, reloading first if another process changed the store.
    /// Registers this store with its directory on the way, so the directory can ask it about
    /// unflushed buckets when its last guard goes.
    ///
    /// # Errors
    ///
    /// As `acquire`, and [`StoreError`] if the reload a stale acquisition demands cannot read the
    /// store.
    async fn claim_with<'a, Acquire>(
        self: &'a Arc<Self>,
        acquire: impl FnOnce(&'a Arc<StoreLock>) -> Acquire,
    ) -> Result<Option<StoreGuard>, StoreError>
    where
        Acquire: Future<Output = Result<StoreGuard, StoreError>>,
    {
        let Some(lock) = self.lock.as_ref() else {
            return Ok(None);
        };
        let mut guard = acquire(lock).await?;
        lock.watch(Arc::<Self>::downgrade(self));
        if guard.is_stale() {
            // Boxed: a reload is rare, and carried inline its state would be part of every
            // operation's future.
            Box::pin(self.refresh()).await.map_err(|err| {
                StoreError::internal_with_context(
                    err,
                    "Failed to reload a store another process changed",
                )
            })?;
            // Adopted only once the reload succeeded — see the immutable store's
            // `hold` for why the epoch cannot be taken at acquisition time.
            guard.note_refreshed();
        }
        Ok(Some(guard))
    }

    /// Releases the flock, and with it the immutable store's its lock is nested in, if nothing is
    /// in flight and nothing is unflushed.
    fn note_flushed(&self) {
        if let Some(lock) = self.lock.as_ref() {
            lock.release_if_clean();
        }
    }

    /// Schedules the group's delayed flush unless one is scheduled, for a bucket a write has just
    /// flagged, whether or not it was flagged before: a sweep that fails leaves its buckets flagged
    /// and none scheduled. The writer sets the bucket's flag itself, under its write lock.
    async fn schedule_flush(self: Arc<Self>, group_index: usize) {
        if self.flush_delay_seconds == 0 {
            return;
        }
        let group = &self.group[group_index];
        // Through the group's flag, set after the bucket's, so a sweep that has already
        // cleared it sees the bucket — see [`MutableStoreGroup::scheduled`].
        if group.scheduled.swap(true, atomic::Ordering::Relaxed) {
            return;
        }
        let mut flush = group.flush.lock().await;
        // Clears a finished sweep, which the set would otherwise keep.
        let _ = flush.try_join_next();
        let weak_self = Arc::downgrade(&self);
        lore_base::lore_spawn_nocontext!(
            flush,
            Self::flush_delayed(weak_self, group_index, self.flush_delay_seconds)
        );
    }

    /// Writes out every dirty bucket in one group, after a delay, as the immutable store's
    /// delayed flush does. Once the delay is up, a sweep with something to write waits for room
    /// under [`MutableStoreSettings::max_parallel_background_flushes`].
    ///
    /// One sweep per group rather than a task per bucket — the shape the immutable
    /// store's delayed flush has. See [`MutableStoreGroup::flush`] for why the handle
    /// does not live in the bucket.
    ///
    /// **Claimed before anything is written, with a guard of its own, and only when there is
    /// something to write.** This wakes long after the operation that scheduled it, by which
    /// time the span that operation ran in may be gone, or may end while this runs. Writing
    /// without a claim would put bucket files and a level marker on disk with no flock and no
    /// epoch advance, over whatever another process has since written, and tell nobody. A
    /// guard of its own keeps the flock for the whole sweep whether or not a span covers it,
    /// and its drop releases the flock once the sweep has left nothing flagged.
    ///
    /// A stale claim is the case that matters most: the claim reloads first, which empties
    /// the buckets, so this finds nothing to flush. That is the right answer — the state
    /// it was about to write had already been invalidated and must not reach disk.
    #[lore_macro::test_pub]
    async fn flush_delayed(weak_ref: Weak<LocalMutableStore>, group_index: usize, delay: u64) {
        // Even a zero sleep waits for the timer's next millisecond tick.
        if delay != 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        #[cfg(feature = "test-util")]
        let _task = crate::test_util::store_task(crate::test_util::StoreTask::MutableDelayedFlush);
        let Some(store) = weak_ref.upgrade().filter(|store| store.path.is_some()) else {
            return;
        };
        // A sweep that is to write nothing takes no turn under the cap, and isn't counted as a
        // flush. Changes made after this look are still written by the sweep, without a turn.
        let flushes = store.group[group_index]
            .dirty
            .iter()
            .any(|flag| flag.load(atomic::Ordering::Relaxed))
            .then(|| store.background_flushes.clone());
        // Waits without a strong reference, so that a store dropped meanwhile isn't kept alive by
        // the flushes queued behind the cap. The group's `scheduled` flag stays set while this
        // waits, so a change made meanwhile is written by this sweep rather than queueing another.
        drop(store);
        let _flush = match &flushes {
            Some(flushes) => Some(flushes.begin(group_index).await),
            None => None,
        };
        if let Some(store) = weak_ref.upgrade()
            && let Some(path) = store.path.as_ref()
        {
            let group = store.group[group_index].clone();
            // Cleared before a single flag is read, as the immutable store's sweep does.
            group.scheduled.store(false, atomic::Ordering::Relaxed);
            // Looked at before claiming, for the reason the immutable store's sweep gives:
            // a sweep that finds nothing must not claim to write.
            let flagged = group
                .dirty
                .iter()
                .any(|flag| flag.load(atomic::Ordering::Relaxed));
            if !flagged {
                store.note_flushed();
                return;
            }
            let Ok(claim) = store.claim(Intent::Write).await else {
                return;
            };

            for bucket_index in 0..group.bucket.len() {
                // Atomic pre-check avoids acquiring the bucket RwLock for clean buckets.
                if !group.dirty[bucket_index].load(atomic::Ordering::Relaxed) {
                    continue;
                }
                let Some(bucket) = group.try_bucket(bucket_index).cloned() else {
                    continue;
                };
                // Same group lock as `flush_all`, so a delayed bucket write cannot be
                // clobbered by a concurrent two-phase commit's rename. Acquired before
                // the bucket guard to keep the lock order
                // flush_lock -> bucket RwLock -> serialize_lock uniform with `flush_all`.
                let flush_guard =
                    crate::local::fan_out::lock_flush(&group.flush_lock, &group.writes).await;

                // Re-check under the lock: a flush that ran while we waited may already
                // have written this bucket, so the read above is stale.
                if !group.dirty[bucket_index].load(atomic::Ordering::Relaxed) {
                    continue;
                }

                if let Err(err) = crate::local::fan_out::roll_pending_commit_forward(
                    &group.writes,
                    &group.committed_level,
                    &group.pending_level,
                    path,
                    group_index,
                    false,
                )
                .await
                {
                    lore_base::lore_warn!(
                        "Failed to roll the fan-out commit of group {group_index} forward: {err}"
                    );
                    return;
                }
                if let Err(err) = crate::local::fan_out::commit_if_initial_level(
                    &flush_guard,
                    &group.writes,
                    &group.committed_level,
                    &group.bucket_count,
                    path,
                    group_index,
                    false,
                )
                .await
                {
                    lore_base::lore_warn!(
                        "Failed to write level marker for group {group_index}: {err}"
                    );
                    return;
                }

                let bucket = bucket.read_owned().await;
                let _ = MutableStoreBucket::serialize(
                    bucket,
                    group.clone(),
                    path,
                    group_index,
                    bucket_index,
                    FlushOptions::default(),
                )
                .await;
            }
            drop(claim);
            store.note_flushed();
        }
    }

    /// Immediate flush of all dirty buckets. Parallel across groups, sequential within a group. A
    /// flush dropped part way leaves each group flush it started running to its end, holding the
    /// group's flush lock, so that no write it started lands after the lock is released, and a
    /// share of the group's writes, so that the store stays claimed while it runs: the flush's
    /// claim goes with the flush, and a group flush has no write in flight between its writes.
    /// Once it ends, it releases this store's flock, and with it the immutable store's its lock is
    /// nested in, if nothing keeps it, as [`Self::note_flushed`] does, see
    /// [`crate::local::fan_out::releasing_once_done`].
    async fn flush_all(
        self: Arc<Self>,
        path: Option<Arc<PathBuf>>,
        options: FlushOptions,
    ) -> Result<(), LocalMutableStoreError> {
        let Some(path) = path else {
            return Ok(());
        };
        let path = Arc::new(path.as_ref().clone());

        let mut tasks = lore_base::runtime::DetachingJoinSet::default();
        let authoritative = self.authoritative;

        for (group_index, group) in self.group.iter().enumerate() {
            #[cfg(feature = "test-util")]
            crate::test_util::pause_point(crate::test_util::PausePoint::Scanning).await;
            if group
                .flush_lock
                .try_lock()
                .is_ok_and(|_held| group.nothing_to_flush())
            {
                continue;
            }

            let group = group.clone();
            let path = path.clone();
            let work = async move {
                let mut first_err: Option<LocalMutableStoreError> = None;

                // One flusher per group at a time. Held for the whole group flush so
                // that the fan-out check, the `committed_level` read that picks the
                // commit path, and the writes themselves are one atomic unit: an
                // overlapping flush must not observe a half-finished level transition
                // and take the other path. See `MutableStoreGroup::flush_lock`.
                let flush_guard =
                    crate::local::fan_out::lock_flush(&group.flush_lock, &group.writes).await;
                let _in_flight = crate::local::fan_out::write_share(&group.writes);

                crate::local::fan_out::roll_pending_commit_forward(
                    &group.writes,
                    &group.committed_level,
                    &group.pending_level,
                    path.as_ref(),
                    group_index,
                    options.sync_data,
                )
                .await
                .map_err(|e| {
                    LocalMutableStoreError::internal_with_context(
                        e,
                        "Failed to roll a failed fan-out commit forward",
                    )
                })?;

                // Re-check under the lock: another flusher may have drained this group
                // while we waited. The scan that got us here released the lock before
                // this task took it, so it is stale: skip the redundant fan-out check, path selection and - in the
                // two-phase branch - the needless level-marker write. A pending level
                // transition (`committed_level != active_buckets`) still has to be
                // completed even with no dirty bucket, so it is never skipped.
                if !group
                    .dirty
                    .iter()
                    .any(|flag| flag.load(atomic::Ordering::Relaxed))
                    && group.committed_level.load(atomic::Ordering::Relaxed)
                        == group.bucket_count.load(atomic::Ordering::Relaxed)
                {
                    return Ok(());
                }

                // Fan-out trigger: if any dirty bucket exceeds the threshold and we're below max level, redistribute entries before serializing.
                if let Err(err) =
                    maybe_fan_out_mutable_group(&group, path.as_ref(), group_index, authoritative)
                        .await
                {
                    first_err = Some(err);
                }

                let active_buckets = group.bucket_count.load(atomic::Ordering::Relaxed);
                let group_path = {
                    let mut p = path.as_path().to_path_buf();
                    p.push("index");
                    crate::local::fan_out::push_group_dir(&mut p, group_index);
                    p
                };
                let fan_out_aware = group.serialize_version.load(atomic::Ordering::Relaxed)
                    == MutableStoreVersion::LazyFanOut as u32;

                // A group never committed holds no bucket file below the top level; at the top
                // level, the flat layout may have left some. Below it, the level marker goes first,
                // and the buckets are then written as at an unchanged level.
                if fan_out_aware
                    && first_err.is_none()
                    && let Err(err) = crate::local::fan_out::commit_if_initial_level(
                        &flush_guard,
                        &group.writes,
                        &group.committed_level,
                        &group.bucket_count,
                        path.as_ref(),
                        group_index,
                        options.sync_data,
                    )
                    .await
                {
                    first_err = Some(LocalMutableStoreError::internal_with_context(
                        err,
                        "writing the level marker of a group never committed",
                    ));
                }
                let committed_level = group.committed_level.load(atomic::Ordering::Relaxed);
                let needs_two_phase_commit = fan_out_aware && committed_level != active_buckets;

                if needs_two_phase_commit && first_err.is_none() {
                    // T10 two-phase commit. Every [0..active_buckets] bucket gets a .new file (skipping clean buckets at index >= committed_level). After all .new files are durable, write level.pending as the commit point. Then rename .new -> final, write the level marker, delete level.pending. Recovery on the next store open rolls forward from any pending state.
                    // A group with a committed level holds its level marker, so its directory is
                    // there.
                    if committed_level == 0
                        && let Err(e) = lore_io::IoDriver::global()
                            .create_dir_all(&group_path)
                            .await
                            .map_err(|e| {
                                LocalMutableStoreError::internal_with_context(
                                    e,
                                    "Failed to create group directory for fan-out commit",
                                )
                            })
                    {
                        first_err = Some(e);
                    }

                    let mut commit = crate::local::fan_out::UnfinishedCommit::new(&group.dirty);
                    if first_err.is_none() {
                        for bucket_index in 0..active_buckets {
                            // Fast path: skip the bucket entirely (no lock acquire) when it's neither dirty nor an old-level slot we need to overwrite. The dirty flag is the cheap proxy for "this bucket has data to flush"; combined with the index < committed_level check (which forces an empty .new to overwrite stale level-N files), this avoids 256× read-lock acquires per group on the common server-fresh-store first flush where most buckets are empty and committed_level == 0.
                            let must_overwrite_old = bucket_index < committed_level;
                            let dirty = group.dirty[bucket_index].load(atomic::Ordering::Relaxed);
                            if !must_overwrite_old && !dirty {
                                continue;
                            }
                            // bucket() not try_bucket(): must_overwrite_old paths need a guard
                            // for serialize_to_new even on slots that were never touched.
                            // A flagged bucket is written even when a removal emptied it: a
                            // group without a level marker can hold its file from the flat
                            // layout, which the commit would otherwise leave holding the removed
                            // entries.
                            let bucket = group.bucket(bucket_index).clone().read_owned().await;
                            let res = MutableStoreBucket::serialize_to_new(
                                bucket,
                                group.clone(),
                                path.as_ref(),
                                group_index,
                                bucket_index,
                                options,
                            )
                            .await;
                            match res {
                                Ok(()) => commit.wrote_new.push(bucket_index),
                                Err(err) => {
                                    if first_err.is_none() {
                                        first_err = Some(err);
                                    }
                                }
                            }
                        }
                    }

                    if commit.wrote_new.is_empty() {
                        // No .new files were written for this group — skip the level.pending sentinel entirely. The sentinel exists to drive roll-forward recovery of a partially-completed transition; with no .new files there is no in-progress state to recover, so a direct marker write is sufficient.
                        if first_err.is_none()
                            && let Err(err) = crate::local::fan_out::write_level_marker(
                                &group_path,
                                active_buckets,
                                options.sync_data,
                                Some(&group.writes),
                            )
                            .await
                            .map_err(|e| {
                                LocalMutableStoreError::internal_with_context(
                                    e,
                                    "Failed to write level marker for empty group",
                                )
                            })
                        {
                            first_err = Some(err);
                        }
                        if first_err.is_none() {
                            group
                                .committed_level
                                .store(active_buckets, atomic::Ordering::Relaxed);
                        }
                    } else {
                        // Full two-phase commit: pending → renames → marker → delete pending.
                        if first_err.is_none()
                            && let Err(err) = Box::pin(crate::local::fan_out::remove_stale_files(
                                &group_path,
                                &commit.wrote_new,
                            ))
                            .await
                            .map_err(|e| {
                                LocalMutableStoreError::internal_with_context(
                                    e,
                                    "Failed to remove stale files from the group directory",
                                )
                            })
                        {
                            first_err = Some(err);
                        }
                        if first_err.is_none() {
                            match crate::local::fan_out::write_level_pending(
                                &group_path,
                                active_buckets,
                                options.sync_data,
                                Some(&group.writes),
                            )
                            .await
                            {
                                Ok(()) => group
                                    .pending_level
                                    .store(active_buckets, atomic::Ordering::Relaxed),
                                Err(e) => {
                                    first_err =
                                        Some(LocalMutableStoreError::internal_with_context(
                                            e,
                                            "Failed to write level.pending",
                                        ));
                                }
                            }
                        }

                        if first_err.is_none() {
                            for &bucket_index in &commit.wrote_new {
                                let new_path = crate::local::fan_out::bucket_new_path(
                                    &group_path,
                                    bucket_index,
                                );
                                let final_path =
                                    crate::local::fan_out::bucket_path(&group_path, bucket_index);
                                if let Err(err) = lore_io::IoDriver::global()
                                    .rename(&new_path, &final_path)
                                    .await
                                    && first_err.is_none()
                                {
                                    first_err = Some(
                                        LocalMutableStoreError::internal_with_context(
                                            err,
                                            "Failed to rename .new bucket file during fan-out commit",
                                        ),
                                    );
                                }
                            }
                        }

                        if first_err.is_none()
                            && let Err(err) = crate::local::fan_out::write_level_marker(
                                &group_path,
                                active_buckets,
                                options.sync_data,
                                Some(&group.writes),
                            )
                            .await
                            .map_err(|e| {
                                LocalMutableStoreError::internal_with_context(
                                    e,
                                    "Failed to write level marker",
                                )
                            })
                        {
                            first_err = Some(err);
                        }

                        if first_err.is_none()
                            && let Err(err) =
                                crate::local::fan_out::delete_level_pending(&group_path)
                                    .await
                                    .map_err(|e| {
                                        LocalMutableStoreError::internal_with_context(
                                            e,
                                            "Failed to delete level.pending",
                                        )
                                    })
                        {
                            first_err = Some(err);
                        }

                        if first_err.is_none() {
                            group
                                .committed_level
                                .store(active_buckets, atomic::Ordering::Relaxed);
                            group.pending_level.store(0, atomic::Ordering::Relaxed);
                            commit.complete();
                        }
                    }
                } else if first_err.is_none() {
                    // Regular flush at unchanged level, for dirty buckets only. No marker write — marker already reflects the current level.
                    for bucket_index in 0..active_buckets {
                        if !group.dirty[bucket_index].load(atomic::Ordering::Relaxed) {
                            continue;
                        }
                        let Some(bucket) = group.try_bucket(bucket_index).cloned() else {
                            continue;
                        };
                        let bucket = bucket.read_owned().await;
                        let res = MutableStoreBucket::serialize(
                            bucket,
                            group.clone(),
                            path.as_ref(),
                            group_index,
                            bucket_index,
                            options,
                        )
                        .await;
                        if let Err(err) = res
                            && first_err.is_none()
                        {
                            first_err = Some(err);
                        }
                    }
                }

                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            };
            lore_base::lore_spawn!(
                tasks,
                crate::local::fan_out::releasing_once_done(self.lock.clone(), work)
            );
        }

        let mut result = Ok(());
        while let Some(task_result) = tasks.join_next().await {
            result = result.and(
                task_result
                    .map_err(|err| {
                        LocalMutableStoreError::internal_with_context(
                            err,
                            "mutable store flush task failed",
                        )
                    })
                    .flatten(),
            );
        }

        result
    }
}

impl LockedStore for LocalMutableStore {
    fn has_unflushed(&self) -> bool {
        self.group.iter().any(|group| {
            group
                .dirty
                .iter()
                .any(|bucket| bucket.load(atomic::Ordering::Relaxed))
        })
    }

    /// Nothing to close: the mutable store opens its files for the span of an
    /// operation and holds none between them.
    fn release_files(&self) -> bool {
        true
    }
}

/// Reads into memory the first `active_buckets` buckets of `group`, group `group_index` of the
/// store at `path`, that are not there yet, for a `list` producer before it sends any of them
/// down `stream`. Stops before the next bucket once nothing can receive `stream`: a list whose
/// caller dropped it, or that failed for another producer, has no use for the rest.
///
/// A bucket a producer cannot read is an error the caller of `list` has to see: once the stream
/// is handed back, the producer has no way to report one, and the stream would end as if
/// complete with that bucket's keys left out. So `list` returns only once every producer has
/// loaded its group, and fails if any could not. The producers send nothing until it returns:
/// keys sent sooner would queue in the unbounded stream with no caller yet to take them, and go
/// for nothing if a later group fails. A list that fails or is dropped before it returns ends
/// the producers still waiting to send.
///
/// # Errors
///
/// [`StoreError`] if a bucket file cannot be read or parsed.
async fn load_group_buckets(
    group: &MutableStoreGroup,
    path: Option<&Path>,
    group_index: usize,
    active_buckets: usize,
    authoritative: bool,
    stream: &UnboundedSender<(Hash, Hash)>,
) -> Result<(), StoreError> {
    let Some(path) = path else {
        return Ok(());
    };
    for bucket_index in 0..active_buckets {
        if stream.is_closed() {
            break;
        }
        let bucket = group.bucket(bucket_index);
        if bucket.read().await.deserialized {
            continue;
        }
        // TODO (raghav.narula) limit the number of deserialized buckets kept in memory on the client/cli
        Box::pin(async {
            bucket
                .write()
                .await
                .deserialize(path, group_index, bucket_index, false, authoritative)
                .await
        })
        .await
        .map_err(|err| {
            StoreError::internal_with_context(err, "Failed to deserialize mutable store bucket")
        })?;
    }
    Ok(())
}

/// Sends `group`'s keys of `key_type` under `partition`, or under every partition for the zero
/// one, down `stream`, bucket by bucket, until `stream` closes.
///
/// Holds the group's layout for read, which a fan-out holds for write as it moves entries between
/// buckets, and reads `bucket_count` under it. Loads no bucket: the producer loaded those of the
/// layout it read, and a fan-out loads every bucket it redistributes. Sends never wait: the stream
/// is unbounded.
async fn send_group(
    group: &MutableStoreGroup,
    key_type: KeyType,
    partition: Partition,
    stream: &UnboundedSender<(Hash, Hash)>,
) {
    if stream.is_closed() {
        return;
    }
    let _layout = group.layout.read().await;
    let active_buckets = group.bucket_count.load(atomic::Ordering::Relaxed);
    for bucket_index in 0..active_buckets {
        #[cfg(feature = "test-util")]
        if bucket_index > 0 {
            crate::test_util::pause_point(crate::test_util::PausePoint::Walking).await;
        }
        if stream.is_closed() {
            return;
        }
        let bucket = group.bucket(bucket_index).read().await;
        if bucket
            .send_keys(bucket_index, active_buckets, key_type, partition, stream)
            .is_err()
        {
            return;
        }
    }
}

#[async_trait]
impl crate::mutable_store::MutableStore for LocalMutableStore {
    async fn hold_for_command(self: Arc<Self>) -> Result<Option<StoreGuard>, StoreError> {
        // Read intent: this hold is for ordering, not for permission. The first write
        // inside the span advances the epoch then.
        self.hold_span().await
    }

    fn try_join_claim(&self) -> Option<StoreGuard> {
        self.lock.as_ref()?.try_join(Intent::Read)
    }

    /// Marks the key type in byte 2, as every key this store keeps.
    fn stored_typed_key(&self, key: Hash, key_type: KeyType) -> Hash {
        Key::make_typed(key, key_type).hash()
    }

    // Assumes that payload has been validated to match the given hash prior to
    // calling this function to store the content payload - no hash validation done
    async fn store(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<(), StoreError> {
        let _hold = self.hold(Intent::Write).await?;
        let key = Key::make_typed(key, key_type);
        let group_index = key.group_index();
        let group = &self.group[group_index];

        let (bucket_index, mut bucket) = group.bucket_for_write(&key.0).await;

        if !bucket.deserialized && self.path.is_some() {
            Box::pin(bucket.deserialize(
                self.path.clone().unwrap().as_ref(),
                group_index,
                bucket_index,
                false,
                self.authoritative,
            ))
            .await
            .map_err(|e| {
                StoreError::internal_with_context(
                    e,
                    "Failed to deserialize mutable store bucket for store",
                )
            })?;
        }

        let looked_up = bucket.lookup(partition, key.hash());
        if !bucket.set(partition, key.hash(), value, looked_up) {
            return Ok(());
        }

        // Flagged while the write lock is still held, so a flush serializing under the
        // read lock never takes this bucket's content without also taking its flag.
        self.group[group_index].dirty[bucket_index].store(true, atomic::Ordering::Relaxed);
        drop(bucket);
        self.clone().schedule_flush(group_index).await;

        Ok(())
    }

    async fn load(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        key_type: KeyType,
    ) -> Result<Hash, StoreError> {
        let _hold = self.hold(Intent::Read).await?;
        let typed_key = Key::make_typed(key, key_type);
        let group_index = typed_key.group_index();
        let group = &self.group[group_index];

        // CAS-retry: re-read bucket_count after acquiring the bucket lock to detect a fan-out that landed between the index computation and the lock acquire. If layout changed, drop and retry.
        loop {
            let n = group.bucket_count.load(atomic::Ordering::Relaxed);
            let bucket_index = crate::local::fan_out::bucket_index_for(&typed_key.hash(), n);
            let bucket_ref = group.bucket(bucket_index).clone();
            let mut bucket = bucket_ref.clone().read_owned().await;
            if group.bucket_count.load(atomic::Ordering::Relaxed) != n {
                drop(bucket);
                continue;
            }

            if !bucket.deserialized && self.path.is_some() {
                drop(bucket);
                let path = self.path.clone().unwrap();
                let authoritative = self.authoritative;
                let bucket_clone = bucket_ref.clone();
                let group_for_check = self.group[group_index].clone();
                let res = Box::pin(async move {
                    let mut bucket_write = bucket_clone.write_owned().await;
                    if group_for_check.bucket_count.load(atomic::Ordering::Relaxed) != n {
                        return Ok(false);
                    }
                    if !bucket_write.deserialized {
                        bucket_write
                            .deserialize(&path, group_index, bucket_index, false, authoritative)
                            .await
                            .map_err(|e| {
                                StoreError::internal_with_context(
                                    e,
                                    "Failed to deserialize mutable store bucket for get",
                                )
                            })?;
                    }
                    Ok::<_, StoreError>(true)
                })
                .await?;
                if !res {
                    continue;
                }
                bucket = bucket_ref.read_owned().await;
                if group.bucket_count.load(atomic::Ordering::Relaxed) != n {
                    drop(bucket);
                    continue;
                }
            }

            let (value, match_made, _) = bucket.lookup(partition, typed_key.hash());
            return if match_made && !value.is_zero() {
                Ok(value)
            } else {
                Err(StoreError::from(AddressNotFound::from(
                    Address::zero_context_hash(key),
                )))
            };
        }
    }

    async fn compare_and_swap(
        self: Arc<Self>,
        partition: Partition,
        key: Hash,
        expected: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<Hash, StoreError> {
        let _hold = self.hold(Intent::Write).await?;
        let key = Key::make_typed(key, key_type);
        let group_index = key.group_index();
        let group = &self.group[group_index];

        let (bucket_index, mut bucket) = group.bucket_for_write(&key.0).await;

        if !bucket.deserialized && self.path.is_some() {
            Box::pin(bucket.deserialize(
                self.path.clone().unwrap().as_ref(),
                group_index,
                bucket_index,
                false,
                self.authoritative,
            ))
            .await
            .map_err(|e| {
                StoreError::internal_with_context(
                    e,
                    "Failed to deserialize mutable store bucket for compare-and-swap",
                )
            })?;
        }

        let looked_up = bucket.lookup(partition, key.hash());
        let held = looked_up.0;
        if held != expected || !bucket.set(partition, key.hash(), value, looked_up) {
            return Ok(held);
        }

        // Flagged while the write lock is still held, so a flush serializing under the
        // read lock never takes this bucket's content without also taking its flag.
        self.group[group_index].dirty[bucket_index].store(true, atomic::Ordering::Relaxed);
        drop(bucket);
        self.clone().schedule_flush(group_index).await;

        Ok(held)
    }

    async fn list(
        self: Arc<Self>,
        partition: Partition,
        key_type: KeyType,
        _consistency: ReadConsistency,
    ) -> Result<KeyValueStream, StoreError> {
        let (stream, sender) = KeyValueStream::new();

        if key_type == KeyType::Untyped {
            return Ok(stream);
        }

        // A counted guard even inside a span, shared with every producer below rather than
        // dropped when this returns: the producers go on reading buckets after the stream is
        // handed back, past the span that covered this call, and the claim has to cover that
        // work. A producer stops once the stream is dropped, which releases it.
        let hold = self.claim(Intent::Read).await?.map(Arc::new);

        let mut loading = Vec::with_capacity(self.group.len());
        let (returning, returned) = tokio::sync::watch::channel(false);
        for group_index in 0..self.group.len() {
            let path = self.path.clone();
            let authoritative = self.authoritative;
            let sender = sender.clone();
            let group = self.group[group_index].clone();
            let hold = hold.clone();
            let (loaded, loaded_receiver) = tokio::sync::oneshot::channel();
            loading.push(loaded_receiver);
            let mut returned = returned.clone();
            let task = async move {
                let _hold = hold;
                let active_buckets = group.bucket_count.load(atomic::Ordering::Relaxed);
                let load = load_group_buckets(
                    &group,
                    path.as_deref().map(PathBuf::as_path),
                    group_index,
                    active_buckets,
                    authoritative,
                    &sender,
                )
                .await;
                let failed = load.is_err();
                if loaded.send(load).is_err()
                    || failed
                    || returned.wait_for(|returned| *returned).await.is_err()
                {
                    return;
                }
                #[cfg(feature = "test-util")]
                crate::test_util::pause_point(crate::test_util::PausePoint::Listing).await;
                send_group(&group, key_type, partition, &sender).await;
            };

            lore_base::lore_spawn!(task);
        }

        for loaded in loading {
            loaded.await.map_err(|err| {
                StoreError::internal_with_context(
                    err,
                    "A mutable store list producer ended before loading its buckets",
                )
            })??;
        }
        returning.send_replace(true);
        Ok(stream)
    }

    async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), StoreError> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        // Claimed to write only when a bucket is flagged, for the reason the immutable
        // store's `flush` gives: this runs after commands and on every handle close, and a
        // write claim over nothing to write would invalidate every other process's state.
        // Each group is read under its flush lock, as there, once every bucket write it had in
        // flight has landed or flagged its bucket again.
        let mut flagged = false;
        for group in &self.group {
            let _held =
                crate::local::fan_out::await_bucket_write(&group.flush_lock, &group.writes).await;
            flagged = group
                .dirty
                .iter()
                .any(|flag| flag.load(atomic::Ordering::Relaxed));
            if flagged {
                break;
            }
        }
        if !flagged {
            self.note_flushed();
            return Ok(());
        }
        let hold = self.hold(Intent::Write).await?;
        let flushed = self
            .clone()
            .flush_all(Some(path), options)
            .await
            .map_err(|e| StoreError::internal_with_context(e, "Failed to flush store to disk"));
        // The claim this flush took, if it took one, goes first, so that the flocks this
        // store kept go with it if nothing is flagged. What a failed flush could not write
        // stays flagged, and keeps the store claimed.
        drop(hold);
        self.note_flushed();
        flushed
    }
}

/// Inspect dirty buckets in `group` and, if any exceeds the per-store fan-out threshold and the
/// group is not yet at max level, atomically redistribute entries to the next ladder level.
///
/// Decision 6 protocol: take the group's layout for write, then write locks on every bucket in
/// `[0..M]` (where M is the target level), redistribute, store the new `bucket_count`, then
/// release. This is `Relaxed` on `bucket_count`
/// because the per-bucket `RwLock` releases publish the store via happens-before — readers and
/// writers using the CAS-retry pattern observe the change after their own re-load.
async fn maybe_fan_out_mutable_group(
    group: &Arc<MutableStoreGroup>,
    path: &Path,
    group_index: usize,
    authoritative: bool,
) -> Result<(), LocalMutableStoreError> {
    let n = group.bucket_count.load(atomic::Ordering::Relaxed);
    if !crate::local::fan_out::can_fan_out(n) {
        return Ok(());
    }
    // Scan dirty buckets briefly under read locks to find max entry count.
    let mut b_max = 0usize;
    for bucket_index in 0..n {
        if !group.dirty[bucket_index].load(atomic::Ordering::Relaxed) {
            continue;
        }
        let Some(bucket_ref) = group.try_bucket(bucket_index) else {
            continue;
        };
        let bucket = bucket_ref.read().await;
        b_max = b_max.max(bucket.entry.len());
    }
    if b_max <= group.fan_out_threshold {
        return Ok(());
    }
    let target = crate::local::fan_out::level_for(n, b_max, group.fan_out_threshold);
    if target <= n {
        return Ok(());
    }

    // Take write locks on ALL buckets [0..target] simultaneously. The [n..target] range is
    // uncontested since no caller computes an index ≥ n while bucket_count == n; their lock
    // releases publish fan-out's writes to subsequent readers/writers.
    let _layout = group.layout.write().await;
    let mut guards: Vec<tokio::sync::OwnedRwLockWriteGuard<MutableStoreBucket>> =
        Vec::with_capacity(target);
    for i in 0..target {
        guards.push(group.bucket(i).clone().write_owned().await);
    }

    // Force-deserialize any [0..n] bucket whose entries are still on disk only. Without this, on-disk-only buckets contribute zero entries to the redistribute and their data is lost when serialize overwrites their files with empty buckets at the new layout.
    for (bucket_index, guard) in guards.iter_mut().take(n).enumerate() {
        if !guard.deserialized {
            Box::pin(guard.deserialize(path, group_index, bucket_index, false, authoritative))
                .await?;
        }
    }

    // Drain entries from old buckets [0..n] into a temporary collection, then redistribute by
    // bucket_index_for(&key, target) into [0..target]. Each entry's destination bucket is computed
    // via the fan_out helper (high-bit selection).
    let mut entries_per_new_bucket: Vec<Vec<MutableStoreEntry>> =
        (0..target).map(|_| Vec::new()).collect();
    for guard in guards.iter_mut().take(n) {
        let old = std::mem::take(&mut guard.entry);
        for entry in old.iter() {
            let new_idx = crate::local::fan_out::bucket_index_for(&entry.key, target);
            entries_per_new_bucket[new_idx].push(*entry);
        }
        guard.sorted_index = lore_base::allocator::GrowVec::new();
    }

    // Repopulate target buckets.
    for (new_idx, entries) in entries_per_new_bucket.into_iter().enumerate() {
        let count = entries.len();
        let bucket = &mut guards[new_idx];
        bucket.entry = lore_base::allocator::GrowVec::new();
        bucket.sorted_index = lore_base::allocator::GrowVec::new();
        // Re-insert via the bucket's existing sort logic to keep sorted_index correct.
        for entry in entries {
            // Recompute insert slot using the bucket's own lookup path. partition+key.
            let (_existing, _match_made, insert_slot) = bucket.lookup(entry.partition, entry.key);
            let entry_index = bucket.entry.len();
            bucket.sorted_index.insert(insert_slot, entry_index as u32);
            bucket.entry.push(entry);
        }
        // The redistribute leaves every `[0..target]` bucket holding exactly the entries it
        // should, while the layout on disk is still the pre-fan-out one until the flush commits.
        // A lazy deserialize of any of them would therefore replace live entries with a stale
        // file, or with nothing for a slot the old layout never wrote.
        bucket.deserialized = true;
        if count > 0 {
            group.dirty[new_idx].store(true, atomic::Ordering::Relaxed);
        }
    }

    // Publish the new bucket_count BEFORE releasing locks; lock releases publish this Relaxed
    // store to subsequent acquirers via happens-before.
    group.bucket_count.store(target, atomic::Ordering::Relaxed);
    drop(guards);
    Ok(())
}

/// Create a mutable store for the given repository and .urc path
pub fn create(
    path: Option<impl AsRef<Path>>,
    settings: MutableStoreSettings,
    immutable_store: Arc<dyn ImmutableStore>,
) -> impl Future<Output = Result<Arc<LocalMutableStore>, StoreError>> {
    ReleasingOpeningClaim(create_claimed(path, settings, immutable_store))
}

/// Creates a mutable store as [`create`] does, and returns with it the claim it was opened
/// under, as [`LocalMutableStore::new_claimed`] describes.
///
/// # Errors
///
/// [`StoreError`] if the store cannot be opened.
pub async fn create_claimed(
    path: Option<impl AsRef<Path>>,
    settings: MutableStoreSettings,
    immutable_store: Arc<dyn ImmutableStore>,
) -> Result<(Arc<LocalMutableStore>, Option<StoreGuard>), StoreError> {
    let (store, opening) = LocalMutableStore::new_claimed(path, settings, immutable_store)
        .await
        .forward::<StoreError>("Failed to create data store for repository")?;

    Ok((Arc::new(store), opening))
}

/// The bodies of [`MutableStoreBucket`]'s `deserialize` and `serialize` and of the methods of this
/// module that hold and create a store, each compiled only in this crate where debug assertions are
/// on.
mod bodies {
    use super::*;

    /// The body of [`MutableStoreBucket::deserialize`].
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn deserialize(
        this: &mut MutableStoreBucket,
        path: &Path,
        group_index: usize,
        bucket_index: usize,
        _epoch_reset: bool,
        authoritative: bool,
    ) -> Result<(), LocalMutableStoreError> {
        if this.deserialized {
            return Ok(());
        }

        // Ensure only one serialization/deserialization of this bucket is happening at any given time
        let _lock = this.serialize_lock.lock().await;

        if this.deserialized {
            return Ok(());
        }

        let path = format_bucket_path(path, group_index, bucket_index);

        let (sorted_index, entry, version) =
            lore_io::top_priority(MutableStoreBucket::deserialize_files(path, authoritative))
                .await?;

        this.sorted_index = sorted_index;
        this.entry = entry;
        this.version = version;
        this.deserialized = true;

        Ok(())
    }

    /// The body of [`MutableStoreBucket::serialize`], which takes the guard out of `bucket`.
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn serialize(
        bucket: &mut Option<OwnedRwLockReadGuard<MutableStoreBucket, MutableStoreBucket>>,
        group: &Arc<MutableStoreGroup>,
        path: &Path,
        group_index: usize,
        bucket_index: usize,
        options: FlushOptions,
    ) -> Result<(), LocalMutableStoreError> {
        let Some(serialize_lock) = bucket.as_ref().map(|bucket| bucket.serialize_lock.clone())
        else {
            return Err(LocalMutableStoreError::internal(
                "mutable store bucket serialized without its guard",
            ));
        };
        // Ensure only one serialization/deserialization of this bucket is happening at any given time
        let _lock = serialize_lock.lock_owned().await;

        if group.fan_out_uncommitted() {
            return Err(LocalMutableStoreError::internal(
                "Bucket left dirty for the uncommitted fan-out of its group",
            ));
        }

        // Atomically flip dirty from true to false; if it was already false another flush
        // task has already claimed this bucket.
        if !group.dirty[bucket_index].swap(false, atomic::Ordering::Relaxed) {
            return Ok(());
        }

        lore_base::lore_trace!("Serialize mutable store group {group_index} bucket {bucket_index}");

        let path = format_bucket_path(path, group_index, bucket_index);

        let Some(bucket) = bucket.take() else {
            return Err(LocalMutableStoreError::internal(
                "mutable store bucket serialized without its guard",
            ));
        };
        MutableStoreBucket::serialize_files(bucket, group, bucket_index, path, options).await
    }

    /// The body of [`LocalMutableStore::hold`].
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn hold(
        this: &Arc<LocalMutableStore>,
        intent: Intent,
    ) -> Result<Option<Claim>, crate::immutable_store::StoreError> {
        let Some(lock) = this.lock.as_ref() else {
            return Ok(None);
        };
        if lock.covers(intent) {
            return Ok(lock.covered(intent));
        }
        this.claim(intent).await.map(|guard| guard.map(Claim::Held))
    }

    /// The body of [`LocalMutableStore::new_claimed`].
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn new_claimed(
        path: Option<&Path>,
        settings: &MutableStoreSettings,
        immutable_store: &Arc<dyn ImmutableStore>,
    ) -> Result<(LocalMutableStore, Option<StoreGuard>), LocalMutableStoreError> {
        let flush_delay_seconds = settings.flush_delay_seconds;
        let authoritative = settings.authoritative;
        let mutable_path = path.map(|path| {
            let mut path = path.to_path_buf();
            path.push("mutable");
            Arc::new(path)
        });

        let mut needs_upgrade = false;
        let mut version = MutableStoreVersion::Initial;
        let mut opening = None;
        let lock = if let Some(path) = mutable_path.as_deref() {
            if !path.exists() {
                let _ = lore_io::IoDriver::global()
                    .create_dir_all(path.as_path())
                    .await;
            }
            let reuse = settings.reuse_state_across_holds;
            let lock = match immutable_store.store_lock() {
                Some(immutable) => StoreLock::new_within(path.as_path(), reuse, &immutable),
                None => StoreLock::new(path.as_path(), reuse),
            }
            .internal("Failed to open the store's lock directory")?;

            // Claimed across the probe, the version read, the stamp and the group survey
            // below. All of them are decisions about the store's on-disk state, so another
            // process must not rewrite it between them — and the stamp is itself a write.
            // One claim for all of it, so the version and the groups describe one store.
            let mut probing = lock
                .acquire_unless_cancelled(Intent::Read)
                .await
                .forward::<LocalMutableStoreError>(
                "Failed to claim the mutable store to read its version",
            )?;
            probing.note_refreshed();

            let index_existed = std::fs::exists(path.join("index")).unwrap_or_default();

            let version_path = path.join("version");
            match lore_io::IoDriver::global()
                .read_file_bytes(&version_path)
                .await
            {
                Ok(bytes) => {
                    let stored = bytes
                        .as_ref()
                        .first_chunk::<4>()
                        .map_or_default(|value| u32::from_ne_bytes(*value));
                    match stored {
                        x if x == MutableStoreVersion::LazyFanOut as u32 => {
                            version = MutableStoreVersion::LazyFanOut;
                        }
                        x if x == MutableStoreVersion::TypedItems as u32 => {
                            version = MutableStoreVersion::TypedItems;
                        }
                        _ => {
                            lore_base::lore_debug!(
                                "Mutable store NOT at latest version: {version:?}"
                            );
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(LocalMutableStoreError::internal_with_context(
                        err,
                        "reading the mutable store's version",
                    ));
                }
            }

            if version == MutableStoreVersion::Initial {
                // A write claim, taken only on the branch that writes. It joins the flock
                // the read claim above already holds, so this costs one epoch advance and
                // no second acquisition — and an open that finds a version it recognises
                // pays neither.
                //
                // Worth claiming rather than not: a `version` file holding an
                // unrecognised value — what a newer client writes — leaves `version` at
                // `Initial`, so every older client re-stamps it and re-flags a migration
                // on every open. That is a repeated write, between live processes, over
                // a store they share.
                let _stamping = lock
                    .acquire(Intent::Write)
                    .await
                    .internal("Failed to claim the mutable store to stamp its version")?;

                // Pre-existing stores need migration (defer until remote is
                // available); brand new stores write LazyFanOut directly.
                let stored_version = if index_existed {
                    needs_upgrade = true;
                    version as u32
                } else {
                    MutableStoreVersion::LazyFanOut as u32
                };
                lore_io::IoDriver::global()
                    .write_file_bytes(
                        &version_path,
                        bytes::Bytes::copy_from_slice(&stored_version.to_ne_bytes()),
                        false,
                    )
                    .await
                    .map_err(|err| {
                        LocalMutableStoreError::internal_with_context(
                            err,
                            "Failed to upgrade mutable store",
                        )
                    })?;
            }
            opening = Some(probing);
            Some(lock)
        } else {
            None
        };

        // Read under the claim taken for the version probe, whose acquisition already
        // adopted the epoch — so the first operation does not reload what is read here.
        let group =
            LocalMutableStore::build_groups(mutable_path.as_ref(), settings, version).await?;
        if let Some(lock) = lock.as_ref() {
            for group in &group {
                crate::local::fan_out::anchor_writes(&group.writes, lock);
            }
        }
        let store = LocalMutableStore {
            path: mutable_path,
            lock,
            group,
            flush_delay_seconds,
            needs_upgrade: AtomicBool::new(needs_upgrade),
            authoritative,
            background_flushes: crate::local::background_flush::BackgroundFlushes::new(
                settings.max_parallel_background_flushes,
                &crate::local::background_flush::MUTABLE,
            ),
            version,
            settings: *settings,
        };

        Ok((store, opening.map(StoreGuard::into_span)))
    }
}
