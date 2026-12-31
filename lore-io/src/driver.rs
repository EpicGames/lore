// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Driver construction and backend dispatch.
//!
//! The backend surface is the set of operations [`DriverInner`]'s match arms call: `open`,
//! `read_at`, `read_exact_at`, `read_vectored_at`, `write_at`, `write_all_at`,
//! `write_vectored_at`, `open_read_head`, `read_file_bytes`, `write_file_bytes`, `sync`,
//! `metadata`, `stat`, `symlink_stat`, `file_metadata`, `holds_name_exactly`, `rename`, `copy`,
//! `remove_file`, `read_dir`, `read_dir_names`, `create_dir_all`, `set_permissions`,
//! `make_owner_writable`, `remove_dir` and `remove_dir_all`. A backend implements all twenty-six
//! as inherent methods on its own type.
//!
//! Those twenty-six dispatch, including the metadata ones a completion backend will keep on the
//! syscall pool anyway — a ring-submitted `statx` is punted to a kernel worker making the same
//! blocking call, so it buys no parallelism. Routing them anyway is what makes a backend able to
//! override any of them and a driver instance self-contained, rather than partly bypassed. It
//! also leaves [`crate::pool`] reachable only from the backends.
//!
//! The operations every backend runs the same way go to the psync backend directly, outside the
//! backend surface, and a backend cannot override them: `write_file_segments_atomic`,
//! `write_file_segments_atomic_ordered`, `write_file_segments`, `write_file_bytes_unbuffered`,
//! `write_file_bytes_stamped`, `write_file_bytes_unbuffered_stamped`,
//! `write_file_bytes_before_rename` on macOS, `set_len`, `empty`, `next_data`, `is_at_raw`,
//! `remove_dir_all_keeping`, `names_one_entry`, `filesystem_of`, `symlink_stat_pair` and
//! `compare_symlinks` run on the syscall pool, and `remove_dir_all_in_background` on a thread of
//! its own.
//!
//! There is no trait, and none is needed to make that complete: adding a variant to
//! [`DriverInner`] makes every match here non-exhaustive, and filling those arms in requires
//! each operation to exist with a compatible signature, so a backend cannot be half-wired. What
//! a trait would add over that is a single place to read the surface and a bar on signatures
//! drifting between backends — worth revisiting when there is a second one to compare against.
//!
//! Dispatch is static. The enum holds backend values rather than trait objects, so each arm
//! binds a concrete type and the call inlines as any inherent method would; no vtable exists on
//! this path.
//!
//! What the arms cannot check is behaviour, which is what `tests/unit/conformance.rs` is for: adding a
//! backend to its `drivers()` list runs every case against it.
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use bytes::Bytes;

use crate::buffer::StableBuf;
use crate::buffer::StableBufList;
use crate::buffer::StableBufListMut;
use crate::file::IoFile;
use crate::file::OpenOptions;
#[cfg(target_family = "windows")]
use crate::iocp::IocpDriver;
use crate::pool::SyscallTask;
use crate::psync::PsyncDriver;
#[cfg(target_os = "linux")]
use crate::uring::UringDriver;

/// Largest file the whole-file operations accept.
///
/// [`IoDriver::read_file_bytes`] and [`IoDriver::write_file_bytes`] exist to keep a scan over
/// many small files at one dispatch each. Both hold a pool thread for the whole transfer and hold
/// the whole file resident, so reaching for them with a large file would occupy one of the pool's
/// threads for its duration. A caller with a large file wants [`open`] plus [`read_exact_at`] or
/// [`write_all_at`], which read and write a bounded length at a time.
///
/// [`open`]: IoDriver::open
/// [`read_exact_at`]: crate::IoFile::read_exact_at
/// [`write_all_at`]: crate::IoFile::write_all_at
pub const WHOLE_FILE_LIMIT: usize = 8 * 1024 * 1024;

pub(crate) fn check_whole_file_len(len: usize) -> std::io::Result<()> {
    if len > WHOLE_FILE_LIMIT {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{len} bytes exceeds the {WHOLE_FILE_LIMIT} byte whole-file limit; \
                 open the file and use read_exact_at or write_all_at"
            ),
        ));
    }
    Ok(())
}

/// Backend selection for an [`IoDriver`].
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// Probe for the best available backend.
    Auto,
    /// Positional syscalls on the bounded syscall pool.
    Psync,
    /// Completion-based operations on sharded `io_uring` instances.
    #[cfg(target_os = "linux")]
    Uring,
    /// Windows only. Overlapped operations on an I/O completion port.
    #[cfg(target_family = "windows")]
    Iocp,
}

pub(crate) enum DriverInner {
    Psync(PsyncDriver),
    #[cfg(target_os = "linux")]
    Uring(UringDriver),
    #[cfg(target_family = "windows")]
    Iocp(IocpDriver),
}

/// The backend names [`backend_kind_from_value`] accepts, for the error it reports when a value
/// is not one of them.
#[lore_macro::test_pub]
#[cfg(target_os = "linux")]
const SUPPORTED_BACKENDS: &str = "auto, psync, uring";
#[lore_macro::test_pub]
#[cfg(target_family = "windows")]
const SUPPORTED_BACKENDS: &str = "auto, psync, iocp";
#[lore_macro::test_pub]
#[cfg(not(any(target_os = "linux", target_family = "windows")))]
const SUPPORTED_BACKENDS: &str = "auto, psync";

