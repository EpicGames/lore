use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::CString;
use std::path::Path;

use dashmap::DashSet;
use lore_base::types::Address;
use lore_error_set::ForwardStrict;
use lore_error_set::WrapInternal;

use crate::fs::filesystem_provider::FileInfo;
use crate::fs::swfs::across_threads::sorted_across_threads;
use crate::fs::swfs::api_interface::swfs_api::SWFSThawFlag_SourceOnly;
use crate::fs::swfs::file::SwfsFile;
use crate::fs::swfs::frozen_files::FrozenFile;
use crate::fs::swfs::frozen_files::moved_sources_in;
use crate::fs::swfs::mount_io::MountIo;
use crate::fs::swfs::mount_resources::SwfsWorkError;
use crate::fs::swfs::paths::RelativePathKey;
use crate::fs::swfs::paths::SwfsPath;
use crate::fs::swfs::paths::rest_below_exactly;
use crate::fs::swfs::paths::self_and_ancestors;
use crate::fs::swfs::served_tree::Served;
use crate::fs::swfs::served_tree::ServedCursor;
use crate::fs::swfs::served_tree::ServedTree;
use crate::state::file_modified_time;
use crate::util::path::RelativePath;

/// What `served` serves at `path`, which is nothing rather than an error where it serves nothing.
pub async fn tracked_file_info(
    served: &ServedTree,
    path: &RelativePath,
) -> Result<FileInfo, SwfsWorkError> {
    match served
        .resolve(path)
        .await
        .internal("Unable to find file node")?
    {
        None => Ok(FileInfo::NotExist),
        Some(Served::Node {
            repository, node, ..
        }) if !node.is_directory() => {
            let mtime = file_modified_time(repository, path).await;
            Ok(FileInfo::from_node_and_mtime(&node, mtime))
        }
        Some(_) => Ok(FileInfo::Directory),
    }
}

/// The removed paths a thaw is told of, by what removed them.
#[derive(Default)]
pub struct ThawRemovals {
    /// Paths not named where the served tree holds nothing there: those SWFS holds deleted, which
    /// the user deleted and no commit took in, the directories the operation removed from the
    /// mount itself, and those a commit deleted where SWFS froze something since, the user's.
    pub held_deleted: HashSet<RelativePathKey>,
    /// What a commit removed that SWFS lists as deleted, spelled as SWFS lists it: the files it
    /// deleted, the deleted directories they lay in, what lay below a directory it deleted whole,
    /// and where the files it took in renamed came from.
    pub committed: HashSet<RelativePathKey>,
}

/// The deletions SWFS lists, each under its lowercase path and spelled as SWFS lists it.
pub type ListedDeletions = HashMap<String, RelativePath>;

/// Notes in `removals` what a commit's thaw names of what the commit removed: each path in
/// `removals.committed`.
///
/// Only a deletion SWFS lists (`listed`) is named, in SWFS's spelling: an entry naming one
/// commits it, and one naming any other path has nothing to clear, so SWFS makes an empty file
/// there. A file the commit removed (`removed`) is named where SWFS lists it, or else by the
/// nearest directory above it SWFS lists, as where the user deleted that directory whole. Every
/// deletion SWFS lists at or below a directory the commit deleted whole (`removed_trees`) is
/// named, as the directory's entry commits nothing below it. A path SWFS `froze` something at
/// since holds the user's, so it goes to `removals.held_deleted` and is not named.
pub fn name_committed_removals(
    removals: &mut ThawRemovals,
    listed: &ListedDeletions,
    removed: impl IntoIterator<Item = RelativePath>,
    removed_trees: &[RelativePath],
    froze: impl Fn(&RelativePath) -> bool,
) {
    let name = |removals: &mut ThawRemovals, listed: &RelativePath| {
        let key = RelativePathKey(listed.clone());
        if froze(listed) {
            removals.held_deleted.insert(key);
        } else {
            removals.committed.insert(key);
        }
    };
    if !removed_trees.is_empty() {
        let trees: HashSet<&str> = removed_trees
            .iter()
            .map(RelativePath::as_lowercase_str)
            .collect();
        for (lowercase, path) in listed {
            if self_and_ancestors(lowercase).any(|at| trees.contains(at)) {
                name(removals, path);
            }
        }
    }
    for path in removed {
        if froze(&path) {
            removals.held_deleted.insert(RelativePathKey(path));
            continue;
        }
        if let Some(listed) =
            self_and_ancestors(path.as_lowercase_str()).find_map(|at| listed.get(at))
        {
            name(removals, listed);
        }
    }
}

/// Whether the mount holds something at `path`, asked with a permit from the bound on syscalls on a
/// mount (ADR-00035).
async fn mount_holds(path: &Path) -> bool {
    let _permit = MountIo::global().permit().await;
    lore_io::IoDriver::global().metadata(path).await.is_ok()
}

