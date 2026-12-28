// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::fs::Metadata;
use std::future::Future;
#[cfg(target_family = "unix")]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use lore_base::lore_spawn;
use tokio::task::JoinSet;

use super::path::DepthPath;
use super::path::RelativePath;
use super::path::RelativePathBuf;
use super::path::path_depth;
use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::fs::filesystem_provider::FileInfo;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::lore_debug;
use crate::lore_trace;
use crate::lore_warn;
use crate::node::NodeFileMode;
use crate::repository::DOT_LORE;
use crate::repository::is_reserved_node_name;
use crate::util::time::Retry;
use crate::util::time::RetryPolicy;

const FILE_MODE_USER_EXEC: u32 = 0o100;
#[cfg(not(target_family = "windows"))]
const FILE_MODE_ALL_EXEC: u32 = 0o111;

/// As [`set_executable`], logging a failure as a warning rather than returning it.
pub async fn metadata_set_executable(
    path: impl AsRef<Path>,
    stat: Option<&lore_io::Stat>,
    executable: bool,
) {
    let path = path.as_ref();
    if let Err(err) = set_executable(path, stat, executable).await {
        lore_warn!(
            "Failed to set the executable bit of {}: {err}",
            path.display()
        );
    }
}

/// Does nothing: Windows has no executable bit. Async to match the other platforms' signature.
#[allow(clippy::unused_async)]
#[cfg(target_family = "windows")]
pub async fn set_executable(
    _path: impl AsRef<Path>,
    _stat: Option<&lore_io::Stat>,
    _executable: bool,
) -> std::io::Result<()> {
    Ok(())
}

/// Gives the file at `path` the executable bit `executable` asks for, for user, group and
/// others, where the user's bit differs from it: the bit a revision stores, read as
/// [`mode_executable_observed`] reads it. The mode comes from `stat`, or from a stat of `path`
/// where `stat` is `None` or holds no mode.
#[cfg(not(target_family = "windows"))]
pub async fn set_executable(
    path: impl AsRef<Path>,
    stat: Option<&lore_io::Stat>,
    executable: bool,
) -> std::io::Result<()> {
    let path = path.as_ref();
    let mode = match stat.and_then(|stat| stat.mode) {
        Some(mode) => mode,
        None => lore_io::IoDriver::global()
            .metadata(path)
            .await?
            .permissions()
            .mode(),
    };
    match executable_permissions(mode, executable) {
        Some(permissions) => {
            lore_io::IoDriver::global()
                .set_permissions(path, permissions)
                .await
        }
        None => Ok(()),
    }
}

/// The permissions that give a file whose permission bits are `mode` the executable bit
/// `executable` asks for, for user, group and others, or `None` where the user's bit already
/// matches.
#[cfg(not(target_family = "windows"))]
fn executable_permissions(mode: u32, executable: bool) -> Option<std::fs::Permissions> {
    if mode_executable_observed(Some(mode)) == Some(executable) {
        return None;
    }
    Some(std::fs::Permissions::from_mode(if executable {
        mode | FILE_MODE_ALL_EXEC
    } else {
        mode & !FILE_MODE_ALL_EXEC
    }))
}

/// The mode to store on a node whose mode is `previous`: the observed executable bit
/// where the platform gave one, `previous`'s where it did not, and none for a path that
/// is not a file. The disk holds no unmergeability decision, so the file keeps `previous`'s.
pub fn mode_from_observed(is_file: bool, executable: Option<bool>, previous: u16) -> u16 {
    if !is_file {
        return 0;
    }
    let kept = previous & NodeFileMode::UNMERGEABLE;
    match executable {
        Some(true) => kept | NodeFileMode::Executable.bits(),
        Some(false) => kept,
        None => previous & NodeFileMode::SUPPORTED,
    }
}

/// Whether a node's mode `to` differs from `from` in a flag of [`NodeFileMode::SUPPORTED`],
/// which is a change of the file in a revision.
pub fn mode_changed(from: u16, to: u16) -> bool {
    (from ^ to) & NodeFileMode::SUPPORTED != 0
}

/// Whether the modes `from` and `to` differ in the executable bit, the only flag the disk holds.
pub fn executable_changed(from: u16, to: u16) -> bool {
    (from ^ to) & NodeFileMode::Executable.bits() != 0
}

pub fn file_mtime(metadata: &Metadata) -> u64 {
    modified_millis(metadata.modified().ok())
}

