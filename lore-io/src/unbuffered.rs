// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Writes that bypass the file cache, and the whole-file writes the driver runs, past the file cache
//! or through it. On Windows an unbuffered write goes through a handle opened with
//! `FILE_FLAG_NO_BUFFERING`, from memory, offsets and lengths aligned to
//! [`UNBUFFERED_ALIGNMENT`](crate::UNBUFFERED_ALIGNMENT), so the data goes to the device during the
//! write and the file holds no cache pages afterwards. Elsewhere the same calls write through the
//! file cache.

#[cfg(target_family = "windows")]
use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

/// Count of unbuffered writes the process made through the file cache, being refused.
static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// Whether `err` is the refusal of an unbuffered open or write, as a volume answers whose sector
/// size [`UNBUFFERED_ALIGNMENT`](crate::UNBUFFERED_ALIGNMENT) is not a multiple of, or one whose
/// file system has no unbuffered I/O, such as a network share: `ERROR_INVALID_PARAMETER` or
/// `ERROR_NOT_SUPPORTED` on Windows. No error is one elsewhere.
pub fn unbuffered_refused(err: &std::io::Error) -> bool {
    #[cfg(target_family = "windows")]
    {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        use windows_sys::Win32::Foundation::ERROR_NOT_SUPPORTED;

        err.raw_os_error().is_some_and(|code| {
            code == ERROR_INVALID_PARAMETER as i32 || code == ERROR_NOT_SUPPORTED as i32
        })
    }
    #[cfg(not(target_family = "windows"))]
    {
        let _ = err;
        false
    }
}

/// How many unbuffered writes of a file the process has made through the file cache, being
/// refused ([`unbuffered_refused`]), since it started.
pub fn unbuffered_fallbacks() -> u64 {
    FALLBACKS.load(Ordering::Relaxed)
}

/// Counts a file whose unbuffered write was refused and goes through the file cache instead, in
/// [`unbuffered_fallbacks`].
pub fn record_unbuffered_fallback() {
    FALLBACKS.fetch_add(1, Ordering::Relaxed);
}

/// The flags an open of `options` adds for unbuffered I/O.
#[cfg(target_family = "windows")]
pub(crate) fn open_flags(options: &crate::OpenOptions) -> u32 {
    if options.is_unbuffered() {
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING
    } else {
        0
    }
}

/// Writes `data` as the whole contents of `path`, created or truncated, with `durable` syncs it,
/// and answers what `written` answers for the file before its handle closes, as the cached
/// whole-file write does, and whether it wrote it unbuffered. On Windows the file is opened
/// unbuffered, `data` is copied into this thread's aligned buffer ([`write_padded_at`]) and written
/// with its padding in one write, and the end of the file is then set to the length of `data`. A
/// refused open or write ([`unbuffered_refused`]) is counted ([`unbuffered_fallbacks`]) and the file
/// written through the file cache, as it is elsewhere.
pub(crate) fn write_file<T>(
    path: &Path,
    data: &[u8],
    durable: bool,
    written: impl Fn(&std::fs::File, u64) -> std::io::Result<T>,
) -> std::io::Result<(T, bool)> {
    #[cfg(target_family = "windows")]
    match write_file_unbuffered(path, data, durable, &written) {
        Err(err) if unbuffered_refused(&err) => record_unbuffered_fallback(),
        answered => return answered.map(|answer| (answer, true)),
    }
    write_file_cached(path, data, durable, written).map(|answer| (answer, false))
}

/// Writes `data` as the whole contents of `path` through the file cache. See [`write_file`].
pub(crate) fn write_file_cached<T>(
    path: &Path,
    data: &[u8],
    durable: bool,
    written: impl Fn(&std::fs::File, u64) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let file = write_whole(path, data)?;
    if durable {
        file.sync_data()?;
    }
    written(&file, data.len() as u64)
}

/// Creates or truncates `path` and writes `data` to it through the file cache, answering the open
/// file.
fn write_whole(path: &Path, data: &[u8]) -> std::io::Result<std::fs::File> {
    use std::io::Write;

    let mut file = crate::file::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .to_std_blocking()
        .open(path)?;
    file.write_all(data)?;
    Ok(file)
}

/// Writes `data` as the whole contents of `path` through the file cache, flushes it with
/// [`crate::psync::sync_ordered`], and answers its metadata read on the open handle:
/// [`crate::IoDriver::write_file_bytes_before_rename`] on macOS.
#[cfg(target_os = "macos")]
#[lore_macro::test_pub]
pub(crate) fn write_file_before_rename(
    path: &Path,
    data: &[u8],
) -> std::io::Result<std::fs::Metadata> {
    let file = write_whole(path, data)?;
    crate::psync::sync_ordered(&file)?;
    queried(&file, data.len() as u64)
}

