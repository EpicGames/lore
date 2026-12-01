// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::OsString;
#[cfg(target_family = "windows")]
use std::path::Path;
use std::path::PathBuf;

use crate::Stat;
use crate::clone::Kind;
use crate::pool::SyscallPool;

/// One child of a directory listing.
#[derive(Debug)]
pub struct DirEntry {
    /// The child's name within its directory, not a path.
    pub file_name: OsString,
    /// What the name refers to, with symlinks followed, or `None` where that could not be
    /// resolved: a link whose target is gone, or an entry unlinked between the listing and the
    /// stat. A listing describes what it can rather than failing over one entry.
    pub metadata: Option<Stat>,
    /// Whether the name is itself a link, which `metadata` describes the target of rather than.
    /// A caller that tracks what a name holds rather than what it points at reads this first.
    pub is_symlink: bool,
    /// The link's target text where the name is a symbolic link and its target can be read.
    pub link_target: Option<PathBuf>,
}

/// One child of a name-only listing.
#[derive(Debug)]
pub struct DirName {
    /// The child's name within its directory, not a path.
    pub file_name: OsString,
    /// What the listing says the name is, a symbolic link not followed.
    pub kind: Kind,
}

/// What a listing yields for each child: a [`DirEntry`], which describes what the name refers
/// to, or a [`DirName`], which gives only its name and kind. Not exported from the crate, so how a
/// child is made from a walk or a search record stays internal.
pub trait DirChild: Sized + Send + 'static {
    /// The child `entry` of `std`'s walk names. An error where what it is could not be read.
    fn from_std(entry: std::fs::DirEntry) -> std::io::Result<Self>;

    /// The child `record` of a search of the directory `root` lists, or `None` for `.` and `..`.
    #[cfg(target_family = "windows")]
    fn from_record(
        root: &Path,
        record: &windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW,
    ) -> Option<Self>;
}

/// Each child is stat'd on Unix, a symbolic link by path to describe its target. On Windows the
/// search's record describes it, and only a symbolic link, or a name whose last-write time
/// `SystemTime` can't hold, is stat'd.
impl DirChild for DirEntry {
    fn from_std(entry: std::fs::DirEntry) -> std::io::Result<Self> {
        Ok(resolve(entry))
    }

    #[cfg(target_family = "windows")]
    fn from_record(
        root: &Path,
        record: &windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW,
    ) -> Option<Self> {
        crate::find::entry(root, record)
    }
}

/// Nothing is stat'd but, on Unix, a child whose file system leaves its `d_type` unknown, with
/// its link not followed, as `std`'s `DirEntry::file_type` does. On Windows the search's record
/// gives the kind.
impl DirChild for DirName {
    fn from_std(entry: std::fs::DirEntry) -> std::io::Result<Self> {
        Ok(DirName {
            kind: kind_of(entry.file_type()?),
            file_name: entry.file_name(),
        })
    }

    #[cfg(target_family = "windows")]
    fn from_record(
        _root: &Path,
        record: &windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW,
    ) -> Option<Self> {
        crate::find::name(record)
    }
}

/// Entries one dispatch reads.
///
/// This is both what a dispatch buys and what the stream holds. On Unix each [`DirEntry`] is a
/// stat, so a chunk is that many stats' worth of work against one round trip to the pool —
/// enough at this size that the round trip stops showing against it. On Windows each entry is
/// decoded from a record of the directory search. On either, a chunk of entries is a bounded
/// amount to hold for a directory of any width.
const CHUNK: usize = 256;

/// The children of a directory, read a chunk at a time, each as a `T`.
///
/// Reading runs on the syscall pool, pulled as the consumer asks: the stream holds at most one
/// chunk, so a directory of any width costs the same memory, and a consumer that stops early
/// stops the walk with it. On Windows the walk is a search that queries the directory with a
/// larger buffer, and `std`'s walk only for the paths the search declines.
pub struct DirListing<T> {
    /// The walk between pulls, `None` once it has ended.
    reader: Option<Reader>,
    buffered: std::vec::IntoIter<std::io::Result<T>>,
}

/// Directory entries, each describing what its name refers to: on Unix a stat per child, which is
/// most of the work.
pub type DirStream = DirListing<DirEntry>;

/// The names of a directory's children and what each is, read without a stat per child: on Unix
/// the kind is the `d_type` the directory read returns, and on Windows the search's record gives
/// it. A consumer that needs what a link points at stats that entry.
pub type DirNames = DirListing<DirName>;

/// The walk a stream pulls its entries from.
enum Reader {
    /// `std`'s walk: every listing on Unix, and on Windows the paths the search declines.
    Std(StdReadDir),
    /// A search that queries the directory with a larger buffer.
    #[cfg(target_family = "windows")]
    Search(crate::find::Search),
}

