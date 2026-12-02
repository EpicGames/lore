// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! OS-backed filesystem provider implementation.
//!
//! This module provides a zero-cost filesystem provider that delegates directly to
//! the operating system via the lore-io driver. The directory listings and name lookups
//! the operation is built on sit here with it, reaching the driver for this provider alone.

#[cfg(not(feature = "test-util"))]
pub(crate) mod clone;
#[cfg(feature = "test-util")]
pub mod clone;

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures::FutureExt;
use lore_base::error::InvalidPath;
use lore_base::error::LocalModifications;
use lore_base::types::Address;
use lore_base::types::Fragment;
use lore_error_set::prelude::*;
use lore_io::StatKind;
use parking_lot::RwLock;

use super::filesystem_provider::CaseLookup;
use super::filesystem_provider::CloneAnswer;
use super::filesystem_provider::CloneRun;
use super::filesystem_provider::DirectoryEntry;
use super::filesystem_provider::DirectoryListing;
use super::filesystem_provider::FileInfo;
use super::filesystem_provider::FilesystemDiffContext;
use super::filesystem_provider::FilesystemProvider;
use super::filesystem_provider::FsError;
use super::filesystem_provider::InstanceCloneError;
use super::filesystem_provider::InstanceWriteOperationImpl;
use super::filesystem_provider::ListedEntry;
use super::filesystem_provider::StaticDispatchDirectoryListing;
use super::filesystem_provider::StaticDispatchInstanceOperation;
use crate::fs::walk::CloneStats;
use crate::hash::hash_string;
use crate::immutable;
use crate::lore_debug;
use crate::lore_warn;
use crate::node::Node;
use crate::node::NodeFileMode;
use crate::repository::RepositoryContext;
use crate::repository::WrittenTime;
use crate::state::ChangeStream;
use crate::state::FilesystemDiffStats;
use crate::state::NodeComparison;
use crate::util;
use crate::util::path::PathError;
use crate::util::path::RelativePath;

/// OS-backed filesystem provider.
#[derive(Debug)]
pub struct OsFilesystem {
    filesystem_root: Arc<Path>,
}

impl OsFilesystem {
    /// Create a new OS-backed filesystem provider.
    pub fn new(filesystem_root: impl AsRef<Path>) -> Self {
        Self {
            filesystem_root: Arc::from(filesystem_root.as_ref()),
        }
    }

    pub fn begin_operation(&self) -> OsOperation {
        OsOperation {
            filesystem_root: self.filesystem_root.clone(),
            unmoved: UnmovedPaths::default(),
        }
    }
}

#[lore_macro::async_trait_impl]
impl FilesystemProvider for OsFilesystem {
    async fn begin_operation(&self) -> Result<Arc<InstanceWriteOperationImpl>, FsError> {
        Ok(Arc::new(InstanceWriteOperationImpl::new(
            StaticDispatchInstanceOperation::Os(OsFilesystem::begin_operation(self)),
            self.holds_state(),
        )))
    }

    async fn clone_answer(
        &self,
        source: &Path,
        dot_path: &Path,
        destination: &Path,
    ) -> Result<CloneAnswer, InstanceCloneError> {
        clone::answer(source, dot_path, destination).await
    }

    async fn clone_instance(
        &self,
        source: &Path,
        dot_path: &Path,
        destination: &Path,
        answer: &CloneAnswer,
        copy_unclonable: bool,
        run: &CloneRun,
    ) -> Result<CloneStats, InstanceCloneError> {
        clone::clone(source, dot_path, destination, answer, copy_unclonable, run).await
    }
}

/// OS-backed filesystem operation context.
pub struct OsOperation {
    /// Where the mounted filesystem starts, which every repository in it shares: a link
    /// or layer context inherits its parent's path, so this is not a repository's root.
    filesystem_root: Arc<Path>,
    /// The moves a dry run answered for without making them.
    unmoved: UnmovedPaths,
}

/// The moves a dry run answered for without making them ([`OsOperation::respell_unmoved`]): each
/// path a move would have filled, with the path that holds what it would have moved there,
/// ordered by the first. Empty in every operation that is not a dry run's, which `any` answers
/// without taking the lock.
#[derive(Default)]
struct UnmovedPaths {
    any: AtomicBool,
    moves: RwLock<Vec<(RelativePath, RelativePath)>>,
}

impl UnmovedPaths {
    /// Has every path at `to` and below it answer from `held` and below it.
    fn note(&self, to: RelativePath, held: RelativePath) {
        let mut moves = self.moves.write();
        if let Err(at) = moves.binary_search_by(|(noted, _)| noted.as_str().cmp(to.as_str())) {
            moves.insert(at, (to, held));
        }
        self.any.store(true, Ordering::Release);
    }

    /// The children the noted moves would have left in the directory `path` itself, each by its
    /// name there and the path that holds it.
    fn children_of(&self, path: &RelativePath) -> Vec<(String, RelativePath)> {
        let moves = self.moves.read();
        let first = moves.partition_point(|(to, _)| to.as_str() <= path.as_str());
        moves[first..]
            .iter()
            .take_while(|(to, _)| to.as_str().starts_with(path.as_str()))
            .filter(|(to, _)| {
                to.below(path)
                    .is_some_and(|below| !below.is_empty() && !below.contains('/'))
            })
            .map(|(to, held)| (to.name().to_owned(), held.clone()))
            .collect()
    }

    /// The path that holds what a move would have left at `path`: the one noted for `path` or
    /// for the nearest directory above it, with the names of `path` below that directory. `None`
    /// where no move reaches `path`, which then holds its own.
    #[cold]
    #[inline(never)]
    fn held_at(&self, path: &RelativePath) -> Option<RelativePath> {
        let moves = self.moves.read();
        let spelled = path.as_str();
        let mut end = spelled.len();
        loop {
            let above = &spelled[..end];
            if let Ok(at) = moves.binary_search_by(|(noted, _)| noted.as_str().cmp(above)) {
                let below = spelled[end..].trim_start_matches('/');
                return Some(RelativePath::new_from_clean_parts(
                    moves[at].1.as_str(),
                    below,
                ));
            }
            end = above.rfind('/')?;
        }
    }
}

impl OsOperation {
    #[lore_macro::test_pub]
    pub(crate) async fn preflight_symlinks(
        &self,
        file_links: bool,
        directory_links: bool,
    ) -> Result<(), FsError> {
        let driver = lore_io::IoDriver::global();
        for target_is_dir in [false, true] {
            if !(target_is_dir && directory_links || !target_is_dir && file_links) {
                continue;
            }
            let suffix = uuid::Uuid::now_v7();
            let target = self
                .filesystem_root
                .join(format!(".lore-symlink-probe-{suffix}-target"));
            let link = self
                .filesystem_root
                .join(format!(".lore-symlink-probe-{suffix}-link"));
            if target_is_dir {
                driver.create_dir_all(target.clone()).await?;
            }
            if let Err(error) = driver
                .create_symlink(target.clone(), link.clone(), target_is_dir)
                .await
            {
                if target_is_dir {
                    let _ = driver.remove_dir(target).await;
                }
                return Err(error.into());
            }
            #[cfg(windows)]
            if target_is_dir {
                driver.remove_dir(link).await?;
            } else {
                driver.remove_file(link).await?;
            }
            #[cfg(not(windows))]
            driver.remove_file(link).await?;
            if target_is_dir {
                driver.remove_dir(target).await?;
            }
        }
        Ok(())
    }

    /// Where `path` is on disk, under the root the operation was opened on -- the top-level
    /// repository every link and layer in it shares. In a dry run that answered for a move to
    /// `path` or above it without making it, where the file system holds what the move would
    /// have left there.
    pub(crate) fn absolute(&self, path: &RelativePath) -> Result<PathBuf, FsError> {
        if self.unmoved.any.load(Ordering::Acquire)
            && let Some(held) = self.unmoved.held_at(path)
        {
            return self.placed(&held);
        }
        self.placed(path)
    }

    /// Where `path` is below the root the operation was opened on, as it is spelled.
    fn placed(&self, path: &RelativePath) -> Result<PathBuf, FsError> {
        path.to_absolute_path(&self.filesystem_root)
            .forward::<FsError>("placing a path below the filesystem root")
    }

    /// The entries a listing of `path` adds for the children a dry run answered for moving there
    /// without moving them, each measured where the file system holds it, a symbolic link not
    /// followed. One that holds nothing a listing yields as tracked is left out, a symbolic link
    /// and any other reparse point among them.
    ///
    /// A cold path, boxed by its caller: only a dry run that met a spelling the tree does not
    /// carry takes it.
    async fn unmoved_children(&self, path: &RelativePath) -> Result<Vec<DirectoryEntry>, FsError> {
        let children = self.unmoved.children_of(path);
        let mut entries = Vec::with_capacity(children.len());
        for (name, held) in children {
            let info = match lore_io::IoDriver::global()
                .symlink_stat(self.placed(&held)?)
                .await
            {
                Ok(stat) if !may_be_symlink(&stat) => FileInfo::from_stat(&stat),
                _ => continue,
            };
            if info.is_dir() || info.is_file() {
                entries.push(DirectoryEntry::new(name, info));
            }
        }
        Ok(entries)
    }

