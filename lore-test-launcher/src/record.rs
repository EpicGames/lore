// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The record of one test binary cargo asked the runner to run, and the spool directory that
//! holds the records of a run and the list of the test binaries cargo built.
//!
//! A record file is a sequence of fields, each ended by a NUL byte: a magic field, the sequence
//! number, the binary's path, the working directory, the number of arguments and the arguments,
//! the number of environment variables and each name and value. No field can hold a NUL byte
//! itself, since the operating system passes paths, arguments and environment variables as
//! NUL-terminated strings. The list of test binaries is a sequence of paths, each ended by a NUL
//! byte.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// The environment variable that names the spool directory to the runner shim.
pub const SPOOL_VAR: &str = "LORE_TEST_LAUNCHER_SPOOL";

const MAGIC: &[u8] = b"lore-test-launcher record 1";
const RECORD_EXTENSION: &str = "rec";
/// The spool's list of the test binaries cargo built.
const TEST_BINARIES: &str = "test-binaries";
/// The lock the launcher holds until it has written the list of test binaries.
const TEST_BINARIES_LOCK: &str = "test-binaries.lock";

/// Why a record could not be made, written or read.
#[derive(Debug)]
pub enum RecordError {
    /// The shim could not read the directory cargo ran it in.
    CurrentDir(io::Error),
    /// A path, argument or variable is not valid Unicode, which a record holds on this platform.
    NotUnicode(OsString),
    /// A file or directory of the spool could not be read, written or renamed: `action` says which.
    Io {
        action: SpoolAction,
        path: PathBuf,
        source: io::Error,
    },
    /// The record file, or the list of test binaries, at `path` is malformed.
    InFile { path: PathBuf, malformed: Malformed },
}

/// What [`RecordError::Io`] did with the spool when it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpoolAction {
    /// Writing a record's temporary file.
    WriteRecord,
    /// Renaming a record's temporary file to its final name.
    RenameRecord,
    /// Listing the spool directory.
    ReadSpool,
    /// Reading a record file.
    ReadRecord,
    /// Creating, opening or taking the lock of the list of test binaries.
    LockTestBinaries,
    /// Writing the list of test binaries.
    WriteTestBinaries,
    /// Reading the list of test binaries.
    ReadTestBinaries,
}

impl fmt::Display for SpoolAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SpoolAction::WriteRecord => "write the record",
            SpoolAction::RenameRecord => "rename the record to",
            SpoolAction::ReadSpool => "read the spool",
            SpoolAction::ReadRecord => "read the record",
            SpoolAction::LockTestBinaries => "lock the list of test binaries",
            SpoolAction::WriteTestBinaries => "write the list of test binaries",
            SpoolAction::ReadTestBinaries => "read the list of test binaries",
        })
    }
}

/// How bytes fail to be a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    /// The last byte is not the NUL byte that ends every field.
    NoFinalNul,
    /// A field the record needs is missing.
    EndsEarly,
    /// The first field is not this launcher's magic: another program's file, or another version's.
    OtherFormat,
    /// A field that holds a number holds something else.
    Number,
    /// A field is not UTF-8, which a record holds on this platform.
    NotUtf8,
    /// Fields follow the last one the record holds.
    FieldsPastEnd,
}

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Malformed::NoFinalNul => "the record does not end with a NUL byte",
            Malformed::EndsEarly => "the record ends early",
            Malformed::OtherFormat => "the file is not a record of this launcher's version",
            Malformed::Number => "the record holds a malformed number",
            Malformed::NotUtf8 => "the record holds a field that is not UTF-8",
            Malformed::FieldsPastEnd => "the record has fields past its end",
        })
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordError::CurrentDir(err) => write!(f, "cannot read the current directory: {err}"),
            RecordError::NotUnicode(text) => write!(
                f,
                "{text:?} is not valid Unicode, which a record holds on this platform"
            ),
            RecordError::Io {
                action,
                path,
                source,
            } => write!(f, "cannot {action} {}: {source}", path.display()),
            RecordError::InFile { path, malformed } => {
                write!(f, "cannot read {}: {malformed}", path.display())
            }
        }
    }
}

impl std::error::Error for RecordError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RecordError::CurrentDir(source) | RecordError::Io { source, .. } => Some(source),
            RecordError::NotUnicode(_) | RecordError::InFile { .. } => None,
        }
    }
}

/// How cargo would have run one test binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Orders the records of a run as cargo made them: nanoseconds since the Unix epoch.
    pub sequence: u128,
    pub exe: PathBuf,
    /// The arguments cargo passed: the test name filter and the libtest options.
    pub args: Vec<OsString>,
    /// The working directory cargo ran the binary in, its package's directory.
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
}