/// Names, for the thaw `files` describes, each path SWFS still reads a moved file at where the
/// source changes with the thaw, as an entry that says only that (`SWFSThawFlag_SourceOnly`).
/// SWFS copies the moved file's bytes before it takes a thaw that names its source path
/// (`swfsThaw` in `swfs.h`), so the file keeps what it held. The source changes at a path where
/// `served`, which the thaw describes from, holds another file there than `described`, which the
/// mount last described, or none.
///
/// `listed` is SWFS's modified list, which gives a moved file its source path
/// ([`source_paths_in`]). Such a path is named unless the thaw names it already (`named`, from
/// [`written_files`]). A path the operation wrote is not always named: one it removed that the
/// mount holds nothing at is left out, which is where a moved file's source path is once the
/// user has made nothing new there.
///
/// A file below a moved directory has no entry of its own in the list: the list gives the
/// directory's source path, and SWFS reads each file below it at that path and the rest of the
/// file's own. So each of `written_paths`, which the operation wrote, at or below the source path
/// of a moved directory is compared too. Until the move is committed SWFS takes an entry that
/// describes such a path as describing the moved file, which would then take the source's new
/// state. So where the mount, at `mount_path`, holds nothing at the path, the entry that
/// describes it is taken out of `files` and `named`, and the path is named as source-only in its
/// place. Where the mount holds something there, the user made it, and its entry stays.
///
/// Only those paths are compared, however many the operation changed.
///
/// [`source_paths_in`]: crate::fs::swfs::frozen_files::source_paths_in
pub async fn source_only_files(
    files: &mut Vec<SwfsFile>,
    named: &mut Vec<RelativePath>,
    listed: &[FrozenFile],
    described: &ServedTree,
    served: &ServedTree,
    mount_path: &Path,
    written_paths: &DashSet<RelativePathKey>,
) -> Result<(), SwfsWorkError> {
    let mut moved_files = Vec::new();
    let mut moved_directories = HashSet::new();
    for (file, source) in moved_sources_in(listed) {
        if file.is_directory {
            moved_directories.insert(source.as_lowercase_str().to_owned());
        } else {
            moved_files.push(source);
        }
    }
    if moved_files.is_empty() && moved_directories.is_empty() {
        return Ok(());
    }
    // Sorted, so each path is resolved from the directory it shares with the one before it
    // rather than from the root, and the thaw names them in one order.
    moved_files.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut change = SourceChange {
        described: ServedCursor::new(described),
        served: ServedCursor::new(served),
    };
    // The paths the thaw describes, and those it names as source-only, each named once.
    let described_paths: HashSet<&str> = named.iter().map(RelativePath::as_lowercase_str).collect();
    let mut source_only_paths = HashSet::new();
    for source in moved_files {
        let key = source.as_lowercase_str();
        if described_paths.contains(key) || source_only_paths.contains(key) {
            continue;
        }
        if change.at(&source).await? {
            source_only_paths.insert(key.to_owned());
            files.push(source_only(source_name(&source)?)?);
        }
    }
    if moved_directories.is_empty() {
        return Ok(());
    }
    let described_no_longer = source_only_below_moved_directories(
        files,
        written_below(written_paths, &moved_directories),
        &described_paths,
        &mut source_only_paths,
        &mut change,
        mount_path,
    )
    .await?;
    if !described_no_longer.is_empty() {
        named.retain(|path| !described_no_longer.contains(path.as_lowercase_str()));
    }
    Ok(())
}

/// The paths of `written_paths` at or below one of `moved_directories`, the lowercase source
/// paths of the directories the user moved, sorted so each is resolved from the directory it
/// shares with the one before it.
fn written_below(
    written_paths: &DashSet<RelativePathKey>,
    moved_directories: &HashSet<String>,
) -> Vec<RelativePath> {
    let mut below: Vec<RelativePath> = written_paths
        .iter()
        .filter(|path| {
            self_and_ancestors(path.0.as_lowercase_str()).any(|at| moved_directories.contains(at))
        })
        .map(|path| path.0.clone())
        .collect();
    below.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    below
}