    /// Checks a dry-run rename from `from` to `to`, another spelling of its name, without moving
    /// anything. It makes the same checks as [`InstanceWriteOperationImpl::rename`]. Both fail if
    /// the rename would replace a file with different content. For each path the rename would fill,
    /// it notes the path that still holds the content. Every later read through the operation uses
    /// [`Self::absolute`] to read what the rename would have left. A file the rename would remove
    /// because its content matches `to` stays in place. Reads for that file use `to`.
    ///
    /// Like the rename, it walks directories present under both spellings child by child. It fails
    /// if either listing contains an entry whose name is not text ([`listed_name`]). The children
    /// of `from` include those placed there by an earlier simulated move. It reads them from their
    /// locations on disk. Notes cannot form chains: each names a path on disk, and a read follows
    /// a single note. The caller boxes this cold path. Only a dry run that encounters a spelling
    /// absent from the tree uses it. It allocates a path per child of a directory present under
    /// both spellings.
    pub(crate) async fn respell_unmoved(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let driver = lore_io::IoDriver::global();
        let held = self.unmoved.held_at(from).unwrap_or_else(|| from.clone());
        let mut pending = vec![(from.clone(), held, to.clone())];
        while let Some((from, held, to)) = pending.pop() {
            let (held_path, to_path) = (self.placed(&held)?, self.absolute(&to)?);
            match held_duplicate(&held_path, &to_path, HeldFiles::Kept).await? {
                HeldDuplicate::Nothing => self.unmoved.note(to, held),
                HeldDuplicate::Alike | HeldDuplicate::OneEntry | HeldDuplicate::Files => {}
                HeldDuplicate::Directories => {
                    refuse_names_not_text(&to_path).await?;
                    let mut listing = driver.read_dir(&held_path).await?;
                    while let Some(entry) = listing.next().await {
                        let entry = entry?;
                        if let Some(name) = listed_name(&entry)? {
                            pending.push((from.join(name), held.join(name), to.join(name)));
                        }
                    }
                    for (name, noted) in self.unmoved.children_of(&from) {
                        pending.push((from.join(&name), noted, to.join(&name)));
                    }
                }
            }
        }
        Ok(())
    }

    /// Renames `from` to `to`, another spelling of its name, as
    /// [`InstanceWriteOperationImpl::rename`] does for a stage. If the system refuses the rename
    /// and the two are directories to merge, [`refuse_names_not_text_in_merge`] rejects a non-text
    /// name in a directory common to both before anything moves. This repeats the start of
    /// [`rename_unifying`] to check names after the refusal and before the merge.
    /// [`InstanceWriteOperationImpl::rename`] checks no names.
    ///
    /// The check covers only directories common to both sides. A directory on only one side moves
    /// whole. The system accepts a rename onto an empty directory and moves all of `from`. In
    /// either case, the stage fails when the walk lists a non-text name after the move. The stage
    /// then stages nothing and no file is lost, but the directory may already have its new spelling
    /// on disk. A dry run moves nothing ([`Self::respell_unmoved`]).
    ///
    /// The caller boxes this cold path. Only a stage that encounters a spelling absent from the
    /// tree takes it.
    pub(crate) async fn respell(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let (from, to) = (self.absolute(from)?, self.absolute(to)?);
        if held_duplicate_dropped(&from, &to).await? {
            return Ok(());
        }
        if let Err(refused) = lore_io::IoDriver::global().rename(&from, &to).await {
            refuse_names_not_text_in_merge(&from, &to).await?;
            unify_refused_rename(&from, &to, refused, HeldFiles::Kept).await?;
        }
        Ok(())
    }

    /// Renames `from` to `to` like [`InstanceWriteOperationImpl::rename`], but a file moved onto a
    /// file of different content replaces it ([`HeldFiles::Replaced`]). This applies at `to` itself
    /// and to children when merging two directories. Like the rename, it rejects conflicts
    /// between a file and a directory.
    pub(crate) async fn rename_replacing(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<(), FsError> {
        let (from, to) = (self.absolute(from)?, self.absolute(to)?);
        rename_unifying(&from, &to, HeldFiles::Replaced).await?;
        Ok(())
    }

    /// Runs the checks that [`InstanceWriteOperationImpl::rename`] of `from` to `to`, another
    /// spelling of its name, makes before moving anything. It moves nothing ([`check_merge`]). It
    /// returns the paths below `to` where the rename would find files with different content. It
    /// returns [`FsError::LocalModifications`] if the rename would find an entry of a different
    /// kind or a file whose path is not text.
    pub(crate) async fn check_respelling(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<Vec<RelativePath>, FsError> {
        let (from_path, to_path) = (self.absolute(from)?, self.absolute(to)?);
        let mut clashes = Vec::new();
        match check_merge(&from_path, &to_path, HeldFiles::Kept, Some(&mut clashes)).await {
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                lore_debug!("{err}");
                return Err(LocalModifications.into());
            }
            checked => checked?,
        }
        clashes
            .iter()
            .map(|clash| {
                spelled_below(to, &to_path, clash).ok_or_else(|| LocalModifications.into())
            })
            .collect()
    }

    /// Deletes a directory and its contents like [`InstanceWriteOperationImpl::remove_recursive`],
    /// but keeps each nested repository and the directories leading to it.
    pub(crate) async fn remove_recursive_keeping_repositories(
        &self,
        path: &RelativePath,
    ) -> Result<(), FsError> {
        util::fs::unlink_recursive_keeping_repositories(&self.absolute(path)?).await?;
        Ok(())
    }
}

#[lore_macro::test_pub]
fn normalized_link_target(root: &Path, link: &Path) -> std::io::Result<(String, bool)> {
    let root = std::fs::canonicalize(root)?;
    let raw = std::fs::read_link(link)?;
    let parent = std::fs::canonicalize(link.parent().unwrap_or(&root))?;
    if !parent.starts_with(&root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symbolic link is outside repository",
        ));
    }
    let root = owning_repository_root(&root, &parent)?;
    let absolute = raw.is_absolute();
    let components = if absolute {
        raw.strip_prefix(&root)
            .map_err(|_error| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symbolic link leaves repository",
                )
            })?
            .components()
            .collect::<Vec<_>>()
    } else {
        raw.components().collect::<Vec<_>>()
    };
    let mut resolved = if absolute {
        root.clone()
    } else {
        parent.clone()
    };
    let mut spelling = Vec::<String>::new();
    for component in components {
        match component {
            std::path::Component::Normal(component) => {
                let component = component.to_str().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid link target")
                })?;
                if component.eq_ignore_ascii_case(".lore") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link targets the repository metadata directory",
                    ));
                }
                let actual =
                    resolve_directory_component(&resolved, component)?.ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "link target is missing")
                    })?;
                resolved.push(&actual);
                resolved = std::fs::canonicalize(&resolved)?;
                if !resolved.starts_with(&root) || is_nested_repository_root(&root, &resolved) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link target resolves outside repository",
                    ));
                }
                if resolved.strip_prefix(&root).ok().is_some_and(|path| {
                    path.components().any(|component| {
                        component
                            .as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(".lore")
                    })
                }) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link resolves into repository metadata",
                    ));
                }
                spelling.push(actual);
            }
            std::path::Component::ParentDir => {
                if !resolved.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "symbolic link target traverses a file",
                    ));
                }
                if resolved == root {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link leaves repository",
                    ));
                }
                resolved.pop();
                spelling.push("..".to_owned());
            }
            std::path::Component::CurDir | std::path::Component::RootDir => {}
            std::path::Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symbolic link leaves repository",
                ));
            }
        }
    }
    let target_parts = if absolute {
        let parent_parts: Vec<String> = parent
            .strip_prefix(&root)
            .unwrap_or_else(|_| Path::new(""))
            .components()
            .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
            .collect();
        let resolved_parts: Vec<String> = resolved
            .strip_prefix(&root)
            .unwrap_or_else(|_| Path::new(""))
            .components()
            .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
            .collect();
        let common = parent_parts
            .iter()
            .zip(&resolved_parts)
            .take_while(|(left, right)| left.eq_ignore_ascii_case(right))
            .count();
        let mut relative = vec!["..".to_owned(); parent_parts.len() - common];
        relative.extend(resolved_parts[common..].iter().cloned());
        relative
    } else {
        spelling
    };
    let target_text = if target_parts.is_empty() {
        ".".to_owned()
    } else {
        target_parts.join("/")
    };
    Ok((target_text, resolved.is_dir()))
}

/// Resolves an exact directory entry without enumerating its siblings, falling back to the
/// repository's case-insensitive path semantics only when the exact spelling is absent.
fn resolve_directory_component(
    directory: &Path,
    component: &str,
) -> std::io::Result<Option<String>> {
    match std::fs::symlink_metadata(directory.join(component)) {
        Ok(_) => return Ok(Some(component.to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let folded = component.to_lowercase();
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut actual = None;
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        if name.to_lowercase() == folded {
            if actual.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "directory entry is ambiguous",
                ));
            }
            actual = Some(name);
        }
    }
    Ok(actual)
}