impl Record {
    /// The value of the environment variable `name` in the record, when it is set and UTF-8. Names
    /// match as the operating system compares them: regardless of ASCII case on Windows.
    pub fn env_var(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(key, _)| env_names_match(key, name))
            .and_then(|(_, value)| value.to_str())
    }

    /// The environment to run the recorded binary in: the one cargo gave it, without
    /// [`SPOOL_VAR`], and with `rust_test_threads` as `RUST_TEST_THREADS` in place of the value
    /// cargo ran it with, or without the variable where that is `None`. Names match as in
    /// [`Record::env_var`].
    pub fn child_env(&self, rust_test_threads: Option<&OsStr>) -> Vec<(OsString, OsString)> {
        self.env
            .iter()
            .filter(|(name, _)| {
                !env_names_match(name, SPOOL_VAR) && !env_names_match(name, "RUST_TEST_THREADS")
            })
            .cloned()
            .chain(
                rust_test_threads
                    .map(|value| (OsString::from("RUST_TEST_THREADS"), value.to_owned())),
            )
            .collect()
    }
}

/// Whether the environment variable names `key` and `name` name the same variable, as the
/// operating system compares them: regardless of ASCII case on Windows, exactly elsewhere.
fn env_names_match(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.eq_ignore_ascii_case(name)
    } else {
        key == name
    }
}

/// The record of the test binary `exe` run with `args` by this process: its working directory,
/// its environment and the current time.
pub fn capture(exe: PathBuf, args: Vec<OsString>) -> Result<Record, RecordError> {
    // The shim records the directory cargo ran it in; it is a process of its own, not a call
    // that runs on behalf of another process.
    #[allow(clippy::disallowed_methods)]
    let cwd = std::env::current_dir().map_err(RecordError::CurrentDir)?;
    let sequence = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    Ok(Record {
        sequence,
        exe,
        args,
        cwd,
        env: std::env::vars_os().collect(),
    })
}

/// The bytes of the record file for `record`.
pub fn encode(record: &Record) -> Result<Vec<u8>, RecordError> {
    let mut out = Vec::new();
    push_field(&mut out, MAGIC);
    push_field(&mut out, record.sequence.to_string().as_bytes());
    push_field(&mut out, os_bytes(record.exe.as_os_str())?);
    push_field(&mut out, os_bytes(record.cwd.as_os_str())?);
    push_field(&mut out, record.args.len().to_string().as_bytes());
    for arg in &record.args {
        push_field(&mut out, os_bytes(arg)?);
    }
    push_field(&mut out, record.env.len().to_string().as_bytes());
    for (name, value) in &record.env {
        push_field(&mut out, os_bytes(name)?);
        push_field(&mut out, os_bytes(value)?);
    }
    Ok(out)
}

fn push_field(out: &mut Vec<u8>, field: &[u8]) {
    out.extend_from_slice(field);
    out.push(0);
}

/// The record a record file holds, or how the bytes fail to be a whole record.
pub fn decode(bytes: &[u8]) -> Result<Record, Malformed> {
    let body = bytes.strip_suffix(&[0]).ok_or(Malformed::NoFinalNul)?;
    let mut fields = body.split(|&byte| byte == 0);
    let mut next = || fields.next().ok_or(Malformed::EndsEarly);
    if next()? != MAGIC {
        return Err(Malformed::OtherFormat);
    }
    let sequence = parse_number(next()?)?;
    let exe = PathBuf::from(os_string(next()?)?);
    let cwd = PathBuf::from(os_string(next()?)?);
    let arg_count: usize = parse_number(next()?)?;
    let args = (0..arg_count)
        .map(|_| os_string(next()?))
        .collect::<Result<Vec<_>, _>>()?;
    let env_count: usize = parse_number(next()?)?;
    let env = (0..env_count)
        .map(|_| Ok((os_string(next()?)?, os_string(next()?)?)))
        .collect::<Result<Vec<_>, Malformed>>()?;
    if next().is_ok() {
        return Err(Malformed::FieldsPastEnd);
    }
    Ok(Record {
        sequence,
        exe,
        args,
        cwd,
        env,
    })
}

fn parse_number<T: std::str::FromStr>(field: &[u8]) -> Result<T, Malformed> {
    std::str::from_utf8(field)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or(Malformed::Number)
}

#[cfg(unix)]
fn os_bytes(text: &OsStr) -> Result<&[u8], RecordError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(text.as_bytes())
}

#[cfg(not(unix))]
fn os_bytes(text: &OsStr) -> Result<&[u8], RecordError> {
    text.to_str()
        .map(str::as_bytes)
        .ok_or_else(|| RecordError::NotUnicode(text.to_owned()))
}

#[cfg(unix)]
fn os_string(field: &[u8]) -> Result<OsString, Malformed> {
    use std::os::unix::ffi::OsStrExt;
    Ok(OsStr::from_bytes(field).to_owned())
}