/// Milliseconds from the Unix epoch to `modified`: to now where there is no time, and zero
/// for a time before the epoch.
pub fn modified_millis(modified: Option<std::time::SystemTime>) -> u64 {
    modified
        .unwrap_or_else(std::time::SystemTime::now)
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Whether the permission bits `mode` carry the user's executable bit, `None` where there are
/// no bits to read.
pub fn mode_executable_observed(mode: Option<u32>) -> Option<bool> {
    mode.map(|mode| mode & FILE_MODE_USER_EXEC != 0)
}

/// The case each directory prefix is held in on disk, resolved once for the
/// paths that share them.
///
/// A set of targets under one tree is mostly the same directories over and over:
/// 200,000 paths of nine components each are 1.8 million lookups against 29,000
/// distinct directories. Resolving each of those once and handing the answers to
/// [`filesystem_path`] leaves each path with only its own leaf to resolve.
///
/// Keys are relative to the base path they were resolved against, and only that
/// one - a map built for the repository root says nothing about a path under a
/// layer or a link mount. A prefix [`spelling_to_take`] cannot settle, or that is
/// not there, is left out, so paths under it resolve as they would have without
/// this.
///
/// It also records, for the stage it is built for, the spelling on disk of each directory on the
/// way to a path the stage resolves one component at a time, by its path from the instance root as
/// the tree spells it ([`DirectorySpelling`]), and, for each directory read, the directories it
/// holds once the stage's merges are made ([`Self::record_settled`]), with the names of its other
/// entries. A parent's listing is read once, by one walk at a time ([`Self::reading_listing`]), and
/// then served from the record to every walk that reaches the parent; walks read different parents
/// at once. A rename to another spelling the stage makes in the parent, or of the parent or a
/// directory above it, drops the parent's listing, and the next lookup reads it again
/// ([`Self::recorded_group`]), but for the renames a walk holding the record's merge lock makes to
/// settle a directory name in the parent, and those the descent of a path makes to unify a
/// directory in the parent with the tree's spelling, after which the parent's listing is settled in
/// place ([`Self::record_settled`], [`Self::record_settled_directory`],
/// [`Self::record_unified_directory`]) and only the listings of the spellings renamed and of the
/// directories below them are dropped; a descent's rename that leaves another spelling of the name
/// has only the spelling it renamed away leave the parent's listing. Neither holds where a rename
/// fails, changes where the parent is listed from, or the settling is not applied: the parent is
/// then read again. Walks settle each
/// directory under the case option once per stage, holding the record's merge lock
/// ([`Self::merging`]); the staging of a path whose descent unified the directory with the tree's
/// spelling records it without that lock ([`Self::record_unified_directory`]), and can overlap a
/// walk's settling of the same directory. Its own lock is held only to look an entry up, to check
/// a listing against the renames noted since it was read, or to record an entry.
#[derive(Default)]
pub struct ResolvedPrefixes {
    prefixes: std::collections::HashMap<String, String>,
    respellings: parking_lot::Mutex<Respellings>,
    merging: tokio::sync::Mutex<()>,
}

/// The spellings a stage's record holds ([`ResolvedPrefixes`]).
#[derive(Default)]
struct Respellings {
    /// Each directory resolved, by its path as the tree spells it.
    directories: std::collections::HashMap<String, DirectorySpelling>,
    /// For each directory read, by its path on disk, what it held ([`Listing`]).
    listings: std::collections::HashMap<String, Listing>,
    /// For each directory walks read into the record, by its path on disk, the lock their reads
    /// take turns on ([`ResolvedPrefixes::reading_listing`]), kept for the stage, so that the
    /// reads after its listing is dropped take turns on it too.
    reads: std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
    /// For each directory on disk the stage settled the spelling of a directory name in
    /// ([`ResolvedPrefixes::record_settled`]), by its path, the settling of each such name last
    /// made, by its fold, which a listing of the directory read again keeps.
    settled: std::collections::HashMap<String, lore_base::types::PassThroughHashMap<u64, Settling>>,
}

/// The spelling a directory name settled on, or one other spelling of it was unified with, in a
/// directory a stage read ([`ResolvedPrefixes::record_settled`],
/// [`ResolvedPrefixes::record_unified_directory`]).
struct Settling {
    spelling: String,
    /// The one spelling renamed or merged into `spelling`, where a descent's rename of it alone
    /// made the settling ([`ResolvedPrefixes::record_unified_directory`]), which may have left
    /// other spellings of the name; `None` where every other spelling was merged into `spelling`.
    unified_from: Option<String>,
    /// How many notes of renames to another spelling the stage's operation had made before the
    /// settling read the spellings it settled, or, for a descent's rename, before the rename
    /// started ([`InstanceReadOperationImpl::noted_respellings`]).
    /// A rename noted after them that moved the directory, or a directory above it, may have
    /// brought another spelling back, and ends the settling
    /// ([`InstanceReadOperationImpl::last_move_note`]).
    notes_before: u64,
    /// How many such notes the operation had made when the settling was recorded. A listing whose
    /// read began before then may hold the spellings as they were before the settling's renames
    /// ended, and is settled in place ([`Listing::settle_in_place`]).
    notes_after: u64,
}

/// The entries of one folded name in a directory a stage read, each name with whether it is a
/// directory ([`Listing`]).
type FoldGroup = smallvec::SmallVec<[(String, bool); 1]>;

/// What a directory a stage read held ([`ResolvedPrefixes::record_listing`]).
struct Listing {
    /// How many notes of renames to another spelling the stage's operation had made when the read
    /// began, or when a lookup last found none of the notes since concerning the directory
    /// ([`InstanceReadOperationImpl::respellings`]).
    read_at: u64,
    /// The name of each entry, with whether it is a directory, by its fold, less the directory
    /// spellings the stage merged away. Each fold is a group of its own, so that a lookup or a
    /// settling of one name touches only the entries of its fold.
    entries: lore_base::types::PassThroughHashMap<u64, FoldGroup>,
}

impl Listing {
    /// The entries folding to `fold`.
    fn folding_to(&self, fold: u64) -> &[(String, bool)] {
        self.entries
            .get(&fold)
            .map_or(&[], |group| group.as_slice())
    }

    /// Leaves `settled` the one directory of the name folding to `fold`, keeping the files of that
    /// name, where the listing holds a directory spelled `settled`
    /// ([`ResolvedPrefixes::record_listing`]). A listing without it is left as it is, so that it
    /// answers what a read of the directory found.
    fn settle(&mut self, fold: u64, settled: &str) {
        let Some(group) = self.entries.get_mut(&fold) else {
            return;
        };
        if group
            .iter()
            .any(|(name, is_dir)| *is_dir && name == settled)
        {
            group.retain(|(name, is_dir)| !*is_dir || name == settled);
        }
    }

    /// Leaves `settled` the one directory of the name folding to `fold`, keeping the files of that
    /// name, whatever directories of the name the listing holds: the listing then holds what the
    /// directory holds once a settling's renames ended, where it was read before they ended.
    fn settle_in_place(&mut self, fold: u64, settled: &str) {
        let group = self.entries.entry(fold).or_default();
        group.retain(|(name, is_dir)| !*is_dir || name == settled);
        if !group
            .iter()
            .any(|(name, is_dir)| *is_dir && name == settled)
        {
            group.push((settled.to_owned(), true));
        }
    }

    /// Whether a rename of the directory `from` to `to`, two spellings of the name folding to
    /// `fold`, leaves one directory of the name, by what the listing holds: every directory of the
    /// name it holds is `from` or `to`, or none is, as where the two spellings name the entry the
    /// listing holds under its stored spelling, on a file system that folds case.
    fn unifies_every_directory(&self, fold: u64, from: &str, to: &str) -> bool {
        let mut pair = false;
        let mut other = false;
        for (name, is_dir) in self.folding_to(fold) {
            if *is_dir {
                if name == from || name == to {
                    pair = true;
                } else {
                    other = true;
                }
            }
        }
        !(pair && other)
    }

    /// [`Self::unify`] where the listing holds a directory spelled `to`. A listing without it is
    /// left as it is, so that it answers what a read of the directory found.
    fn unify_where_held(&mut self, fold: u64, from: &str, to: &str) {
        if self
            .folding_to(fold)
            .iter()
            .any(|(name, is_dir)| *is_dir && name == to)
        {
            self.unify(fold, from, to);
        }
    }

    /// Leaves the directory `from` of the name folding to `fold` out of the listing, and the
    /// directory `to` in it, keeping every other entry: the listing then holds what the directory
    /// holds once `from` was renamed or merged into `to`.
    fn unify(&mut self, fold: u64, from: &str, to: &str) {
        let group = self.entries.entry(fold).or_default();
        group.retain(|(name, is_dir)| !*is_dir || name != from);
        if !group.iter().any(|(name, is_dir)| *is_dir && name == to) {
            group.push((to.to_owned(), true));
        }
    }
}

impl Settling {
    /// Settles the name folding to `fold` in `listing`, read once the stage's operation had made
    /// `read_at` notes of renames ([`ResolvedPrefixes::record_listing`]): in place where the read
    /// began before the settling was recorded, so that it holds what the directory holds once the
    /// settling's renames ended, and otherwise, for a settling that merged every other spelling,
    /// where the listing holds the settled spelling, so that a listing read again in a dry run,
    /// whose merges move nothing, answers the settled spelling as the listing it replaces did. A
    /// listing read after a settling made by one rename has the spelling renamed away leave it
    /// where it holds the settled spelling, as a dry run, whose renames move nothing, still lists
    /// both.
    fn apply(&self, listing: &mut Listing, fold: u64, read_at: u64) {
        match &self.unified_from {
            Some(from) if read_at < self.notes_after => listing.unify(fold, from, &self.spelling),
            Some(from) => listing.unify_where_held(fold, from, &self.spelling),
            None if read_at < self.notes_after => listing.settle_in_place(fold, &self.spelling),
            None => listing.settle(fold, &self.spelling),
        }
    }
}

impl Respellings {
    /// The count of notes a settling of the name folding to `fold` in `parent` by `operation` is
    /// recorded with, `notes_before` ([`ResolvedPrefixes::record_settled`]), where the settling
    /// is applied. A settling whose `notes_before` is `None`, or less than the last note of a
    /// rename that moved `parent` or a directory above it
    /// ([`InstanceReadOperationImpl::last_move_note`]), is not: `None` is answered, the settling of
    /// `fold` recorded before ends, and `operation` notes a change of what `parent` lists
    /// ([`InstanceReadOperationImpl::note_listing_changed`]), so that every listing of `parent`
    /// whose read began before then, recorded or recorded later, is read again, as its renames,
    /// noted as moves alone, may have left it holding the spellings they moved away.
    fn settling_applied(
        &mut self,
        operation: &InstanceReadOperationImpl,
        parent: &str,
        fold: u64,
        notes_before: Option<u64>,
    ) -> Option<u64> {
        let last_moved = operation.last_move_note(parent);
        let applied = notes_before.filter(|notes_before| *notes_before >= last_moved);
        if applied.is_none() {
            if let Some(by_fold) = self.settled.get_mut(parent) {
                by_fold.remove(&fold);
            }
            operation.note_listing_changed(parent);
        }
        applied
    }

    /// Records `settling` of the name folding to `fold` in `parent`, in place of the one recorded
    /// before.
    fn record_settling(&mut self, parent: &str, fold: u64, settling: Settling) {
        if let Some(by_fold) = self.settled.get_mut(parent) {
            by_fold.insert(fold, settling);
        } else {
            self.settled.insert(
                parent.to_owned(),
                std::iter::once((fold, settling)).collect(),
            );
        }
    }

    /// [`ResolvedPrefixes::record_settled`], under the lock the caller holds, for the settlings
    /// of `operation`, where the settling is applied ([`Self::settling_applied`]).
    fn settle_listing(
        &mut self,
        operation: &InstanceReadOperationImpl,
        parent: &str,
        fold: u64,
        settled: &str,
        notes_before: Option<u64>,
    ) {
        let Some(notes_before) = self.settling_applied(operation, parent, fold, notes_before)
        else {
            return;
        };
        if let Some(listing) = self.listings.get_mut(parent) {
            listing.settle_in_place(fold, settled);
        }
        let settling = Settling {
            spelling: settled.to_owned(),
            unified_from: None,
            notes_before,
            notes_after: operation.respellings(),
        };
        self.record_settling(parent, fold, settling);
    }
}

/// What a directory on the way to a missing tracked path resolved to on disk.
#[lore_macro::test_pub]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DirectorySpelling {
    /// Held under the spelling the tree gives it, and under no other.
    Tree,
    /// Held under no spelling, or under two or more and not the tree's.
    Missing,
    /// Held, after the case option settled it, at this path on disk.
    Settled(String),
}

