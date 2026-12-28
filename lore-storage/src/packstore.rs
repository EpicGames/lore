// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use bytes::BytesMut;
use lore_error_set::prelude::*;
use lore_io::IoDriver;
use lore_io::IoFile;
use lore_io::OpenOptions;
use tokio::sync::Mutex;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::RwLock;
use tokio::sync::RwLockReadGuard;
use tokio::sync::RwLockWriteGuard;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::caller_buffer::CallerBuffer;
use crate::local::store_lock::LockAnchor;
use crate::local::store_lock::StoreLock;

#[error_set]
pub enum PackfileError {}

/// What stands at the path of a packstore's directory where a stat that follows symbolic links
/// finds nothing there, see [`PackStore::absent_directory`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackDirectory {
    /// Nothing, at the directory or above it, that a symbolic link may stand for, below a group
    /// directory that is there.
    Nothing,
    /// Nothing at the group directory above the directory, and no symbolic link above it that may
    /// stand for one.
    NoGroupDirectory,
    /// A symbolic link at the directory or above it, up to the directory that holds the store's
    /// group directories, or something there that is not a directory, which the directory is
    /// created through: the creation fails where the link's target is away.
    Linked,
}

#[derive(Debug)]
pub struct PackStoreRef {
    pub id: u32,
    pub offset: u32,
}

/// A packfile's id and the bytes reserved in it, as a bucket file records it, see
/// [`PackStore::unsettled_sizes`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, IntoBytes, FromBytes, Immutable)]
pub struct PackfileSize {
    pub id: u32,
    pub size: u32,
}

struct PackFile {
    id: u32,
    file: Option<IoFile>,
    /// The length of the file when the packfile was opened, or emptied.
    opened: u32,
    /// Marks writes not yet synced: set by a write once it lands, and claimed by the sync that
    /// covers it.
    dirty: AtomicBool,
    /// Set once the packfile takes no more writes and a sync covers every write to it, so that a
    /// crash cannot leave it shorter than an entry pointing into it. A packfile opened at the
    /// size limit is taken to be settled, by the sync that followed its last write, unless it was
    /// closed holding writes no sync covered, see [`PackStore::released`].
    settled: AtomicBool,
    /// Set by a failed sync. A later sync could report success without the writes the failed one
    /// dropped, so every later sync fails, see [`PackStore::sync_packfile`].
    sync_failed: AtomicBool,
    syncing: Mutex<()>,
    contents: RwLock<Contents>,
}

/// What a packfile's lock guards.
struct Contents {
    /// Bytes reserved, including the ranges of writes still in flight.
    size: usize,
    /// The bytes of a packfile held in memory, which has no file.
    memory: MemorySegments,
}

/// The bytes of a packfile held in memory, in segments that never move, so that a write copies
/// its payload once. A write fills the last segment and puts the rest in a new segment the size of
/// all the segments before it together, capped at what the packfile takes before its size limit,
/// and never smaller than the rest. The segments then reserve less than twice the bytes they hold,
/// and less than the size limit and one payload together.
#[derive(Default)]
struct MemorySegments {
    segments: Vec<MemorySegment>,
}

/// A segment of [`MemorySegments`], and the packfile offset of its first byte.
struct MemorySegment {
    start: usize,
    bytes: Vec<u8>,
}

impl MemorySegments {
    /// Append `payload` after the bytes the segments hold. A new segment opens only once every
    /// segment is full, so the segments before it reserve as many bytes as its start offset.
    fn append(&mut self, payload: &[u8]) {
        let mut rest = payload;
        let mut start = 0;
        if let Some(last) = self.segments.last_mut() {
            let (fits, beyond) =
                rest.split_at(rest.len().min(last.bytes.capacity() - last.bytes.len()));
            last.bytes.extend_from_slice(fits);
            rest = beyond;
            start = last.start + last.bytes.len();
        }
        if rest.is_empty() {
            return;
        }
        let room = usize::try_from(size_limit())
            .unwrap_or(usize::MAX)
            .saturating_sub(start);
        let mut bytes = Vec::with_capacity(start.min(room).max(rest.len()));
        bytes.extend_from_slice(rest);
        self.segments.push(MemorySegment { start, bytes });
    }

    /// The `size` bytes at `offset`, as the parts of the segments that hold them, in order, or
    /// `None` where the segments do not hold them all.
    fn get(&self, offset: usize, size: usize) -> Option<impl Iterator<Item = &[u8]>> {
        let end = offset.checked_add(size)?;
        let last = self.segments.last()?;
        if end > last.start + last.bytes.len() {
            return None;
        }
        let first = self
            .segments
            .partition_point(|segment| segment.start <= offset)
            .checked_sub(1)?;
        Some(self.segments[first..].iter().map_while(move |segment| {
            let from = offset.saturating_sub(segment.start);
            let to = end.checked_sub(segment.start)?.min(segment.bytes.len());
            (from < to).then(|| &segment.bytes[from..to])
        }))
    }
}

/// What the packfile list of a packstore holds, see [`PackStore::resume`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Holding {
    /// Packfiles, or none yet where the list is not loaded.
    #[default]
    Packfiles,
    /// Nothing: the last load found nothing at the packstore's directory, see
    /// [`PackDirectory::Nothing`], and no packfile was opened since.
    Nothing,
    /// Nothing: the last load found no group directory above the packstore's directory, see
    /// [`PackDirectory::NoGroupDirectory`], and no packfile was opened since.
    NothingWithoutGroupDirectory,
}

/// The packfiles of a packstore, and the anchor of the store directory's lock they keep alive
/// while any I/O holds them, see [`crate::local::store_lock::FilesInUse`].
#[derive(Default)]
struct Packfiles {
    files: Vec<PackFile>,
    holding: Holding,
    anchor: Option<LockAnchor>,
}

impl Packfiles {
    /// Whether the list is loaded and holds no packfile, see [`Holding::Nothing`] and
    /// [`Holding::NothingWithoutGroupDirectory`]: no directory is created until a store, a read of
    /// a packfile, an obliterate or a bucket load that finds an entry pointing into a packfile.
    fn holds_nothing(&self) -> bool {
        self.holding != Holding::Packfiles
    }

    /// Marks the list as one that may hold packfiles, see [`Holding::Packfiles`].
    fn may_hold_packfiles(&mut self) {
        self.holding = Holding::Packfiles;
    }
}

impl Deref for Packfiles {
    type Target = Vec<PackFile>;

    fn deref(&self) -> &Vec<PackFile> {
        &self.files
    }
}

impl DerefMut for Packfiles {
    fn deref_mut(&mut self) -> &mut Vec<PackFile> {
        &mut self.files
    }
}

impl PackFile {
    fn new(id: u32, file: Option<IoFile>, size: usize) -> Self {
        PackFile {
            id,
            file,
            opened: u32::try_from(size).unwrap_or(u32::MAX),
            dirty: AtomicBool::default(),
            settled: AtomicBool::new(size as u64 >= PACKSTORE_SIZE_LIMIT),
            sync_failed: AtomicBool::default(),
            syncing: Mutex::default(),
            contents: RwLock::new(Contents {
                size,
                memory: MemorySegments::default(),
            }),
        }
    }
}