/// Writes `data` as the whole contents of `path` through the file cache, and answers its metadata
/// read on the open handle: [`crate::IoDriver::write_file_bytes`] on every backend.
pub(crate) fn write_file_queried(
    path: &Path,
    data: &[u8],
    durable: bool,
) -> std::io::Result<std::fs::Metadata> {
    write_file_cached(path, data, durable, queried)
}

/// Writes `data` as the whole contents of `path` as [`write_file`] does, and answers its metadata
/// read on the open handle: [`crate::IoDriver::write_file_bytes_unbuffered`].
pub(crate) fn write_file_unbuffered_queried(
    path: &Path,
    data: &[u8],
    durable: bool,
) -> std::io::Result<(std::fs::Metadata, bool)> {
    write_file(path, data, durable, queried)
}

/// Writes `data` as the whole contents of `path` through the file cache, and answers what
/// [`stamped`] answers: [`crate::IoDriver::write_file_bytes_stamped`].
pub(crate) fn write_file_stamped(
    path: &Path,
    data: &[u8],
    durable: bool,
) -> std::io::Result<crate::Stat> {
    write_file_cached(path, data, durable, stamped)
}

/// Writes `data` as the whole contents of `path` as [`write_file`] does, and answers what
/// [`stamped`] answers: [`crate::IoDriver::write_file_bytes_unbuffered_stamped`].
pub(crate) fn write_file_unbuffered_stamped(
    path: &Path,
    data: &[u8],
    durable: bool,
) -> std::io::Result<(crate::Stat, bool)> {
    write_file(path, data, durable, stamped)
}

/// The metadata of the file a whole-file write wrote, read on its open handle.
pub(crate) fn queried(file: &std::fs::File, _len: u64) -> std::io::Result<std::fs::Metadata> {
    file.metadata()
}

/// What is known of the file a whole-file write wrote, `len` bytes long, on a volume that settles
/// the time of a write when the handle closes, as `ReFS` does, where a time read on the open handle
/// can differ from the one the file keeps. On Windows its time of last write is set on the handle
/// ([`stamp`]) in place of reading it there, and the file keeps that time once closed. A volume that
/// refuses the time has it read on the handle instead. The set follows a durable write's sync, so
/// after a power loss the file can carry another time, which costs a later scan a hash of it.
/// Elsewhere what [`queried`] reads.
pub(crate) fn stamped(file: &std::fs::File, len: u64) -> std::io::Result<crate::Stat> {
    #[cfg(target_family = "windows")]
    if let Some(stat) = stamp(file, len) {
        return Ok(stat);
    }
    #[cfg(not(target_family = "windows"))]
    let _ = len;
    file.metadata().map(|metadata| crate::Stat::from(&metadata))
}

/// Sets the time of last write of `file`, `len` bytes long, on its handle to the system clock the
/// file system stamps writes with, and answers what is then known of it without a query. That
/// coarse clock, rather than the precise one, gives the file the time the file system would have
/// given it, on the scale of the times it gives later writes. `None` where the volume refuses the
/// time, or where `SystemTime` cannot hold the clock's time.
#[cfg(target_family = "windows")]
fn stamp(file: &std::fs::File, len: u64) -> Option<crate::Stat> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;

    let mut now = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: `now` is writable for the time the call fills in.
    unsafe { GetSystemTimeAsFileTime(&raw mut now) };
    let modified = crate::stat::system_time(
        (u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime),
    )?;
    file.set_modified(modified).ok()?;
    Some(crate::Stat {
        kind: crate::StatKind::File,
        len,
        modified: Some(modified),
        mode: None,
        reparse_point: false,
    })
}

#[cfg(target_family = "windows")]
fn write_file_unbuffered<T>(
    path: &Path,
    data: &[u8],
    durable: bool,
    written: impl Fn(&std::fs::File, u64) -> std::io::Result<T>,
) -> std::io::Result<T> {
    #[cfg(feature = "test-util")]
    test_util::refuse(path, test_util::Refusal::Open)?;
    let file = crate::file::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .unbuffered(true)
        .to_std_blocking()
        .open(path)?;
    if !data.is_empty() {
        #[cfg(feature = "test-util")]
        test_util::refuse(path, test_util::Refusal::Write)?;
        write_padded_at(&file, data.len(), std::iter::once(data), 0)?;
        if !data.len().is_multiple_of(crate::UNBUFFERED_ALIGNMENT) {
            file.set_len(data.len() as u64)?;
        }
    }
    if durable {
        file.sync_data()?;
    }
    written(&file, data.len() as u64)
}