#[lore_macro::test_pub]
pub(crate) fn validate_stored_link_target(
    root: &Path,
    link_parent: &Path,
    target: &str,
) -> std::io::Result<()> {
    let relative_parent = link_parent.strip_prefix(root).map_err(|_error| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symbolic link is outside repository",
        )
    })?;
    let root = std::fs::canonicalize(root)?;
    let link_parent = resolve_link_path(&root, &root.join(relative_parent))?;
    let root = owning_repository_root(&root, &link_parent)?;
    let target = Path::new(target);
    if target.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symbolic link target is absolute",
        ));
    }
    let components = target.components().collect::<Vec<_>>();
    let mut resolved = link_parent;
    for (index, component) in components.iter().enumerate() {
        match component {
            std::path::Component::Normal(component) => {
                let component = component.to_str().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid link target")
                })?;
                if component.eq_ignore_ascii_case(".lore") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link targets the repository metadata directory",
                    ));
                }
                let actual = resolve_directory_component(&resolved, component)?;
                let Some(actual) = actual else {
                    validate_missing_target_tail(&root, &mut resolved, &components[index + 1..])?;
                    return Ok(());
                };
                resolved.push(actual);
                resolved = std::fs::canonicalize(resolved)?;
                if !resolved.starts_with(&root)
                    || is_nested_repository_root(&root, &resolved)
                    || resolved.strip_prefix(&root).ok().is_some_and(|path| {
                        path.components().any(|component| {
                            component
                                .as_os_str()
                                .to_string_lossy()
                                .eq_ignore_ascii_case(".lore")
                        })
                    })
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link target resolves outside repository",
                    ));
                }
            }
            std::path::Component::ParentDir => {
                if resolved == root {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link leaves repository",
                    ));
                }
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symbolic link target is absolute",
                ));
            }
        }
    }
    Ok(())
}

fn validate_missing_target_tail(
    root: &Path,
    resolved: &mut PathBuf,
    components: &[std::path::Component<'_>],
) -> std::io::Result<()> {
    for component in components {
        match component {
            std::path::Component::Normal(component) => {
                if component.to_string_lossy().eq_ignore_ascii_case(".lore") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link targets the repository metadata directory",
                    ));
                }
                resolved.push(component);
            }
            std::path::Component::ParentDir => {
                if resolved == root {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link leaves repository",
                    ));
                }
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symbolic link target is absolute",
                ));
            }
        }
    }
    Ok(())
}

fn owning_repository_root(root: &Path, directory: &Path) -> std::io::Result<PathBuf> {
    let relative = directory.strip_prefix(root).map_err(|_error| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symbolic link is outside repository",
        )
    })?;
    let mut owner = root.to_path_buf();
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if current.join(".lore").is_dir() {
            owner.clone_from(&current);
        }
    }
    Ok(owner)
}

fn is_nested_repository_root(owner: &Path, path: &Path) -> bool {
    path != owner && path.starts_with(owner) && path.join(".lore").is_dir()
}

fn resolve_link_path(root: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let relative = path.strip_prefix(root).map_err(|_error| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "symbolic link is outside repository",
        )
    })?;
    let mut resolved = root.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(component) => {
                let component_text = component.to_str().ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid link path")
                })?;
                if component_text.eq_ignore_ascii_case(".lore") {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link is inside repository metadata",
                    ));
                }
                let actual =
                    resolve_directory_component(&resolved, component_text)?.ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "symbolic link parent is missing",
                        )
                    })?;
                resolved.push(actual);
                resolved = std::fs::canonicalize(resolved)?;
                if !resolved.starts_with(root) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link parent resolves outside repository",
                    ));
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if resolved == root {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "symbolic link parent leaves repository",
                    ));
                }
                resolved.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "symbolic link parent is absolute",
                ));
            }
        }
    }
    Ok(resolved)
}

/// A directory read from the OS file system, one chunk of entries and their metadata per
/// dispatch to the io driver.
pub struct OsDirectoryListing {
    entries: lore_io::DirStream,
    root: Arc<Path>,
    directory: PathBuf,
    /// The children a dry run answered for moving here without moving them
    /// ([`UnmovedPaths::children_of`]), listed after the directory's own.
    unmoved: Vec<DirectoryEntry>,
}

impl OsDirectoryListing {
    /// The next entry the repository tracks, passing over every entry it holds nothing for.
    pub(crate) async fn next(&mut self) -> Option<Result<DirectoryEntry, FsError>> {
        loop {
            match self.next_with_untracked().await? {
                Ok(ListedEntry::Tracked(entry)) => return Some(Ok(entry)),
                Ok(ListedEntry::Untracked(_) | ListedEntry::Unnamed) => {}
                Err(err) => return Some(Err(err)),
            }
        }
    }

    /// The next entry, a symbolic link and a special file included, one of those whose name is not
    /// text as [`ListedEntry::Unnamed`], which the repository holds nothing for either way. An
    /// entry that could not be read is passed over, and any other entry whose name is not text is
    /// an error.
    pub(crate) async fn next_with_untracked(&mut self) -> Option<Result<ListedEntry, FsError>> {
        while let Some(entry) = self.entries.next().await {
            if let Ok(found) = &entry
                && found.is_symlink
                && found.file_name.to_str().is_none()
            {
                continue;
            }
            if let Ok(found) = &entry
                && (found
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.kind == StatKind::Other))
            {
                return Some(Ok(match entry_name(found.file_name.clone()) {
                    Ok(name) => ListedEntry::Untracked(name),
                    Err(_) => ListedEntry::Unnamed,
                }));
            }
            let link_target = if let Ok(found) = &entry
                && found.is_symlink
            {
                let link_path = self.directory.join(&found.file_name);
                let root = self.root.clone();
                let normalized = lore_base::lore_spawn_blocking!(move || {
                    normalized_link_target(&root, &link_path)
                })
                .await
                .internal("resolving a listed symbolic link");
                Some(match normalized {
                    Ok(normalized) => normalized,
                    Err(error) => return Some(Err(error.into())),
                })
            } else {
                None
            };
            if let Some(Err(error)) = &link_target
                && error.kind() == std::io::ErrorKind::PermissionDenied
            {
                if let Ok(found) = &entry {
                    lore_warn!(
                        "Skipping symbolic link '{}': {}",
                        self.directory.join(&found.file_name).display(),
                        error
                    );
                    if let Ok(name) = entry_name(found.file_name.clone()) {
                        return Some(Ok(ListedEntry::Untracked(name)));
                    }
                }
                continue;
            }
            match file_list_item(entry)
                .forward_any::<FsError>("A directory entry names what is not text")
            {
                Ok(Some(item)) => {
                    let mut info = item.info;
                    if let Some(Ok((target, target_is_dir))) = link_target {
                        info = FileInfo::Symlink {
                            target_is_dir,
                            target_exists: true,
                            size: target.len() as u64,
                            mtime: info.mtime(),
                        };
                    }
                    return Some(Ok(ListedEntry::Tracked(DirectoryEntry {
                        name: item.name,
                        info,
                        name_hash: item.name_hash,
                    })));
                }
                Ok(None) => {}
                Err(err) => return Some(Err(err)),
            }
        }
        self.unmoved
            .pop()
            .map(|entry| Ok(ListedEntry::Tracked(entry)))
    }
}

/// All operations delegate to the regular OS file system.
impl OsOperation {
    /// This provider's
    /// [`changes_from_filesystem_to_state`](crate::fs::filesystem_provider::InstanceReadOperationImpl::changes_from_filesystem_to_state).
    pub fn changes_from_filesystem_to_state(
        &self,
        diff: FilesystemDiffContext,
    ) -> ChangeStream<FilesystemDiffStats> {
        ChangeStream::spawn(async move |changes| {
            crate::state::os_diff::diff_os_filesystem(diff, &changes).await
        })
    }

