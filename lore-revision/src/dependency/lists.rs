// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Reading and rewriting the two dependency lists of a node together, its metadata loaded and
//! stored once.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use lore_base::lore_warn;
use lore_error_set::prelude::*;
use lore_storage::write_tracker::WriteTracker;
use smallvec::SmallVec;

use super::DEPENDENCIES_KEY;
use super::DEPENDENCY_BLOB_MAX_SIZE;
use super::DEPENDENTS_KEY;
use super::DependencyData;
use super::DependencyEntry;
use super::DependencyError;
use super::MAGIC;
use super::read_options;
use super::read_value;
use super::write_list;
use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::errors::NotConnected;
use crate::lore::Context;
use crate::lore::Hash;
use crate::metadata::METADATA_MAX_SIZE;
use crate::metadata::Metadata;
use crate::metadata::MetadataType;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::state::State;

/// The two lists of a file: what it depends on, and what depends on it.
pub(super) type Lists = [DependencyData; 2];

/// The metadata key of each of [`Lists`].
const KEYS: [&str; 2] = [DEPENDENCIES_KEY, DEPENDENTS_KEY];

/// The file on `node` of `tree`, whose metadata a call reads.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(super) struct FileIn<'t> {
    pub(super) tree: &'t State,
    pub(super) node: NodeID,
}

/// Reads and changes the lists of the files of one call, and stops at a cancel of the call.
#[lore_macro::test_pub]
pub(super) struct ListAccess<'a> {
    repository: &'a Arc<RepositoryContext>,
    /// The writes of [`Self::edit`] in flight, which [`Self::run`] waits for.
    writes: parking_lot::Mutex<Arc<WriteTracker>>,
    /// The metadata no store holds that a warning named, each with the file ID of its file.
    missing: parking_lot::Mutex<HashSet<(Hash, Context)>>,
    cancellation: CancellationCheck,
}

impl<'a> ListAccess<'a> {
    #[lore_macro::test_pub]
    pub(super) fn new(repository: &'a Arc<RepositoryContext>) -> Self {
        Self {
            repository,
            writes: parking_lot::Mutex::default(),
            missing: parking_lot::Mutex::default(),
            cancellation: CancellationCheck::current(),
        }
    }

    /// Fails with `Cancelled` once the call is cancelled.
    #[cfg_attr(feature = "test-util", track_caller)]
    pub(super) fn check(&self) -> Result<(), DependencyError> {
        Ok(self.cancellation.check()?)
    }