async fn packfile_read(file: &IoFile, offset: usize, size: usize) -> Result<Bytes, PackfileError> {
    Ok(
        crate::fs_util::retry_transient(|| file.read_exact_at(size, offset as u64))
            .await
            .internal("Failed reading from packstore file")?,
    )
}

/// Read `len` bytes at `offset` into `dst`, scattering straight into it and allocating nothing.
async fn packfile_read_into(
    file: &IoFile,
    offset: usize,
    dst: &mut CallerBuffer,
    len: usize,
) -> Result<(), PackfileError> {
    crate::fs_util::retry_transient(|| {
        // SAFETY: `len` is within `dst`, as the one caller checks. A scattering read keeps the
        // handle it is given until the read completes, even past a dropped future, so each attempt
        // takes its own: `retry_transient` never overlaps two, and the holder of `dst` writes
        // nothing through it while one lives, as `CallerBuffer` requires.
        file.read_exact_vectored_at(unsafe { dst.prefix(len) }, offset as u64)
    })
    .await
    .internal("Failed reading from packstore file into caller buffer")?;
    Ok(())
}

/// A payload being written to a packfile, holding the packfile list read-locked while any copy of
/// it lives. The driver keeps a copy until the write completes, even when the future that issued
/// it is dropped, so that no stop, truncate or discard of the packfile overtakes the write.
#[derive(Clone)]
struct PackfileWrite(Arc<HeldWrite>);

struct HeldWrite {
    payload: Bytes,
    packfiles: OwnedRwLockReadGuard<Packfiles>,
    index: usize,
}

impl PackfileWrite {
    fn new(payload: Bytes, packfiles: OwnedRwLockReadGuard<Packfiles>, index: usize) -> Self {
        PackfileWrite(Arc::new(HeldWrite {
            payload,
            packfiles,
            index,
        }))
    }

    /// The packfile written to.
    fn packfile(&self) -> &PackFile {
        &self.0.packfiles[self.0.index]
    }

    /// Write the payload at `offset` in the packfile's file.
    async fn write_at(&self, offset: usize) -> Result<(), PackfileError> {
        #[cfg(feature = "test-util")]
        if crate::test_util::take_packfile_write_failure() {
            return Err(PackfileError::internal("Failed writing to packstore file"));
        }
        #[cfg(feature = "test-util")]
        crate::test_util::park_packfile_write(self).await;
        let Some(file) = self.packfile().file.as_ref() else {
            return Err(PackfileError::internal(
                "Packfile held in memory has no file to write",
            ));
        };
        crate::fs_util::retry_transient(|| file.write_all_at(self.clone(), offset as u64))
            .await
            .internal("Failed writing to packstore file")?;
        Ok(())
    }
}

impl AsRef<[u8]> for PackfileWrite {
    fn as_ref(&self) -> &[u8] {
        &self.0.payload
    }
}

impl lore_io::StableBuf for PackfileWrite {}

/// Maximum size of a single packfile
const PACKSTORE_SIZE_LIMIT: u64 = 3 * 1024 * 1024 * 1024;

/// The size at which a write marks its packfile full, [`PACKSTORE_SIZE_LIMIT`] unless a test set
/// it lower.
#[inline]
fn size_limit() -> u64 {
    #[cfg(feature = "test-util")]
    if let Some(limit) = crate::test_util::packfile_size_limit() {
        return limit;
    }
    PACKSTORE_SIZE_LIMIT
}

pub struct PackStore {
    path: Option<PathBuf>,
    min_count: usize,
    /// Shared with the writes in flight, see `PackfileWrite`.
    packfile: Arc<RwLock<Packfiles>>,
    /// Ids of the packfiles that take writes, ascending.
    writeable: RwLock<Vec<u32>>,
    /// Shared per-store GC counters; `resume()` feeds loaded packfile sizes into them
    /// so an over-cap store fires compaction without a startup scan. `None` for stores
    /// that don't participate in automatic GC (e.g. migration/scratch packstores).
    gc_counters: Option<Arc<crate::maintenance::GcCounters>>,
    /// What [`Self::resume`] last added to the GC counters, taken out again when the
    /// packfiles are closed so that the next `resume` does not count them twice.
    accounted: AtomicU64,
    /// The packfiles [`Self::release_files`] closed holding writes no sync covered, with the bytes
    /// reserved in them, until they are loaded again. [`Self::unsettled_sizes`] reports them while
    /// they are closed, and a load marks them dirty and not settled, so that closing a packfile
    /// loses neither the size a bucket file records for it nor the sync a later flush owes it.
    released: parking_lot::Mutex<smallvec::SmallVec<[PackfileSize; 2]>>,
    /// Whether the directory that holds the group directories of the packstore's store may be a
    /// symbolic link, as the store last found it, see [`Self::set_index_linked`]. Unset for a
    /// packstore no store surveys.
    index_linked: AtomicBool,
}

impl PackStore {
    pub fn new(
        path: Option<PathBuf>,
        min_count: usize,
        gc_counters: Option<Arc<crate::maintenance::GcCounters>>,
    ) -> Self {
        PackStore {
            path: path.map(|path| {
                let mut path = path;
                path.push("pack");
                path
            }),
            min_count,
            packfile: Arc::default(),
            writeable: RwLock::default(),
            gc_counters,
            accounted: AtomicU64::new(0),
            released: parking_lot::Mutex::default(),
            index_linked: AtomicBool::new(false),
        }
    }

    /// Record whether the directory that holds the group directories of the packstore's store may
    /// be a symbolic link, as a survey of the store found it: where it may, a group directory not
    /// found is taken for one below a symbolic link that may dangle, see
    /// [`Self::absent_directory`].
    pub(crate) fn set_index_linked(&self, index_linked: bool) {
        self.index_linked.store(index_linked, Ordering::Relaxed);
    }

    /// Drop the cached packfile set so the next [`Self::resume`] re-reads the
    /// directory.
    ///
    /// For a store that has discovered another process changed it underneath. The
    /// open files go with the vector, which is the point: they may name packfiles
    /// that have since been compacted away.
    ///
    /// Cannot fail and does no I/O, which is what lets a caller invalidate all 256
    /// groups without the possibility of stopping half way. Reloading is left to
    /// `resume()`, which every read and write path already calls, so nothing is read
    /// back until something actually wants it.
    ///
    /// The GC counters are not adjusted here: a reload resets them as a whole before any
    /// group is forgotten, so what this packstore had added is already gone.
    pub async fn forget(&self) {
        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;
        packfile.clear();
        packfile.may_hold_packfiles();
        writeable.clear();
        self.accounted.store(0, Ordering::Relaxed);
        self.released.lock().clear();
    }