impl ResolvedPrefixes {
    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.prefixes.len()
    }

    /// The longest resolved prefix covering `path`, as the number of components
    /// it accounts for and the case variation to use for them.
    ///
    /// Starts from `path` itself so a prefix asked about directly answers for
    /// itself, then walks up. The parent hits on the first or second try for any
    /// path in a set that shares its directories, which is the case this is for.
    pub fn longest_prefix_of(&self, path: &str) -> Option<(usize, &str)> {
        let mut end = path.len();
        loop {
            let candidate = &path[..end];
            if let Some(resolved) = self.prefixes.get(candidate) {
                return Some((path_depth(candidate), resolved.as_str()));
            }
            end = candidate.rfind('/')?;
        }
    }

    /// Takes the resolved prefixes of `resolved`, in place of those this record holds.
    pub(crate) fn adopt_prefixes(&mut self, resolved: ResolvedPrefixes) {
        self.prefixes = resolved.prefixes;
    }

    #[lore_macro::test_pub]
    pub(crate) fn insert(&mut self, path: String, resolved: String) {
        self.prefixes.insert(path, resolved);
    }

    /// What the directory at `path`, as the tree spells it, resolved to on disk, where the stage
    /// has resolved it ([`Self::record_directory_spelling`]).
    #[lore_macro::test_pub]
    pub(crate) fn directory_spelling(&self, path: &str) -> Option<DirectorySpelling> {
        self.respellings.lock().directories.get(path).cloned()
    }

    /// Records what the directory at `path`, as the tree spells it, was read to resolve to on disk
    /// without the case option, unless the stage settled it meanwhile
    /// ([`Self::record_settled_directory`], [`Self::record_unified_directory`]): a listing read
    /// after the settling holds the one spelling the settling left, which is no reason to undo it.
    /// Answers what is then recorded.
    #[lore_macro::test_pub]
    pub(crate) fn record_directory_spelling(
        &self,
        path: &str,
        spelling: DirectorySpelling,
    ) -> DirectorySpelling {
        let mut respellings = self.respellings.lock();
        if let Some(settled @ DirectorySpelling::Settled(_)) = respellings.directories.get(path) {
            return settled.clone();
        }
        respellings
            .directories
            .insert(path.to_owned(), spelling.clone());
        spelling
    }

    /// Records that the directory at `directory`, as the tree spells it, settled under the case
    /// option at `settled`, its path on disk ([`DirectorySpelling::Settled`]), every other spelling
    /// of its name dropped from the listing recorded for its parent, as [`Self::record_settled`]
    /// drops them for a settling that read the spellings it settled once `notes_before` notes of
    /// renames were made, `None` where `operation` noted no renames then. Both are recorded under
    /// one lock, so no walk reads the recorded listing the settling left without the settling.
    /// Answers what it recorded.
    #[lore_macro::test_pub]
    pub(crate) fn record_settled_directory(
        &self,
        operation: &InstanceReadOperationImpl,
        directory: &str,
        settled: &str,
        notes_before: Option<u64>,
    ) -> DirectorySpelling {
        let (parent, name) = settled.rsplit_once('/').unwrap_or(("", settled));
        let spelling = DirectorySpelling::Settled(settled.to_owned());
        let mut respellings = self.respellings.lock();
        respellings.settle_listing(
            operation,
            parent,
            crate::hash::hash_string(name),
            name,
            notes_before,
        );
        respellings
            .directories
            .insert(directory.to_owned(), spelling.clone());
        spelling
    }

    /// Records that the directory `from`, a path on disk, was renamed or merged into `to`, another
    /// spelling of its name in the same directory, which the tree spells it as, by a rename that
    /// started once `notes_before` notes of renames were made. Where the listing recorded for
    /// their parent leaves one directory of the name once the rename ended
    /// ([`Listing::unifies_every_directory`]), the rename settled the name at `to`, recorded as
    /// [`Self::record_settled_directory`] records it. Where the listing holds another spelling,
    /// which the rename left, `from` alone leaves it ([`Listing::unify`]): while the listing is
    /// recorded no read of the parent runs, so no other listing of it can hold `from`. That holds
    /// only where the rename is applied as a settling is ([`Self::settling_applied`]): where
    /// `notes_before` is `None`, or a rename noted after the first `notes_before` notes moved the
    /// parent or a directory above it, which may have brought `from` back into the parent, the
    /// listing is left as read and read again at its next lookup, and the settling of the name
    /// recorded before is dropped. Where no
    /// listing is recorded, or the one recorded was dropped by a rename noted since its read, nothing tells
    /// whether the rename left another spelling: a listing of the parent recorded later has `from`
    /// alone leave it where its read began before the rename was recorded
    /// ([`Self::record_listing`]), unless another settling of the name is recorded in the parent,
    /// which this one would replace, or this one is not applied ([`Self::settling_applied`]):
    /// every listing of the parent whose read began before then is then read again. On every path
    /// but the first the directory is resolved again from the parent's listing.
    #[lore_macro::test_pub]
    pub(crate) fn record_unified_directory(
        &self,
        operation: &InstanceReadOperationImpl,
        from: &str,
        to: &str,
        notes_before: Option<u64>,
    ) {
        let (parent, to_name) = to.rsplit_once('/').unwrap_or(("", to));
        let from_name = from.rsplit_once('/').map_or(from, |(_, name)| name);
        let fold = crate::hash::hash_string(to_name);
        let mut respellings = self.respellings.lock();
        let respellings = &mut *respellings;
        let unifies_every_directory = respellings
            .listings
            .get(parent)
            .filter(|listing| !operation.respelled_since(parent, listing.read_at))
            .map(|listing| listing.unifies_every_directory(fold, from_name, to_name));
        match unifies_every_directory {
            Some(true) => {
                respellings.settle_listing(operation, parent, fold, to_name, notes_before);
                respellings
                    .directories
                    .insert(to.to_owned(), DirectorySpelling::Settled(to.to_owned()));
                return;
            }
            Some(false) => {
                if respellings
                    .settling_applied(operation, parent, fold, notes_before)
                    .is_some()
                {
                    if let Some(listing) = respellings.listings.get_mut(parent) {
                        listing.unify(fold, from_name, to_name);
                    }
                    if let Some(by_fold) = respellings.settled.get_mut(parent) {
                        by_fold.remove(&fold);
                    }
                }
            }
            None if respellings
                .settled
                .get(parent)
                .is_some_and(|by_fold| by_fold.contains_key(&fold)) =>
            {
                if let Some(by_fold) = respellings.settled.get_mut(parent) {
                    by_fold.remove(&fold);
                }
                operation.note_listing_changed(parent);
            }
            None => {
                if let Some(notes_before) =
                    respellings.settling_applied(operation, parent, fold, notes_before)
                {
                    let settling = Settling {
                        spelling: to_name.to_owned(),
                        unified_from: Some(from_name.to_owned()),
                        notes_before,
                        notes_after: operation.respellings(),
                    };
                    respellings.record_settling(parent, fold, settling);
                }
            }
        }
        respellings.directories.remove(to);
    }

    /// Answers `answer` of the entries of the name folding to `fold` that the directory at
    /// `parent` on disk holds, each name with whether it is a directory, from the listing the
    /// stage recorded of it ([`Self::record_listing`]). `None` where no listing is recorded, or
    /// where `operation` noted, since the listing was read, a rename to another spelling of an
    /// entry of `parent`, or of `parent` or a directory above it
    /// ([`InstanceReadOperationImpl::respelled_since`]): that listing is dropped, so that the
    /// directory is read again. The listing is checked and answered under one lock, so that the
    /// answer is of the listing as it is then. Where `operation` noted no rename since, the check
    /// is one atomic load; otherwise the notes are read under the operation's lock, which is
    /// taken inside the record's and never the other way round.
    #[lore_macro::test_pub]
    pub(crate) fn recorded_group<T>(
        &self,
        operation: &InstanceReadOperationImpl,
        parent: &str,
        fold: u64,
        answer: impl FnOnce(&[(String, bool)]) -> T,
    ) -> Option<T> {
        let mut respellings = self.respellings.lock();
        let listing = respellings.listings.get_mut(parent)?;
        let notes = operation.respellings();
        if listing.read_at != notes {
            if operation.respelled_since(parent, listing.read_at) {
                respellings.listings.remove(parent);
                return None;
            }
            listing.read_at = notes;
        }
        Some(answer(listing.folding_to(fold)))
    }

    /// Whether the stage has read the directory at `parent` on disk ([`Self::record_listing`]).
    pub(crate) fn listing_recorded(&self, parent: &str) -> bool {
        self.respellings.lock().listings.contains_key(parent)
    }

    /// Records `listing`, the name of each entry the directory at `parent` on disk holds, with its
    /// fold and whether it is a directory, read once the stage's operation had made `read_at`
    /// notes of renames to another spelling ([`InstanceReadOperationImpl::respellings`]), where no
    /// listing of `parent` is recorded yet; a listing recorded first is kept. The spellings the
    /// stage settled in `parent` are settled in it ([`Self::record_settled`]): in place where the
    /// read began before the settling was recorded, so that it holds no spelling the settling's
    /// renames moved away, and otherwise where it holds the settled spelling, so that a listing
    /// read again in a dry run, whose merges move nothing, answers the settled spelling as the
    /// listing it replaces did, except those settled before `operation` noted a rename that moved
    /// `parent` or a directory above it ([`InstanceReadOperationImpl::last_move_note`]), which may
    /// have brought another spelling back, and those settled while it noted no renames: those
    /// settlings are dropped, and the listing answers as read.
    #[lore_macro::test_pub]
    pub(crate) fn record_listing(
        &self,
        operation: &InstanceReadOperationImpl,
        parent: &str,
        read_at: u64,
        listing: Vec<(u64, String, bool)>,
    ) {
        let mut entries = std::collections::HashMap::with_capacity_and_hasher(
            listing.len(),
            std::hash::BuildHasherDefault::default(),
        );
        for (fold, name, is_dir) in listing {
            entries
                .entry(fold)
                .or_insert_with(FoldGroup::new)
                .push((name, is_dir));
        }
        let mut respellings = self.respellings.lock();
        let respellings = &mut *respellings;
        if let std::collections::hash_map::Entry::Vacant(vacant) =
            respellings.listings.entry(parent.to_owned())
        {
            let listing = vacant.insert(Listing { read_at, entries });
            if let Some(settled) = respellings.settled.get_mut(parent) {
                let last_moved = operation.last_move_note(parent);
                settled.retain(|fold, settling| {
                    let kept = settling.notes_before >= last_moved;
                    if kept {
                        settling.apply(listing, *fold, read_at);
                    }
                    kept
                });
            }
        }
    }

    /// Leaves `settled` the one spelling of the directory name folding to `fold` in the listing
    /// recorded for `parent`, once every other was merged into it or renamed to it, in place, and
    /// in each listing of `parent` recorded after it, in place where its read began before the
    /// settling was recorded and otherwise where it holds `settled` ([`Self::record_listing`]),
    /// until a rename noted after the first `notes_before` notes, those made before the settling
    /// read the spellings it settled ([`InstanceReadOperationImpl::noted_respellings`]), moves
    /// `parent` or a directory above it. Where `operation` noted such a rename already, or
    /// `notes_before` is `None`, as where `operation` noted no renames when the settling read its
    /// spellings, the settling is not applied: every listing of `parent` whose read began before
    /// then, recorded now or later, is read again at its next lookup
    /// ([`InstanceReadOperationImpl::note_listing_changed`]), and the settling of the name recorded
    /// before is dropped.
    #[lore_macro::test_pub]
    pub(crate) fn record_settled(
        &self,
        operation: &InstanceReadOperationImpl,
        parent: &str,
        fold: u64,
        settled: &str,
        notes_before: Option<u64>,
    ) {
        let mut respellings = self.respellings.lock();
        respellings.settle_listing(operation, parent, fold, settled, notes_before);
    }

    /// Whether the stage has settled every directory on the way to `path` that a lookup for
    /// another spelling would read: each resolved to the spelling the tree gives it, up to one held
    /// under no spelling, below which nothing is held.
    pub(crate) fn spelled_once(&self, path: &str) -> bool {
        let respellings = self.respellings.lock();
        for (end, _) in path.match_indices('/') {
            match respellings.directories.get(&path[..end]) {
                Some(DirectorySpelling::Tree) => {}
                Some(DirectorySpelling::Missing) => return true,
                _ => return false,
            }
        }
        true
    }

    /// Waits until no other walk of the stage settles the spellings of a directory under the case
    /// option, and holds that off until the guard is dropped.
    pub(crate) async fn merging(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.merging.lock().await
    }

    /// Waits until no other walk of the stage reads the directory at `parent` on disk into the
    /// record, and holds that off until the guard is dropped; walks reading other directories go
    /// on. `None` at once where a listing of `parent` is recorded ([`Self::record_listing`]). Every
    /// walk that reads `parent` takes the same lock, after a read that failed or once its listing
    /// was dropped included. Taken after [`Self::merging`] where a walk holds both.
    #[lore_macro::test_pub]
    pub(crate) async fn reading_listing(
        &self,
        parent: &str,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let read = {
            let mut respellings = self.respellings.lock();
            if respellings.listings.contains_key(parent) {
                return None;
            }
            if let Some(read) = respellings.reads.get(parent) {
                read.clone()
            } else {
                let read = std::sync::Arc::<tokio::sync::Mutex<()>>::default();
                respellings.reads.insert(parent.to_owned(), read.clone());
                read
            }
        };
        Some(read.lock_owned().await)
    }
}