/// The backend [`BackendKind::Auto`] hands out: `psync`, on every platform.
///
/// The completion backends take most of the synthetic phases, and the earlier rule preferred them
/// wherever one could be created. What overrode that is the smoke suite, which drives the real call
/// sites end to end: it measured a regression under the completion backends and recovered under
/// `psync`. A whole-workload result outranks a per-operation one, and `psync` is also the semantic
/// reference the other two are conformance-tested against, so it is what a caller expressing no
/// preference should get.
///
/// This is a default, not a verdict on the mechanism. Where the end-to-end cost sits is still
/// unmeasured — the synthetic phases and the suite disagree, and neither the ring's submission path
/// nor the completion port's has been profiled under the suite's access pattern.
/// [`BackendKind::Uring`], [`BackendKind::Iocp`] and `LORE_IO_BACKEND` select them explicitly, which
/// is how that investigation gets its A/B without a code change. `lore-io/BENCHMARKS.md` has the
/// per-case numbers.
fn probe() -> DriverInner {
    DriverInner::Psync(PsyncDriver)
}

/// Parses a `LORE_IO_BACKEND` value. Separate from reading the variable so the accepted set and
/// the error are testable without a process-global environment.
#[lore_macro::test_pub]
fn backend_kind_from_value(value: &str) -> std::io::Result<BackendKind> {
    match value.to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(BackendKind::Auto),
        "psync" => Ok(BackendKind::Psync),
        #[cfg(target_os = "linux")]
        "uring" => Ok(BackendKind::Uring),
        #[cfg(target_family = "windows")]
        "iocp" => Ok(BackendKind::Iocp),
        other => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsupported LORE_IO_BACKEND \"{other}\" (supported: {SUPPORTED_BACKENDS})"),
        )),
    }
}

/// A file I/O driver instance dispatching to one backend.
///
/// Cloning is cheap and clones share the backend. Most code uses
/// [`IoDriver::global`]; tests and benchmarks construct instances per
/// backend.
#[lore_macro::test_pub]
#[derive(Clone)]
pub struct IoDriver {
    inner: Arc<DriverInner>,
}

impl std::fmt::Debug for IoDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IoDriver")
            .field("backend", &self.backend_name())
            .finish()
    }
}

impl IoDriver {
    pub fn new(kind: BackendKind) -> std::io::Result<IoDriver> {
        let inner = match kind {
            BackendKind::Auto => probe(),
            BackendKind::Psync => DriverInner::Psync(PsyncDriver),
            #[cfg(target_os = "linux")]
            BackendKind::Uring => DriverInner::Uring(UringDriver::new()?),
            #[cfg(target_family = "windows")]
            BackendKind::Iocp => DriverInner::Iocp(IocpDriver::new()?),
        };
        Ok(IoDriver {
            inner: Arc::new(inner),
        })
    }

    /// Constructs a driver honoring the `LORE_IO_BACKEND` environment
    /// variable, failing on an unrecognised value.
    pub fn from_env() -> std::io::Result<IoDriver> {
        let kind = match std::env::var("LORE_IO_BACKEND") {
            Ok(value) => backend_kind_from_value(&value)?,
            Err(_) => BackendKind::Auto,
        };
        IoDriver::new(kind)
    }