    /// A path mid-deletion stats as `PermissionDenied` on Windows rather than
    /// `NotFound`, and a path below a file as `NotADirectory`, so all of them report a
    /// non-existent path.
    pub async fn file_info(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
        let path = self.absolute(path)?;
        if let Ok(link) = lore_io::IoDriver::global().symlink_stat(path.clone()).await
            && (link.reparse_point || link.kind == StatKind::Other)
        {
            match lore_io::IoDriver::global().read_link(path.clone()).await {
                Ok(raw_target) => {
                    let root = self.filesystem_root.clone();
                    let link_path = path.clone();
                    let normalized = lore_base::lore_spawn_blocking!(move || {
                        normalized_link_target(&root, &link_path)
                    })
                    .await
                    .internal("resolving a symbolic link target")?;
                    let (target, target_is_dir, target_exists) = match normalized {
                        Ok((target, target_is_dir)) => (target, target_is_dir, true),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                            raw_target.to_string_lossy().into_owned(),
                            link.kind == StatKind::Directory,
                            false,
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                            (raw_target.to_string_lossy().into_owned(), false, false)
                        }
                        Err(error) => return Err(error.into()),
                    };
                    return Ok(FileInfo::Symlink {
                        target_is_dir,
                        target_exists,
                        size: target.len() as u64,
                        mtime: 0,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(error.into()),
            }
        }
        match lore_io::IoDriver::global().stat(path).await {
            Ok(stat) => Ok(FileInfo::from_stat(&stat)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(FileInfo::NotExist)
            }
            Err(e)
                if cfg!(target_family = "windows")
                    && e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                Ok(FileInfo::NotExist)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Reads the paths on the blocking pool, [`DIRECTORIES_PER_TASK`] to a task and
    /// [`DIRECTORY_TASKS_AT_ONCE`] tasks side by side, each through one path buffer
    /// ([`directories_held_below`]).
    pub async fn directories_held(
        &self,
        paths: Arc<[RelativePath]>,
        held: &mut Vec<bool>,
    ) -> Result<(), FsError> {
        held.reserve(paths.len());
        let mut tasks = tokio::task::JoinSet::new();
        let mut answered: Vec<Option<Vec<bool>>> = Vec::new();
        let mut starts = (0..paths.len()).step_by(DIRECTORIES_PER_TASK).enumerate();
        loop {
            while tasks.len() < DIRECTORY_TASKS_AT_ONCE
                && let Some((index, start)) = starts.next()
            {
                let root = self.filesystem_root.clone();
                let paths = paths.clone();
                let end = paths.len().min(start + DIRECTORIES_PER_TASK);
                lore_base::lore_spawn_blocking!(tasks, move || {
                    (index, directories_held_below(&root, &paths[start..end]))
                });
            }
            let Some(joined) = tasks.join_next().await else {
                break;
            };
            let (index, read) = joined.internal("Reading whether directories are held")?;
            if answered.len() <= index {
                answered.resize_with(index + 1, || None);
            }
            answered[index] = Some(read?);
        }
        for read in answered.into_iter().flatten() {
            held.extend(read);
        }
        Ok(())
    }

    /// The same lookup as [`file_info`](Self::file_info): the working tree is the only view
    /// this provider has, so a tracked path and an untracked one are read alike.
    pub async fn untracked_file_info(&self, path: &RelativePath) -> Result<FileInfo, FsError> {
        self.file_info(path).await
    }

    /// A path through a name no node may carry, which the root is refused for, is held in no
    /// spelling.
    /// [`CaseLookup::OnMiss`] on Linux, whose file systems do not fold case, and
    /// [`CaseLookup::Listing`] elsewhere.
    pub fn case_lookup(&self) -> CaseLookup {
        if cfg!(target_os = "linux") {
            CaseLookup::OnMiss
        } else {
            CaseLookup::Listing
        }
    }

    /// This provider's
    /// [`holds_name_exactly`](crate::fs::filesystem_provider::InstanceReadOperationImpl::holds_name_exactly).
    pub async fn holds_name_exactly(&self, path: &RelativePath) -> Option<bool> {
        let Ok(path) = self.absolute(path) else {
            return Some(false);
        };
        lore_io::IoDriver::global().holds_name_exactly(path).await
    }

    /// A path holding no directory, nothing or a file, is not found ([`listing_failure`]).
    ///
    /// In a dry run that answered for moves without making them, the children those moves would
    /// have left in the directory are listed with its own, read on the cold path
    /// [`Self::unmoved_children`] is boxed as.
    pub async fn read_directory(&self, path: &RelativePath) -> Result<DirectoryListing, FsError> {
        let directory = self.absolute(path)?;
        let entries = lore_io::IoDriver::global()
            .read_dir(directory.clone())
            .await
            .map_err(|error| listing_failure(error, path))?;
        let unmoved = if self.unmoved.any.load(Ordering::Acquire) {
            Box::pin(self.unmoved_children(path)).await?
        } else {
            Vec::new()
        };
        Ok(DirectoryListing::new(StaticDispatchDirectoryListing::Os(
            Box::new(OsDirectoryListing {
                entries,
                root: self.filesystem_root.clone(),
                directory,
                unmoved,
            }),
        )))
    }

    /// This provider's
    /// [`content_source`](crate::fs::filesystem_provider::InstanceReadOperationImpl::content_source).
    #[allow(clippy::unused_async)]
    pub async fn content_source(
        &self,
        path: &RelativePath,
    ) -> Result<lore_storage::ContentSource<'static>, FsError> {
        let absolute = self.absolute(path)?;
        if let Ok(link) = lore_io::IoDriver::global()
            .symlink_stat(absolute.clone())
            .await
            && (link.reparse_point || link.kind == StatKind::Other)
        {
            match lore_io::IoDriver::global()
                .read_link(absolute.clone())
                .await
            {
                Ok(raw_target) => {
                    let root = self.filesystem_root.clone();
                    let link_path = absolute.clone();
                    let normalized = lore_base::lore_spawn_blocking!(move || {
                        normalized_link_target(&root, &link_path)
                    })
                    .await
                    .internal("resolving a symbolic link target")?;
                    let target = match normalized {
                        Ok((target, _)) => target,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            raw_target.to_string_lossy().into_owned()
                        }
                        Err(error) => return Err(error.into()),
                    };
                    return Ok(lore_storage::ContentSource::memory(Bytes::copy_from_slice(
                        target.as_bytes(),
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(lore_storage::ContentSource::owned_file(absolute))
    }

    /// Measures the file the operation's root holds at `path` against the stored object's own
    /// fragmentation, which is the only comparison that holds: a commit may reuse a previous
    /// fragmentation, so the stored hash is a function of the content and of how it came to be
    /// chunked, and re-hashing the content from scratch does not reproduce it.
    ///
    /// Fetches fragment metadata but never content payloads, so the cost is bounded by the file
    /// however large the stored object is.
    ///
    /// The source is named per call and the hashes come from `established`, so a caller measuring
    /// one path against several addresses reads it no more than the answers require.
    pub async fn file_holds_content(
        &self,
        repository: Arc<RepositoryContext>,
        path: &RelativePath,
        _mtime: u64,
        previous: Address,
        previous_size: u64,
        established: &lore_storage::ContentHashes,
    ) -> Result<NodeComparison, FsError> {
        let source = self.content_source(path).await?;
        let matched = crate::immutable::file_matches(
            repository,
            previous,
            Some(previous_size as usize),
            &source,
            established,
        )
        .await
        .forward_any::<FsError>("Failed to compare the file to stored content")?;

        Ok(crate::state::node_comparison(matched))
    }

    /// Answers from the file system's own identity of the file each path names, following symbolic
    /// links, as [`lore_io::IoDriver::names_one_entry`] does.
    pub async fn names_one_entry(
        &self,
        from: &RelativePath,
        to: &RelativePath,
    ) -> Result<Option<bool>, FsError> {
        Ok(lore_io::IoDriver::global()
            .names_one_entry(self.absolute(from)?, self.absolute(to)?)
            .await?)
    }
}

impl OsOperation {
    /// This provider's
    /// [`make_executable`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::make_executable).
    pub async fn make_executable(
        &self,
        path: &RelativePath,
        executable: bool,
    ) -> Result<(), FsError> {
        util::fs::set_executable(self.absolute(path)?, None, executable).await?;
        Ok(())
    }

    /// This provider's
    /// [`create_dir_all`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::create_dir_all).
    pub async fn create_dir_all(&self, path: &RelativePath) -> Result<(), FsError> {
        let path = self.absolute(path)?;
        lore_io::IoDriver::global().create_dir_all(path).await?;
        Ok(())
    }

    /// This provider's
    /// [`write_file`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::write_file).
    pub async fn write_file(&self, path: &RelativePath, contents: Bytes) -> Result<(), FsError> {
        let path = self.absolute(path)?;
        lore_io::IoDriver::global()
            .write_file_bytes(path, contents, false)
            .await?;
        Ok(())
    }

    /// Only a move to another spelling of the path's own name is checked for a file it would
    /// replace ([`held_duplicate_dropped`]), boxed as the cold path it is: no other rename pays
    /// for it.
    pub async fn rename(&self, from: &RelativePath, to: &RelativePath) -> Result<(), FsError> {
        let respelled =
            from.as_str() != to.as_str() && from.as_lowercase_str() == to.as_lowercase_str();
        let (from, to) = (self.absolute(from)?, self.absolute(to)?);
        if respelled && Box::pin(held_duplicate_dropped(&from, &to)).await? {
            return Ok(());
        }
        rename_unifying(&from, &to, HeldFiles::Kept).await?;
        Ok(())
    }

    /// This provider's
    /// [`remove`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::remove).
    pub async fn remove(&self, path: &RelativePath) -> Result<(), FsError> {
        let path = self.absolute(path)?;
        util::fs::unlink(path).await?;
        Ok(())
    }

    /// This provider's
    /// [`remove_recursive`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::remove_recursive).
    pub async fn remove_recursive(&self, path: &RelativePath) -> Result<(), FsError> {
        let path = self.absolute(path)?;
        util::fs::unlink_recursive(path).await?;
        Ok(())
    }

    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub fn remove_empty_directory(
        &self,
        path: &RelativePath,
    ) -> impl Future<Output = Result<(), FsError>> + Send {
        async move {
            lore_io::IoDriver::global()
                .remove_dir(self.absolute(path)?)
                .await
                .map_err(|error| removal_failure(error, path))?;
            Ok(())
        }
    }

    /// Takes the mode for the executable bit from what the write answered, or from a stat by
    /// path where the write answered nothing.
    ///
    /// Answers the [`FileInfo`] the write answered for a file of one fragment on Windows, where
    /// the volume of the working tree's root keeps the time the write answers ([`WrittenTime`])
    /// and nothing changes the file's mode after the write. Every other file is stat'd by path
    /// once closed: one written from a fragment list, whose write answers nothing; one in a
    /// working tree whose volume is not measured, where the time read on the open handle may not
    /// be the time the file keeps; and one on Unix, whose volumes are not measured, and where
    /// setting the executable bit changes the mode the write answered. A `ReFS` volume that
    /// refuses the time set on the handle answers the time read there, which can be a tick
    /// early, and the next scan hashes the file once.
    ///
    /// The directory above the file is created where the write finds it missing, so a file
    /// written into a directory that is there costs no call on that directory.
    pub async fn write_node(
        &self,
        repository: Arc<RepositoryContext>,
        node: &Node,
        path: &RelativePath,
    ) -> Result<FileInfo, FsError> {
        let relative_path = path.clone();
        let path = self.absolute(path)?;
        let keeps_written_time =
            cfg!(target_family = "windows") && repository.written_time() != WrittenTime::Unmeasured;
        if node.mode & NodeFileMode::SYMBOLIC_LINK != 0 {
            let target = immutable::read(
                repository.clone(),
                node.address,
                None,
                immutable::read_options_from_repository(&repository),
            )
            .await
            .forward_any::<FsError>("reading symbolic link target")?;
            let target = std::str::from_utf8(&target).map_err(|error| {
                FsError::internal_with_context(error, "decoding symbolic link target")
            })?;
            let validation_root = self.filesystem_root.to_path_buf();
            let validation_parent = path.parent().unwrap_or(&self.filesystem_root).to_path_buf();
            let validation_target = target.to_owned();
            let validation = lore_base::lore_spawn_blocking!(move || {
                validate_stored_link_target(
                    &validation_root,
                    &validation_parent,
                    &validation_target,
                )
            })
            .await
            .internal("validating symbolic link target")?;
            if let Err(error) = validation {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    lore_warn!("Skipping symbolic link '{}': {}", path.display(), error);
                    return Ok(FileInfo::NotExist);
                }
                return Err(error.into());
            }
            let target_path = PathBuf::from(target);
            let target_is_dir = node.mode & NodeFileMode::SYMBOLIC_LINK_DIRECTORY != 0;
            let driver = lore_io::IoDriver::global();
            if let Some(parent) = path.parent() {
                driver.create_dir_all(parent.to_path_buf()).await?;
            }
            if let Ok(existing) = driver.symlink_stat(path.clone()).await {
                if existing.kind == StatKind::Directory {
                    driver.remove_dir(path.clone()).await?;
                } else {
                    driver.remove_file(path.clone()).await?;
                }
            }
            #[cfg(target_family = "windows")]
            let target_path = if target_is_dir {
                let parent = path.parent().unwrap_or(&self.filesystem_root);
                absolute_lexical(&parent.join(&target_path))?
            } else {
                target_path
            };
            driver
                .create_symlink(target_path, path.clone(), target_is_dir)
                .await?;
            return self.file_info(&relative_path).await;
        }
        {
            let options = immutable::read_options_from_repository(&repository).creating_parent();
            let (_, written) =
                write_addressed_content(repository, node.address, &path, options).await?;
            let executable = node.mode & NodeFileMode::Executable == NodeFileMode::Executable;
            util::fs::metadata_set_executable(&path, written.as_ref(), executable).await;
            if keeps_written_time && let Some(stat) = written {
                return Ok(FileInfo::from_stat(&stat));
            }
        }
        Ok(FileInfo::from_stat(
            &lore_io::IoDriver::global().stat(path).await?,
        ))
    }

    /// This provider's
    /// [`set_file_to_immutable_store_contents`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::set_file_to_immutable_store_contents).
    pub async fn set_file_to_immutable_store_contents(
        &self,
        repository: Arc<RepositoryContext>,
        address: Address,
        path: &RelativePath,
    ) -> Result<(Fragment, Option<FileInfo>), FsError> {
        let path = self.absolute(path)?;
        let options = immutable::read_options_from_repository(&repository);
        let (fragment, metadata) =
            write_addressed_content(repository, address, &path, options).await?;
        Ok((fragment, metadata.as_ref().map(FileInfo::from_stat)))
    }

    /// This provider's
    /// [`copy_file`](crate::fs::filesystem_provider::InstanceWriteOperationImpl::copy_file).
    pub async fn copy_file(
        &self,
        source_path: &RelativePath,
        destination_path: &RelativePath,
    ) -> Result<(), FsError> {
        lore_io::IoDriver::global()
            .copy(
                self.absolute(source_path)?,
                self.absolute(destination_path)?,
            )
            .await?;
        Ok(())
    }
}

#[cfg(target_family = "windows")]
fn absolute_lexical(path: &Path) -> std::io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Represents a single filesystem item.
/// Used for directory children enumeration and single file metadata.
pub struct FileListItem {
    /// The name of the file/directory (not the full path).
    pub name: String,
    /// What was measured of it: a file with its size, time and mode, or a directory.
    pub info: FileInfo,
    /// Pre-computed hash of the lowercase name for efficient lookups.
    pub name_hash: u64,
}

/// The entries of a directory a walk takes one at a time: read from the file system, or held by an
/// operation that answers for the directory itself.
pub enum EntryListing {
    Os {
        entries: Box<lore_io::DirStream>,
        root: PathBuf,
        directory: PathBuf,
    },
    Items(std::vec::IntoIter<FileListItem>),
}

impl EntryListing {
    /// The next entry: `Ok(None)` for one the walk carries nothing for, and `None` once the
    /// directory is exhausted. See [`file_list_item`].
    pub async fn next(&mut self) -> Option<Result<Option<FileListItem>, PathError>> {
        match self {
            EntryListing::Os {
                entries,
                root,
                directory,
            } => {
                let entry = entries.next().await?;
                Some(file_list_item_in_root(entry, root, directory).await)
            }
            EntryListing::Items(items) => items.next().map(|item| Ok(Some(item))),
        }
    }

    /// [`Self::next`], skipping each entry read from the file system that `passes_over` says the
    /// walk passes over unread. An operation's own entries are what it holds, and are all taken.
    pub async fn next_unless(
        &mut self,
        mut passes_over: impl FnMut(&std::io::Result<lore_io::DirEntry>) -> bool,
    ) -> Option<Result<Option<FileListItem>, PathError>> {
        match self {
            EntryListing::Os {
                entries,
                root,
                directory,
            } => loop {
                let entry = entries.next().await?;
                if !passes_over(&entry) {
                    return Some(file_list_item_in_root(entry, root, directory).await);
                }
            },
            EntryListing::Items(items) => items.next().map(|item| Ok(Some(item))),
        }
    }
}

async fn file_list_item_in_root(
    entry: std::io::Result<lore_io::DirEntry>,
    root: &Path,
    directory: &Path,
) -> Result<Option<FileListItem>, PathError> {
    let Ok(found) = &entry else {
        return file_list_item(entry);
    };
    if !found.is_symlink {
        return file_list_item(entry);
    }
    let path = directory.join(&found.file_name);
    let root = root.to_path_buf();
    let link_path = path.clone();
    let normalized =
        lore_base::lore_spawn_blocking!(move || { normalized_link_target(&root, &link_path) })
            .await
            .map_err(|_error| InvalidPath {
                path: directory.display().to_string(),
            })?;
    match normalized {
        Ok((target, target_is_dir)) => {
            let mut item = file_list_item(entry)?;
            if let Some(item) = &mut item {
                item.info = FileInfo::Symlink {
                    target_is_dir,
                    target_exists: true,
                    size: target.len() as u64,
                    mtime: item.info.mtime(),
                };
            }
            Ok(item)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => file_list_item(entry),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            lore_warn!("Skipping symbolic link '{}': {}", path.display(), error);
            Ok(None)
        }
        Err(error) => Err(InvalidPath {
            path: format!("{} ({error})", path.display()),
        }
        .into()),
    }
}

/// Result of listing a filesystem path.
/// Provides type-safe distinction between file and directory cases.
pub enum PathListingResult {
    /// The path was a directory.
    ///
    /// The listing yields an entry per child, named relative to the directory (just the
    /// filename, not the full path). [`file_list_item`] turns one into a [`FileListItem`].
    Directory { listing: EntryListing },

    /// The path was a file or symbolic link.
    ///
    /// The `item.name` is the filename component of the path that was queried.
    /// For example, querying `/foo/bar/file.txt` yields `item.name = "file.txt"`.
    File { item: FileListItem },

    /// The path names a symbolic link whose target escapes the repository.
    Skipped,

    /// The path did not exist, was not accessible, or was a special file type (device, socket)
    /// that the repository does not track.
    NotFound,

    /// The path was a directory that could not be listed, so what it holds is unknown.
    Unlistable,
}

impl PathListingResult {
    /// Returns true if the path was a directory.
    pub fn is_directory(&self) -> bool {
        matches!(self, PathListingResult::Directory { .. })
    }

    /// Returns true if the path was a file.
    pub fn is_file(&self) -> bool {
        matches!(self, PathListingResult::File { .. })
    }

    /// Returns true if the path was not found or not accessible.
    pub fn is_not_found(&self) -> bool {
        matches!(self, PathListingResult::NotFound)
    }
}

/// Describes one listing entry.
///
/// `Ok(None)` is an entry the repository does not track, such as a special file, or one whose
/// metadata could not be read. A symbolic link is reported by its own name and target text,
/// including one whose target is missing. One unreadable name says nothing about the rest of the
/// directory.
///
/// An error is a name that is not text. Nothing can be done with such a name that is not a
/// guess: it hashes to a node the tree does not hold, and staging it would record a name no
/// file answers to. Only the message it is reported in spells it lossily.
pub fn file_list_item(
    entry: std::io::Result<lore_io::DirEntry>,
) -> Result<Option<FileListItem>, PathError> {
    let Ok(entry) = entry else {
        return Ok(None);
    };
    if entry.is_symlink {
        let name = entry_name(entry.file_name)?;
        let name_hash = hash_string(name.as_str());
        let target = entry
            .link_target
            .as_ref()
            .map(|target| target.as_os_str().to_string_lossy());
        return Ok(Some(FileListItem {
            info: FileInfo::Symlink {
                target_is_dir: entry
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.kind == lore_io::StatKind::Directory),
                target_exists: entry.link_target.is_some() && entry.metadata.is_some(),
                size: target.map_or(0, |target| target.len() as u64),
                mtime: entry
                    .metadata
                    .as_ref()
                    .map_or(0, |metadata| util::fs::modified_millis(metadata.modified)),
            },
            name,
            name_hash,
        }));
    }
    let Some(metadata) = listed_metadata(&entry) else {
        return Ok(None);
    };
    let info = FileInfo::from_stat(metadata);
    let name = entry_name(entry.file_name)?;
    let name_hash = hash_string(name.as_str());
    Ok(Some(FileListItem {
        info,
        name,
        name_hash,
    }))
}

/// The metadata of `entry` where a listing describes it ([`file_list_item`]): `None` for a link,
/// an entry whose metadata would not resolve, and one the file system holds as neither a file nor
/// a directory.
fn listed_metadata(entry: &lore_io::DirEntry) -> Option<&lore_io::Stat> {
    if entry.is_symlink {
        return None;
    }
    entry
        .metadata
        .as_ref()
        .filter(|metadata| metadata.kind != lore_io::StatKind::Other)
}

/// A directory entry's name as text, taking the bytes the listing already owns rather than a
/// copy of them. A name that is not text is an error naming it lossily.
pub fn entry_name(name: std::ffi::OsString) -> Result<String, PathError> {
    name.into_string().map_err(|name| {
        InvalidPath {
            path: name.to_string_lossy().into_owned(),
        }
        .into()
    })
}

/// Lists a filesystem path, automatically handling both file and directory cases.
///
/// # Arguments
/// * `path` - The filesystem path to list
///
/// # Returns
/// * `PathListingResult::Directory` - If path is a directory, with a listing of its children
/// * `PathListingResult::File` - If path is a single file, with its metadata
/// * `PathListingResult::Unlistable` - If path is a directory that cannot be listed
/// * `PathListingResult::NotFound` - If path doesn't exist or isn't accessible
///
/// # Path Semantics
/// - For directories: Each item's `name` is the child filename (e.g., "file.txt")
/// - For files: The item's `name` is the filename component (e.g., "file.txt" for "/foo/file.txt")
///
/// Listing is attempted before the path is described, since a caller walking a tree reaches this
/// with a directory almost every time — the walk recurses into those and compares files in place.
pub async fn list_path(path: PathBuf) -> Result<PathListingResult, PathError> {
    let driver = lore_io::IoDriver::global();
    let root = if let Ok(link) = driver.symlink_stat(path.clone()).await
        && (link.reparse_point || link.kind == lore_io::StatKind::Other)
    {
        path.parent().unwrap_or(&path).to_path_buf()
    } else if driver
        .stat(path.clone())
        .await
        .is_ok_and(|stat| stat.kind == lore_io::StatKind::Directory)
    {
        path.clone()
    } else {
        path.parent().unwrap_or(&path).to_path_buf()
    };
    list_path_in_root(path, root).await
}

pub(crate) async fn list_path_in_root(
    path: PathBuf,
    root: PathBuf,
) -> Result<PathListingResult, PathError> {
    let driver = lore_io::IoDriver::global();

    if let Ok(link) = driver.symlink_stat(path.clone()).await
        && (link.reparse_point || link.kind == lore_io::StatKind::Other)
    {
        match driver.read_link(path.clone()).await {
            Ok(raw_target) => {
                let link_path = path.clone();
                let normalized = lore_base::lore_spawn_blocking!(move || {
                    normalized_link_target(&root, &link_path)
                })
                .await
                .map_err(|_error| InvalidPath {
                    path: path.display().to_string(),
                })?;
                let (target, target_is_dir, target_exists) = match normalized {
                    Ok((target, target_is_dir)) => (target, target_is_dir, true),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                        raw_target.to_string_lossy().into_owned(),
                        link.kind == lore_io::StatKind::Directory,
                        false,
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        lore_warn!("Skipping symbolic link '{}': {}", path.display(), error);
                        return Ok(PathListingResult::Skipped);
                    }
                    Err(error) => {
                        return Err(InvalidPath {
                            path: format!("{} ({error})", path.display()),
                        }
                        .into());
                    }
                };
                let file_name = match path.file_name() {
                    Some(name) => entry_name(name.to_os_string())?,
                    None => String::new(),
                };
                let name_hash = hash_string(&file_name);
                return Ok(PathListingResult::File {
                    item: FileListItem {
                        name: file_name,
                        info: FileInfo::Symlink {
                            target_is_dir,
                            target_exists,
                            size: target.len() as u64,
                            mtime: 0,
                        },
                        name_hash,
                    },
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(error) => {
                return Err(InvalidPath {
                    path: format!("{} ({error})", path.display()),
                }
                .into());
            }
        }
    }

    if let Ok(listing) = driver.read_dir(path.as_path()).await {
        return Ok(PathListingResult::Directory {
            listing: EntryListing::Os {
                entries: Box::new(listing),
                root,
                directory: path,
            },
        });
    }

    let Ok(metadata) = driver.stat(path.as_path()).await else {
        return Ok(PathListingResult::NotFound);
    };

    if metadata.kind == lore_io::StatKind::Directory {
        return Ok(PathListingResult::Unlistable);
    }
    if metadata.kind == lore_io::StatKind::File {
        let file_name = match path.file_name() {
            Some(name) => entry_name(name.to_os_string())?,
            None => String::new(),
        };
        let name_hash = hash_string(file_name.as_str());

        Ok(PathListingResult::File {
            item: FileListItem {
                name: file_name,
                info: FileInfo::from_stat(&metadata),
                name_hash,
            },
        })
    } else {
        // Symlink or other special file type
        Ok(PathListingResult::NotFound)
    }
}

/// Puts the content `address` names at `path`, read with `options`, with the fragment it came
/// from and what the write left there where the write reported it.
///
/// The zero hash every empty file carries addresses nothing and leaves an empty file: the store
/// answers for it without being read, there being no content to find.
///
/// Returns [`immutable::read_into_file`]'s future with its error forwarded, without a future of
/// its own.
fn write_addressed_content(
    repository: Arc<RepositoryContext>,
    address: Address,
    path: &Path,
    options: lore_storage::ReadOptions,
) -> impl Future<Output = Result<(Fragment, Option<lore_io::Stat>), FsError>> {
    immutable::read_into_file(repository, address, path, None, options)
        .map(|written| written.forward_any::<FsError>("Failed to read file"))
}

/// Carries the file at `from_path` to `to_path` without a rename, which is what a move between two
/// filesystems takes: no rename crosses one.
async fn copy_and_unlink(from_path: &Path, to_path: &Path) -> std::io::Result<()> {
    let driver = lore_io::IoDriver::global();
    lore_debug!(
        "Copying {} -> {}, no rename carries it",
        from_path.display(),
        to_path.display()
    );
    driver.copy(from_path, to_path).await?;
    driver.remove_file(from_path).await?;
    Ok(())
}

/// The OS implementation of [`InstanceWriteOperationImpl::rename`] tries to rename the entry at
/// `from_path` to `to_path`. If the rename fails, it uses [`unify_refused_rename`]. On Windows,
/// renaming a directory onto a file succeeds: the system replaces the file with the directory.
///
/// It boxes only the future for a refused rename because unification recurses through that
/// future. A successful rename boxes no future. This is not an `async fn`, which would hold a
/// second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn rename_unifying<'a>(
    from_path: &'a Path,
    to_path: &'a Path,
    held: HeldFiles,
) -> impl Future<Output = std::io::Result<()>> + Send + 'a {
    async move {
        lore_debug!(
            "Try rename {} -> {}",
            from_path.display(),
            to_path.display()
        );
        match lore_io::IoDriver::global().rename(from_path, to_path).await {
            Ok(()) => {
                lore_debug!("Renamed {} -> {}", from_path.display(), to_path.display());
                Ok(())
            }
            Err(refused) => {
                let unifying: Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>> =
                    Box::pin(unify_refused_rename(from_path, to_path, refused, held));
                unifying.await
            }
        }
    }
}

/// The path `clash`, an absolute path below `to_path`, the absolute path of `to`, names, spelled
/// from the root `to` is spelled from. `None` where a name on the way is not text.
fn spelled_below(to: &RelativePath, to_path: &Path, clash: &Path) -> Option<RelativePath> {
    let mut spelled = to.clone();
    for name in clash.strip_prefix(to_path).ok()?.components() {
        spelled = spelled.join(name.as_os_str().to_str()?);
    }
    Some(spelled)
}

/// How a merge of two directories settles a child file that meets a file of other content at its
/// destination.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldFiles {
    /// The merge is refused before it moves anything, and both files stay.
    Kept,
    /// The child file replaces the file at its destination.
    Replaced,
}

/// Moves what the file system holds at `from_path` to `to_path` by hand, the rename between them
/// having been refused with `refused`.
///
/// A file goes to `to_path` whether or not a file is there, one that is there being removed first.
/// A directory hands each child over to `to_path` before it goes ([`merge_directory`]); a
/// destination that is not there is created to take them. A destination directory that is there
/// is first checked in full ([`check_merge`]), so a merge `held` refuses moves nothing. A
/// `from_path` and `to_path` of different kinds are refused, there being no move that leaves one of
/// them.
///
/// A `to_path` naming the entry `from_path` does, as another spelling of its name does on a file
/// system that folds case, or one that cannot be told apart from it, is not unified: removing or
/// emptying it could remove the source. `refused` is answered and both stay as they stand, as it
/// is for a `to_path` the rename refused as not found, whose directory is missing.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn unify_refused_rename<'a>(
    from_path: &'a Path,
    to_path: &'a Path,
    refused: std::io::Error,
    held: HeldFiles,
) -> impl Future<Output = std::io::Result<()>> + Send + 'a {
    async move {
        let driver = lore_io::IoDriver::global();
        let from_kind = driver.stat(from_path).await?.kind;
        let to_kind = match driver.stat(to_path).await {
            Ok(stat) => Some(stat.kind),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        if to_kind.is_none() && refused.kind() == std::io::ErrorKind::NotFound {
            return Err(refused);
        }

        if let Some(to_kind) = to_kind
            && (from_kind == StatKind::Directory) != (to_kind == StatKind::Directory)
        {
            return Err(tokio::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Unable to rename, file/directory mismatch",
            ));
        }

        if to_kind.is_some()
            && !matches!(
                driver.names_one_entry(from_path, to_path).await,
                Ok(Some(false) | None)
            )
        {
            return Err(refused);
        }

        if from_kind == StatKind::File {
            if to_kind.is_some() {
                driver.remove_file(to_path).await?;
                if driver.rename(from_path, to_path).await.is_ok() {
                    return Ok(());
                }
            }
            copy_and_unlink(from_path, to_path).await?;
        } else {
            if to_kind.is_none() {
                driver.create_dir_all(to_path).await?;
            } else {
                check_merge(from_path, to_path, held, None).await?;
            }
            merge_directory(from_path, to_path, held).await?;
        }

        lore_debug!("Renamed {} -> {}", from_path.display(), to_path.display());
        Ok(())
    }
}

/// Hands each child of the directory `from_path` over to the directory `to_path`, then removes
/// `from_path`. A child the destination holds nothing under is renamed ([`rename_unifying`]), a
/// child directory meeting a directory is merged into it in turn, and a child file meeting a file
/// of the same content is removed. A child file meeting a file of other content replaces it where
/// `held` says so, and otherwise fails the merge, which leaves the children handed over before it
/// where they went; [`check_merge`] answers that before anything moves.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn merge_directory<'a>(
    from_path: &'a Path,
    to_path: &'a Path,
    held: HeldFiles,
) -> impl Future<Output = std::io::Result<()>> + Send + 'a {
    async move {
        let driver = lore_io::IoDriver::global();
        // The listing is drained before the directory goes, so nothing is still walking it.
        let names = {
            let mut listing = driver.read_dir(from_path).await?;
            let mut names = Vec::new();
            while let Some(entry) = listing.next().await {
                names.push(entry?.file_name);
            }
            names
        };
        for name in names {
            let from_path = from_path.join(&name);
            let to_path = to_path.join(&name);
            match held_duplicate(&from_path, &to_path, HeldFiles::Kept).await {
                Ok(HeldDuplicate::Alike) => driver.remove_file(&from_path).await?,
                Ok(HeldDuplicate::Directories) => {
                    let merged: Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + '_>> =
                        Box::pin(merge_directory(&from_path, &to_path, held));
                    merged.await?;
                }
                Ok(HeldDuplicate::Nothing | HeldDuplicate::OneEntry | HeldDuplicate::Files) => {
                    rename_unifying(&from_path, &to_path, held).await?;
                }
                Err(err)
                    if held == HeldFiles::Replaced
                        && err.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    rename_unifying(&from_path, &to_path, held).await?;
                }
                Err(err) => return Err(err),
            }
        }
        driver.remove_dir_all(from_path).await
    }
}