/// Resolve the on-disk case of each of `paths`, each against the case already
/// established for its parent.
///
/// `paths` must be shallowest first, so a parent is always resolved before the
/// children that are resolved against it - which the caller has anyway, since
/// that is the order shared ancestors have to be created in.
///
/// A run of paths at the same depth resolves as one batch. Nothing in such a run
/// is an ancestor of anything else in it, so none of them is waiting on another,
/// and each is one or two syscalls: doing them one at a time is one round trip to
/// the syscall pool per path.
#[lore_macro::test_pub]
pub(crate) async fn resolve_prefixes(
    operation: &Arc<InstanceReadOperationImpl>,
    base_path: impl AsRef<Path>,
    paths: &[DepthPath],
) -> ResolvedPrefixes {
    /// The parent a run of siblings shares, resolved once for the run.
    struct ParentRun<'a> {
        parent: &'a str,
        variation: Arc<str>,
        directory: Arc<RelativePath>,
    }

    fn parent_of(path: &str) -> &str {
        path.rfind('/').map_or("", |separator| &path[..separator])
    }

    fn resolve_parent<'a>(parent: &'a str, resolved: &ResolvedPrefixes) -> ParentRun<'a> {
        // A parent left out of the map resolves to itself: either it is the root,
        // or it could not be resolved and this will not resolve either.
        let variation: Arc<str> = resolved
            .longest_prefix_of(parent)
            .map_or(parent, |(_, it)| it)
            .into();
        ParentRun {
            parent,
            directory: Arc::new(RelativePath::new_from_clean_parts(variation.as_ref(), "")),
            variation,
        }
    }

    fn collect(
        joined: Result<Option<(String, String)>, tokio::task::JoinError>,
        resolved: &mut ResolvedPrefixes,
    ) {
        if let Ok(Some((path, variation))) = joined {
            resolved.insert(path, variation);
        }
    }

    let base_path = base_path.as_ref();
    let root: Arc<Path> = Arc::from(base_path.to_path_buf());
    let mut resolved = ResolvedPrefixes::default();
    let mut level_start = 0;
    while level_start < paths.len() {
        let depth = paths[level_start].depth();
        let mut level_end = level_start;
        while level_end < paths.len() && paths[level_end].depth() == depth {
            level_end += 1;
        }

        // Every parent of a level sits above it, so nothing the level resolves
        // changes one and a run of siblings answers from the first of them.
        let mut shared = resolve_parent(parent_of(paths[level_start].path()), &resolved);

        let mut tasks: JoinSet<Option<(String, String)>> = JoinSet::new();
        for path in &paths[level_start..level_end] {
            let parent = parent_of(path.path());
            if shared.parent != parent {
                shared = resolve_parent(parent, &resolved);
            }

            let variation = shared.variation.clone();
            let directory = shared.directory.clone();
            let path = path.path().to_string();
            let operation = operation.clone();
            let _root = root.clone();
            lore_spawn!(tasks, async move {
                let name = path
                    .rfind('/')
                    .map_or(path.as_str(), |separator| &path[separator + 1..]);
                let candidate = candidate_path(directory.as_str(), name);
                if operation.holds_name_exactly(&candidate).await == Some(true) {
                    let resolved = join_relative(&variation, name);
                    return Some((path, resolved));
                }
                // A platform that would not say arrives here too, and the read settles it.
                if let Ok(names) = operation.names_folding_to(&directory, name).await
                    && let Some(spelling) = spelling_to_take(&names, name)
                {
                    let resolved = join_relative(&variation, spelling);
                    return Some((path, resolved));
                }
                None
            });

            while let Some(joined) = tasks.try_join_next() {
                collect(joined, &mut resolved);
            }
            while tasks.len() >= MAX_CONCURRENT_TREE_TASKS
                && let Some(joined) = tasks.join_next().await
            {
                collect(joined, &mut resolved);
            }
        }
        while let Some(joined) = tasks.join_next().await {
            collect(joined, &mut resolved);
        }
        level_start = level_end;
    }
    resolved
}