    /// Closes the packfiles, so that none is held open while the store's lock is not.
    ///
    /// Both vectors are cleared, as [`Self::forget`] does, which re-arms
    /// [`Self::resume`] for the next operation; what `resume` added to the GC counters
    /// is taken out again, so the reopen is not counted on top of it. The packfiles holding
    /// writes no sync covered are kept in [`Self::released`].
    ///
    /// Called as the last guard on the store's directory goes, under the lock's state
    /// mutex, so it does not wait: packfiles an operation or its I/O still holds are left open,
    /// and the answer `false` keeps the flock until they are not.
    pub fn release_files(&self) -> bool {
        if self.path.is_none() {
            return true;
        }
        let (Ok(mut packfile), Ok(mut writeable)) =
            (self.packfile.try_write(), self.writeable.try_write())
        else {
            return false;
        };
        packfile.may_hold_packfiles();
        if packfile.is_empty() {
            return true;
        }
        self.released
            .lock()
            .extend(packfile.iter_mut().filter_map(|closed| {
                (!*closed.settled.get_mut() && *closed.dirty.get_mut()).then(|| PackfileSize {
                    id: closed.id,
                    size: u32::try_from(closed.contents.get_mut().size).unwrap_or(u32::MAX),
                })
            }));
        packfile.clear();
        writeable.clear();
        let accounted = self.accounted.swap(0, Ordering::Relaxed);
        if let Some(gc) = &self.gc_counters {
            gc.remove_loaded_size(accounted);
        }
        true
    }

    /// Registers the packfiles with the lock of the directory they are in, so that I/O on them
    /// keeps the flock, past the store's own life included, see [`crate::local::store_lock::FilesInUse`].
    pub async fn anchor(&self, lock: &StoreLock) {
        let anchor = lock.anchor(Arc::downgrade(&self.packfile) as _);
        self.packfile.write().await.anchor = Some(anchor);
    }

    /// How many packfiles are open, without opening any. Test builds only.
    #[cfg(feature = "test-util")]
    pub async fn open_packfiles(&self) -> usize {
        self.packfile.read().await.len()
    }

    /// Load the packfiles from disk unless they are loaded, and open packfiles to writes up to
    /// the minimum count. A load that fails leaves no packfile loaded, so that a later call loads
    /// them all again. A load that finds nothing at the packstore's directory, see
    /// [`PackDirectory::Nothing`] and [`PackDirectory::NoGroupDirectory`], creates nothing and opens no packfile: the packstore holds
    /// nothing until a store opens its first packfile, see [`Self::refill`], or a read of a
    /// packfile, an obliterate or a bucket load resumes it as one that holds packfiles, see
    /// [`Self::resume_holding`].
    pub async fn resume(&self) -> Result<(), PackfileError> {
        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;

        if packfile.is_empty()
            && !packfile.holds_nothing()
            && let Some(path) = self.path.as_ref()
        {
            match Self::load_packfiles(path).await? {
                Some(loaded) => self.take_loaded(&mut packfile, &mut writeable, loaded),
                None => Box::pin(self.load_absent(&mut packfile, &mut writeable)).await?,
            }
        }

        let _ = self.fill_writeable(packfile, writeable).await;
        Ok(())
    }

