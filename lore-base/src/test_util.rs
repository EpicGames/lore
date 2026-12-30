// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Temporary directories and files for the tests, [`file_identity`], which tells a file written in
//! place from one replaced, [`CLOSED_PORT`], a loopback port that refuses connections, and
//! [`allocations`], the process's allocation count where an interposer counts them,
//! [`own_process`], which runs a test in a process of its own, and [`child`], which waits for child
//! processes up to a bound.
//!
//! [`TempDir`], and [`TempFile`] for a single file, are the only way a test asks
//! for scratch space on disk. Names carry a random suffix, so a test is isolated
//! from every other test and from a second run on the same machine, and removal
//! happens in `Drop`, so it happens whether the test passes, fails an assertion,
//! or returns early.
//!
//! Hand-building a path under [`std::env::temp_dir`] gives up both of those, and
//! removing a directory on the last line of a test body gives up the second: a
//! failing assertion panics before reaching that line.
//!
//! Three environment variables change how the tests use the disk. Each is read
//! once per process, and any value but an empty one sets it:
//!
//! - `LORE_KEEP_TEST_DATA` ([`keep_test_data`]) keeps the directories instead of
//!   removing them. The prefix is all there is to go on when picking one out
//!   afterwards, so make it name the test where several in a module would
//!   otherwise share one.
//! - `LORE_TEST_STORES_ON_DISK` ([`stores_on_disk`]) puts the stores of the
//!   `lore-revision` test fixtures that keep them in memory on disk, in the
//!   repository's `.lore` directory, so their tests run on the on-disk store path.
//!   No CI run sets it: run `LORE_TEST_STORES_ON_DISK=1 cargo unit` by hand.
//! - `LORE_TEST_DISK_DIR` ([`disk_dir`]) names the directory [`TempDir::on_disk`]
//!   makes its directories in, for a run whose system temp directory is on a
//!   file system that lacks what a test needs, such as a tmpfs. It lies outside
//!   any Lore working tree, as some of the tests make instances in it.
//!
//! [`EXTERNAL_ROOT_ON_TMPFS_VAR`] is for a process a test starts, and is read at each call.
//!
//! A process that asks for scratch space through either arms the checks only tests run
//! ([`arm_test_checks`], [`test_checks_armed`]), so that they stay off in a process no test runs
//! in.
//!
//! Behind the `test-util` feature, which the crates whose tests need it enable
//! from their dev-dependencies, so none of this reaches a normal build.

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub mod child;
pub mod own_process;

/// Whether [`arm_test_checks`] has run in this process.
static TEST_CHECKS_ARMED: AtomicBool = AtomicBool::new(false);

/// Arms, for the rest of the process, the checks only tests run, such as the store lock's count
/// of the operations a span covers. Making a [`TempDir`] or a [`TempFile`] arms them, and so must
/// a process a test starts that makes neither. No shipped binary calls it.
pub fn arm_test_checks() {
    TEST_CHECKS_ARMED.store(true, Ordering::Relaxed);
}

/// Whether [`arm_test_checks`] has run in this process. One relaxed load.
#[inline]
pub fn test_checks_armed() -> bool {
    TEST_CHECKS_ARMED.load(Ordering::Relaxed)
}

/// The environment variable that keeps test directories on disk.
pub const KEEP_TEST_DATA_VAR: &str = "LORE_KEEP_TEST_DATA";

/// Whether this process should leave its test directories behind.
///
/// Read once. The variable is read from `Drop`, where there is nothing useful to
/// do about a mid-run change, and a test that set or cleared it partway through
/// would otherwise have some directories removed and others kept. Any value but an
/// empty one keeps them, `0` included: being generous costs a stale directory, and
/// being strict costs the evidence someone set the variable to collect.
pub fn keep_test_data() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| is_set(KEEP_TEST_DATA_VAR))
}

/// The environment variable that puts the test fixtures' stores on disk.
const STORES_ON_DISK_VAR: &str = "LORE_TEST_STORES_ON_DISK";

/// Whether the test fixtures that keep a repository's stores in memory put them on disk instead.
///
/// Read once, so every fixture of a run makes the same choice.
pub fn stores_on_disk() -> bool {
    static ON_DISK: OnceLock<bool> = OnceLock::new();
    *ON_DISK.get_or_init(|| is_set(STORES_ON_DISK_VAR))
}

/// The environment variable that names the directory [`TempDir::on_disk`] makes its directories in.
pub const DISK_DIR_VAR: &str = "LORE_TEST_DISK_DIR";

/// The directory [`DISK_DIR_VAR`] names, or `None` where it names none.
///
/// Read once, so every directory a process makes on the disk is on the same one.
pub fn disk_dir() -> Option<&'static Path> {
    static DISK_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DISK_DIR
        .get_or_init(|| value_of(DISK_DIR_VAR).map(PathBuf::from))
        .as_deref()
}