    /// The process-wide driver, selected once from the environment.
    ///
    /// An unrecognised `LORE_IO_BACKEND` reports the problem and falls back to the probed
    /// backend rather than failing. The variable exists for diagnosis and rollback, and this
    /// crate runs inside host applications: a typo in it should not be able to take the host
    /// down on its first file read. Callers that would rather refuse to run misconfigured use
    /// [`from_env`](Self::from_env), which returns the error.
    pub fn global() -> &'static IoDriver {
        static GLOBAL: OnceLock<IoDriver> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            IoDriver::from_env().unwrap_or_else(|error| {
                eprintln!("lore-io: {error}; using the probed backend instead");
                IoDriver::new(BackendKind::Auto).expect("the probed backend is always available")
            })
        })
    }

    /// Ring statistics when this driver is on the `uring` backend, `None` otherwise.
    #[cfg(target_os = "linux")]
    pub fn uring_stats(&self) -> Option<crate::uring::UringStats> {
        match &*self.inner {
            DriverInner::Psync(_) => None,
            DriverInner::Uring(driver) => Some(driver.stats()),
        }
    }

    /// The name of the selected backend, for logs and benchmarks.
    /// Completion-port statistics when this driver is on the `iocp` backend, `None` otherwise.
    #[cfg(target_family = "windows")]
    pub fn iocp_stats(&self) -> Option<crate::iocp::IocpStats> {
        match &*self.inner {
            DriverInner::Psync(_) => None,
            DriverInner::Iocp(driver) => Some(driver.stats()),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match &*self.inner {
            DriverInner::Psync(_) => "psync",
            #[cfg(target_os = "linux")]
            DriverInner::Uring(_) => "uring",
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(_) => "iocp",
        }
    }

    /// Opens the file at `path` with `options`. An open that only reads runs on the syscall pool
    /// as a read, at a read's priority, and any other as a write.
    pub async fn open(
        &self,
        path: impl AsRef<Path>,
        options: &OpenOptions,
    ) -> std::io::Result<IoFile> {
        let std_options = options.to_std();
        let path = path.as_ref().to_path_buf();
        #[cfg(all(feature = "test-util", target_family = "windows"))]
        let refused_writes = crate::unbuffered::test_util::refused_open(&path, options)?;
        let file = if options.only_reads() {
            match &*self.inner {
                DriverInner::Psync(driver) => driver.open_to_read(std_options, path).await?,
                #[cfg(target_os = "linux")]
                DriverInner::Uring(driver) => driver.open_to_read(std_options, path).await?,
                #[cfg(target_family = "windows")]
                DriverInner::Iocp(driver) => driver.open_to_read(std_options, path).await?,
            }
        } else {
            match &*self.inner {
                DriverInner::Psync(driver) => driver.open(std_options, path).await?,
                #[cfg(target_os = "linux")]
                DriverInner::Uring(driver) => driver.open(std_options, path).await?,
                #[cfg(target_family = "windows")]
                DriverInner::Iocp(driver) => driver.open(std_options, path).await?,
            }
        };
        let file = IoFile::new(self.clone(), Arc::new(file));
        #[cfg(all(feature = "test-util", target_family = "windows"))]
        let file = file.refusing_writes(refused_writes);
        Ok(file)
    }

    /// Prepares `file`, which the caller opened, for this driver's operations as an open prepares
    /// the files it opens: `iocp` binds it to the completion port, and the other backends need
    /// nothing.
    pub(crate) fn register(&self, file: &File) -> std::io::Result<()> {
        match &*self.inner {
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.register(file),
            _ => {
                let _ = file;
                Ok(())
            }
        }
    }

    /// Opens a file and reads its first `head_len` bytes (or the whole
    /// file when smaller) in a single backend dispatch — open, stat,
    /// read. Returns the open file, its metadata, and the head bytes.
    ///
    /// For header-then-body access patterns: when the file fits in the
    /// head, the caller is done after one dispatch; otherwise the
    /// returned handle serves the follow-up positional reads.
    ///
    /// `options` must only read ([`OpenOptions::only_reads`]): the dispatch runs on the syscall
    /// pool as a read.
    pub async fn open_read_head(
        &self,
        path: impl AsRef<Path>,
        options: &OpenOptions,
        head_len: usize,
    ) -> std::io::Result<(IoFile, std::fs::Metadata, Bytes)> {
        debug_assert!(
            options.only_reads(),
            "the head read runs on the syscall pool as a read"
        );
        let std_options = options.to_std();
        let path = path.as_ref().to_path_buf();
        let (file, metadata, head) = match &*self.inner {
            DriverInner::Psync(driver) => {
                driver.open_read_head(std_options, path, head_len).await?
            }
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => {
                driver.open_read_head(std_options, path, head_len).await?
            }
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.open_read_head(std_options, path, head_len).await?,
        };
        Ok((IoFile::new(self.clone(), Arc::new(file)), metadata, head))
    }

    /// The storage layer's atomic whole-file write as a single job on the syscall pool, whatever
    /// the backend: creates `temporary_path` (per `options`), writes the gathered contents of all
    /// segments, with `durable` syncs file data and metadata, renames over `final_path`, and with
    /// `durable` best-effort syncs the parent directory.
    ///
    /// A write, sync or rename that fails removes the temporary file in the
    /// same dispatch, and its error is the one returned: a failure to remove
    /// the file is not reported over it. `temporary_path` is the write's alone
    /// while it runs, as another write there would be removed or renamed with it.
    ///
    /// The segments are consumed rather than handed back, and dropped as soon as the kernel has
    /// the bytes — before the sync and the rename, which touch the page cache and the directory
    /// rather than the caller's memory. A caller holding a lock to keep the segments stable
    /// therefore holds it across the gather alone. The drop happens on the thread running the
    /// operation, so anything it releases is released there.
    ///
    /// Takes the paths by value so a caller building them for the call hands them over rather than
    /// having them copied.
    ///
    /// `completion` is dropped on the thread running the operation once the operation has ended,
    /// the rename and the directory sync included, whether or not the call is still awaited. The
    /// operation runs to its end after the call is dropped, so a caller that may drop it part way
    /// passes a value whose drop says the write has landed.
    pub async fn write_file_segments_atomic<B: StableBufList, C: Send + 'static>(
        &self,
        temporary_path: impl Into<PathBuf>,
        final_path: impl Into<PathBuf>,
        options: &OpenOptions,
        buffers: B,
        durable: bool,
        completion: C,
    ) -> std::io::Result<()> {
        // Every backend runs this on the syscall pool, as one job, so it goes there directly:
        // dispatched through a backend, its arguments would be carried at each level.
        PsyncDriver
            .write_file_segments_atomic(
                options.clone(),
                temporary_path.into(),
                final_path.into(),
                buffers,
                durable,
                completion,
            )
            .await
    }

    /// [`Self::write_file_segments_atomic`] with the file flushed so that its contents reach the
    /// drive before the rename does, for a write that needs a crash to leave the previous file or
    /// the new one and nothing more: [`crate::sync_ordered`], `F_BARRIERFSYNC` on macOS, which
    /// doesn't empty the drive's cache, so there the write may still be lost to a power loss once
    /// the call returns. Elsewhere it is [`Self::write_file_segments_atomic`] with `durable`. The
    /// parent directory is synced, best-effort, either way.
    pub async fn write_file_segments_atomic_ordered<B: StableBufList, C: Send + 'static>(
        &self,
        temporary_path: impl Into<PathBuf>,
        final_path: impl Into<PathBuf>,
        options: &OpenOptions,
        buffers: B,
        completion: C,
    ) -> std::io::Result<()> {
        PsyncDriver
            .write_file_segments_atomic_ordered(
                options.clone(),
                temporary_path.into(),
                final_path.into(),
                buffers,
                completion,
            )
            .await
    }

    /// The storage layer's whole-file write in place, as a single job on the syscall pool, whatever
    /// the backend: creates or truncates `path` (per `options`), writes the gathered contents of all
    /// segments, and with `durable` syncs file data and metadata and best-effort syncs the parent
    /// directory. Unlike [`Self::write_file_segments_atomic`], a process stopped part way, or a
    /// write that fails, can leave `path` holding part of the contents.
    ///
    /// Releases the segments after the gather, and drops `completion` on the thread running the
    /// operation once the operation has ended, whether or not the call is still awaited, as
    /// [`Self::write_file_segments_atomic`] does.
    pub async fn write_file_segments<B: StableBufList, C: Send + 'static>(
        &self,
        path: impl Into<PathBuf>,
        options: &OpenOptions,
        buffers: B,
        durable: bool,
        completion: C,
    ) -> std::io::Result<()> {
        PsyncDriver
            .write_file_segments(options.clone(), path.into(), buffers, durable, completion)
            .await
    }

    /// The metadata of `path`.
    ///
    /// Takes the path by value so a caller building one for the call hands it
    /// over rather than having it copied, which a walk does once per component.
    pub async fn metadata(&self, path: impl Into<PathBuf>) -> std::io::Result<std::fs::Metadata> {
        let path = path.into();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.metadata(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.metadata(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.metadata(path).await,
        }
    }

    /// The kind, size, modification time and permission bits of what `path` names, with
    /// links followed: what [`metadata`](Self::metadata) answers of them, for a caller that
    /// needs no more.
    ///
    /// On Windows, `metadata` opens the path, queries the handle and closes it, and every
    /// filter driver on the volume sees the open and the close. This queries an absolute path
    /// with one `GetFileAttributesExW`, which opens no handle, and answers from it where the
    /// path names nothing, or names no reparse point and carries a time `SystemTime` can hold.
    /// The file system answers that query without an open, unless a filter driver declines it
    /// and the system opens, queries and closes the file instead. Every other path answers as
    /// `metadata` does.
    ///
    /// Takes the path by value so a caller building one for the call hands it over rather
    /// than having it copied.
    pub async fn stat(&self, path: impl Into<PathBuf>) -> std::io::Result<crate::Stat> {
        let path = path.into();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.stat(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.stat(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.stat(path).await,
        }
    }

    /// The kind, size, modification time and permission bits of what `path` names itself, a
    /// symbolic link described rather than followed: what `std::fs::symlink_metadata` answers of
    /// them, but for the kind on Windows.
    ///
    /// The kind is the one the name gives: on Unix a symbolic link is [`StatKind::Other`], as
    /// `std` has it. On Windows the kind is taken from the name's file attributes, so a symbolic
    /// link or junction made to a directory is a [`StatKind::Directory`] and one made to a file a
    /// [`StatKind::File`], as Windows removes and renames them, where `std` types each as a
    /// symbolic link.
    ///
    /// On Windows this is one `GetFileAttributesExW`, which opens no handle and follows no
    /// reparse point, for an absolute path the call can take and whose time `SystemTime` can
    /// hold. Every other path answers as `std::fs::symlink_metadata` does.
    ///
    /// Takes the path by value so a caller building one for the call hands it over rather
    /// than having it copied.
    ///
    /// [`StatKind::Other`]: crate::StatKind::Other
    /// [`StatKind::Directory`]: crate::StatKind::Directory
    /// [`StatKind::File`]: crate::StatKind::File
    pub async fn symlink_stat(&self, path: impl Into<PathBuf>) -> std::io::Result<crate::Stat> {
        let path = path.into();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.symlink_stat(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.symlink_stat(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.symlink_stat(path).await,
        }
    }

    /// Reads the target text of the symbolic link at `path` without following it.
    pub async fn read_link(&self, path: impl Into<PathBuf>) -> std::io::Result<PathBuf> {
        PsyncDriver.read_link(path.into()).await
    }

    /// Creates a symbolic link at `path` with target text `target`, recording whether it targets
    /// a directory. Windows uses a junction for directory targets.
    pub async fn create_symlink(
        &self,
        target: impl Into<PathBuf>,
        path: impl Into<PathBuf>,
        target_is_dir: bool,
    ) -> std::io::Result<()> {
        PsyncDriver
            .create_symlink(target.into(), path.into(), target_is_dir)
            .await
    }

    /// Whether the filesystem holds `path` spelled exactly the way it is given.
    ///
    /// A case-insensitive filesystem keeps one spelling of a name and answers a
    /// lookup in any other, so `Path::exists` cannot answer this: it says yes for
    /// a neighbouring spelling. On Windows a single `FindFirstFileExW` can,
    /// where the alternative is listing the parent and comparing every child -
    /// and a caller resolving a path does that once per component.
    ///
    /// `Some(false)` is "not under this spelling", never "no such path", and
    /// `None` is "this platform cannot say": macOS has no call for it and
    /// answers `None` to everything, as does Windows for a path longer than the
    /// lookup is built for. A caller that needs to know whether the name is
    /// there in some other spelling has to read the directory, and so does one
    /// that cannot act on `None`.
    ///
    /// Takes the path by value so a caller building one for the call hands it
    /// over rather than having it copied.
    pub async fn holds_name_exactly(&self, path: impl Into<PathBuf>) -> Option<bool> {
        let path = path.into();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.holds_name_exactly(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.holds_name_exactly(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.holds_name_exactly(path).await,
        }
    }

    /// Whether `to` names the entry `from` does, as another spelling of its name does on a file
    /// system that folds case: `None` where `from` names nothing, and `false` where `to` names
    /// nothing or another entry. A path through a file names nothing. One entry is one file,
    /// symbolic links followed: the same device and inode numbers on Unix, the same volume serial
    /// number and file ID on Windows. Both paths are read in one job, so the answer is about one
    /// moment.
    ///
    /// Takes the paths by value so a caller building them for the call hands them over rather than
    /// having them copied. Every backend runs this on the syscall pool, so it goes there directly,
    /// as [`Self::write_file_segments_atomic`] does.
    pub async fn names_one_entry(
        &self,
        from: impl Into<PathBuf>,
        to: impl Into<PathBuf>,
    ) -> std::io::Result<Option<bool>> {
        PsyncDriver.names_one_entry(from.into(), to.into()).await
    }

    /// The name of the file system on the volume that holds `path`, such as `NTFS` or `ReFS`,
    /// read with `GetVolumePathNameW` and `GetVolumeInformationW`, which open no file.
    ///
    /// Takes the path by value so a caller building one for the call hands it over rather than
    /// having it copied. Every backend runs this on the syscall pool, so it goes there directly,
    /// as [`Self::names_one_entry`] does.
    #[cfg(target_family = "windows")]
    pub async fn filesystem_of(&self, path: impl Into<PathBuf>) -> std::io::Result<String> {
        PsyncDriver.filesystem_of(path.into()).await
    }

    /// `from` and `to` described as [`Self::symlink_stat`] describes them, neither followed, and
    /// whether the two are one entry, read in one job on the syscall pool, which takes both paths
    /// in one allocation. `to` is read first, and a path names nothing where its
    /// stat fails as [`std::io::ErrorKind::NotFound`]; any other failure of either stat is the
    /// answer. One entry is one name's entry, a symbolic link as the link itself: the same device
    /// and inode numbers on Unix, read with the stat, and the same volume serial number and file
    /// ID on Windows, read through a handle opened on the reparse point itself once both stats
    /// have found an entry.
    pub async fn symlink_stat_pair(
        &self,
        from: &Path,
        to: &Path,
    ) -> std::io::Result<crate::StatPair> {
        PsyncDriver
            .symlink_stat_pair(crate::psync::PathPair::new(from, to))
            .await
    }

    /// How `from` and `to` compare as symbolic links, neither followed: [`Symlinks::OneEntry`]
    /// where the two name one entry, as two spellings of a name do on a file system that folds
    /// case, [`Symlinks::Alike`] where they are two symbolic links holding the same target text,
    /// [`Symlinks::Unlike`] where they are two holding other target text, [`Symlinks::Apart`] where
    /// one is a symbolic link and the other is not, and [`Symlinks::Neither`] where neither is. An
    /// error where either names nothing. Both paths are read in one job on the syscall pool, as
    /// [`Self::names_one_entry`] reads them.
    ///
    /// [`Symlinks::OneEntry`]: crate::Symlinks::OneEntry
    /// [`Symlinks::Alike`]: crate::Symlinks::Alike
    /// [`Symlinks::Unlike`]: crate::Symlinks::Unlike
    /// [`Symlinks::Apart`]: crate::Symlinks::Apart
    /// [`Symlinks::Neither`]: crate::Symlinks::Neither
    pub async fn compare_symlinks(
        &self,
        from: impl Into<PathBuf>,
        to: impl Into<PathBuf>,
    ) -> std::io::Result<crate::Symlinks> {
        PsyncDriver.compare_symlinks(from.into(), to.into()).await
    }

    pub async fn rename(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
    ) -> std::io::Result<()> {
        let from = from.as_ref().to_path_buf();
        let to = to.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.rename(from, to).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.rename(from, to).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.rename(from, to).await,
        }
    }

    pub async fn remove_file(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.remove_file(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.remove_file(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.remove_file(path).await,
        }
    }

    /// Lists `path`, resolving each entry's metadata, a chunk of entries per dispatch.
    ///
    /// The open is awaited, so a directory that cannot be read fails here rather than as an
    /// empty listing, and the first chunk arrives with it. The stream holds one chunk, so a
    /// directory of any width costs the same memory and a consumer that stops early stops the
    /// walk.
    ///
    /// This is a driver operation rather than an inline `read_dir` because a listing is not one
    /// syscall: it is a read of the directory plus, on Unix, a stat per child, and a caller
    /// wanting the children's metadata otherwise pays all of them on whatever thread polls it. On
    /// Windows the children are described by the records of a directory search that queries
    /// with a larger buffer, and only a symbolic link, or a name whose last-write time
    /// `SystemTime` can't hold, is stat'd.
    pub async fn read_dir(&self, path: impl AsRef<Path>) -> std::io::Result<crate::DirStream> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.read_dir(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.read_dir(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_dir(path).await,
        }
    }

    /// Lists the names in `path` and what each is, a symbolic link not followed, a chunk of names
    /// per dispatch.
    ///
    /// The listing [`Self::read_dir`] makes without its stat per child: on Unix each kind is the
    /// `d_type` the directory read returns, and only a name whose file system leaves it unknown is
    /// stat'd. On Windows it reads the same search as [`Self::read_dir`], whose records give each
    /// kind, and stats nothing. The open is awaited, so a directory that cannot be read fails
    /// here.
    pub async fn read_dir_names(&self, path: impl AsRef<Path>) -> std::io::Result<crate::DirNames> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.read_dir_names(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.read_dir_names(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_dir_names(path).await,
        }
    }

    /// Creates `path` and any missing ancestors. Succeeds if `path` is already a directory,
    /// even when the underlying `mkdir` fails to say so: a Windows container bind-mount root
    /// answers `PermissionDenied` rather than `AlreadyExists` for a directory it will not let
    /// the caller create, which `std::fs::create_dir_all` alone no longer forgives (Rust 1.94,
    /// rust-lang/rust#148196). The postcondition is what every caller here relies on: success
    /// means the directory exists, however that came to be true.
    pub async fn create_dir_all(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.create_dir_all(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.create_dir_all(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.create_dir_all(path).await,
        }
    }

    /// Sets a path's permissions.
    ///
    /// Takes `std::fs::Permissions` rather than a mode, so what a permission is stays the
    /// platform's business and a caller reads one off `metadata` and hands it back changed.
    pub async fn set_permissions(
        &self,
        path: impl AsRef<Path>,
        permissions: std::fs::Permissions,
    ) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.set_permissions(path, permissions).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.set_permissions(path, permissions).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.set_permissions(path, permissions).await,
        }
    }

    /// Makes what `path` names itself writable by its owner, for a removal its permissions
    /// refused: on Unix it adds the owner's write permission to a directory, which removing the
    /// entries the directory holds needs, and on Windows it clears the read-only attribute, which
    /// keeps a directory from being removed.
    ///
    /// The name is opened without following a symbolic link and changed through the handle, so
    /// nothing a link stands for is changed, where [`set_permissions`](Self::set_permissions)
    /// follows the link: on Unix a name that is not a directory itself fails, and on Windows a
    /// symbolic link or junction has its own attribute cleared. A name already writable is left
    /// as it is.
    pub async fn make_owner_writable(&self, path: impl Into<PathBuf>) -> std::io::Result<()> {
        let path = path.into();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.make_owner_writable(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.make_owner_writable(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.make_owner_writable(path).await,
        }
    }

    pub async fn remove_dir(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.remove_dir(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.remove_dir(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.remove_dir(path).await,
        }
    }

    pub async fn copy(&self, from: impl AsRef<Path>, to: impl AsRef<Path>) -> std::io::Result<u64> {
        let from = from.as_ref().to_path_buf();
        let to = to.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.copy(from, to).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.copy(from, to).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.copy(from, to).await,
        }
    }

    pub async fn remove_dir_all(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.remove_dir_all(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.remove_dir_all(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.remove_dir_all(path).await,
        }
    }

    /// Removes the tree at `path` as [`Self::remove_dir_all`] does, but keeps each directory that
    /// holds a directory named `boundary`, with all it holds and the directories leading to it, and
    /// each entry whose name `reserved` answers for, with the directories leading to it. A link is
    /// removed, not followed, and a path that does not exist is `Ok`.
    ///
    /// The walk runs as one job, with as many listings and removals as [`Self::remove_dir_all`],
    /// and reads both rules from each listing, with no stat of its own. Each directory is listed in
    /// full before anything in it is removed, so the job holds the entry names of each directory
    /// on its current path.
    ///
    /// Every backend runs this on the syscall pool, so it goes there directly, as
    /// [`Self::write_file_segments_atomic`] does.
    pub async fn remove_dir_all_keeping(
        &self,
        path: impl AsRef<Path>,
        boundary: &'static str,
        reserved: impl Fn(&str) -> bool + Send + 'static,
    ) -> std::io::Result<()> {
        PsyncDriver
            .remove_dir_all_keeping(path.as_ref().to_path_buf(), boundary, reserved)
            .await
    }

    /// Removes the directory at `path` at background disk priority. With `aside`, renames it
    /// there first, so `path` is free early, or removes it in place where `path` is a mount point
    /// and cannot be renamed. Without `aside`, removes `path` where it is. Returns the directory
    /// it removed from, which holds what is left on failure.
    ///
    /// The rename refusing tells a mount point: `EXDEV` or `EBUSY` on Unix,
    /// `ERROR_NOT_SAME_DEVICE` on Windows. A mount point removed in place keeps its own empty
    /// directory where the system refuses to remove it. On Windows a directory that is a reparse
    /// point with the mount-point tag, a volume mounted in a folder or a junction, is not renamed,
    /// since the rename would move the reparse point without the files it leads to: the files are
    /// removed through it, and the reparse point is kept. Where it leads to the root of a volume,
    /// the entries there that are both hidden and system, which the system keeps and which deny
    /// access, are kept too. With `make_writable`, where a directory in the tree denies the removal,
    /// as one without its owner's write permission does on Unix, every directory in the tree is
    /// made readable, writable and searchable by its owner, and the removal is tried once more. A
    /// directory already gone counts as removed, and a missing `path` leaves `aside` as it is. To
    /// repeat a call that failed after renaming the directory, which it says by returning `aside`,
    /// pass `aside` as `path` and no `aside`: whatever is at `path` by then is not the directory the
    /// first call renamed.
    ///
    /// The removal takes minutes for millions of files, so it runs on a thread of its own, outside
    /// the syscall pool and its cap, at background disk priority, and the thread ends with it.
    /// Where the system refuses a thread, the job runs on the syscall pool, and the pool thread
    /// restores its priority before it runs another. Every backend runs this the same way, so it
    /// goes to the thread directly, as [`Self::write_file_segments_atomic`] goes to the pool.
    pub async fn remove_dir_all_in_background(
        &self,
        path: impl Into<PathBuf>,
        aside: Option<PathBuf>,
        make_writable: bool,
    ) -> (PathBuf, std::io::Result<()>) {
        PsyncDriver
            .remove_dir_all_in_background(path.into(), aside, make_writable)
            .await
    }

    pub(crate) async fn file_metadata_raw(
        &self,
        file: Arc<File>,
    ) -> std::io::Result<std::fs::Metadata> {
        match &*self.inner {
            DriverInner::Psync(driver) => driver.file_metadata(file).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.file_metadata(file).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.file_metadata(file).await,
        }
    }

    /// Every backend runs this on the syscall pool, so it goes there directly, as
    /// [`Self::names_one_entry`] does.
    pub(crate) async fn is_at_raw(&self, file: Arc<File>, path: PathBuf) -> std::io::Result<bool> {
        PsyncDriver.is_at(file, path).await
    }

    /// Every backend runs this on the syscall pool, so it goes there directly, as
    /// [`Self::write_file_segments_atomic`] does.
    pub(crate) async fn set_len_raw<C: Send + 'static>(
        &self,
        file: Arc<File>,
        len: u64,
        sparse: bool,
        completion: C,
    ) -> std::io::Result<()> {
        PsyncDriver.set_len(file, len, sparse, completion).await
    }

    /// Every backend runs this on the syscall pool, as [`Self::set_len_raw`]. Returns the pool's
    /// task, which runs whether or not it is awaited, as [`Self::next_data_raw`] does.
    pub(crate) fn empty_raw(file: Arc<File>, len: u64) -> SyscallTask<std::io::Result<()>> {
        PsyncDriver::empty(file, len)
    }

    /// Every backend runs this on the syscall pool, as [`Self::set_len_raw`]. Returns the pool's
    /// task, which runs whether or not it is awaited, as do the other hole calls.
    pub(crate) fn next_data_raw(
        file: Arc<File>,
        offset: u64,
        cursor: crate::DataCursor,
    ) -> SyscallTask<(
        std::io::Result<Option<std::ops::Range<u64>>>,
        crate::DataCursor,
    )> {
        PsyncDriver::next_data(file, offset, cursor)
    }

    /// Every backend runs this on the syscall pool, as [`Self::next_data_raw`].
    #[cfg(target_vendor = "apple")]
    pub(crate) fn punch_holes_raw(
        file: Arc<File>,
        holes: Vec<std::ops::Range<u64>>,
    ) -> SyscallTask<std::io::Result<()>> {
        PsyncDriver::punch_holes(file, holes)
    }

    /// Every backend runs this on the syscall pool, as [`Self::next_data_raw`].
    #[cfg(target_vendor = "apple")]
    pub(crate) fn holds_holes_raw(file: Arc<File>) -> SyscallTask<bool> {
        PsyncDriver::holds_holes(file)
    }

    /// Reads an entire file into pooled memory as a single backend
    /// dispatch — open, stat, read to the stat length, close — and
    /// returns it as [`Bytes`] without copying.
    ///
    /// The whole-file read twin of
    /// [`write_file_bytes`](Self::write_file_bytes): small-file scans pay
    /// one dispatch per file instead of separate open and read round
    /// trips.
    ///
    /// Fails with `InvalidInput` for a file larger than [`WHOLE_FILE_LIMIT`].
    pub async fn read_file_bytes(&self, path: impl AsRef<Path>) -> std::io::Result<Bytes> {
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(driver) => driver.read_file_bytes(path).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.read_file_bytes(path).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_file_bytes(path).await,
        }
    }

    /// Writes `data` as the entire contents of `path` in a single backend
    /// dispatch — create (or truncate), write, optionally sync file data,
    /// stat, close — and returns the resulting metadata.
    ///
    /// The whole-file write twin of
    /// [`read_file_bytes`](Self::read_file_bytes), matching the atomic
    /// whole-file write pattern used by the storage layer.
    ///
    /// Fails with `InvalidInput` for data larger than [`WHOLE_FILE_LIMIT`]. The check runs
    /// before the file is opened, so a rejected call cannot have truncated an existing file.
    pub async fn write_file_bytes(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
        durable: bool,
    ) -> std::io::Result<std::fs::Metadata> {
        check_whole_file_len(data.len())?;
        let path = path.as_ref().to_path_buf();
        match &*self.inner {
            DriverInner::Psync(_) => {
                PsyncDriver::write_file_bytes(
                    path,
                    data,
                    durable,
                    crate::unbuffered::write_file_queried,
                )
                .await
            }
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.write_file_bytes(path, data, durable).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.write_file_bytes(path, data, durable).await,
        }
    }

    /// Writes `data` as the entire contents of `path`, a temporary file the caller renames over its
    /// target once this returns, and flushes it so that its contents reach the drive before that
    /// rename does: a crash then leaves the target with its old contents or the new ones, never
    /// part of them. On macOS the flush is [`crate::sync_ordered`]'s `F_BARRIERFSYNC`,
    /// which orders the writes without emptying the drive's cache, so the contents survive a power
    /// loss only once a later full flush, such as [`crate::sync_dir`]'s, returns. Elsewhere it is
    /// [`Self::write_file_bytes`] with `durable`.
    ///
    /// Fails with `InvalidInput` for data larger than [`WHOLE_FILE_LIMIT`], as
    /// [`Self::write_file_bytes`] does.
    #[cfg(target_os = "macos")]
    pub fn write_file_bytes_before_rename(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
    ) -> impl Future<Output = std::io::Result<std::fs::Metadata>> {
        let path = path.as_ref().to_path_buf();
        async move {
            check_whole_file_len(data.len())?;
            PsyncDriver::write_file_bytes(path, data, false, |path, data, _| {
                crate::unbuffered::write_file_before_rename(path, data)
            })
            .await
        }
    }

    /// Writes `data` as the entire contents of `path`, a temporary file the caller renames over its
    /// target once this returns, as [`Self::write_file_bytes`] with `durable` does: the flush
    /// reaches the drive here, so the contents reach it before that rename does.
    #[cfg(not(target_os = "macos"))]
    pub fn write_file_bytes_before_rename(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
    ) -> impl Future<Output = std::io::Result<std::fs::Metadata>> {
        self.write_file_bytes(path, data, true)
    }

    /// Writes `data` as the entire contents of `path` as [`Self::write_file_bytes`] does, in one
    /// job, unbuffered on Windows: the file is written past the file cache in one write of `data`
    /// padded with zeros to a multiple of [`crate::UNBUFFERED_ALIGNMENT`], and its end then set to
    /// the length of `data`, so it holds no cache pages afterwards and its first read comes from
    /// the device. The copy into aligned memory goes to a buffer each pool thread keeps. A volume
    /// that refuses the unbuffered open or write ([`crate::unbuffered_refused`]) has the file
    /// written through the file cache, counted in [`crate::unbuffered_fallbacks`]. Elsewhere it
    /// is [`Self::write_file_bytes`]. Answers the metadata and whether the file was written
    /// unbuffered.
    ///
    /// Every backend runs this on the syscall pool, so it goes there directly, as
    /// [`Self::write_file_segments_atomic`] does.
    pub async fn write_file_bytes_unbuffered(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
        durable: bool,
    ) -> std::io::Result<(std::fs::Metadata, bool)> {
        check_whole_file_len(data.len())?;
        PsyncDriver::write_file_bytes(
            path.as_ref().to_path_buf(),
            data,
            durable,
            crate::unbuffered::write_file_unbuffered_queried,
        )
        .await
    }

    /// Writes `data` as the entire contents of `path` as [`Self::write_file_bytes`] does, for a
    /// volume that settles the time of a write when the handle closes, as `ReFS` does: on Windows
    /// the file's time of last write is set on its handle in place of being read there, so the
    /// answer holds the time the file keeps once closed. Elsewhere it answers what
    /// [`Self::write_file_bytes`] reads.
    ///
    /// Every backend runs this on the syscall pool, so it goes there directly, as
    /// [`Self::write_file_segments_atomic`] does.
    pub async fn write_file_bytes_stamped(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
        durable: bool,
    ) -> std::io::Result<crate::Stat> {
        check_whole_file_len(data.len())?;
        PsyncDriver::write_file_bytes(
            path.as_ref().to_path_buf(),
            data,
            durable,
            crate::unbuffered::write_file_stamped,
        )
        .await
    }

    /// Writes `data` as the entire contents of `path` as [`Self::write_file_bytes_unbuffered`]
    /// does, with the time of last write set as [`Self::write_file_bytes_stamped`] sets it.
    /// Answers what is known of the file and whether it was written unbuffered.
    pub async fn write_file_bytes_unbuffered_stamped(
        &self,
        path: impl AsRef<Path>,
        data: Bytes,
        durable: bool,
    ) -> std::io::Result<(crate::Stat, bool)> {
        check_whole_file_len(data.len())?;
        PsyncDriver::write_file_bytes(
            path.as_ref().to_path_buf(),
            data,
            durable,
            crate::unbuffered::write_file_unbuffered_stamped,
        )
        .await
    }

    pub(crate) async fn read_at_raw(
        &self,
        file: Arc<File>,
        max_len: usize,
        offset: u64,
    ) -> std::io::Result<Bytes> {
        match &*self.inner {
            DriverInner::Psync(driver) => driver.read_at(file, max_len, offset).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.read_at(file, max_len, offset).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_at(file, max_len, offset).await,
        }
    }

    pub(crate) async fn read_exact_at_raw(
        &self,
        file: Arc<File>,
        len: usize,
        offset: u64,
    ) -> std::io::Result<Bytes> {
        match &*self.inner {
            DriverInner::Psync(driver) => driver.read_exact_at(file, len, offset).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.read_exact_at(file, len, offset).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_exact_at(file, len, offset).await,
        }
    }

    pub(crate) async fn write_all_at_raw<B: StableBuf>(
        &self,
        file: Arc<File>,
        buffer: B,
        len: usize,
        offset: u64,
    ) -> std::io::Result<B> {
        match &*self.inner {
            DriverInner::Psync(driver) => driver.write_all_at(file, buffer, len, offset).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.write_all_at(file, buffer, len, offset).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.write_all_at(file, buffer, len, offset).await,
        }
    }

    pub(crate) async fn write_at_raw<B: StableBuf>(
        &self,
        file: Arc<File>,
        buffer: B,
        buffer_offset: usize,
        len: usize,
        offset: u64,
    ) -> std::io::Result<(B, usize)> {
        match &*self.inner {
            DriverInner::Psync(driver) => {
                driver
                    .write_at(file, buffer, buffer_offset, len, offset)
                    .await
            }
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => {
                driver
                    .write_at(file, buffer, buffer_offset, len, offset)
                    .await
            }
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => {
                driver
                    .write_at(file, buffer, buffer_offset, len, offset)
                    .await
            }
        }
    }

    pub(crate) async fn read_vectored_at_raw<B: StableBufListMut>(
        &self,
        file: Arc<File>,
        buffers: B,
        skip: usize,
        offset: u64,
    ) -> std::io::Result<(B, usize)> {
        match &*self.inner {
            DriverInner::Psync(driver) => {
                driver.read_vectored_at(file, buffers, skip, offset).await
            }
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => {
                driver.read_vectored_at(file, buffers, skip, offset).await
            }
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.read_vectored_at(file, buffers, skip, offset).await,
        }
    }

    pub(crate) async fn write_vectored_at_raw<B: StableBufList>(
        &self,
        file: Arc<File>,
        buffers: B,
        skip: usize,
        offset: u64,
    ) -> std::io::Result<(B, usize)> {
        match &*self.inner {
            DriverInner::Psync(driver) => {
                driver.write_vectored_at(file, buffers, skip, offset).await
            }
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => {
                driver.write_vectored_at(file, buffers, skip, offset).await
            }
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => {
                driver.write_vectored_at(file, buffers, skip, offset).await
            }
        }
    }

    pub(crate) async fn sync_raw(&self, file: Arc<File>, data_only: bool) -> std::io::Result<()> {
        match &*self.inner {
            DriverInner::Psync(driver) => driver.sync(file, data_only).await,
            #[cfg(target_os = "linux")]
            DriverInner::Uring(driver) => driver.sync(file, data_only).await,
            #[cfg(target_family = "windows")]
            DriverInner::Iocp(driver) => driver.sync(file, data_only).await,
        }
    }
}