    /// Load the packfiles in the packstore's directory, where a stat that follows symbolic links
    /// finds nothing, into `packfile` and `writeable`, which hold none: where a symbolic link may
    /// stand for the directory, create it and load, see [`Self::create_and_load`], and where
    /// nothing does, mark the packstore as holding nothing, see [`Packfiles::holds_nothing`], and
    /// drop the packfiles [`Self::released`] holds, as a load that finds none of them does. A cold
    /// path, boxed by its caller.
    async fn load_absent(
        &self,
        packfile: &mut Packfiles,
        writeable: &mut Vec<u32>,
    ) -> Result<(), PackfileError> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        packfile.holding = match self.absent_directory(path).await? {
            PackDirectory::Nothing => Holding::Nothing,
            PackDirectory::NoGroupDirectory => Holding::NothingWithoutGroupDirectory,
            PackDirectory::Linked => return self.create_and_load(path, packfile, writeable).await,
        };
        self.released.lock().clear();
        Ok(())
    }

    /// Resume the packstore as [`Self::resume`] resumes one whose directory holds packfiles, where
    /// nothing was at its directory as well: the directory is created where nothing is at it, and
    /// packfiles are opened to writes up to the minimum count. For a read of a packfile, an
    /// obliterate and a bucket load that finds an entry pointing into a packfile, of a packstore
    /// that holds nothing. A cold path, boxed by its caller.
    async fn resume_holding(&self) -> Result<(), PackfileError> {
        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;

        if packfile.is_empty()
            && let Some(path) = self.path.as_ref()
        {
            let held_nothing = packfile.holds_nothing();
            packfile.may_hold_packfiles();
            if held_nothing {
                self.create_and_load(path, &mut packfile, &mut writeable)
                    .await?;
            } else {
                match Self::load_packfiles(path).await? {
                    Some(loaded) => self.take_loaded(&mut packfile, &mut writeable, loaded),
                    None => {
                        self.create_and_load(path, &mut packfile, &mut writeable)
                            .await?;
                    }
                }
            }
        }

        let _ = self.fill_writeable(packfile, writeable).await;
        Ok(())
    }

    /// Whether the packstore holds nothing, see [`Packfiles::holds_nothing`], read without
    /// waiting: a list not yet loaded, which may hold nothing once loaded, reads as not, and so
    /// does a list another call holds for writing, as while it loads, fills or releases it.
    pub(crate) fn may_hold_nothing(&self) -> bool {
        self.packfile
            .try_read()
            .is_ok_and(|packfile| packfile.holds_nothing())
    }

    /// Whether the packstore holds nothing because the last load found no group directory above
    /// its directory, see [`Holding::NothingWithoutGroupDirectory`], read without waiting as
    /// [`Self::may_hold_nothing`] reads. No bucket of the group that is not loaded has a file
    /// then: another process writes the store only once this one holds no lock, and a reload or
    /// a release of the store's files clears the answer, see [`Self::forget`] and
    /// [`Self::release_files`], and this process writes the bucket files only of buckets it has
    /// loaded.
    pub(crate) fn group_directory_absent(&self) -> bool {
        self.packfile
            .try_read()
            .is_ok_and(|packfile| packfile.holding == Holding::NothingWithoutGroupDirectory)
    }

    /// Resume the packstore as [`Self::resume_holding`] does where it holds nothing, see
    /// [`Packfiles::holds_nothing`], for a bucket load that finds an entry of its group pointing
    /// into a packfile once the packstore is loaded. Otherwise does nothing. A cold path, boxed by
    /// its caller, which asks only where [`Self::may_hold_nothing`].
    pub(crate) async fn resume_pointed_into(&self) -> Result<(), PackfileError> {
        if !self.packfile.read().await.holds_nothing() {
            return Ok(());
        }
        self.resume_holding().await
    }

    /// What stands at the packstore's directory `path`, where a stat that follows symbolic links
    /// finds nothing, see [`PackDirectory`]. The group directory above `path` is examined, and
    /// `path` itself only where the group directory is a directory that is not a symbolic link,
    /// which takes one call more. A group directory not found is taken for
    /// [`PackDirectory::Linked`] where the directory above it may be a symbolic link, see
    /// [`Self::set_index_linked`]. A stat that fails other than as not found is returned, so that
    /// a group directory that cannot be read is never taken for an absent one.
    async fn absent_directory(&self, path: &Path) -> Result<PackDirectory, PackfileError> {
        let Some(group) = path.parent() else {
            return Ok(PackDirectory::Linked);
        };
        match Self::group_directory_stat(group).await {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(if self.index_linked.load(Ordering::Relaxed) {
                    PackDirectory::Linked
                } else {
                    PackDirectory::NoGroupDirectory
                })
            }
            Ok(stat) if crate::fs_util::is_plain_directory(&stat) => {
                match IoDriver::global().symlink_stat(path.to_path_buf()).await {
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        Ok(PackDirectory::Nothing)
                    }
                    result => {
                        result.internal_with(|| {
                            format!("Failed to read packstore directory {}", path.display())
                        })?;
                        Ok(PackDirectory::Linked)
                    }
                }
            }
            result => {
                result.internal_with(|| {
                    format!("Failed to read group directory {}", group.display())
                })?;
                Ok(PackDirectory::Linked)
            }
        }
    }

    /// Create the packstore's directory `path`, with those missing above it.
    async fn create_directory(path: &Path) -> Result<(), PackfileError> {
        IoDriver::global()
            .create_dir_all(path)
            .await
            .internal_with(|| format!("Failed to create packstore directory {}", path.display()))?;
        Ok(())
    }

    /// Create the packstore's directory `path`, see [`Self::create_directory`], and load the
    /// packfiles in it into `packfile` and `writeable`, which hold none, see
    /// [`Self::load_packfiles`] and [`Self::take_loaded`]. Fails where nothing is at `path` once
    /// created.
    async fn create_and_load(
        &self,
        path: &Path,
        packfile: &mut Packfiles,
        writeable: &mut Vec<u32>,
    ) -> Result<(), PackfileError> {
        Self::create_directory(path).await?;
        let Some(loaded) = Self::load_packfiles(path).await? else {
            return Err(PackfileError::internal(
                "Failed to read packstore directory once created",
            ));
        };
        self.take_loaded(packfile, writeable, loaded);
        Ok(())
    }

    /// Put the packfiles [`Self::load_packfiles`] loaded into `packfile` and `writeable`, which
    /// hold none, mark those [`Self::released`] holds dirty and not settled, and add their size to
    /// the GC counters.
    fn take_loaded(
        &self,
        packfile: &mut Packfiles,
        writeable: &mut Vec<u32>,
        (loaded, loaded_writeable, loaded_size): (Vec<PackFile>, Vec<u32>, u64),
    ) {
        packfile.files = loaded;
        *writeable = loaded_writeable;
        for closed in self.released.lock().drain(..) {
            if let Some(reopened) = (closed.id as usize)
                .checked_sub(1)
                .and_then(|index| packfile.get_mut(index))
            {
                *reopened.dirty.get_mut() = true;
                *reopened.settled.get_mut() = false;
            }
        }
        lore_base::lore_trace!("{} writable packfiles", writeable.len());
        self.accounted.store(loaded_size, Ordering::Relaxed);
        if let Some(gc) = &self.gc_counters {
            gc.add_loaded_size(loaded_size);
        }
    }

    /// The packfiles in the directory `path`, the packfile with id `n` at index `n - 1` up to the
    /// highest id found, with the ascending ids of those under the size limit and their total size
    /// in bytes, or `None` where a stat that follows symbolic links finds nothing at `path`. A
    /// packfile missing below the highest id is created empty.
    async fn load_packfiles(
        path: &Path,
    ) -> Result<Option<(Vec<PackFile>, Vec<u32>, u64)>, PackfileError> {
        let exists = crate::fs_util::exists(path)
            .await
            .internal_with(|| format!("Failed to read packstore directory {}", path.display()))?;
        if !exists {
            return Ok(None);
        }
        let paths = std::fs::read_dir(path)
            .internal_with(|| format!("Failed to read packstore directory {}", path.display()))?;
        // A packfile that cannot be listed or read fails the load, which a later one retries: left
        // out, the highest would be taken for one never written, and every payload in it for lost.
        let mut packfile_count = 0;
        for entry in paths {
            let entry = entry.internal_with(|| {
                format!("Failed to read packstore directory {}", path.display())
            })?;
            let file_name = entry.file_name();
            let Some(file_id) = file_name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            let file_path = entry.path();
            let file_meta = Self::packfile_metadata(&file_path)
                .await
                .internal_with(|| {
                    format!("Failed reading packstore file {}", file_path.display())
                })?;
            if !file_meta.is_file() {
                continue;
            }
            packfile_count = packfile_count.max(file_id);
        }

        let mut packfiles = Vec::with_capacity(packfile_count as usize);
        let mut writeable = vec![];
        let mut loaded_size = 0;
        for file_id in 1..=packfile_count {
            let mut file = Self::open_packfile(path, file_id).await?;
            let size = file.contents.get_mut().size;
            lore_base::lore_trace!("Resuming packfile {file_id}");
            loaded_size += size as u64;
            if (size as u64) < PACKSTORE_SIZE_LIMIT {
                writeable.push(file_id);
            }
            packfiles.push(file);
        }
        Ok(Some((packfiles, writeable, loaded_size)))
    }

    /// What a stat that doesn't follow symbolic links finds at the group directory `group`.
    async fn group_directory_stat(group: &Path) -> std::io::Result<lore_io::Stat> {
        #[cfg(feature = "test-util")]
        if crate::test_util::take_group_directory_stat_failure() {
            return Err(std::io::Error::other(
                "group directory stat failed as asked",
            ));
        }
        IoDriver::global().symlink_stat(group.to_path_buf()).await
    }

    /// The metadata of the packfile at `path`.
    async fn packfile_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
        #[cfg(feature = "test-util")]
        if crate::test_util::take_packfile_stat_failure() {
            return Err(std::io::Error::other("packfile stat failed as asked"));
        }
        IoDriver::global().metadata(path).await
    }

    /// Open packfile `id` in `path` with its size, creating it empty when there is no file. An
    /// existing file is opened as it is, never truncated, since an entry may point into it. A
    /// packfile is the store's own, and is open only while this process holds the store's flock:
    /// on Windows nothing outside this process may write it while it is open, where the driver
    /// shares the files it opens by default. An open that fails transiently, as on Windows while
    /// another handle such as a virus scanner's holds the file without sharing writes, is logged and
    /// tried again at once, then with the backoff and limit of [`crate::fs_util::retry_transient`].
    /// The retry is a cold path and is boxed, so that an open that succeeds at once allocates
    /// nothing for it. Not an `async fn`, which would hold `path` beside the packfile's own path.
    #[allow(clippy::manual_async_fn)]
    fn open_packfile(
        path: &Path,
        id: u32,
    ) -> impl Future<Output = Result<PackFile, PackfileError>> + use<> {
        let file_path = path.join(id.to_string());
        async move {
            let file_options = OpenOptions::new().read(true).write(true).create(true);
            #[cfg(target_family = "windows")]
            let file_options =
                file_options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
            let mut opened = Self::open_packfile_once(&file_path, &file_options).await;
            if let Err(err) = &opened
                && crate::fs_util::is_transient(err)
            {
                lore_base::lore_warn!(
                    "Opening packstore file {} failed transiently, trying again: {err}",
                    file_path.display()
                );
                #[cfg(feature = "test-util")]
                crate::test_util::packfile_open_failed_transiently();
                opened = Box::pin(crate::fs_util::retry_transient(|| {
                    Self::open_packfile_once(&file_path, &file_options)
                }))
                .await;
            }
            let file = opened.internal_with(|| {
                format!("Failed opening packstore file {}", file_path.display())
            })?;
            let size = file
                .metadata()
                .await
                .internal_with(|| {
                    format!("Failed reading packstore file size {}", file_path.display())
                })?
                .len();
            Ok(PackFile::new(id, Some(file), size as usize))
        }
    }

    /// One attempt at opening the packfile at `path` with `options`, which fails in test builds
    /// as [`crate::test_util::fail_packfile_opens_transiently`] and
    /// [`crate::test_util::fail_packfile_opens`] ask. Not an `async fn`, so that the attempt is the
    /// driver's open future alone outside test builds.
    fn open_packfile_once<'a>(
        path: &'a Path,
        options: &'a OpenOptions,
    ) -> impl Future<Output = std::io::Result<IoFile>> + 'a {
        #[cfg(feature = "test-util")]
        {
            let failure = if crate::test_util::take_transient_packfile_open_failure() {
                Some(std::io::Error::from(std::io::ErrorKind::Interrupted))
            } else if crate::test_util::take_packfile_open_failure() {
                Some(std::io::Error::other("packfile open failed as asked"))
            } else {
                None
            };
            match failure {
                Some(err) => futures::future::Either::Left(std::future::ready(Err(err))),
                None => futures::future::Either::Right(IoDriver::global().open(path, options)),
            }
        }
        #[cfg(not(feature = "test-util"))]
        IoDriver::global().open(path, options)
    }

    /// Take packfile `id` off the writeable list, as when it is full or a sync of it failed, which
    /// more than one caller may do, and open packfiles to keep the minimum count taking writes.
    /// The caller that takes it off settles it, see [`PackStore::settle`].
    async fn mark_full(&self, id: u32) {
        let packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;
        let taken_off = writeable
            .iter()
            .position(|writeable_id| *writeable_id == id)
            .map(|position| writeable.remove(position))
            .is_some();

        let _ = self.fill_writeable(packfile, writeable).await;
        if taken_off {
            self.settle(id);
        }
    }

    /// Sync packfile `id`, taken off the writeable list, in a task of its own, and mark it settled
    /// once the sync succeeds, see [`PackFile::settled`]. Taking it off waited for every write to
    /// it in flight, so the sync covers them all. The task holds the packfile list, so that no
    /// truncate empties the packfile before it is marked.
    fn settle(&self, id: u32) {
        let packfiles = self.packfile.clone();
        lore_base::runtime::outside_call(|| {
            lore_base::lore_spawn_guarded!(async move {
                let packfiles = packfiles.read_owned().await;
                if let Some(packfile) = packfiles.get(id as usize - 1)
                    && Self::sync_packfile(packfile).await.is_ok()
                {
                    packfile.settled.store(true, Ordering::Release);
                }
            });
        });
    }

    /// Open packfiles after the last until the minimum count take writes. A file already at the
    /// path of a new packfile is kept and appended to, see [`PackStore::open_packfile`]. A
    /// packstore that holds nothing opens none, see [`Packfiles::holds_nothing`]: its first store
    /// opens its first packfile, see [`PackStore::refill`].
    async fn fill_writeable<'a>(
        &'a self,
        mut packfile: RwLockWriteGuard<'a, Packfiles>,
        mut writeable: RwLockWriteGuard<'a, Vec<u32>>,
    ) -> Result<(), PackfileError> {
        if packfile.holds_nothing() {
            return Ok(());
        }
        while writeable.len() < self.min_count {
            let id = (packfile.len() + 1) as u32;
            lore_base::lore_trace!("Create additional packfile {id}");
            let mut file = match self.path.as_ref() {
                Some(path) => Self::open_packfile(path, id).await?,
                None => PackFile::new(id, None, 0),
            };
            let takes_writes = (file.contents.get_mut().size as u64) < PACKSTORE_SIZE_LIMIT;
            packfile.push(file);
            if takes_writes {
                writeable.push(id);
            }
        }

        Ok(())
    }

    /// The packfile list, loaded from disk first if it is not yet.
    async fn loaded_packfiles(&self) -> Result<RwLockReadGuard<'_, Packfiles>, PackfileError> {
        let packfiles = self.packfile.read().await;
        if !packfiles.is_empty() || packfiles.holds_nothing() {
            return Ok(packfiles);
        }
        drop(packfiles);
        self.resume().await?;
        Ok(self.packfile.read().await)
    }

    /// As [`PackStore::loaded_packfiles`], with a guard that owns its hold on the list.
    async fn loaded_packfiles_owned(
        &self,
    ) -> Result<OwnedRwLockReadGuard<Packfiles>, PackfileError> {
        let packfiles = self.packfile.clone().read_owned().await;
        if !packfiles.is_empty() || packfiles.holds_nothing() {
            return Ok(packfiles);
        }
        drop(packfiles);
        self.resume().await?;
        Ok(self.packfile.clone().read_owned().await)
    }

    /// The packfile list, for a read of a packfile or an obliterate: loaded from disk first if it
    /// is not yet, see [`Self::resume`], and resumed as one that holds packfiles where it holds
    /// nothing, see [`Self::resume_holding`], so that the call finds the packfiles as a packstore
    /// whose directory holds packfiles has them.
    async fn named_packfiles(&self) -> Result<RwLockReadGuard<'_, Packfiles>, PackfileError> {
        let mut packfiles = self.packfile.read().await;
        if packfiles.is_empty() && !packfiles.holds_nothing() {
            drop(packfiles);
            self.resume().await?;
            packfiles = self.packfile.read().await;
        }
        if packfiles.holds_nothing() {
            drop(packfiles);
            Box::pin(self.resume_holding()).await?;
            packfiles = self.packfile.read().await;
        }
        Ok(packfiles)
    }

    /// As [`PackStore::named_packfiles`], with a guard that owns its hold on the list.
    async fn named_packfiles_owned(
        &self,
    ) -> Result<OwnedRwLockReadGuard<Packfiles>, PackfileError> {
        let mut packfiles = self.packfile.clone().read_owned().await;
        if packfiles.is_empty() && !packfiles.holds_nothing() {
            drop(packfiles);
            self.resume().await?;
            packfiles = self.packfile.clone().read_owned().await;
        }
        if packfiles.holds_nothing() {
            drop(packfiles);
            Box::pin(self.resume_holding()).await?;
            packfiles = self.packfile.clone().read_owned().await;
        }
        Ok(packfiles)
    }

    /// The bytes reserved in every packfile, including the ranges of writes still in flight, the
    /// packfile with id `n` at index `n - 1`.
    pub async fn sizes(&self) -> Result<Vec<usize>, PackfileError> {
        if self.path.is_none() {
            return Err(PackfileError::internal(
                "Packfile sizes need a packstore on disk",
            ));
        }

        let packfiles = self.loaded_packfiles().await?;
        let mut sizes = Vec::with_capacity(packfiles.len());
        for packfile in packfiles.iter() {
            sizes.push(packfile.contents.read().await.size);
        }
        Ok(sizes)
    }

    /// Write the bytes reserved in each packfile not settled, see [`PackFile::settled`], to the
    /// start of `sizes`, and return how many, or `None` when `sizes` cannot hold them. Every entry
    /// added before this call points below the size written for its packfile, or into a settled
    /// packfile, which a crash cannot leave shorter than the entry. Packfiles not yet loaded are
    /// left out, and not loaded: no write in this process went to them, since a write loads them
    /// first, and no entry that points into them was loaded from a file recording sizes, since
    /// loading one compares the sizes with them, see [`PackStore::short_of`]. Packfiles closed
    /// holding writes no sync covered are written with the sizes they were closed at, see
    /// [`PackStore::released`].
    pub async fn unsettled_sizes(&self, sizes: &mut [PackfileSize]) -> Option<usize> {
        let packfiles = self.packfile.read().await;
        if packfiles.is_empty() {
            let released = self.released.lock();
            sizes.get_mut(..released.len())?.copy_from_slice(&released);
            return Some(released.len());
        }
        let mut count = 0;
        for packfile in packfiles
            .iter()
            .filter(|packfile| !packfile.settled.load(Ordering::Acquire))
        {
            let recorded = sizes.get_mut(count)?;
            let size = packfile.contents.read().await.size;
            *recorded = PackfileSize {
                id: packfile.id,
                size: u32::try_from(size).unwrap_or(u32::MAX),
            };
            count += 1;
        }
        Some(count)
    }

    /// Whether the packfile of one of `sizes` was shorter when opened than recorded, a missing
    /// packfile taken to be empty, as when a crash lost the end of a packfile that a bucket file
    /// recording `sizes` points into, see [`PackFile::opened`].
    pub async fn short_of(
        &self,
        sizes: impl IntoIterator<Item = PackfileSize>,
    ) -> Result<bool, PackfileError> {
        let packfiles = self.loaded_packfiles().await?;
        Ok(sizes.into_iter().any(|recorded| {
            let opened = (recorded.id as usize)
                .checked_sub(1)
                .and_then(|index| packfiles.get(index))
                .map_or(0, |packfile| packfile.opened);
            opened < recorded.size
        }))
    }

    /// The length of each packfile's file when it was opened, see [`PackFile::opened`], the
    /// packfile with id `n` at index `n - 1`.
    pub async fn opened_lengths(&self) -> Result<Vec<u32>, PackfileError> {
        let packfiles = self.loaded_packfiles().await?;
        Ok(packfiles.iter().map(|packfile| packfile.opened).collect())
    }

    /// Stop writes to the packfiles `ids` and return their sizes in bytes, in the same order,
    /// opening packfiles to keep the minimum count taking writes. An invalid id stops none.
    pub async fn stop_writes(&self, ids: &[u32]) -> Result<Vec<usize>, PackfileError> {
        if self.path.is_none() {
            return Err(PackfileError::internal(
                "Stopping writes needs a packstore on disk",
            ));
        }
        drop(self.loaded_packfiles().await?);

        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;
        let mut sizes = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(stopped) = (*id as usize)
                .checked_sub(1)
                .and_then(|index| packfile.get_mut(index))
            else {
                return Err(PackfileError::internal("Invalid packfile"));
            };
            sizes.push(stopped.contents.get_mut().size);
        }
        writeable.retain(|id| !ids.contains(id));
        let _ = self.fill_writeable(packfile, writeable).await;
        Ok(sizes)
    }

    /// Truncate packfile `id`, which nothing may reference, to zero bytes and let it take writes
    /// again, after discarding the empty packfiles at the end, see
    /// [`PackStore::discard_empty_tail`]. A packfile that is itself discarded is removed once
    /// truncated. A failed truncate or sync is reported and leaves the packfile out of writes, see
    /// [`PackStore::empty_packfile`]. `completion` is dropped once the truncate has landed, whether
    /// or not the call is still awaited, see [`lore_io::IoFile::set_len`]: a store passes a share
    /// of the group's writes in flight, which keeps the flock and the group's next flush waiting
    /// for a truncate left in flight.
    pub async fn truncate<C: Send + 'static>(
        &self,
        id: u32,
        completion: C,
    ) -> Result<(), PackfileError> {
        if self.path.is_none() {
            return Err(PackfileError::internal(
                "Truncating a packfile needs a packstore on disk",
            ));
        }

        if id == 0 {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;

        if writeable.contains(&id) {
            lore_base::lore_warn!("Tried truncating a writeable packfile {id}");
            return Err(PackfileError::internal(
                "Cannot truncate a writeable packfile",
            ));
        }

        let index = (id - 1) as usize;
        if index >= packfile.len() {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        Self::empty_packfile(&mut packfile[index], completion).await?;
        self.discard_empty_tail(&mut packfile, &mut writeable).await;
        if index < packfile.len() {
            lore_base::lore_debug!("Truncated compacted packfile {id} to zero");
            if let Err(position) = writeable.binary_search(&id) {
                writeable.insert(position, id);
            }
        }
        let _ = self.fill_writeable(packfile, writeable).await;

        Ok(())
    }

    /// Truncate `packfile`'s file to zero bytes and sync it, then record the packfile empty and not
    /// settled. A failed truncate leaves the packfile as it was. A failed sync after it records the
    /// packfile empty, as its file now is, and is reported, and fails later syncs of it, see
    /// [`PackFile::sync_failed`].
    async fn empty_packfile<C: Send + 'static>(
        packfile: &mut PackFile,
        completion: C,
    ) -> Result<(), PackfileError> {
        let synced = match packfile.file.as_ref() {
            Some(file) => {
                #[cfg(feature = "test-util")]
                let completion = crate::test_util::park_store_write(completion).await;
                file.set_len(0, completion)
                    .await
                    .internal("Failed truncating packstore file")?;
                file.sync_all().await
            }
            None => Ok(()),
        };
        packfile.opened = 0;
        *packfile.settled.get_mut() = false;
        *packfile.sync_failed.get_mut() = synced.is_err();
        packfile.dirty.store(false, Ordering::Release);
        let contents = packfile.contents.get_mut();
        contents.memory = MemorySegments::default();
        contents.size = 0;
        synced.internal("Failed syncing truncated packstore file")?;
        Ok(())
    }

    /// Discard the empty packfiles at the end, beyond the minimum count, whether they take writes
    /// or are stopped, and remove their files, so that emptied packfiles do not accumulate.
    async fn discard_empty_tail(&self, packfile: &mut Vec<PackFile>, writeable: &mut Vec<u32>) {
        while packfile.len() > self.min_count
            && packfile
                .last_mut()
                .is_some_and(|last| last.contents.get_mut().size == 0)
        {
            let last_id = packfile.len() as u32;
            writeable.retain(|writeable_id| *writeable_id != last_id);
            drop(packfile.pop());

            if let Some(path) = self.path.as_ref() {
                let file_path = path.join(last_id.to_string());
                lore_base::lore_debug!(
                    "Discard compacted and truncated packfile {}",
                    file_path.display()
                );
                let _ = IoDriver::global().remove_file(file_path.as_path()).await;
            }
        }
    }

    /// Let those of the packfiles `ids` under the size limit, whose syncs have not failed, take
    /// writes again after [`PackStore::stop_writes`], then discard the empty packfiles at the end,
    /// see [`PackStore::discard_empty_tail`]. A packstore not loaded is left alone.
    pub async fn restart_writes(&self, ids: &[u32]) {
        let mut packfile = self.packfile.write().await;
        let mut writeable = self.writeable.write().await;
        if packfile.is_empty() {
            return;
        }
        for id in ids {
            let Some(restarted) = (*id as usize)
                .checked_sub(1)
                .and_then(|index| packfile.get_mut(index))
            else {
                continue;
            };
            if restarted.contents.get_mut().size >= PACKSTORE_SIZE_LIMIT as usize
                || *restarted.sync_failed.get_mut()
            {
                continue;
            }
            if let Err(position) = writeable.binary_search(id) {
                writeable.insert(position, *id);
            }
        }
        self.discard_empty_tail(&mut packfile, &mut writeable).await;
        let _ = self.fill_writeable(packfile, writeable).await;
    }

    pub async fn load(&self, id: u32, offset: u32, size: u32) -> Result<Bytes, PackfileError> {
        if size == 0 {
            return Ok(Bytes::default());
        }
        if id == 0 {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let index = (id - 1) as usize;
        let size = size as usize;
        let offset = offset as usize;

        let packfiles = self.named_packfiles().await?;

        if index >= packfiles.len() {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let packfile = &packfiles[index];
        if packfile.id != id {
            return Err(PackfileError::internal("Packfile ID mismatch index"));
        }

        if let Some(file) = packfile.file.as_ref() {
            return packfile_read(file, offset, size).await;
        }

        let contents = packfile.contents.read().await;
        let Some(parts) = contents.memory.get(offset, size) else {
            return Err(PackfileError::internal(
                "Failed reading from packstore buffer, boundary violation",
            ));
        };

        let mut bytes = Vec::with_capacity(size);
        parts.for_each(|part| bytes.extend_from_slice(part));
        Ok(Bytes::from(bytes))
    }

    /// As [`load`](Self::load), reading into `dst` instead of allocating a buffer.
    pub async fn load_into(
        &self,
        id: u32,
        offset: u32,
        size: u32,
        dst: &mut CallerBuffer,
    ) -> Result<(), PackfileError> {
        if size == 0 {
            return Ok(());
        }
        if id == 0 {
            return Err(PackfileError::internal("Invalid packfile"));
        }
        if size as usize > dst.len() {
            return Err(PackfileError::internal(
                "Destination buffer is smaller than the payload to read",
            ));
        }

        let index = (id - 1) as usize;
        let size = size as usize;
        let offset = offset as usize;

        let packfiles = self.named_packfiles().await?;

        if index >= packfiles.len() {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let packfile = &packfiles[index];
        if packfile.id != id {
            return Err(PackfileError::internal("Packfile ID mismatch index"));
        }

        if let Some(file) = packfile.file.as_ref() {
            return packfile_read_into(file, offset, dst, size).await;
        }

        let contents = packfile.contents.read().await;
        let Some(parts) = contents.memory.get(offset, size) else {
            return Err(PackfileError::internal(
                "Failed reading from packstore buffer, boundary violation",
            ));
        };
        let Some(mut target) = dst.as_mut_slice().get_mut(..size) else {
            return Err(PackfileError::internal(
                "Destination buffer is smaller than the payload to read",
            ));
        };

        // An in-memory packstore holds the bytes already, so this copy is unavoidable.
        for part in parts {
            let (copied, remaining) = std::mem::take(&mut target).split_at_mut(part.len());
            copied.copy_from_slice(part);
            target = remaining;
        }
        Ok(())
    }

    /// Append `payload` to a packfile taking writes, and return where it landed.
    ///
    /// The range is reserved under the packfile's lock and written once the lock is released, so
    /// that loads from the packfile and other writes to it go on during the write. The packfile
    /// list stays read-locked until the write lands, even when the future is dropped mid-write,
    /// see `PackfileWrite`, which keeps every stop, truncate and discard of the packfile out of a
    /// range still being written. The packfile is marked dirty only once the write lands, so that
    /// a sync claiming the mark meanwhile leaves it for the sync that covers the write. A packfile
    /// at the size limit takes no reservation, so that no write starts at or past the limit, where
    /// an offset no longer fits an entry's 32 bits; one held in memory as well. A failed write gives
    /// its range back unless another was reserved after it, which leaves a hole no entry points
    /// into. Where no packfile takes writes, as in a packstore that holds nothing, see
    /// [`Packfiles::holds_nothing`], or once opening the next packfile failed, as with no
    /// descriptor left, the store opens one, see [`Self::refill`], and fails with the reason where
    /// that fails.
    pub async fn store(&self, payload: Bytes) -> Result<PackStoreRef, PackfileError> {
        let size = payload.len();
        if size == 0 {
            return Err(PackfileError::internal(
                "Failed to store invalid zero sized buffer",
            ));
        }

        loop {
            let packfiles = self.loaded_packfiles_owned().await?;
            let Some((index, mut contents)) = self
                .packfile_to_write(&packfiles, size + payload.as_ptr() as usize)
                .await
            else {
                drop(packfiles);
                Box::pin(self.refill()).await?;
                continue;
            };
            let packfile = &packfiles[index];
            let id = packfile.id;

            let reserved = u32::try_from(contents.size)
                .ok()
                .filter(|offset| u64::from(*offset) < size_limit());
            let Some(offset) = reserved else {
                drop(contents);
                drop(packfiles);
                self.mark_full(id).await;
                continue;
            };
            contents.size += size;
            let full = contents.size as u64 >= size_limit();

            if packfile.file.is_none() {
                contents.memory.append(&payload);
                packfile.dirty.store(true, Ordering::Release);
                drop(contents);
                drop(packfiles);
                if full {
                    self.mark_full(id).await;
                }
                return Ok(PackStoreRef { id, offset });
            }
            drop(contents);

            let write = PackfileWrite::new(payload, packfiles, index);
            #[cfg(feature = "test-util")]
            crate::test_util::pause_point(crate::test_util::PausePoint::Reserved).await;

            if let Err(err) = write.write_at(offset as usize).await {
                let mut contents = write.packfile().contents.write().await;
                if contents.size == offset as usize + size {
                    contents.size = offset as usize;
                }
                return Err(err);
            }
            write.packfile().dirty.store(true, Ordering::Release);
            drop(write);

            if full {
                self.mark_full(id).await;
            }
            return Ok(PackStoreRef { id, offset });
        }
    }

    /// The index of the lowest-numbered writeable packfile whose lock is free, with the lock, so
    /// that writes fill low packfiles first and high packfiles empty and can be discarded. When
    /// every one is locked, the one `spread` picks, so that waiting writes spread over them. None
    /// when no packfile takes writes. Writeable ids name packfiles in `packfiles`: an id leaves the
    /// packfile list only after leaving the writeable list, under both locks.
    async fn packfile_to_write<'a>(
        &self,
        packfiles: &'a [PackFile],
        spread: usize,
    ) -> Option<(usize, RwLockWriteGuard<'a, Contents>)> {
        let writeable = self.writeable.read().await;
        if writeable.is_empty() {
            return None;
        }
        for id in writeable.iter() {
            let index = (*id - 1) as usize;
            if let Ok(contents) = packfiles[index].contents.try_write() {
                return Some((index, contents));
            }
        }
        let index = (writeable[spread % writeable.len()] - 1) as usize;
        drop(writeable);
        Some((index, packfiles[index].contents.write().await))
    }

    /// Open packfiles until the minimum count take writes: the first of a packstore that holds
    /// nothing, see [`Packfiles::holds_nothing`], once its directory is created, or another where
    /// opening one failed and left fewer. Where the first packfile cannot be opened, the packstore
    /// is left holding no packfile and not marked, so that the next call loads it from its
    /// directory again.
    async fn refill(&self) -> Result<(), PackfileError> {
        let mut packfile = self.packfile.write().await;
        let writeable = self.writeable.write().await;
        if packfile.holds_nothing()
            && let Some(path) = self.path.as_ref()
        {
            Self::create_directory(path).await?;
            packfile.may_hold_packfiles();
        }
        self.fill_writeable(packfile, writeable).await
    }

    /// Overwrite `size` bytes at `offset` in packfile `id` with zeros, then sync the packfile. A
    /// failed sync is not reported, and takes the packfile off the writeable list, see
    /// [`PackStore::sync_packfile`], in a call boxed as it runs only after a failure. A packfile
    /// held in memory is left as it is.
    pub async fn obliterate(&self, id: u32, offset: u32, size: u32) -> Result<(), PackfileError> {
        let packfiles = self.named_packfiles_owned().await?;

        if id == 0 || id as usize > packfiles.len() {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let index = (id - 1) as usize;
        let packfile = &packfiles[index];
        if packfile.id != id {
            return Err(PackfileError::internal("Packfile ID mismatch index"));
        }
        if packfile.file.is_none() {
            return Ok(());
        }

        let write = PackfileWrite::new(BytesMut::zeroed(size as usize).freeze(), packfiles, index);
        write.write_at(offset as usize).await?;
        write.packfile().dirty.store(true, Ordering::Release);
        if Self::sync_packfile(write.packfile()).await.is_err() {
            drop(write);
            Box::pin(self.mark_full(id)).await;
        }

        Ok(())
    }

    /// With `sync_data`, sync packfile `id` when it holds writes not yet synced, see
    /// [`PackStore::sync_packfile`]. A failed sync takes the packfile off the writeable list, see
    /// [`PackStore::stop_writes_after_failed_sync`].
    pub async fn flush(&self, id: u32, sync_data: bool) -> Result<(), PackfileError> {
        let packfiles = self.packfile.read().await;

        if id == 0 || id as usize > packfiles.len() {
            return Err(PackfileError::internal("Invalid packfile"));
        }

        let packfile = &packfiles[(id - 1) as usize];
        if packfile.id != id {
            return Err(PackfileError::internal("Packfile ID mismatch index"));
        }
        if !sync_data {
            return Ok(());
        }
        let Err(err) = Self::sync_packfile(packfile).await else {
            return Ok(());
        };
        drop(packfiles);
        Err(Box::pin(self.stop_writes_after_failed_sync([id], err)).await)
    }

    /// With `sync_data`, sync every packfile holding writes not yet synced, see
    /// [`PackStore::sync_packfile`], loading those closed holding them first, see
    /// [`PackStore::released`], in a call boxed as it runs only after a release. Returns the first
    /// error. A failed sync takes its packfile off the writeable list, see
    /// [`PackStore::stop_writes_after_failed_sync`].
    pub async fn flush_all(&self, sync_data: bool) -> Result<(), PackfileError> {
        if !sync_data {
            return Ok(());
        }
        #[cfg(feature = "test-util")]
        crate::test_util::pause_point(crate::test_util::PausePoint::Syncing).await;
        if !self.released.lock().is_empty() {
            Box::pin(self.resume()).await?;
        }
        let packfiles = self.packfile.read().await;
        let synced = futures::future::join_all(packfiles.iter().map(Self::sync_packfile)).await;
        let failed: Vec<u32> = packfiles
            .iter()
            .zip(&synced)
            .filter(|(_, synced)| synced.is_err())
            .map(|(packfile, _)| packfile.id)
            .collect();
        drop(packfiles);
        let Err(err) = synced.into_iter().collect::<Result<(), _>>() else {
            return Ok(());
        };
        Err(Box::pin(self.stop_writes_after_failed_sync(failed, err)).await)
    }

    /// Take the packfiles `ids`, whose sync failed with `err`, off the writeable list, and return
    /// `err`. Its callers box it, as it runs only after a failure, and pass `ids` and `err` in so
    /// that they hold nothing across it.
    async fn stop_writes_after_failed_sync(
        &self,
        ids: impl IntoIterator<Item = u32>,
        err: PackfileError,
    ) -> PackfileError {
        for id in ids {
            self.mark_full(id).await;
        }
        err
    }

    /// Sync `packfile` when it holds writes not yet synced. A sync of it already running is
    /// waited for, so that a flush finding it clean returns only once the writes before it are
    /// synced. A write sets the mark once it lands, so a claim sees every write that landed before
    /// it, and a write landing after it sets the mark again for the next sync. A failed sync
    /// leaves the packfile dirty and fails every later sync of it, see [`PackFile::sync_failed`],
    /// and the caller takes the packfile off the writeable list.
    async fn sync_packfile(packfile: &PackFile) -> Result<(), PackfileError> {
        let _syncing = packfile.syncing.lock().await;
        if packfile.sync_failed.load(Ordering::Relaxed) {
            return Err(PackfileError::internal(
                "Packstore file failed an earlier sync",
            ));
        }
        if !packfile.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let Some(file) = packfile.file.as_ref() else {
            return Ok(());
        };
        let synced = file.sync_data().await;
        #[cfg(feature = "test-util")]
        let synced = synced.and_then(|()| crate::test_util::packfile_sync_result());
        if synced.is_err() {
            packfile.dirty.store(true, Ordering::Relaxed);
            packfile.sync_failed.store(true, Ordering::Relaxed);
        }
        synced.internal("Failed syncing packstore file")?;
        Ok(())
    }

    pub async fn total_size(&self) -> Result<usize, PackfileError> {
        let mut size = 0;
        let packfiles = self.loaded_packfiles().await?;
        for packfile in packfiles.iter() {
            size += packfile.contents.read().await.size;
        }
        Ok(size)
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use std::sync::atomic::Ordering;

    use super::PackStore;

    impl PackStore {
        /// Whether packfile `id` holds a write that no sync has claimed, open or closed, see
        /// `PackStore::released`.
        pub async fn is_dirty(&self, id: u32) -> bool {
            match self.packfile.read().await.get((id - 1) as usize) {
                Some(packfile) => packfile.dirty.load(Ordering::Acquire),
                None => self.released.lock().iter().any(|closed| closed.id == id),
            }
        }

        /// Whether packfile `id` is settled, see `PackFile::settled`.
        pub async fn is_settled(&self, id: u32) -> bool {
            self.packfile.read().await[(id - 1) as usize]
                .settled
                .load(Ordering::Acquire)
        }

        /// The ids of the packfiles that take writes, ascending.
        pub async fn writeable_ids(&self) -> Vec<u32> {
            self.writeable.read().await.clone()
        }

        /// Whether a change to the packfile list, such as marking a packfile full, holds the list
        /// or waits for it.
        pub fn list_change_pending(&self) -> bool {
            self.packfile.try_read().is_err()
        }

        /// The bytes the packfiles held in memory hold, and the bytes their segments reserve.
        pub async fn memory_held_and_reserved(&self) -> (usize, usize) {
            let mut held = 0;
            let mut reserved = 0;
            for packfile in self.packfile.read().await.iter() {
                for segment in &packfile.contents.read().await.memory.segments {
                    held += segment.bytes.len();
                    reserved += segment.bytes.capacity();
                }
            }
            (held, reserved)
        }
    }
}