/// The environment variable that makes a process accept a tmpfs as the volume of the external root,
/// for a test that starts `lore` or its service as a process of its own.
/// [`crate::env::external_root_on_tmpfs`] reads it.
pub const EXTERNAL_ROOT_ON_TMPFS_VAR: &str = "LORE_TEST_EXTERNAL_ROOT_ON_TMPFS";

/// Whether the environment variable `name` holds a value other than an empty one.
///
/// Unset and empty both mean unset; anything else, including the `0` a shell script might pass,
/// means set.
pub fn is_set(name: &str) -> bool {
    value_of(name).is_some()
}

/// The value of the environment variable `name`, or `None` where it is unset or empty.
fn value_of(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// The canonical form of `path`, without a Windows verbatim prefix.
///
/// Canonicalizing resolves the symlink the system temp directory is on macOS, so
/// a path a test built compares equal to one the code under test reports back.
/// On Windows it also returns the `\\?\` form, which is not the spelling the
/// rest of the system produces: APIs that treat a verbatim path as
/// already-normalized behave differently on one, and a test holding one is
/// testing a path shape it would never otherwise see. Only the prefix is
/// dropped; a UNC or long path keeps it, since removing it there changes which
/// file the path names.
fn canonical_without_verbatim(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path)
        .unwrap_or_else(|error| panic!("Failed to canonicalize {path:?}: {error}"));
    #[cfg(target_family = "windows")]
    {
        if let Some(text) = canonical.to_str()
            && let Some(stripped) = text.strip_prefix(r"\\?\")
            // `\\?\UNC\server\share` needs the prefix to stay a UNC path, and a
            // drive path is the only shape that reads the same without it.
            && stripped.len() >= 2
            && stripped.as_bytes()[1] == b':'
        {
            return PathBuf::from(stripped);
        }
    }
    canonical
}

/// A uniquely named directory, under the system temp directory unless the test
/// asks for another place, removed when this value is dropped.
///
/// Hold it for as long as the paths under it are in use: the directory goes when
/// the last owner drops it, so binding it to `_` removes it immediately, while
/// binding it to a name starting with `_` keeps it for the rest of the scope.
#[derive(Debug)]
pub struct TempDir {
    /// `None` only after `LORE_KEEP_TEST_DATA` has taken the directory out of
    /// the guard's hands in `Drop`.
    inner: Option<tempfile::TempDir>,
    /// Resolved once at construction rather than through `inner` on every call:
    /// `path()` has to keep working after `Drop` has taken `inner`.
    path: PathBuf,
}

impl TempDir {
    /// Creates a directory named `<prefix><random>` under the system temp
    /// directory.
    ///
    /// Give `prefix` the test's or module's name, ending in `-`: it is what
    /// identifies the directory under `LORE_KEEP_TEST_DATA`, and what someone
    /// looking at a stale directory has to work back from.
    pub fn new(prefix: &str) -> Self {
        Self::created(tempfile::Builder::new().prefix(prefix).tempdir())
    }

    /// Creates a directory named `<prefix><random>` under `parent`, for a test that needs its
    /// scratch space on a particular volume.
    pub fn new_in(parent: &Path, prefix: &str) -> Self {
        Self::created(tempfile::Builder::new().prefix(prefix).tempdir_in(parent))
    }

    /// Creates a directory named `<prefix><random>` in the one [`DISK_DIR_VAR`] names, or under
    /// the system temp directory where it names none, for a test that needs what the file system
    /// of a normal disk has and a tmpfs may lack, such as holes or file cloning.
    pub fn on_disk(prefix: &str) -> Self {
        match disk_dir() {
            Some(parent) => Self::new_in(parent, prefix),
            None => Self::new(prefix),
        }
    }

    fn created(made: std::io::Result<tempfile::TempDir>) -> Self {
        let inner =
            made.unwrap_or_else(|error| panic!("Failed to create a temp directory: {error}"));
        arm_test_checks();
        // The guard still removes the directory by its own path; both name the
        // same directory.
        let path = canonical_without_verbatim(inner.path());
        Self {
            inner: Some(inner),
            path,
        }
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path to `name` inside the directory. Nothing is created.
    ///
    /// For a test that wants several named files under one guard; [`TempFile`]
    /// covers a single file on its own.
    pub fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if keep_test_data()
            && let Some(inner) = self.inner.take()
        {
            // `keep` consumes the guard without removing anything, which is the
            // whole mechanism; dropping it instead would delete the directory.
            let _ = inner.keep();
        }
        // Otherwise `inner` drops here and removes the tree, ignoring errors.
        // Silence is deliberate: this runs while unwinding from a failed
        // assertion as often as from a passing test, and panicking in a drop
        // during a panic aborts the process, which would replace the assertion
        // message with a far less useful one.
    }
}

/// A uniquely named file under the system temp directory, removed when this
/// value is dropped.
///
/// For the tests that need a file rather than a tree — a payload to upload, a
/// certificate to point a config at.
#[derive(Debug)]
pub struct TempFile {
    inner: Option<tempfile::NamedTempFile>,
    path: PathBuf,
}

impl TempFile {
    /// Creates a file named `<prefix><random>` holding `contents`.
    pub fn with_contents(prefix: &str, contents: &[u8]) -> Self {
        use std::io::Write as _;

        let mut inner = tempfile::Builder::new()
            .prefix(prefix)
            .tempfile()
            .unwrap_or_else(|error| panic!("Failed to create a temp file: {error}"));
        // Written through the handle that is already open. Opening the same path
        // a second time would depend on the share mode of the first open, which
        // is a Windows question worth not having.
        inner
            .as_file_mut()
            .write_all(contents)
            .unwrap_or_else(|error| panic!("Failed to write {:?}: {error}", inner.path()));
        arm_test_checks();
        let path = canonical_without_verbatim(inner.path());
        Self {
            inner: Some(inner),
            path,
        }
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempFile {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if keep_test_data()
            && let Some(inner) = self.inner.take()
        {
            // Errors are ignored: this drop runs while unwinding from a failed
            // assertion as often as from a passing test, and panicking there
            // aborts the process, which would replace the assertion message
            // with a far less useful one.
            let _ = inner.keep();
        }
    }
}

/// The identity of the file at `path`: its device and inode on Unix, its volume serial number and
/// file index on Windows. A file written in place keeps its identity, and a file renamed over
/// `path` brings its own.
pub fn file_identity(path: &Path) -> (u64, u64) {
    #[cfg(target_family = "unix")]
    {
        use std::os::unix::fs::MetadataExt as _;

        let metadata = std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("Failed to stat {path:?}: {error}"));
        (metadata.dev(), metadata.ino())
    }
    #[cfg(target_family = "windows")]
    {
        use std::os::windows::io::AsRawHandle as _;

        use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
        use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;

        let file = std::fs::File::open(path)
            .unwrap_or_else(|error| panic!("Failed to open {path:?}: {error}"));
        // SAFETY: all zeroes is a valid `BY_HANDLE_FILE_INFORMATION`, which the call writes through
        // a handle open for the call.
        let (queried, info) = unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            let queried = GetFileInformationByHandle(file.as_raw_handle(), &raw mut info);
            (queried, info)
        };
        assert_ne!(
            queried,
            0,
            "Failed to query {path:?}: {}",
            std::io::Error::last_os_error()
        );
        (
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    }
}

/// A loopback port that refuses connections: port 1, which nothing on a test host listens on, and
/// which a listener bound to port 0 is never handed. A port that is bound but never listens isn't
/// enough: Linux refuses a connection to it, but macOS drops it, and the connection times out.
pub const CLOSED_PORT: u16 = 1;

/// `<scheme>://127.0.0.1:<CLOSED_PORT>`, a URL whose connections are refused.
pub fn closed_port_url(scheme: &str) -> String {
    format!("{scheme}://127.0.0.1:{CLOSED_PORT}")
}

/// The tasks the process has made so far through `spawned_blocking_task`, whether the blocking pool
/// runs them or a thread of their own does.
pub fn blocking_spawns() -> usize {
    crate::runtime::BLOCKING_SPAWNS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The allocations the process has made so far, as the `scripts/allocations/allocount.c`
/// interposer counts them, or `None` where nothing counts them: the interposer isn't preloaded, or
/// `LORE_ALLOCATOR` doesn't select the system allocator, without which the global allocator is
/// rpmalloc, which takes its pages from `mmap` and never calls `malloc`.
///
/// The counter is resolved at run time rather than linked, so a test builds and runs without the
/// interposer. The environment is read without allocating, by the allocator's own selection
/// (`allocator::system_allocator_selected`), so a count taken after a measured window adds nothing
/// to the window.
#[cfg(target_os = "linux")]
pub fn allocations() -> Option<u64> {
    type Total = unsafe extern "C" fn() -> u64;
    if !crate::allocator::system_allocator_selected() {
        return None;
    }
    // SAFETY: the name is a NUL-terminated literal.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"allocount_total".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: `allocount_total` in `allocount.c` takes nothing and returns an `unsigned long long`.
    let total = unsafe { std::mem::transmute::<*mut libc::c_void, Total>(symbol) };
    // SAFETY: the counter reads atomics and has no precondition.
    Some(unsafe { total() })
}

/// Nothing counts allocations off Linux, since the interposer forwards to glibc's allocator.
#[cfg(not(target_os = "linux"))]
pub fn allocations() -> Option<u64> {
    None
}