    /// Whether the metadata of `files`, one metadata, not zero, which each is given with, can hold
    /// a list.
    #[lore_macro::test_pub]
    pub(super) async fn any(&self, files: &[(Hash, FileIn<'_>)]) -> Result<bool, DependencyError> {
        self.check()?;
        let Some(&(metadata, file)) = files.first() else {
            return Ok(false);
        };
        let held = match self.stored(metadata).await {
            Ok(Some(held)) => held,
            Ok(None) => {
                for &(_, file) in files {
                    Box::pin(self.pass_over_missing(file, metadata)).await?;
                }
                return Ok(false);
            }
            Err(error) if is_out_of_reach(&error) => {
                return Box::pin(self.fail_to_load(file, error)).await;
            }
            Err(error) => return Err(error),
        };
        Ok(lists_in(&held).iter().any(Option::is_some))
    }

    /// The metadata of `file`, stored at `hash`, none where it is zero. Metadata the store lacks is
    /// passed over ([`Self::pass_over_missing`]) and answered as none.
    async fn metadata(&self, file: FileIn<'_>, hash: Hash) -> Result<Metadata, DependencyError> {
        match self.stored(hash).await {
            Ok(Some(metadata)) => return Ok(metadata),
            Ok(None) => Box::pin(self.pass_over_missing(file, hash)).await?,
            Err(error) if is_out_of_reach(&error) => {
                return Box::pin(self.fail_to_load(file, error)).await;
            }
            Err(error) => return Err(error),
        }
        Ok(Metadata::empty())
    }

    /// Fails with `error`, which kept the metadata of `file`, or the record of whether it has some,
    /// from being loaded, naming the file. A cold path.
    pub(super) async fn fail_to_load<T>(
        &self,
        file: FileIn<'_>,
        error: DependencyError,
    ) -> Result<T, DependencyError> {
        let path = self.path_of(file).await?;
        let context = "reading the custom metadata of a file";
        let error = not_local(&path).chain_err_from(error, context);
        Err(DependencyError::NotConnected(error))
    }

    /// What names `file`, whose metadata the store lacks: its path, or its node where no path leads
    /// to it, as in a directory a merge put below itself. A cold path.
    async fn path_of(&self, file: FileIn<'_>) -> Result<String, DependencyError> {
        let FileIn { tree, node } = file;
        let path = tree.live_node_path(self.repository.clone(), node).await;
        let path =
            path.forward_any::<DependencyError>("naming a file whose metadata is missing")?;
        Ok(path.unwrap_or_else(|| format!("the file on node {node}")))
    }

    /// Warns, once for each file, that no store holds the metadata of `file`, or a list of it, stored
    /// at `hash`, as an earlier version could push a file without it: it holds no list that can be
    /// merged. Fails on an offline client, as the remote can hold it. A cold path.
    async fn pass_over_missing(&self, file: FileIn<'_>, hash: Hash) -> Result<(), DependencyError> {
        let FileIn { tree, node } = file;
        let held = tree
            .node(self.repository.clone(), node)
            .await
            .forward_any::<DependencyError>("reading a file whose metadata is missing")?;
        let path = self.path_of(file).await?;
        if self.repository.is_offline() {
            return Err(not_local(&path).into());
        }
        if !self.missing.lock().insert((hash, held.address.context)) {
            return Ok(());
        }
        lore_warn!(
            "The custom metadata of {path} is missing from the store ({hash}): the file is taken as \
             having no dependency"
        );
        Ok(())
    }

    /// The metadata stored at `hash`, empty where it is zero, and `None` where the store lacks it.
    async fn stored(&self, hash: Hash) -> Result<Option<Metadata>, DependencyError> {
        match metadata_at(self.repository, hash).await {
            Err(error) if is_missing(&error) => Ok(None),
            read => read.map(Some),
        }
    }

    /// The two lists of the metadata of `file`, stored at `metadata`, empty where it is zero.
    #[lore_macro::test_pub]
    pub(super) async fn at(
        &self,
        file: FileIn<'_>,
        metadata: Hash,
    ) -> Result<Lists, DependencyError> {
        let metadata = self.metadata(file, metadata).await?;
        Ok(self.of(file, &metadata).await?.0)
    }

    /// [`Self::metadata`] for each of the addresses, all of `file`.
    pub(super) async fn metadata_of(
        &self,
        file: FileIn<'_>,
        [one, two, three]: [Hash; 3],
    ) -> Result<[Metadata; 3], DependencyError> {
        let (one, two, three) = tokio::try_join!(
            self.metadata(file, one),
            self.metadata(file, two),
            self.metadata(file, three)
        )?;
        Ok([one, two, three])
    }

    /// The two lists `metadata`, that of `file`, holds, as [`Self::at`] reads them, and the keys of
    /// those that can't be changed: a value of the user's own takes their place
    /// (`lore file metadata set`), or the store lacks them ([`Self::pass_over_missing`]).
    pub(super) async fn of(
        &self,
        file: FileIn<'_>,
        metadata: &Metadata,
    ) -> Result<(Lists, SmallVec<[&'static str; 2]>), DependencyError> {
        let mut lists = Lists::default();
        let mut taken = SmallVec::new();
        let held = lists_in(metadata);
        for ((key, list), held) in KEYS.into_iter().zip(&mut lists).zip(held) {
            let Some((value, held)) = held else {
                continue;
            };
            let held = match held {
                MetadataType::Binary | MetadataType::Address => {
                    let options = read_options(self.repository, DEPENDENCY_BLOB_MAX_SIZE);
                    let read = read_value(self.repository, metadata, key, options, decode_list);
                    match read.await {
                        // No list is stored that a client can't read back.
                        Err(error) if error.is_oversized() => None,
                        Err(error) if is_missing(&error) => {
                            let list = Metadata::to_address(value)
                                .forward_any::<DependencyError>("reading the address of a list")?;
                            Box::pin(self.pass_over_missing(file, list.hash)).await?;
                            None
                        }
                        Err(error) if is_out_of_reach(&error) => {
                            return Box::pin(self.fail_to_load(file, error)).await;
                        }
                        read => read?.flatten(),
                    }
                }
                _ => None,
            };
            match held {
                Some(held) => *list = held,
                None => taken.push(key),
            }
        }
        Ok((lists, taken))
    }

    /// Makes `edit` to the lists of `node` of `state`, where it answers which it changed, loading
    /// the node's metadata once, and storing it only where a list changed. The rest of the metadata
    /// stays as it is, a value of the user's own under the key of a list among it, and so does
    /// metadata no store holds. `edit` also gets the lists of the metadata stored at `other`, where
    /// that is given.
    ///
    /// The write is in flight still once this ends ([`Self::run`]). A cancel of the call stops it
    /// before it loads anything, never part way. Not for two edits of one node at once: the later
    /// one to end would leave out the other's.
    pub(super) async fn edit(
        &self,
        state: &State,
        node: NodeID,
        other: Option<Hash>,
        edit: impl FnOnce(&mut Lists, Option<Lists>) -> [bool; 2],
    ) -> Result<(), DependencyError> {
        self.check()?;
        let held = state
            .file_metadata_hash(self.repository.clone(), node)
            .await
            .forward_any::<DependencyError>("loading file metadata")?;
        let sides = [held, other.unwrap_or_default(), Hash::default()];
        let file = FileIn { tree: state, node };
        let [mut metadata, other_metadata, _] = self.metadata_of(file, sides).await?;
        if metadata.is_empty() && !held.is_zero() {
            return Ok(());
        }
        let (mut lists, taken) = self.of(file, &metadata).await?;
        let other = match other {
            Some(_) => Some(self.of(file, &other_metadata).await?.0),
            None => None,
        };
        let changed = edit(&mut lists, other);
        if changed == [false; 2] {
            return Ok(());
        }
        let writes = self.writes.lock().clone();
        for (key, (list, changed)) in KEYS.into_iter().zip(lists.iter().zip(changed)) {
            if changed && !taken.contains(&key) {
                let writes = Some(writes.clone());
                write_list(self.repository, &mut metadata, key, list, writes).await?;
            }
        }
        if let Err(error) = metadata.check_size() {
            let path = Box::pin(self.path_of(file)).await?;
            let context = format!("the custom metadata of {path} has no room for its dependencies");
            return Err(error).forward_with::<DependencyError, _>(|| context);
        }
        let updated = if metadata.entries().next().is_none() {
            Hash::default()
        } else {
            metadata
                .serialize_with_tracker(self.repository.clone(), Some(writes))
                .await
                .forward_any::<DependencyError>("serializing metadata")?
        };
        state
            .replace_file_metadata_hash(self.repository.clone(), node, updated)
            .await
            .forward_any::<DependencyError>("storing file metadata")?;
        Ok(())
    }

    /// Runs `edits`, each an [`Self::edit`] of another node, and waits for what they write. Once
    /// one fails none of the rest starts, and each in flight runs to its end.
    pub(super) async fn run(
        &self,
        mut edits: impl Iterator<Item = impl Future<Output = Result<(), DependencyError>>>,
    ) -> Result<(), DependencyError> {
        let failed = AtomicBool::new(false);
        let unfailed = || edits.next().filter(|_| !failed.load(Ordering::Relaxed));
        let mut running = futures::stream::iter(std::iter::from_fn(unfailed))
            .buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
        let mut failure = None;
        while let Some(result) = running.next().await {
            if let Err(error) = result {
                failed.store(true, Ordering::Relaxed);
                failure.get_or_insert(error);
            }
        }
        drop(running);
        let writes = std::mem::take(&mut *self.writes.lock());
        let written = writes
            .await_all()
            .await
            .forward_any::<DependencyError>("storing the dependencies of a merge");
        failure.map_or(written, Err)
    }
}

/// What `metadata` holds under the key of each list, a list or a value of the user's own.
fn lists_in(metadata: &Metadata) -> [Option<(&[u8], MetadataType)>; 2] {
    let held = metadata.find_typed_each(&KEYS);
    held.map(|entry| entry.ok().flatten())
}

/// The failure of a call without the remote that needs the metadata of the file at `path`.
fn not_local(path: &str) -> NotConnected {
    NotConnected {
        reason: format!("the custom metadata of {path} isn't in the local store"),
    }
}

/// Whether `error` says that no store asked holds what was read.
fn is_missing(error: &DependencyError) -> bool {
    error.is_address_not_found() || error.is_payload_not_found()
}

/// Whether `error` says that the remote, which may hold what was read, can't be reached.
fn is_out_of_reach(error: &DependencyError) -> bool {
    error.is_disconnected() || error.is_not_connected()
}

/// Whether `error` says that what was read can't be loaded: no store asked holds it, or the remote,
/// which may hold it, can't be asked.
pub(super) fn cannot_load(error: &DependencyError) -> bool {
    is_missing(error)
        || is_out_of_reach(error)
        || error.is_no_remote()
        || error.is_not_authenticated()
        || error.is_not_authorized()
        || error.is_slow_down()
        || error.is_maintenance()
}

/// The list `blob` stores, `None` where it is something else.
fn decode_list(blob: &[u8]) -> Result<Option<DependencyData>, DependencyError> {
    if !blob.starts_with(&MAGIC.to_le_bytes()) {
        return Ok(None);
    }
    Ok(Some(DependencyData::deserialize(blob)?))
}

/// Leaves out of `list` the entries `keep` refuses, and gives back the memory they took: a merge
/// holds what stays until it ends.
#[lore_macro::test_pub]
pub(super) fn keep_entries(list: &mut DependencyData, keep: impl FnMut(&DependencyEntry) -> bool) {
    list.entries.retain(keep);
    list.entries.shrink_to_fit();
}

/// The nodes the entries of `lists` name.
pub(super) fn listed_files(lists: &Lists) -> impl Iterator<Item = NodeID> + '_ {
    lists
        .iter()
        .flat_map(DependencyData::iter)
        .map(|entry| entry.node)
}

/// Takes the entries naming a node that is `gone` out of `list`, and answers whether it had any.
pub(super) fn leave_out(list: &mut DependencyData, gone: impl Fn(NodeID) -> bool) -> bool {
    let held = list.len();
    list.entries.retain(|entry| !gone(entry.node));
    list.len() != held
}

/// The metadata stored at `hash`, none where it is zero.
async fn metadata_at(
    repository: &Arc<RepositoryContext>,
    hash: Hash,
) -> Result<Metadata, DependencyError> {
    if hash.is_zero() {
        return Ok(Metadata::empty());
    }
    let options = read_options(repository, METADATA_MAX_SIZE);
    Metadata::deserialize_with(repository.clone(), hash, options)
        .await
        .forward_any::<DependencyError>("deserializing metadata")
}