fn join_relative(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// The path a candidate name has, named as the operation names paths: from the root it was
/// opened on, which is what `parent` is already a path under.
fn candidate_path(parent: &str, name: &str) -> RelativePath {
    RelativePath::new_from_clean_parts(parent, name)
}

/// The spelling to take from the ones the directory holds: the one asked for where it is among
/// them, and the sole variation otherwise.
///
/// Several variations with none of them the spelling asked for is the ambiguity
/// [`filesystem_path`] forks on, and is no answer here.
///
/// The spelling asked for is among them only where the platform declined the lookup that would
/// have settled it — macOS for every name, Windows past its path limit. A platform that answers
/// reports a name it holds as held, so a resolver reaching here has already been told the
/// spelling is not there.
#[lore_macro::test_pub]
fn spelling_to_take<'a>(held: &'a [String], name: &str) -> Option<&'a str> {
    if let Some(exact) = held.iter().find(|spelling| *spelling == name) {
        return Some(exact);
    }
    match held {
        [single] => Some(single.as_str()),
        _ => None,
    }
}

/// The error [`filesystem_path`] answers for a path the file system holds a component of under two
/// or more spellings, none of them the one given, so that no one spelling can be taken for it.
/// An ambiguity found below one spelling of a directory fails the whole path, even where another
/// spelling of that directory holds the rest of it once.
#[derive(Debug)]
pub struct AmbiguousSpelling(pub RelativePath);