/// Checks the merge of the directory `from_path` into the directory `to_path` that
/// [`merge_directory`] makes, moving nothing: answers the error the merge would fail with, for a
/// child file meeting a file of other content where `held` keeps it, or a child meeting an entry of
/// another kind, at any depth. Descends only into the directories both hold.
///
/// Where `clashes` is given, a child file meeting a file of other content that `held` keeps does
/// not fail the check: the path of the file it meets is pushed onto `clashes` instead. A child
/// file meeting a file that `held` replaces passes without their content being compared, and so
/// does a symbolic link meeting one of other target text.
///
/// A cold path: only a rename the system refused onto a directory that is there, and a check of a
/// rename to another spelling, take it, and it allocates a path per child of the directories both
/// hold.
async fn check_merge(
    from_path: &Path,
    to_path: &Path,
    held: HeldFiles,
    mut clashes: Option<&mut Vec<PathBuf>>,
) -> std::io::Result<()> {
    let driver = lore_io::IoDriver::global();
    let mut pending = vec![(from_path.to_path_buf(), to_path.to_path_buf())];
    while let Some((from, to)) = pending.pop() {
        match held_duplicate(&from, &to, held).await {
            Ok(HeldDuplicate::Directories) => {
                let mut listing = driver.read_dir(&from).await?;
                while let Some(entry) = listing.next().await {
                    let name = entry?.file_name;
                    pending.push((from.join(&name), to.join(&name)));
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => match &mut clashes {
                _ if held == HeldFiles::Replaced => {}
                Some(clashes) => clashes.push(to),
                None => return Err(err),
            },
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Fails where a directory both `from_path` and `to_path` hold, the two themselves or one below
/// them that a merge of the two descends into, holds in either an entry a listing describes under
/// a name that is not text ([`listed_name`]). Moves nothing. It descends into every directory
/// both hold, one the ignore file or the view excludes too, which no filter reaches here.
///
/// It walks the directories both hold as [`check_merge`] does, which checks no name: a merge it
/// passes moves such a name with the rest. A cold path: only a stage's rename to another spelling
/// that the system refused takes it, and it allocates a path per child of the directories both
/// hold.
async fn refuse_names_not_text_in_merge(from_path: &Path, to_path: &Path) -> Result<(), FsError> {
    let driver = lore_io::IoDriver::global();
    let mut pending = vec![(from_path.to_path_buf(), to_path.to_path_buf())];
    while let Some((from, to)) = pending.pop() {
        if !matches!(
            held_duplicate(&from, &to, HeldFiles::Kept).await,
            Ok(HeldDuplicate::Directories)
        ) {
            continue;
        }
        refuse_names_not_text(&to).await?;
        let mut listing = driver.read_dir(&from).await?;
        while let Some(entry) = listing.next().await {
            let entry = entry?;
            if let Some(name) = listed_name(&entry)? {
                pending.push((from.join(name), to.join(name)));
            }
        }
    }
    Ok(())
}

/// Fails where the directory at `path` holds an entry a listing describes under a name that is not
/// text ([`listed_name`]).
/// A cold path: only a stage's rename to another spelling ([`refuse_names_not_text_in_merge`])
/// and a dry run's ([`OsOperation::respell_unmoved`]) call it.
async fn refuse_names_not_text(path: &Path) -> Result<(), FsError> {
    let mut listing = lore_io::IoDriver::global().read_dir(path).await?;
    while let Some(entry) = listing.next().await {
        listed_name(&entry?)?;
    }
    Ok(())
}

/// The name of `entry` as text. `None` where it is not text and a listing leaves the entry out
/// ([`listed_metadata`]), as no stage takes it; [`name_not_text`] where it is not text otherwise.
fn listed_name(entry: &lore_io::DirEntry) -> Result<Option<&str>, FsError> {
    match entry.file_name.to_str() {
        Some(name) => Ok(Some(name)),
        None if listed_metadata(entry).is_none() => Ok(None),
        None => Err(name_not_text(&entry.file_name)),
    }
}

/// The error of a merge of two directories one of which holds an entry whose name, `name`, is not
/// text: [`InvalidPath`] naming the entry by its name, lossily, as a listing names it
/// ([`entry_name`]).
#[cold]
fn name_not_text(name: &std::ffi::OsStr) -> FsError {
    InvalidPath {
        path: name.to_string_lossy().into_owned(),
    }
    .into()
}

/// Settles a path moved to another spelling of its own name onto a destination holding a file, so
/// that it replaces no file: a file holding the content the destination's file holds is removed,
/// the destination keeping its own, and `true` is answered. A file the move may not replace is
/// refused and both are left as they stand ([`held_duplicate`]). `false` where the destination
/// holds nothing, the two are directories, or the two name one entry: the caller moves or
/// unifies those.
async fn held_duplicate_dropped(from_path: &Path, to_path: &Path) -> std::io::Result<bool> {
    if !matches!(
        held_duplicate(from_path, to_path, HeldFiles::Kept).await?,
        HeldDuplicate::Alike
    ) {
        return Ok(false);
    }
    lore_debug!(
        "Dropping {}, {} holds the same content or symbolic link target",
        from_path.display(),
        to_path.display()
    );
    lore_io::IoDriver::global().remove_file(from_path).await?;
    Ok(true)
}

/// What a move finds at its destination ([`held_duplicate`]).
#[lore_macro::test_pub]
#[derive(Debug, PartialEq, Eq)]
enum HeldDuplicate {
    /// The destination holds nothing, so the move replaces nothing.
    Nothing,
    /// The two name one entry, as two spellings do on a file system that folds case, or cannot
    /// be told apart.
    OneEntry,
    /// The two are directories, which are unified child by child.
    Directories,
    /// The two are files holding the same content, or symbolic links holding the same target
    /// text.
    Alike,
    /// The two are files, their content not compared: the move replaces the one at the
    /// destination ([`HeldFiles::Replaced`]).
    Files,
}

/// What moving `from_path` finds at `to_path`, changing neither. A file moved onto a file holding
/// other content is refused as already existing where `held` keeps it, and a file moved onto a
/// file `held` replaces is answered without the two being compared. A file against anything but
/// a file or a directory is refused as unsupported. No symbolic link is followed: where either may
/// be one, a name that is neither a file nor a directory or a reparse point, the two are compared
/// as symbolic links ([`linked_duplicate`]), and two that are neither, as two reparse points of
/// another kind, as files or directories. A `from_path` naming nothing is answered as naming the
/// entry `to_path` does, as nothing can be told about it, and so are two whose identities cannot
/// be read. The two are described, and told apart as one entry or two, in one job on the syscall
/// pool ([`lore_io::IoDriver::symlink_stat_pair`]), and two that are one entry are answered
/// without the comparison of symbolic links.
#[lore_macro::test_pub]
async fn held_duplicate(
    from_path: &Path,
    to_path: &Path,
    held: HeldFiles,
) -> std::io::Result<HeldDuplicate> {
    let (from_kind, from_len, to_kind, to_len, linked, one_entry) =
        match lore_io::IoDriver::global()
            .symlink_stat_pair(from_path, to_path)
            .await?
        {
            lore_io::StatPair::ToMissing => return Ok(HeldDuplicate::Nothing),
            lore_io::StatPair::FromMissing => return Ok(HeldDuplicate::OneEntry),
            lore_io::StatPair::Both {
                from,
                to,
                one_entry,
            } => (
                from.kind,
                from.len,
                to.kind,
                to.len,
                may_be_symlink(&from) || may_be_symlink(&to),
                one_entry,
            ),
        };
    if one_entry == Some(true) {
        return Ok(HeldDuplicate::OneEntry);
    }
    if linked && let Some(held) = Box::pin(linked_duplicate(from_path, to_path)).await? {
        return Ok(held);
    }
    if one_entry.is_none() {
        return Ok(HeldDuplicate::OneEntry);
    }
    match (from_kind, to_kind) {
        (StatKind::Directory, StatKind::Directory) => Ok(HeldDuplicate::Directories),
        (StatKind::File, StatKind::File) if held == HeldFiles::Replaced => Ok(HeldDuplicate::Files),
        (StatKind::File, StatKind::File) => {
            if from_len != to_len
                || !Box::pin(holds_same_content(from_path, to_path, from_len)).await?
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "Unable to unify {} into {}, the two hold different content",
                        from_path.display(),
                        to_path.display()
                    ),
                ));
            }
            Ok(HeldDuplicate::Alike)
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unable to rename, file/directory mismatch",
        )),
    }
}