/// The largest write [`write_padded_at`] makes from the aligned buffer a pool thread keeps between
/// unbuffered writes; a larger one allocates a buffer of its own. It holds a file of one fragment
/// many times over, and the writes of a fragmented file are merged up to it.
#[cfg(target_family = "windows")]
pub const PADDED_WRITE_RETAINED: usize = 4 * 1024 * 1024;

#[cfg(target_family = "windows")]
thread_local! {
    /// The aligned buffer [`write_padded_at`] copies into, allocated once per pool thread, so an
    /// unbuffered write allocates nothing.
    static SCRATCH: std::cell::RefCell<Option<crate::AlignedBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Writes `segments`, `len` bytes in all, and the zeros that pad them to a multiple of the
/// alignment, in one write at `offset` of `file`, through this thread's aligned buffer. No
/// completion reaches a completion port `file` is bound to.
#[cfg(target_family = "windows")]
pub(crate) fn write_padded_at<'a>(
    file: &File,
    len: usize,
    segments: impl Iterator<Item = &'a [u8]>,
    offset: u64,
) -> std::io::Result<()> {
    let fill = |content: &mut [u8]| {
        let mut at = 0;
        for segment in segments {
            content[at..at + segment.len()].copy_from_slice(segment);
            at += segment.len();
        }
    };
    if len > PADDED_WRITE_RETAINED {
        // SAFETY: `segments` hold `len` bytes, so the copy writes every byte of the content before
        // the write reads it.
        let mut buffer = unsafe { crate::AlignedBuf::uninit(len) };
        fill(buffer.content_mut());
        return crate::psync::write_all_at_impl(file, buffer.as_ref(), offset);
    }
    SCRATCH.with_borrow_mut(|scratch| {
        // SAFETY: as above.
        let scratch = scratch
            .get_or_insert_with(|| unsafe { crate::AlignedBuf::uninit(PADDED_WRITE_RETAINED) });
        // SAFETY: as above.
        unsafe { scratch.set_len(len) };
        fill(scratch.content_mut());
        crate::psync::write_all_at_impl(file, scratch.as_ref(), offset)
    })
}

/// Test points that refuse unbuffered opens and writes of chosen paths, as a volume refuses them.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    /// The step of an unbuffered write a test refuses.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Refusal {
        /// The unbuffered open of the file.
        Open,
        /// The unbuffered writes to the file, its open allowed.
        Write,
    }

    static REFUSED: Mutex<Vec<(PathBuf, Refusal)>> = Mutex::new(Vec::new());
    /// Whether [`refuse_unbuffered`] has refused anything, so that a process that refuses nothing
    /// takes no lock.
    static ANY_REFUSED: AtomicBool = AtomicBool::new(false);

    /// Refuses `refusal` for every file at or below `path` from now on, in this process, with
    /// `ERROR_INVALID_PARAMETER` on Windows.
    pub fn refuse_unbuffered(path: &Path, refusal: Refusal) {
        REFUSED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((path.to_path_buf(), refusal));
        ANY_REFUSED.store(true, Ordering::Relaxed);
    }

    /// Whether `refusal` of `path` is refused; `false` at once where nothing is.
    #[cfg(target_family = "windows")]
    fn refuses(path: &Path, refusal: Refusal) -> bool {
        ANY_REFUSED.load(Ordering::Relaxed)
            && REFUSED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(refused, step)| *step == refusal && path.starts_with(refused))
    }

    /// Holds the list of refusals until the guard it returns is dropped.
    pub fn hold_refusals() -> std::sync::MutexGuard<'static, Vec<(PathBuf, Refusal)>> {
        REFUSED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The error a volume that refuses an unbuffered call answers: `ERROR_INVALID_PARAMETER`.
    #[cfg(target_family = "windows")]
    pub(crate) fn refused() -> std::io::Error {
        std::io::Error::from_raw_os_error(
            windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER as i32,
        )
    }

    /// Fails as a volume that refuses an unbuffered call fails ([`refused`]) where `refusal` of
    /// `path` is refused.
    #[cfg(target_family = "windows")]
    pub(crate) fn refuse(path: &Path, refusal: Refusal) -> std::io::Result<()> {
        if refuses(path, refusal) {
            return Err(refused());
        }
        Ok(())
    }

    /// Fails an unbuffered open of `path` with `options` as [`refuse`] does where
    /// [`Refusal::Open`] of it is refused, and answers whether to refuse the padded writes of the
    /// file it opens ([`crate::IoFile::write_padded_at`]): where [`Refusal::Write`] of it is.
    #[cfg(target_family = "windows")]
    pub(crate) fn refused_open(path: &Path, options: &crate::OpenOptions) -> std::io::Result<bool> {
        if !options.is_unbuffered() {
            return Ok(false);
        }
        refuse(path, Refusal::Open)?;
        Ok(refuses(path, Refusal::Write))
    }
}