#[cfg(not(unix))]
fn os_string(field: &[u8]) -> Result<OsString, Malformed> {
    std::str::from_utf8(field)
        .ok()
        .map(OsString::from)
        .ok_or(Malformed::NotUtf8)
}

/// Writes `record` into the spool directory `spool`. It writes a temporary file and renames it,
/// so a reader of the spool sees each record whole or not at all.
pub fn write_to_spool(spool: &Path, record: &Record) -> Result<(), RecordError> {
    let name = format!("{}-{}", record.sequence, std::process::id());
    let temporary = spool.join(format!("{name}.tmp"));
    let final_path = spool.join(format!("{name}.{RECORD_EXTENSION}"));
    fs::write(&temporary, encode(record)?).map_err(|source| RecordError::Io {
        action: SpoolAction::WriteRecord,
        path: temporary.clone(),
        source,
    })?;
    fs::rename(&temporary, &final_path).map_err(|source| RecordError::Io {
        action: SpoolAction::RenameRecord,
        path: final_path,
        source,
    })
}

/// The records in `spool` whose file names are not in `seen`, ordered by sequence number. Adds
/// their names to `seen`. A record that cannot be read is an `Err` naming its file.
pub fn read_new_records(
    spool: &Path,
    seen: &mut HashSet<OsString>,
) -> Result<Vec<Result<Record, RecordError>>, RecordError> {
    let spool_error = |source| RecordError::Io {
        action: SpoolAction::ReadSpool,
        path: spool.to_path_buf(),
        source,
    };
    let entries = fs::read_dir(spool).map_err(spool_error)?;
    let mut records = Vec::new();
    for entry in entries {
        let path = entry.map_err(spool_error)?.path();
        if path.extension() != Some(OsStr::new(RECORD_EXTENSION)) {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        if !seen.insert(name.to_owned()) {
            continue;
        }
        let record = match fs::read(&path) {
            Ok(bytes) => decode(&bytes).map_err(|malformed| RecordError::InFile {
                path: path.clone(),
                malformed,
            }),
            Err(source) => Err(RecordError::Io {
                action: SpoolAction::ReadRecord,
                path,
                source,
            }),
        };
        records.push(record);
    }
    records.sort_by_key(|record| record.as_ref().map_or(0, |record| record.sequence));
    Ok(records)
}

/// Creates the lock of the list of test binaries in the spool `spool` and takes it, so that the
/// runner shim waits for the list ([`test_binaries`]) until the launcher has written it
/// ([`write_test_binaries`]) and releases the lock.
pub fn lock_test_binaries(spool: &Path) -> Result<File, RecordError> {
    let path = spool.join(TEST_BINARIES_LOCK);
    let lock_error = |source| RecordError::Io {
        action: SpoolAction::LockTestBinaries,
        path: path.clone(),
        source,
    };
    let file = File::create(&path).map_err(lock_error)?;
    file.lock().map_err(lock_error)?;
    Ok(file)
}

/// Writes the list of the test binaries cargo built, `test_binaries`, into the spool `spool`. It
/// writes a temporary file and renames it, so a reader sees the whole list or none.
pub fn write_test_binaries(spool: &Path, test_binaries: &[PathBuf]) -> Result<(), RecordError> {
    let mut list = Vec::new();
    for exe in test_binaries {
        push_field(&mut list, os_bytes(exe.as_os_str())?);
    }
    let final_path = spool.join(TEST_BINARIES);
    let temporary = spool.join(format!("{TEST_BINARIES}.tmp"));
    let write_error = |path: &Path, source| RecordError::Io {
        action: SpoolAction::WriteTestBinaries,
        path: path.to_path_buf(),
        source,
    };
    fs::write(&temporary, list).map_err(|source| write_error(&temporary, source))?;
    fs::rename(&temporary, &final_path).map_err(|source| write_error(&final_path, source))
}

/// The test binaries cargo built, from the list in the spool `spool`. Waits while the launcher
/// holds the list's lock, which it releases once cargo's build has finished and the list is
/// written; a list that is missing then is an error, since the launcher could not write it.
pub fn test_binaries(spool: &Path) -> Result<Vec<PathBuf>, RecordError> {
    let lock_path = spool.join(TEST_BINARIES_LOCK);
    let lock_error = |source| RecordError::Io {
        action: SpoolAction::LockTestBinaries,
        path: lock_path.clone(),
        source,
    };
    let lock = File::open(&lock_path).map_err(lock_error)?;
    lock.lock_shared().map_err(lock_error)?;
    let path = spool.join(TEST_BINARIES);
    let bytes = fs::read(&path).map_err(|source| RecordError::Io {
        action: SpoolAction::ReadTestBinaries,
        path: path.clone(),
        source,
    })?;
    bytes
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| os_string(field).map(PathBuf::from))
        .collect::<Result<_, _>>()
        .map_err(|malformed| RecordError::InFile { path, malformed })
}