/// Names as source-only, in `files`, each of `below`, the paths the operation wrote at or below a
/// moved directory's source path, where the source changes (`change`) and the mount, at
/// `mount_path`, holds nothing. An entry of `files` that describes such a path
/// (`described_paths`, in lowercase) is taken out, and the lowercase paths of those entries are
/// returned. A path among `source_only_paths` is named already, as a moved file's source path
/// or as another spelling of one of `below`, and each path named here joins them.
async fn source_only_below_moved_directories(
    files: &mut Vec<SwfsFile>,
    below: Vec<RelativePath>,
    described_paths: &HashSet<&str>,
    source_only_paths: &mut HashSet<String>,
    change: &mut SourceChange<'_>,
    mount_path: &Path,
) -> Result<HashSet<String>, SwfsWorkError> {
    // The entries that describe a path named here, as `written_files` spells them, and the
    // paths as the thaw's list of what it describes holds them.
    let mut entries_no_longer = HashSet::new();
    let mut described_no_longer = HashSet::new();
    for source in below {
        let key = source.as_lowercase_str();
        if source_only_paths.contains(key)
            || !change.at(&source).await?
            || mount_holds(&mount_path.join(source.as_str())).await
        {
            continue;
        }
        let name = source_name(&source)?;
        if described_paths.contains(key) {
            entries_no_longer.insert(name.clone());
            described_no_longer.insert(key.to_owned());
        }
        source_only_paths.insert(key.to_owned());
        files.push(source_only(name)?);
    }
    if !entries_no_longer.is_empty() {
        files.retain(|file| {
            file.file().mod_flags & SWFSThawFlag_SourceOnly != 0
                || !entries_no_longer.contains(file.path())
        });
    }
    Ok(described_no_longer)
}

/// Whether the source changes at a path with a thaw: the tree the mount last described and the
/// one the thaw describes from, each resolved from the directory a path shares with the one
/// asked before it.
struct SourceChange<'a> {
    described: ServedCursor<'a>,
    served: ServedCursor<'a>,
}

impl SourceChange<'_> {
    /// Whether the described tree holds a file at `source` and the served one holds another
    /// there, or none.
    async fn at(&mut self, source: &RelativePath) -> Result<bool, SwfsWorkError> {
        let was = file_content_at(&mut self.described, source).await?;
        Ok(was.is_some() && was != file_content_at(&mut self.served, source).await?)
    }
}

/// `source` as a thaw entry spells a path.
fn source_name(source: &RelativePath) -> Result<CString, SwfsWorkError> {
    SwfsPath::c_string_from_relative_path(source).forward::<SwfsWorkError>("Parsing path")
}

/// A thaw entry that says only that the source changes at `name`, or loses the path.
fn source_only(name: CString) -> Result<SwfsFile, SwfsWorkError> {
    SwfsFile::new(name, &FileInfo::NotExist, Some(SWFSThawFlag_SourceOnly))
        .forward::<SwfsWorkError>("Creating SWFS file struct")
}

/// The content `tree` holds for a file at `path`, as its address and size, or `None` where it
/// holds no file there.
async fn file_content_at(
    tree: &mut ServedCursor<'_>,
    path: &RelativePath,
) -> Result<Option<(Address, u64)>, SwfsWorkError> {
    Ok(
        match tree
            .resolve(path)
            .await
            .forward::<SwfsWorkError>("Resolving a moved file's source path")?
        {
            Some(Served::Node { node, .. }) if !node.is_directory() => {
                Some((node.address, node.size))
            }
            _ => None,
        },
    )
}