impl std::fmt::Display for AmbiguousSpelling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Ambiguous case variations for path {}", self.0)
    }
}

impl std::error::Error for AmbiguousSpelling {}

/// Whether `err` is the [`AmbiguousSpelling`] [`filesystem_path`] answers.
pub fn is_ambiguous_spelling(err: &std::io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<AmbiguousSpelling>())
}

/// The [`AmbiguousSpelling`] error for `find_path`.
fn ambiguous_spelling(find_path: &RelativePath) -> tokio::io::Error {
    lore_debug!("Found ambiguous path case variations for {find_path}");
    tokio::io::Error::other(AmbiguousSpelling(find_path.clone()))
}

// TODO(mjansson): We could pass around a hashmap cache of directory to file list mappings
// while executing an operation, to reduce the number of iterations on the file system to
// find files and their existing names - used by the resolver here and by the name lookups
// and listings under `crate::fs::os`.
/// `find_path` in the case the file system holds it, relative to `base` -- itself a clean path
/// from the root the operation was opened on, and empty where the two are the same.
///
/// The components are read off the file system and joined here, so the result is
/// clean by construction and a caller can walk it without validating or cleaning
/// it again.
///
/// A path the file system does not hold is an error rather than a case.
pub async fn filesystem_path(
    operation: &InstanceReadOperationImpl,
    base: &str,
    find_path: &RelativePath,
    prefixes: Option<&ResolvedPrefixes>,
) -> tokio::io::Result<RelativePath> {
    filesystem_path_and_info(operation, base, find_path, prefixes)
        .await
        .map(|(path, _)| path)
}