/// Whether the name `stat` describes may be a symbolic link: one that is neither a file nor a
/// directory, as a symbolic link is on Unix, or a reparse point, as a symbolic link or junction is
/// on Windows, where its kind is the file or directory it is made to.
fn may_be_symlink(stat: &lore_io::Stat) -> bool {
    stat.kind == StatKind::Other || stat.reparse_point
}

/// Whether a component of `path`, a path of the working tree at `root`, may be a symbolic link
/// ([`may_be_symlink`]), which a walk of the working tree passes over rather than follows. Reads
/// each component until the first the working tree does not hold.
pub(crate) async fn crosses_symlink(root: &Path, path: &RelativePath) -> bool {
    let mut absolute = root.to_path_buf();
    for name in path.as_str().split('/').filter(|name| !name.is_empty()) {
        absolute.push(name);
        match lore_io::IoDriver::global()
            .symlink_stat(absolute.clone())
            .await
        {
            Ok(stat) if may_be_symlink(&stat) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// [`held_duplicate`] where `from_path` or `to_path` may be a symbolic link ([`may_be_symlink`]):
/// the two compared as symbolic links, neither followed ([`lore_io::IoDriver::compare_symlinks`]).
/// Two holding the same target text are alike, two holding other target text are refused as
/// already existing, and a symbolic link against an entry that is not one as unsupported. `None`
/// where neither is a symbolic link, which leaves the two to be compared as what they are.
///
/// A cold path, boxed by its caller: only a merge meeting such an entry takes it.
async fn linked_duplicate(
    from_path: &Path,
    to_path: &Path,
) -> std::io::Result<Option<HeldDuplicate>> {
    Ok(Some(
        match lore_io::IoDriver::global()
            .compare_symlinks(from_path, to_path)
            .await?
        {
            lore_io::Symlinks::Neither => return Ok(None),
            lore_io::Symlinks::OneEntry => HeldDuplicate::OneEntry,
            lore_io::Symlinks::Alike => HeldDuplicate::Alike,
            lore_io::Symlinks::Unlike => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "Unable to unify {} into {}, the two symbolic links hold other targets",
                        from_path.display(),
                        to_path.display()
                    ),
                ));
            }
            lore_io::Symlinks::Apart => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!(
                        "Unable to unify {} into {}, the two are not both symbolic links",
                        from_path.display(),
                        to_path.display()
                    ),
                ));
            }
        },
    ))
}