/// Builds the SWFS files describing `written_paths` and the directories leading to them, other
/// than to what a commit removed, as `served` serves them: below a link or layer, from the
/// repository mounted there.
///
/// A path `served` serves nothing at was removed, and is left out unless the mount still holds
/// something there: an entry naming it reads to SWFS as a file that exists, an empty one, so one
/// SWFS holds deleted already (`removals.held_deleted`), or that the mount holds nothing at, is not
/// named. A path a commit removed (`removals.committed`) is named where `served` serves nothing
/// there, as the source then holds nothing there either: the entry takes SWFS's deletion off its
/// list, which otherwise pairs with a later rename of the file as where it came from. One
/// `served` serves something at is not named, as the commit did not take in its removal. A link
/// or layer is described as the directory it mounts. No entry carries a time: SWFS takes a
/// file's from the listing of its directory (`MountResources::keep_times`). Returns each path
/// named other than as a directory, which takes the source's
/// state and comes off SWFS's list of what it holds modified, and each directory holding a
/// written path or leading to one, once, the root as the empty path.
///
/// The root, the empty path, is named only where `written_paths` holds it: SWFS then lists it
/// again, and each directory below it when something first opens it, so a tree SWFS has listed
/// nothing of is described by that one entry.
pub async fn written_files(
    files: &mut Vec<SwfsFile>,
    served: &ServedTree,
    mount_path: &Path,
    removals: &ThawRemovals,
    removed_below_mounts: &DashSet<RelativePathKey>,
    written_paths: &DashSet<RelativePathKey>,
) -> Result<(Vec<RelativePath>, Vec<String>), SwfsWorkError> {
    let mut named = Vec::new();
    // Sorted, so a directory always precedes what it holds, which SWFS needs to see in that
    // order. Built before any await so no `DashSet` shard guard is held across one.
    let mut alone = Vec::new();
    let mut written = Vec::new();
    for path in written_paths.iter() {
        // The root is named on its own below.
        if path.0.is_empty() {
            continue;
        }
        // What a commit removed is named alone. It is spelled as SWFS lists it, which may be
        // how a directory above it was spelled before the user renamed it, and an entry naming
        // that directory would give it the spelling back. One the user deleted whole is the
        // user's deletion still, which an entry naming it would commit.
        if removals.committed.contains(&*path) {
            alone.push(path.0.as_str().to_owned());
        } else {
            written.push(path.0.as_str().to_owned());
        }
    }
    alone.sort_unstable();
    let written = sorted_across_threads(written, String::cmp)
        .await
        .internal("Sorting the written paths")?;
    let mut directories = directories_leading_to(&written);
    let paths = merged_paths(merged_paths(written, &directories), &alone);
    // What is named alone is described in the directory holding it as any other path is, though
    // no entry names the directories leading to it.
    if !alone.is_empty() {
        directories.extend(directories_leading_to(&alone));
        directories.sort_unstable();
        directories.dedup();
    }
    // The root holds the paths at the top.
    if !paths.is_empty() {
        directories.push(String::new());
    }

    if written_paths.contains(&RelativePathKey(RelativePath::new())) {
        let root = SwfsPath::c_string_from_relative_path(&RelativePath::new())
            .forward::<SwfsWorkError>("Parsing path")?;
        files.push(
            SwfsFile::new(root, &FileInfo::Directory, None)
                .forward::<SwfsWorkError>("Creating SWFS file struct")?,
        );
    }

    // In sorted order each path is resolved from the directory it shares with the one before it
    // rather than from the root.
    let mut cursor = ServedCursor::new(served);
    for path in paths {
        let relative = RelativePath::new_from_initial_path(&path)
            .forward::<SwfsWorkError>("Parsing written path")?;
        let key = RelativePathKey(relative.clone());
        let node = if removed_below_mounts.contains(&key) {
            None
        } else {
            cursor
                .resolve(&relative)
                .await
                .forward::<SwfsWorkError>("Unable to find written node")?
        };
        let file_name = SwfsPath::c_string_from_relative_path(&relative)
            .forward::<SwfsWorkError>("Parsing path")?;
        // `from_node_and_mtime` describes every node as a file, so a directory is named here.
        let info = match &node {
            Some(Served::Node { node, .. }) if !node.is_directory() => {
                FileInfo::from_node_and_mtime(node, 0)
            }
            Some(_) => FileInfo::Directory,
            None => FileInfo::NotExist,
        };
        let committed_removal = removals.committed.contains(&key);
        if committed_removal && node.is_some() {
            continue;
        }
        if node.is_none()
            && !committed_removal
            && (removals.held_deleted.contains(&key)
                || !mount_holds(&mount_path.join(relative.as_str())).await)
        {
            continue;
        }
        if !info.is_dir() {
            named.push(relative);
        }
        files.push(
            SwfsFile::new(file_name, &info, None)
                .forward::<SwfsWorkError>("Creating SWFS file struct")?,
        );
    }

    Ok((named, directories))
}

/// The directories leading to each of `written`, which is sorted: each once, and sorted.
#[lore_macro::test_pub]
fn directories_leading_to(written: &[String]) -> Vec<String> {
    let mut directories = Vec::new();
    let mut previous = "";
    for path in written {
        let mut directory = path.as_str();
        while let Some((parent, _)) = directory.rsplit_once('/') {
            match rest_below_exactly(previous, parent) {
                // The path before is `parent`, so what leads to it is listed.
                Some("") => {
                    directories.push(parent.to_owned());
                    break;
                }
                // The path before lies below `parent`, which was listed for it.
                Some(_) => break,
                None => {
                    directories.push(parent.to_owned());
                    directory = parent;
                }
            }
        }
        previous = path;
    }
    directories.sort_unstable();
    directories.dedup();
    directories
}

/// `written` and `directories`, each sorted and holding no path twice, as one sorted list, a
/// path both hold coming once.
#[lore_macro::test_pub]
fn merged_paths(written: Vec<String>, directories: &[String]) -> Vec<String> {
    let mut paths = Vec::with_capacity(written.len() + directories.len());
    let mut directories = directories.iter().peekable();
    for path in written {
        while let Some(directory) = directories.next_if(|directory| **directory < path) {
            paths.push(directory.clone());
        }
        if directories
            .peek()
            .is_some_and(|directory| **directory == path)
        {
            directories.next();
        }
        paths.push(path);
    }
    paths.extend(directories.cloned());
    paths
}