/// [`filesystem_path`], and what the operation reported about the resolved path where
/// establishing it read that, so a caller needing both asks once.
///
/// `None` where the path was resolved a component at a time, which establishes
/// each name without reading anything about the whole.
///
/// Names are established in the space the operation names paths in, so the buffer starts at
/// `base` and the base is taken off the answer at the end -- a view moving rather than a path
/// being built.
pub async fn filesystem_path_and_info(
    operation: &InstanceReadOperationImpl,
    base: &str,
    find_path: &RelativePath,
    prefixes: Option<&ResolvedPrefixes>,
) -> tokio::io::Result<(RelativePath, Option<FileInfo>)> {
    // TODO(mjansson): This should be a test for file system case sensitivity, in the sense that the file system
    //                 support multiple concurrent case variations of the same file name
    #[cfg(target_os = "linux")]
    {
        let initial_path = candidate_path(base, find_path.as_str());
        if let Ok(info) = operation.file_info_as_spelled(&initial_path).await
            && info.exists()
        {
            return Ok((find_path.clone(), Some(info)));
        }
    }

    let mut remain_path = find_path.clone();
    let base_depth = if base.is_empty() { 0 } else { path_depth(base) };
    let mut found_path = RelativePathBuf::with_capacity(base.len() + 1 + find_path.len());
    found_path.push(base);

    // Whatever an earlier path already established is not established again.
    if let Some((components, resolved)) =
        prefixes.and_then(|prefixes| prefixes.longest_prefix_of(find_path.as_str()))
    {
        found_path.push(resolved);
        remain_path.pop_root_repeat(components);
    }

    while !remain_path.is_empty() {
        let name = remain_path.pop_root();
        // Nearly every component is already in the case the filesystem holds it,
        // and that costs one lookup to establish. Only where it is not, or where
        // the platform will not say, does the directory get read, and a name
        // allocated for what it says.
        if operation
            .holds_name_exactly(&candidate_path(found_path.as_str(), name))
            .await
            == Some(true)
        {
            found_path.push(name);
            continue;
        }
        let directory = candidate_path(found_path.as_str(), "");
        let Ok(fs_names) = operation.names_folding_to(&directory, name).await else {
            return Err(tokio::io::Error::other(
                "Failed to read the directory for case variations",
            ));
        };
        if fs_names.is_empty() {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::NotFound,
                "Matching file not found",
            ));
        }
        if let Some(spelling) = spelling_to_take(&fs_names, name) {
            found_path.push(spelling);
            continue;
        }
        if remain_path.is_empty() {
            return Err(ambiguous_spelling(find_path));
        }

        // Find the match in either or many of the potential variations
        let mut found_variation = false;
        for entry in fs_names.iter() {
            let next_full_path = directory.join(entry);

            lore_debug!(
                "Fork case variation check for {remain_path} in {}",
                next_full_path
            );
            match filesystem_path_fork(operation, next_full_path.as_str(), &remain_path).await {
                Ok(_) if found_variation => return Err(ambiguous_spelling(find_path)),
                Ok(sub_path) => {
                    found_path.push(entry);
                    found_path.push(sub_path.as_str());

                    lore_debug!(
                        "Fork found case variation {sub_path} for {remain_path} in {}",
                        next_full_path
                    );
                    found_variation = true;
                }
                Err(err) if is_ambiguous_spelling(&err) => {
                    return Err(ambiguous_spelling(find_path));
                }
                Err(_) => {
                    lore_debug!(
                        "Fork found NO case variation for {remain_path} in {}",
                        next_full_path
                    );
                }
            }
        }

        if !found_variation {
            return Err(tokio::io::Error::new(
                tokio::io::ErrorKind::NotFound,
                "Matching file not found",
            ));
        }

        break;
    }

    let mut found = found_path.freeze();
    found.pop_root_repeat(base_depth);
    log_resolved_case(found.as_str(), find_path.as_str(), base);
    Ok((found, None))
}

/// Record a resolved path: at debug where the file system holds the name in a
/// different case than the caller asked for, at trace where it matches, which is
/// every other path a walk resolves.
fn log_resolved_case(found: &str, requested: &str, base: &str) {
    if found == requested {
        lore_trace!("Resolved path {found} in {base}");
    } else {
        lore_debug!("Found full path case variation {found} for path {requested} in path {base}");
    }
}

pub fn filesystem_path_fork<'a>(
    operation: &'a InstanceReadOperationImpl,
    base: &str,
    find_path: &RelativePath,
) -> Pin<Box<dyn Future<Output = tokio::io::Result<RelativePath>> + Send + 'a>> {
    let base = base.to_owned();
    let find_path = find_path.clone();
    // The fork resolves a path under one of several case variations of a
    // directory, which is not a prefix any map here was built against.
    Box::pin(async move { filesystem_path(operation, &base, &find_path, None).await })
}

/// Removes the file or empty directory at `absolute_path`, a symbolic link as a link, retrying
/// once where [`Removal::retries`] says a retry can succeed, and answers `Ok` for a path that does
/// not exist or cannot be stat'd.
pub fn unlink<P: AsRef<Path>>(absolute_path: P) -> impl Future<Output = tokio::io::Result<()>> {
    unlink_as(absolute_path, Removal::EmptyDirectory)
}