/// Whether the files at `left` and `right`, each `len` bytes long, hold the same bytes, read a
/// block at a time so that neither is held whole.
///
/// A cold path, boxed by its caller: only a file moved onto a file of the same length takes it.
async fn holds_same_content(left: &Path, right: &Path, len: u64) -> std::io::Result<bool> {
    const BLOCK: usize = 1024 * 1024;
    let driver = lore_io::IoDriver::global();
    let options = lore_io::OpenOptions::new().read(true);
    let left = driver.open(left, &options).await?;
    let right = driver.open(right, &options).await?;
    let mut offset = 0;
    while offset < len {
        let block = usize::try_from(len - offset).map_or(BLOCK, |rest| rest.min(BLOCK));
        let (left, right) = tokio::try_join!(
            left.read_exact_at(block, offset),
            right.read_exact_at(block, offset)
        )?;
        if left != right {
            return Ok(false);
        }
        offset += block as u64;
    }
    Ok(true)
}

/// What removing the directory `path` answers for `error`: a path holding nothing is not found.
#[cold]
#[inline(never)]
fn removal_failure(error: std::io::Error, path: &RelativePath) -> FsError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return lore_base::error::FileNotFound {
            resource: path.to_string(),
        }
        .into();
    }
    error.into()
}

/// What a listing of `path` answers for `error`: a path holding no directory, nothing or a file,
/// is not found.
fn listing_failure(error: std::io::Error, path: &RelativePath) -> FsError {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            lore_base::error::FileNotFound {
                resource: path.to_string(),
            }
            .into()
        }
        _ => error.into(),
    }
}

/// The paths [`InstanceReadOperationImpl::directories_held`] reads on one blocking task.
const DIRECTORIES_PER_TASK: usize = 256;

/// The blocking tasks [`InstanceReadOperationImpl::directories_held`] runs side by side, so a cold
/// cache waits on several reads at once.
const DIRECTORY_TASKS_AT_ONCE: usize = 4;

/// Whether `root` holds a directory at each of `paths`, as
/// [`InstanceReadOperationImpl::directories_held`] answers, read with one path buffer: a path a
/// stat is refused permission for holds one, a path holding nothing or through a file none.
fn directories_held_below(root: &Path, paths: &[RelativePath]) -> Result<Vec<bool>, FsError> {
    let mut buffer = PathBuf::new();
    let mut held = Vec::with_capacity(paths.len());
    for path in paths {
        path.place_below(root, &mut buffer)
            .forward::<FsError>("placing a path below the filesystem root")?;
        held.push(match lore_io::stat_blocking(&buffer) {
            Ok(stat) => matches!(stat.kind, StatKind::Directory),
            Err(error) => match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => false,
                std::io::ErrorKind::PermissionDenied => true,
                _ => return Err(error.into()),
            },
        });
    }
    Ok(held)
}