#[cfg(not(target_family = "windows"))]
type StdReadDir = std::fs::ReadDir;

/// Boxed on Windows, where `std`'s walk holds a whole find record and lists only the paths the
/// search declines, a cold path that would otherwise make every stream as large.
#[cfg(target_family = "windows")]
type StdReadDir = Box<std::fs::ReadDir>;

/// Opens the directory at `path` and reads the first chunk of its entries.
///
/// Called on a pool thread, so opening and the first chunk are one dispatch rather than two. A
/// directory that cannot be read fails here, with the error `std::fs::read_dir` reports for it.
pub(crate) fn open<T: DirChild>(path: PathBuf) -> std::io::Result<DirListing<T>> {
    #[cfg(target_family = "windows")]
    let path = {
        let mut first = windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW::default();
        match crate::find::open(path, &mut first)? {
            crate::find::Opened::Search(search) => {
                return Ok(DirListing::holding(read_search_chunk(search, Some(&first))));
            }
            crate::find::Opened::Empty => return Ok(DirListing::holding((None, Vec::new()))),
            crate::find::Opened::Declined(path) => path,
        }
    };
    let reader = std::fs::read_dir(path)?;
    #[cfg(target_family = "windows")]
    let reader = Box::new(reader);
    Ok(DirListing::holding(read_std_chunk(reader)))
}

impl<T: DirChild> DirListing<T> {
    /// The stream holding `chunk`, with the walk that continues it.
    fn holding((reader, chunk): (Option<Reader>, Vec<std::io::Result<T>>)) -> Self {
        DirListing {
            reader,
            buffered: chunk.into_iter(),
        }
    }

    /// The next entry, or `None` once the directory is exhausted.
    ///
    /// An entry the walk could not read is yielded as an error rather than skipped, leaving a
    /// consumer to decide: a listing may reasonably ignore one, and a scan deciding what changed
    /// may not, since skipping is indistinguishable from the name not being there.
    pub async fn next(&mut self) -> Option<std::io::Result<T>> {
        loop {
            if let Some(entry) = self.buffered.next() {
                return Some(entry);
            }
            let reader = self.reader.take()?;
            let (reader, chunk) = SyscallPool::global()
                .submit_read(move || read_chunk(reader))
                .await;
            if chunk.is_empty() {
                return None;
            }
            self.reader = reader;
            self.buffered = chunk.into_iter();
        }
    }
}

/// Reads up to [`CHUNK`] entries, handing the walk back when it has more to give.
fn read_chunk<T: DirChild>(reader: Reader) -> (Option<Reader>, Vec<std::io::Result<T>>) {
    match reader {
        Reader::Std(reader) => read_std_chunk(reader),
        #[cfg(target_family = "windows")]
        Reader::Search(search) => read_search_chunk(search, None),
    }
}

/// Reads up to [`CHUNK`] entries from `std`'s walk.
fn read_std_chunk<T: DirChild>(
    mut reader: StdReadDir,
) -> (Option<Reader>, Vec<std::io::Result<T>>) {
    let mut chunk = Vec::with_capacity(CHUNK);
    for _ in 0..CHUNK {
        let Some(entry) = reader.next() else {
            return (None, chunk);
        };
        chunk.push(entry.and_then(T::from_std));
    }
    (Some(Reader::Std(reader)), chunk)
}

/// Reads up to [`CHUNK`] entries from a search, starting with `first` where it has just opened.
#[cfg(target_family = "windows")]
fn read_search_chunk<T: DirChild>(
    mut search: crate::find::Search,
    first: Option<&windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW>,
) -> (Option<Reader>, Vec<std::io::Result<T>>) {
    let mut chunk = Vec::with_capacity(CHUNK);
    let more = search.fill(first, &mut chunk, CHUNK);
    (more.then_some(Reader::Search(search)), chunk)
}

/// Describes what a name refers to, following a link to its target.
fn resolve(entry: std::fs::DirEntry) -> DirEntry {
    let path = entry.path();
    let (metadata, is_symlink) = match entry.metadata() {
        // `DirEntry::metadata` does not follow links, so a link is stat'd again by path to
        // describe the target the name stands for.
        Ok(metadata) if metadata.is_symlink() => (crate::psync::std_stat(&path).ok(), true),
        Ok(metadata) => (Some(Stat::from(&metadata)), false),
        Err(_) => (None, false),
    };
    DirEntry {
        file_name: entry.file_name(),
        metadata,
        is_symlink,
        link_target: is_symlink.then(|| std::fs::read_link(path).ok()).flatten(),
    }
}

/// What `file_type` says an entry is, a symbolic link not followed.
pub(crate) fn kind_of(file_type: std::fs::FileType) -> Kind {
    if file_type.is_symlink() {
        Kind::Symlink
    } else if file_type.is_dir() {
        Kind::Directory
    } else if file_type.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}