/// Removes the file, or the directory and everything below it, at `absolute_path`, a symbolic
/// link as a link, retrying once where [`Removal::retries`] says a retry can succeed, and answers
/// `Ok` for a path that does not exist or cannot be stat'd.
pub fn unlink_recursive<P: AsRef<Path>>(
    absolute_path: P,
) -> impl Future<Output = tokio::io::Result<()>> {
    unlink_as(absolute_path, Removal::Tree)
}

/// Removes what `absolute_path` names, a directory as `directory` says and anything else as a
/// file, through [`unlink_retrying`].
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn unlink_as<P: AsRef<Path>>(
    absolute_path: P,
    directory: Removal,
) -> impl Future<Output = tokio::io::Result<()>> {
    async move {
        let Some(is_dir) = removal_is_dir(absolute_path.as_ref()).await else {
            return Ok(());
        };
        let removal = if is_dir { directory } else { Removal::File };
        unlink_retrying(absolute_path.as_ref(), removal).await
    }
}

/// Whether the name `absolute_path` is a directory, which decides how a removal removes it, or
/// `None` for a path that does not exist or cannot be stat'd, which a removal takes as nothing to
/// remove. A symbolic link is not followed, so a removal takes the link and leaves what it stands
/// for: on Unix a link is removed as a file, and on Windows a link made to a directory is removed
/// as a directory, which removes the link alone.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn removal_is_dir(absolute_path: &Path) -> impl Future<Output = Option<bool>> + '_ {
    async move {
        lore_trace!("Deleting {}", absolute_path.display());
        match lore_io::IoDriver::global()
            .symlink_stat(absolute_path)
            .await
        {
            Ok(stat) => Some(stat.kind == lore_io::StatKind::Directory),
            Err(err) if err.kind() == tokio::io::ErrorKind::NotFound => {
                lore_trace!("Path to delete does not exist: {}", absolute_path.display());
                None
            }
            Err(err) => {
                lore_debug!(
                    "Stat of path to delete {} failed: {}",
                    absolute_path.display(),
                    err
                );
                None
            }
        }
    }
}

/// What a removal removes, which decides the call that removes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// A file.
    File,
    /// An empty directory. One that holds entries is not retried, since no retry can let it be
    /// removed.
    EmptyDirectory,
    /// A directory and everything below it.
    Tree,
}

impl Removal {
    /// Whether a refused removal can succeed after [`make_removable`]: on Windows every removal,
    /// a read-only attribute refusing a directory's, and on Unix only a tree's, since there a
    /// name's own permissions decide nothing but whether a directory's entries can go.
    fn retries(self) -> bool {
        cfg!(target_family = "windows") || self == Removal::Tree
    }
}

/// Removes what `absolute_path` names as `removal` says, retrying once after [`make_removable`]
/// where [`Removal::retries`] says a retry can succeed, and answers `Ok` for a path that is
/// already gone.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn unlink_retrying(
    absolute_path: &Path,
    removal: Removal,
) -> impl Future<Output = tokio::io::Result<()>> + '_ {
    async move {
        let mut retry = false;
        loop {
            if retry {
                make_removable(absolute_path).await;
            }
            let removed = match removal {
                Removal::File => lore_io::IoDriver::global().remove_file(absolute_path).await,
                Removal::EmptyDirectory => {
                    lore_io::IoDriver::global().remove_dir(absolute_path).await
                }
                Removal::Tree => {
                    lore_io::IoDriver::global()
                        .remove_dir_all(absolute_path)
                        .await
                }
            };
            match removed {
                Ok(()) => {
                    lore_trace!("Deleted {}", absolute_path.display());
                    return Ok(());
                }
                Err(err) if err.kind() == tokio::io::ErrorKind::NotFound => {
                    lore_trace!("Path to delete does not exist: {}", absolute_path.display());
                    return Ok(());
                }
                Err(err)
                    if retry
                        || !removal.retries()
                        || (removal == Removal::EmptyDirectory
                            && err.kind() == tokio::io::ErrorKind::DirectoryNotEmpty) =>
                {
                    lore_debug!("Error deleting {}: {}", absolute_path.display(), err);
                    return Err(err);
                }
                Err(err) => {
                    lore_debug!(
                        "Error deleting {}: {} - retry after making it removable",
                        absolute_path.display(),
                        err
                    );
                }
            }
            retry = true;
        }
    }
}

/// Makes the name `absolute_path` itself writable by its owner, for a failed removal to retry, as
/// [`lore_io::IoDriver::make_owner_writable`] does: on Unix a directory gains its owner's write
/// permission, and on Windows the read-only attribute is cleared, a symbolic link never followed.
/// A name that cannot be changed is left as it is.
///
/// Only a failed removal retries, a cold path, so the change is boxed: inline, it would make every
/// removal's future as large as its own.
fn make_removable(absolute_path: &Path) -> crate::BoxFuture<'_, ()> {
    Box::pin(async move {
        let _ = lore_io::IoDriver::global()
            .make_owner_writable(absolute_path)
            .await;
    })
}

/// Removes what `absolute_path` holds as [`unlink_recursive`] does, but keeps each nested
/// repository in it, a directory holding `.lore`, and each entry [`is_reserved_node_name`] answers
/// for, such as `.lore` or `.urc`, with the directories leading to them. A legacy `.urc` is no
/// boundary, as `state::is_nested_repository_root` describes, so the entries beside it go. A failed
/// removal is retried once after [`make_removable`].
pub async fn unlink_recursive_keeping_repositories(absolute_path: &Path) -> tokio::io::Result<()> {
    let driver = lore_io::IoDriver::global();
    let Err(err) = driver
        .remove_dir_all_keeping(absolute_path, DOT_LORE, is_reserved_node_name)
        .await
    else {
        lore_trace!(
            "Deleted {} around nested repositories",
            absolute_path.display()
        );
        return Ok(());
    };
    lore_debug!(
        "Error deleting {}: {} - retry after making it removable",
        absolute_path.display(),
        err
    );
    make_removable(absolute_path).await;
    driver
        .remove_dir_all_keeping(absolute_path, DOT_LORE, is_reserved_node_name)
        .await
}

pub fn file_unlink_retry() -> Retry {
    RetryPolicy::builder()
        .with_initial_backoff_millis(2)
        .with_max_backoff_millis(500)
        .with_limit(10)
        .build()
        .retry()
}
