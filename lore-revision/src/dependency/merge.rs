// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Merging the dependencies of the files a merge, a cherry-pick, a revert or a restore changes.
//!
//! A dependency is stored in the lists of both its files, each naming the other by its node ID in
//! the tree that holds the list. Merging compares the lists the merged side holds for a changed
//! file with those the base revision holds, and makes the same change to the merged tree's lists of
//! both files, in that tree's node IDs. A file is the same file across the trees by its file ID.
//!
//! The dependencies of a merge without a conflict are merged once the merged tree holds each file
//! once, on the node the revision holds it on ([`merge_copied`]).

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use lore_error_set::prelude::*;
use parking_lot::Mutex;
use tokio::sync::OnceCell;

use super::DependencyData;
use super::DependencyEntry;
use super::DependencyError;
use super::lists::FileIn;
use super::lists::ListAccess;
use super::lists::Lists;
use super::lists::cannot_load;
use super::lists::keep_entries;
use super::lists::leave_out;
use super::lists::listed_files;
use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::lore::Context;
use crate::lore::Hash;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeID;
use crate::repository::RemoteStatus;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::runtime::execution_context;
use crate::state;
use crate::state::AtHand;
use crate::state::FileIds;
use crate::state::State;

/// The tags of a dependency, sorted.
type Tags = Vec<Box<str>>;

/// The node each of some nodes of one tree is in another, by its node in the first.
type NodeMap = HashMap<NodeID, NodeID>;

/// The trees a merge of dependencies compares and changes.
#[derive(Clone, Copy)]
pub(crate) struct MergeTrees<'a> {
    /// The base revision.
    pub(crate) base: Hash,
    /// The merged side.
    pub(crate) source: &'a Arc<State>,
    /// The revision merged into.
    pub(crate) target: Hash,
    /// Its tree, where the caller has it.
    pub(crate) target_tree: Option<&'a Arc<State>>,
    /// The merged tree, built on `target`, with the changes of the merge staged or committed.
    pub(crate) staged: &'a Arc<State>,
}

/// A node of the merged tree the merge copied the merged side's metadata onto.
#[derive(Clone, Copy)]
pub(crate) struct CopiedFile {
    pub(crate) staged: NodeID,
    /// The file's node in the merged side's tree.
    pub(crate) source: NodeID,
    /// The metadata copied.
    pub(crate) held: Hash,
    /// The metadata it replaced.
    pub(crate) own: Hash,
    /// Whether the node held the file before the merge.
    pub(crate) in_place: bool,
}

impl CopiedFile {
    /// Whether either side holds metadata for it.
    pub(crate) fn has_metadata(&self) -> bool {
        !self.held.is_zero() || !self.own.is_zero()
    }
}

/// The files of a merge without a conflict, for [`merge_copied`].
#[derive(Default)]
pub(crate) struct CopiedFiles {
    files: Vec<CopiedFile>,
    /// Whether the merge moves a file, a directory or a link, or puts one in place of another. The
    /// dependencies then stay as the metadata copied holds them.
    relocates: bool,
    /// Whether it takes a directory whole. A file moved across the edge of one is added in one diff and
    /// deleted in another.
    grafts: bool,
}

impl CopiedFiles {
    /// No files, `relocates` telling whether the merge moves or replaces some.
    pub(crate) fn new(relocates: bool) -> Self {
        Self {
            relocates,
            ..Self::default()
        }
    }

    /// [`Self::new`] for a directory taken whole.
    pub(crate) fn of_graft(relocates: bool) -> Self {
        Self {
            grafts: true,
            ..Self::new(relocates)
        }
    }

    /// Adds `file`, unless its dependencies need no merge: neither side holds metadata for it. One that
    /// wasn't on its node, where the target holds metadata, is in place of another.
    pub(crate) fn add(&mut self, file: Option<CopiedFile>) {
        self.relocates |= file.is_some_and(|file| !file.in_place && !file.own.is_zero());
        self.files.extend(file.filter(CopiedFile::has_metadata));
    }

    /// Whether the merge moves or replaces a file.
    pub(crate) fn relocates(&self) -> bool {
        self.relocates
    }

    /// Whether the merge has dependencies to merge.
    pub(crate) fn has_lists_to_merge(&self) -> bool {
        !self.relocates && !self.files.is_empty()
    }

    /// The files as they were added.
    pub(crate) fn files(&self) -> &[CopiedFile] {
        &self.files
    }

    /// Adds what `other` holds.
    pub(crate) fn extend(&mut self, other: Self) {
        self.relocates |= other.relocates;
        self.grafts |= other.grafts;
        self.files.extend(other.files);
    }

    /// The files, each node once. A path finds a node under every spelling of its name, so a file
    /// respelled can be copied onto its node by the change of each spelling: the metadata one of
    /// them replaced is then what the other copied.
    fn by_node(mut self) -> Vec<CopiedFile> {
        self.files.sort_unstable_by_key(|file| file.staged);
        self.files.dedup_by(|file, first| {
            let same = file.staged == first.staged;
            if same {
                let own = if first.own == first.held {
                    file.own
                } else {
                    first.own
                };
                let in_place = first.in_place || file.in_place;
                if file.in_place {
                    std::mem::swap(file, first);
                }
                (first.own, first.in_place) = (own, in_place);
            }
            same
        });
        self.files
    }
}

/// The lists of a merged file on the two sides a merge compares, without the entries both sides
/// hold alike.
struct ChangedLists {
    file: CopiedFile,
    /// The entries the merged side holds, in its node IDs.
    held: Lists,
    /// The entries the base revision holds, in its node IDs.
    before: Lists,
    /// The entries both hold alike for a node that isn't the same in both trees, each with its
    /// list: kept in `held` and `before` until [`Merge::drop_unlisted`] has settled them.
    alike: Vec<(usize, NodeID)>,
    /// The nodes the target's lists name that the merge deleted, where the listing file is on its node
    /// still.
    gone: Vec<NodeID>,
    /// The nodes each of those lists names that the target holds nothing on ([`Merge::left_entries`]).
    stale: Stale,
}

/// The nodes entries of a file's two lists name that hold no file for that one, in order.
type Stale = [Vec<NodeID>; 2];

/// What the merged side made of one dependency since the base revision.
#[lore_macro::test_pub]
#[derive(Clone, Debug, PartialEq, Eq)]
enum EdgeChange {
    /// Removed it, where the base holds it with these tags.
    Removed(Tags),
    /// Changed its tags.
    Retagged { before: Tags, held: Tags },
    /// Added it with these tags.
    Added(Tags),
}

impl EdgeChange {
    /// The change from `before`, the tags the base holds a dependency with, to `held`, those the
    /// merged side holds it with. `None` where it made none.
    #[lore_macro::test_pub]
    fn between(before: Option<Tags>, held: Option<Tags>) -> Option<Self> {
        match (before, held) {
            (None, None) => None,
            (Some(before), None) => Some(Self::Removed(before)),
            (None, Some(held)) => Some(Self::Added(held)),
            (Some(before), Some(held)) => {
                (before != held).then_some(Self::Retagged { before, held })
            }
        }
    }

    /// The tags the change leaves a dependency with that the merged tree holds with the tags `own`,
    /// `None` for no dependency:
    ///
    /// - A dependency removed goes, unless its tags are others than the base held.
    /// - One added has the tags of both sides.
    /// - One retagged takes the tags added and loses those removed. It goes where that leaves none
    ///   and neither side held it without tags, and comes back where the merged tree lost it.
    #[lore_macro::test_pub]
    fn made_to(self, own: Option<Tags>) -> Option<Tags> {
        match (self, own) {
            (Self::Removed(before), own) => own.filter(|own| *own != before),
            (Self::Added(held) | Self::Retagged { held, .. }, None) => Some(held),
            (Self::Added(held), Some(own)) => Some(joined(own, held, &[])),
            (Self::Retagged { before, held }, Some(own)) => {
                let tagged = !own.is_empty() && !held.is_empty();
                Some(joined(own, held, &before)).filter(|tags| !tags.is_empty() || !tagged)
            }
        }
    }
}

/// `own` with the tags of `held` not in `before` added, and those of `before` not in `held`
/// removed. Each is sorted.
fn joined(mut own: Tags, held: Tags, before: &[Box<str>]) -> Tags {
    own.retain(|tag| before.binary_search(tag).is_err() || held.binary_search(tag).is_ok());
    own.extend(
        held.into_iter()
            .filter(|tag| before.binary_search(tag).is_err()),
    );
    own.sort_unstable();
    own.dedup();
    own
}

/// Makes `changes`, each with the node at the dependency's other end, to `list`, and answers
/// whether they changed it.
fn make_changes(list: &mut DependencyData, mut changes: Vec<(NodeID, EdgeChange)>) -> bool {
    if changes.is_empty() {
        return false;
    }
    changes.sort_unstable_by_key(|&(node, _)| node);
    let mut entries = Vec::with_capacity(list.len() + changes.len());
    let mut own = std::mem::take(&mut list.entries).into_iter().peekable();
    let mut changed = false;
    for (node, change) in changes {
        while let Some(entry) = own.next_if(|entry| entry.node < node) {
            entries.push(entry);
        }
        let held = own.next_if(|entry| entry.node == node);
        let held = held.map(|entry| entry.tags);
        let made = change.made_to(held.clone());
        changed |= made != held;
        entries.extend(made.map(|tags| DependencyEntry { node, tags }));
    }
    entries.extend(own);
    list.entries = entries;
    changed
}

/// Merges the dependencies of `copied` into the merged tree of `trees`, for a merge without a
/// conflict, once every change of the merge is staged and the metadata of each file it changes is
/// that of the merged side ([`CopiedFile`]).
///
/// Each file keeps the lists the target holds for it, with what the merged side changed in them
/// since the base revision made to them: an entry added, removed or retagged
/// ([`EdgeChange::made_to`]). The same change is made to the list of the file at the dependency's
/// other end. A dependency the merged side brings whose other file the merged tree doesn't hold is
/// dropped. The rest of a file's custom metadata stays as it is. The files are matched across the
/// trees by their file IDs ([`Merge::counterparts`]).
///
/// Leaves the dependencies as the metadata copied holds them for a merge that moves or replaces a file
/// ([`CopiedFiles::new`], [`Merge::moves_across`]), or where one names a file the merged tree doesn't
/// hold while it has another at its path ([`Merge::is_replaced`]).
///
/// Reads the metadata of each file on the merged side and in the target, in the base revision only
/// where some file of the merge has a dependency, and then loads and stores the metadata of each
/// file whose lists change once.
///
/// Fails with `Cancelled` on a cancel of the call, between two files or in a search. What it changed
/// until then is in the merged tree alone.
///
/// Does nothing for no files, and is boxed otherwise: a cold path, run once for a merge that
/// changes a file with custom metadata.
pub(crate) async fn merge_copied(
    repository: &Arc<RepositoryContext>,
    trees: MergeTrees<'_>,
    copied: CopiedFiles,
) -> Result<(), DependencyError> {
    if !copied.has_lists_to_merge() {
        return Ok(());
    }
    let merge = Merge::new(repository, trees);
    let merging: crate::BoxFuture<'_, _> = Box::pin(async move {
        let grafts = copied.grafts;
        let files = copied.by_node();
        if grafts && merge.moves_across(&files).await? {
            return Ok(());
        }
        merge.run(files).await
    });
    merging.await
}

/// Whether the merged side holds metadata for one of `files`, nodes of the merged side that a merge is
/// about to change, or the target for one of them. `trees` has the target's tree as the merged one.
/// Answers that it holds none once the reads here connect the client, which can then load the rest.
///
/// Boxed: a cold path, for a client that isn't connected.
pub(crate) async fn hold_metadata(
    repository: &Arc<RepositoryContext>,
    trees: MergeTrees<'_>,
    files: &[NodeID],
) -> Result<bool, DependencyError> {
    let merge = Merge::new(repository, trees);
    let (source, target) = (trees.source, trees.staged);
    let reading: crate::BoxFuture<'_, _> = Box::pin(async move {
        let mut elsewhere = Vec::new();
        load_records(repository, source, files.iter().copied()).await?;
        load_records(repository, target, files.iter().copied()).await?;
        if !is_unconnected(repository).await {
            return Ok(false);
        }
        for &node in files {
            if !merge.metadata(source, Some(node)).await?.is_zero() {
                return Ok(true);
            }
            let held = live(repository, source, node).await?;
            let own = live(repository, target, node).await?;
            let own = same_node(held.as_ref(), own.as_ref()).then_some(node);
            if own.is_none() {
                elsewhere.push(node);
            }
            if !merge.metadata(target, own).await?.is_zero() {
                return Ok(true);
            }
        }
        let elsewhere = merge.look_at_hand((source, target), elsewhere).await?;
        for node in elsewhere.found.into_values() {
            if !merge.metadata(target, Some(node)).await?.is_zero() {
                return Ok(true);
            }
        }
        Ok(false)
    });
    reading.await
}

/// Loads the records that say whether `nodes` of `state` have custom metadata, for the caller to read
/// one after another: those that aren't in the local store take a call of the remote for each block of
/// them. What fails here fails again there, where the caller names the file. Fails with `Cancelled` on
/// a cancel of the call.
pub(crate) async fn load_records(
    repository: &Arc<RepositoryContext>,
    state: &State,
    nodes: impl Iterator<Item = NodeID>,
) -> Result<(), DependencyError> {
    let nodes = one_of_each_block(repository, state, nodes).await?;
    load_at_once(nodes.into_iter().map(|node| async move {
        let record = state.file_metadata_hash(repository.clone(), node);
        record.await.is_ok()
    }))
    .await
}

/// Loads the blocks of `nodes` of `state` that aren't in memory, for the caller to read the nodes one
/// after another, as [`load_records`] does the records.
async fn load_nodes(
    repository: &Arc<RepositoryContext>,
    state: &State,
    nodes: impl Iterator<Item = NodeID>,
) -> Result<(), DependencyError> {
    let missing = |node: &NodeID| state.resident_block(NodeBlock::index(*node)).is_none();
    let nodes = nodes.filter(missing);
    let nodes = one_of_each_block(repository, state, nodes).await?;
    load_at_once(nodes.into_iter().map(|node| async move {
        let block = state.block(repository.clone(), NodeBlock::index(node));
        block.await.is_ok()
    }))
    .await
}

/// One of `nodes` for each node block of `state` they are in.
async fn one_of_each_block(
    repository: &Arc<RepositoryContext>,
    state: &State,
    nodes: impl Iterator<Item = NodeID>,
) -> Result<Vec<NodeID>, DependencyError> {
    let tree = state.tree(repository.clone()).await;
    let tree = tree.forward_any::<DependencyError>("reading a tree of a merge")?;
    let blocks = tree.block_count as usize;
    let mut nodes: Vec<NodeID> = nodes
        .filter(|&node| NodeBlock::index(node) < blocks)
        .collect();
    nodes.sort_unstable();
    nodes.dedup_by_key(|node| NodeBlock::index(*node));
    Ok(nodes)
}

/// Runs `reads`, [`MAX_CONCURRENT_TREE_TASKS`] at once, and nothing for one alone, which its caller
/// makes as fast.
async fn load_at_once(
    reads: impl ExactSizeIterator<Item = impl Future<Output = bool>>,
) -> Result<(), DependencyError> {
    if reads.len() < 2 {
        return Ok(());
    }
    let cancellation = CancellationCheck::current();
    let mut reads = futures::stream::iter(reads).buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
    while reads.next().await.is_some() {
        cancellation.check()?;
    }
    Ok(())
}

/// Whether the call is a client's that isn't connected to its remote.
async fn is_unconnected(repository: &RepositoryContext) -> bool {
    let connected = matches!(repository.remote_status().await, RemoteStatus::Connected(_));
    !connected && !execution_context().is_server()
}

/// The tree of `revision`.
async fn tree_of(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> Result<Arc<State>, DependencyError> {
    State::deserialize(repository.clone(), revision)
        .await
        .forward::<DependencyError>("reading a tree of the merge")
}

/// The node of `state` at `node`, where it holds one that isn't staged for deletion.
async fn live(
    repository: &Arc<RepositoryContext>,
    state: &State,
    node: NodeID,
) -> Result<Option<Node>, DependencyError> {
    let node = state
        .live_node(repository, node)
        .await
        .forward_any::<DependencyError>("reading a node of a merged tree")?;
    Ok(node.filter(|node| !node.is_staged_delete()))
}

/// Takes from `missed`, files with the node each was searched by, those `searched` knows, and adds
/// the ones it has a node for to `found`.
fn take_searched(
    searched: &HashMap<Context, Option<NodeID>>,
    missed: &mut FileIds,
    found: &mut NodeMap,
) {
    missed.retain(|file_id, node| {
        let known = searched.get(file_id);
        found.extend(known.copied().flatten().map(|at| (*node, at)));
        known.is_none()
    });
}

/// Notes in `searched` what a search for `missed`, files with the node each was searched by, found,
/// `files`, and adds that to `found`.
fn note_searched(
    searched: &mut HashMap<Context, Option<NodeID>>,
    missed: FileIds,
    files: &FileIds,
    found: &mut NodeMap,
) {
    for (file_id, node) in missed {
        let at = files.get(&file_id).copied();
        searched.insert(file_id, at);
        found.extend(at.map(|at| (node, at)));
    }
}

/// Whether `one` and `other`, the nodes two trees hold at one node ID, are one file or directory.
fn same_node(one: Option<&Node>, other: Option<&Node>) -> bool {
    one.zip(other).is_some_and(|(one, other)| {
        one.node_type() == other.node_type() && one.address.context == other.address.context
    })
}

/// One merge of dependencies.
struct Merge<'a> {
    repository: &'a Arc<RepositoryContext>,
    trees: MergeTrees<'a>,
    /// The base revision's tree, once something needs it.
    base: OnceCell<Arc<State>>,
    /// The target's tree, once something needs it.
    target: OnceCell<Arc<State>>,
    /// Where the merged tree holds the files that weren't at hand there, `None` for one it lacks: a
    /// search for one can compare whole trees.
    in_staged: Mutex<HashMap<Context, Option<NodeID>>>,
    /// The nodes the base revision's lists name, until the first search of the merged tree for what
    /// the merged side's name looks for them too.
    named_before: Mutex<Vec<NodeID>>,
    lists: ListAccess<'a>,
}

impl<'a> Merge<'a> {
    fn new(repository: &'a Arc<RepositoryContext>, trees: MergeTrees<'a>) -> Self {
        Self {
            repository,
            trees,
            base: OnceCell::new(),
            target: OnceCell::new_with(trees.target_tree.cloned()),
            in_staged: Mutex::default(),
            named_before: Mutex::default(),
            lists: ListAccess::new(repository),
        }
    }

    /// The base revision's tree.
    async fn base(&self) -> Result<&Arc<State>, DependencyError> {
        let read = || tree_of(self.repository, self.trees.base);
        self.base.get_or_try_init(read).await
    }

    /// The target's tree.
    async fn target(&self) -> Result<&Arc<State>, DependencyError> {
        let read = || tree_of(self.repository, self.trees.target);
        self.target.get_or_try_init(read).await
    }

    /// The metadata `state` holds for `node`, zero for `None`.
    async fn metadata(&self, state: &State, node: Option<NodeID>) -> Result<Hash, DependencyError> {
        let Some(node) = node else {
            return Ok(Hash::default());
        };
        let held = state
            .file_metadata_hash(self.repository.clone(), node)
            .await;
        match held.forward_any("reading the metadata of a file of a merge") {
            Err(error) if cannot_load(&error) => {
                Box::pin(self.lists.fail_to_load(FileIn { tree: state, node }, error)).await
            }
            held => held,
        }
    }

    /// Whether the target holds one of `files` that the merge added, as where a file was moved across the
    /// edge of a directory taken whole.
    async fn moves_across(&self, files: &[CopiedFile]) -> Result<bool, DependencyError> {
        let added = files.iter().filter(|file| !file.in_place);
        let added: Vec<NodeID> = added.map(|file| file.source).collect();
        let target = self.target().await?;
        let held = self
            .look_at_hand((self.trees.source, target), added)
            .await?;
        for node in held.found.into_values() {
            let held = live(self.repository, target, node).await?;
            if held.is_some_and(|held| held.is_file()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn run(self, files: Vec<CopiedFile>) -> Result<(), DependencyError> {
        match self.edits_of(files).await? {
            Some(edits) => self.edit(edits).await,
            None => Ok(()),
        }
    }

    /// What the merge makes of the lists of the merged tree for `files`, `None` where none has a
    /// dependency or one is on a file that is replaced ([`Self::edits`]).
    async fn edits_of(&self, files: Vec<CopiedFile>) -> Result<Option<Edits>, DependencyError> {
        if !self.any_lists(&files).await? {
            return Ok(None);
        }
        let compared = files.iter().filter(|file| file.in_place);
        let compared: Vec<NodeID> = compared.map(|file| file.source).collect();
        let base = if compared.is_empty() {
            None
        } else {
            Some(self.base().await?)
        };
        let in_base = match base {
            Some(base) => {
                let trees = (self.trees.source, base);
                self.counterparts(trees, compared).await?
            }
            None => NodeMap::new(),
        };
        let mut lists = self.changed_lists(base, &files, &in_base).await?;
        self.drop_unlisted(&mut lists).await?;
        self.edits(base, &files, &in_base, lists).await
    }

    /// `file` in the merged tree, for a message that names it.
    fn named(&self, file: &CopiedFile) -> FileIn<'a> {
        FileIn {
            tree: self.trees.staged,
            node: file.staged,
        }
    }

    /// The nodes of `to` that are `nodes` of `from`, two trees of the merge, each by its node in `from`:
    /// those at hand ([`state::look_at_hand`]), and else, for a file, by its file ID in one diff of the
    /// two trees ([`Self::search`]), which costs more than the rest of a merge.
    async fn counterparts(
        &self,
        (from, to): (&Arc<State>, &Arc<State>),
        nodes: Vec<NodeID>,
    ) -> Result<NodeMap, DependencyError> {
        let AtHand { mut found, missed } = self.look_at_hand((from, to), nodes).await?;
        found.extend(self.search((from, to), missed).await?);
        Ok(found)
    }

    /// The nodes in `to` of the files `missed` that aren't at hand there, by the nodes in `from` they
    /// are given with. Looks for each file in the merged tree once, whichever trees name it.
    async fn search(
        &self,
        (from, to): (&Arc<State>, &Arc<State>),
        mut missed: FileIds,
    ) -> Result<NodeMap, DependencyError> {
        let mut found = NodeMap::new();
        let in_staged = Arc::ptr_eq(to, self.trees.staged).then_some(&self.in_staged);
        if let Some(in_staged) = in_staged {
            take_searched(&in_staged.lock(), &mut missed, &mut found);
        }
        if missed.is_empty() {
            return Ok(found);
        }
        if in_staged.is_some() && Arc::ptr_eq(from, self.trees.source) {
            // The base revision's lists are read next: one diff finds what both name.
            let before = std::mem::take(&mut *self.named_before.lock());
            if !before.is_empty() {
                let base = self.base().await?;
                let in_source = self.look_at_hand((base, from), before).await?.found;
                let in_source = in_source.into_values().collect();
                missed.extend(self.look_at_hand((from, to), in_source).await?.missed);
            }
        }
        let wanted = missed.keys().copied().collect();
        let files = self.files_by_id((from, to), (HashSet::new(), wanted));
        let files = files.await?.to;
        let mut searched = HashMap::new();
        note_searched(&mut searched, missed, &files, &mut found);
        if let Some(in_staged) = in_staged {
            in_staged.lock().extend(searched);
        }
        Ok(found)
    }

    /// [`Self::counterparts`] of `nodes` of `from` in the merged tree.
    async fn in_staged(
        &self,
        from: &Arc<State>,
        nodes: Vec<NodeID>,
    ) -> Result<NodeMap, DependencyError> {
        self.counterparts((from, self.trees.staged), nodes).await
    }

    /// [`state::look_at_hand`], with the error of this module.
    async fn look_at_hand(
        &self,
        trees: (&Arc<State>, &Arc<State>),
        nodes: Vec<NodeID>,
    ) -> Result<AtHand, DependencyError> {
        state::look_at_hand(self.repository, trees, nodes)
            .await
            .forward_any::<DependencyError>("finding the files of a dependency in another tree")
    }

    /// [`state::find_files_by_id`], with the error of this module.
    async fn files_by_id(
        &self,
        (from, to): (&Arc<State>, &Arc<State>),
        (in_from, in_to): (HashSet<Context>, HashSet<Context>),
    ) -> Result<state::FilesFound, DependencyError> {
        state::find_files_by_id(self.repository, from, to, in_from, in_to)
            .await
            .forward_any::<DependencyError>("finding the files of a dependency in another tree")
    }

    /// Whether the metadata of any of `files`, on the merged side or in the target, holds a
    /// dependency. Reads each metadata once, stops at the first that does, and drops the reads in
    /// flight, which change nothing.
    async fn any_lists(&self, files: &[CopiedFile]) -> Result<bool, DependencyError> {
        let merged = files.iter().flat_map(|file| {
            let named = self.named(file);
            [file.held, file.own].map(|metadata| (metadata, named))
        });
        let mut held: Vec<(Hash, FileIn<'_>)> =
            merged.filter(|(metadata, _)| !metadata.is_zero()).collect();
        held.sort_by_key(|&(metadata, _)| metadata);
        let mut start = 0;
        let same = std::iter::from_fn(|| {
            let &(metadata, _) = held.get(start)?;
            let from = start;
            start += held[from..].partition_point(|&(other, _)| other == metadata);
            Some(from..start)
        });
        let mut reads = futures::stream::iter(same.map(|same| self.lists.any(&held[same])))
            .buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
        while let Some(found) = reads.next().await {
            if found? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What the merged side changed in the lists of each of `files`, whose nodes in `base`
    /// `in_base` names by their nodes in the merged side. A file with nothing to change is left out. A
    /// failure drops the reads in flight, which change nothing.
    async fn changed_lists(
        &self,
        base: Option<&Arc<State>>,
        files: &[CopiedFile],
        in_base: &NodeMap,
    ) -> Result<Vec<ChangedLists>, DependencyError> {
        let same = match base {
            Some(base) => Some(
                state::SameNodes::new(self.repository, self.trees.source, base)
                    .await
                    .forward_any::<DependencyError>("reading the blocks of the merged trees")?,
            ),
            None => None,
        };
        let base = base.zip(same.as_ref());
        let mut reads = futures::stream::iter((0..files.len()).map(|index| {
            let file = files[index];
            let node = in_base.get(&file.source).copied();
            self.changed_lists_of(file, base.zip(node.filter(|_| file.in_place)))
        }))
        .buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
        let mut changed = Vec::new();
        while let Some(lists) = reads.next().await {
            changed.extend(lists?);
        }
        Ok(changed)
    }

    /// [`Self::changed_lists`] for one file, given the base's tree, the nodes it shares with the
    /// merged side's, and the file's node in it, where it has one that is compared. For a file that
    /// wasn't on its node, everything the merged side's lists hold is added.
    async fn changed_lists_of(
        &self,
        file: CopiedFile,
        base: Option<((&Arc<State>, &state::SameNodes<'_>), NodeID)>,
    ) -> Result<Option<ChangedLists>, DependencyError> {
        self.lists.check()?;
        let before_at = match base {
            Some(((base, _), node)) => Some(self.metadata(base, Some(node)).await?),
            None => None,
        };
        let one = before_at == Some(file.held);
        let own_at = Some(file.own).filter(|own| file.in_place && *own != file.held);
        let before_apart = before_at.filter(|at| !one && Some(*at) != own_at);
        let sides = [
            file.held,
            own_at.unwrap_or_default(),
            before_apart.unwrap_or_default(),
        ];
        let named = self.named(&file);
        let [held, own, before] = self.lists.metadata_of(named, sides).await?;
        let lists =
            async |metadata| Ok::<_, DependencyError>(self.lists.of(named, metadata).await?.0);
        let (mut held, own, mut before) =
            tokio::try_join!(lists(&held), lists(&own), lists(&before))?;
        if own_at.is_some() && before_at == own_at {
            before.clone_from(&own);
        }
        let own = own_at.map(|_| own);
        let empty = |lists: &Lists| lists.iter().all(DependencyData::is_empty);
        if empty(&held) && own.as_ref().is_none_or(empty) {
            return Ok(None);
        }
        let (gone, stale) = if file.in_place {
            let own = own.as_ref().unwrap_or(&held);
            self.left_entries(own).await?
        } else {
            Default::default()
        };
        let restores = !file.in_place || own.is_some_and(|own| own != held);
        let mut alike = Vec::new();
        if let Some(((_, same), _)) = base {
            for (list, (held, before)) in held.iter_mut().zip(&mut before).enumerate() {
                let mut unchanged = Vec::new();
                for entry in held.iter() {
                    if !one && before.get(entry.node) != Some(entry) {
                        continue;
                    }
                    self.lists.check()?;
                    let kept = same
                        .holds(entry.node)
                        .await
                        .forward_any::<DependencyError>("comparing a node of the merged trees")?;
                    if kept {
                        unchanged.push(entry.node);
                    } else {
                        alike.push((list, entry.node));
                    }
                }
                for list in [held, before] {
                    keep_entries(list, |entry| unchanged.binary_search(&entry.node).is_err());
                }
            }
            if one {
                before = held.clone();
            }
        }
        let changed = held.iter().chain(&before).any(|list| !list.is_empty());
        let leaves = !gone.is_empty() || stale.iter().any(|stale| !stale.is_empty());
        Ok((changed || restores || leaves).then_some(ChangedLists {
            file,
            held,
            before,
            alike,
            gone,
            stale,
        }))
    }

    /// The nodes that `own`, the lists that a file the target holds on its node has in the merged tree,
    /// names and that hold no file for it: those the merge deleted, and those the target holds nothing
    /// on, by the list. A delete leaves the entries of the files linked to it, and a file the merge adds
    /// can take the node.
    async fn left_entries(&self, own: &Lists) -> Result<(Vec<NodeID>, Stale), DependencyError> {
        let (mut gone, mut stale) = (Vec::new(), Stale::default());
        if listed_files(own).next().is_none() {
            return Ok((gone, stale));
        }
        let target = self.target().await?;
        load_nodes(self.repository, target, listed_files(own)).await?;
        for (list, stale) in stale.iter_mut().enumerate() {
            for entry in own[list].iter() {
                self.lists.check()?;
                if self.deletes(entry.node) {
                    gone.push(entry.node);
                } else if !self.can_hold(target, entry.node).await? {
                    stale.push(entry.node);
                }
            }
        }
        Ok((gone, stale))
    }

    /// Whether the target holds something on `node`, or a client that isn't connected can't tell, as its
    /// store lacks the block.
    async fn can_hold(&self, target: &State, node: NodeID) -> Result<bool, DependencyError> {
        match live(self.repository, target, node).await {
            Err(error) if cannot_load(&error) && is_unconnected(self.repository).await => Ok(true),
            held => Ok(held?.is_some()),
        }
    }

    /// Whether the merge deleted what the target holds on `node`. Reads nothing: the merged tree has the
    /// blocks it staged a delete in in memory.
    fn deletes(&self, node: NodeID) -> bool {
        let block = self.trees.staged.resident_block(NodeBlock::index(node));
        block.is_some_and(|block| {
            let (block, index) = (block.read(), Node::index(node));
            block.is_node_in_use(index) && block.node(index).is_staged_delete()
        })
    }

    /// Drops from `changed` the entries both sides hold alike for a node that isn't the same in
    /// both trees, where the file it is on the merged side doesn't list the changed file back. The
    /// merged side never made such an entry: an earlier version left it as it copied the lists of
    /// the base revision, naming the file it names there. Reads the lists of each other file once.
    async fn drop_unlisted(&self, changed: &mut [ChangedLists]) -> Result<(), DependencyError> {
        let mut asked: HashMap<NodeID, Vec<(usize, usize)>> = HashMap::new();
        for (file, lists) in changed.iter_mut().enumerate() {
            for (list, node) in std::mem::take(&mut lists.alike) {
                asked.entry(node).or_default().push((file, list));
            }
        }
        let source: &State = self.trees.source;
        let unlisted = self.unlisted(source, changed, asked);
        let unlisted = unlisted.await?;
        if unlisted.is_empty() {
            return Ok(());
        }
        for (file, lists) in changed.iter_mut().enumerate() {
            for sides in [&mut lists.held, &mut lists.before] {
                for (list, entries) in sides.iter_mut().enumerate() {
                    keep_entries(entries, |entry| {
                        !unlisted.contains(&(file, list, entry.node))
                    });
                }
            }
        }
        Ok(())
    }

    /// Those of `asked`, nodes of `tree`, the merged side's, each with the files of `changed` and their
    /// list that name it, that don't list the file back. One whose slot `tree` has freed lists none,
    /// whatever its record still names, which a store can lack. Reads the lists of each node once,
    /// however many files name it. A failure drops the reads in flight, which change nothing.
    async fn unlisted(
        &self,
        tree: &State,
        changed: &[ChangedLists],
        asked: HashMap<NodeID, Vec<(usize, usize)>>,
    ) -> Result<HashSet<(usize, usize, NodeID)>, DependencyError> {
        let mut unlisted = HashSet::new();
        if asked.is_empty() {
            return Ok(unlisted);
        }
        let mut reads = futures::stream::iter(asked.into_iter().map(|(node, files)| async move {
            self.lists.check()?;
            let lists = if live(self.repository, tree, node).await?.is_some() {
                let metadata = self.metadata(tree, Some(node)).await?;
                self.lists.at(FileIn { tree, node }, metadata).await?
            } else {
                Lists::default()
            };
            Ok::<_, DependencyError>((node, files, lists))
        }))
        .buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
        while let Some(read) = reads.next().await {
            let (node, files, lists) = read?;
            let listed =
                |file: usize, list: usize| lists[1 - list].contains(changed[file].file.source);
            unlisted.extend(
                files
                    .into_iter()
                    .filter(|&(file, list)| !listed(file, list))
                    .map(|(file, list)| (file, list, node)),
            );
        }
        Ok(unlisted)
    }

    /// What `lists`, the changes of `files`, make of the lists of each node of the merged tree. `None`
    /// where one names a file that is replaced there ([`Self::is_replaced`]).
    async fn edits(
        &self,
        base: Option<&Arc<State>>,
        files: &[CopiedFile],
        in_base: &NodeMap,
        lists: Vec<ChangedLists>,
    ) -> Result<Option<Edits>, DependencyError> {
        *self.named_before.lock() = lists
            .iter()
            .flat_map(|lists| listed_files(&lists.before))
            .collect();
        let from_source = self
            .staged_nodes(
                self.trees.source,
                files.iter().map(|file| (file.source, file.staged)),
                lists.iter().map(|lists| &lists.held),
            )
            .await?;
        let from_base = match base {
            Some(base) => {
                let merged = files
                    .iter()
                    .filter_map(|file| Some((*in_base.get(&file.source)?, file.staged)));
                self.staged_nodes(base, merged, lists.iter().map(|lists| &lists.before))
                    .await?
            }
            None => NodeMap::new(),
        };
        let others = (&from_base, &from_source);
        let named = [(Some(self.trees.source), &from_source), (base, &from_base)];
        for (side, (tree, found)) in named.into_iter().enumerate() {
            let Some(tree) = tree else { continue };
            for lists in &lists {
                let lists = [&lists.held, &lists.before][side];
                for node in listed_files(lists).filter(|node| !found.contains_key(node)) {
                    if self.is_replaced(tree, node).await? {
                        return Ok(None);
                    }
                }
            }
        }

        let mut nodes: HashMap<NodeID, NodeEdit> = HashMap::with_capacity(lists.len());
        let mut gone = HashSet::new();
        let mut edges: HashMap<(NodeID, NodeID), EdgeChange> = HashMap::new();
        let mut dependents = Vec::with_capacity(lists.len());
        for lists in lists {
            self.lists.check()?;
            let node = lists.file.staged;
            let start = if lists.file.in_place {
                Start::Lists(lists.file.own)
            } else {
                Start::Empty
            };
            let edit = NodeEdit {
                start,
                stale: lists.stale,
                changes: Default::default(),
            };
            nodes.insert(node, edit);
            gone.extend(lists.gone);
            let ([held, held_dependents], [before, before_dependents]) = (lists.held, lists.before);
            for (other, change) in list_changes(before, held, others) {
                edges.insert((node, other), change);
            }
            dependents.push((node, before_dependents, held_dependents));
        }
        // Where the lists of a dependency's two files record different changes, that of the file
        // that depends decides.
        for (node, before, held) in dependents {
            self.lists.check()?;
            for (other, change) in list_changes(before, held, others) {
                edges.entry((other, node)).or_insert(change);
            }
        }
        for ((dependent, dependency), change) in edges {
            nodes.entry(dependent).or_default().changes[0].push((dependency, change.clone()));
            nodes.entry(dependency).or_default().changes[1].push((dependent, change));
        }
        Ok(Some(Edits { nodes, gone }))
    }

    /// Whether the merged tree holds something else at the path of `node`, a file of `tree` it doesn't
    /// hold. A diff takes a file added again with the same bytes for the one it replaced.
    async fn is_replaced(&self, tree: &State, node: NodeID) -> Result<bool, DependencyError> {
        self.lists.check()?;
        if live(self.repository, tree, node).await?.is_none() {
            return Ok(false);
        }
        let staged = self.trees.staged;
        let at_path = state::path_counterpart(self.repository, tree, node, staged).await;
        let at_path =
            at_path.forward_any::<DependencyError>("finding the file at a path of another tree")?;
        let Some(at_path) = at_path else {
            return Ok(false);
        };
        Ok(live(self.repository, staged, at_path).await?.is_some())
    }

    /// The nodes in the merged tree of the files `lists`, lists of the tree `from`, name, by their
    /// nodes in `from`: those of `merged`, the merged files' nodes in both trees, and those
    /// [`Self::in_staged`] finds.
    async fn staged_nodes<'l>(
        &self,
        from: &Arc<State>,
        merged: impl Iterator<Item = (NodeID, NodeID)>,
        lists: impl Iterator<Item = &'l Lists>,
    ) -> Result<NodeMap, DependencyError> {
        let mut nodes: NodeMap = merged.collect();
        let mut wanted: Vec<NodeID> = lists
            .flat_map(listed_files)
            .filter(|node| !nodes.contains_key(node))
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        nodes.extend(self.in_staged(from, wanted).await?);
        Ok(nodes)
    }

    /// Makes `edits` to the merged tree.
    async fn edit(&self, edits: Edits) -> Result<(), DependencyError> {
        let Edits { nodes, gone } = edits;
        let mut nodes: Vec<(NodeID, NodeEdit)> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|&(node, _)| node);
        let edits = nodes
            .into_iter()
            .map(|edit| edit_node(&self.lists, self.trees.staged, edit, &gone));
        self.lists.run(edits).await
    }
}

/// Makes `edit` to the lists of `node` of the merged tree `staged`, once the entries naming a node
/// of `gone`, or one that is stale for the list, have left them.
async fn edit_node(
    lists: &ListAccess<'_>,
    staged: &State,
    (node, edit): (NodeID, NodeEdit),
    gone: &HashSet<NodeID>,
) -> Result<(), DependencyError> {
    let NodeEdit {
        start,
        stale,
        changes,
    } = edit;
    lists
        .edit(staged, node, start.metadata(), |lists, start| {
            let mut changed = [false; 2];
            if let Some(start) = start {
                changed = [0, 1].map(|list| lists[list] != start[list]);
                *lists = start;
            }
            for (index, changes) in changes.into_iter().enumerate() {
                let (list, stale) = (&mut lists[index], &stale[index]);
                changed[index] |= leave_out(list, |node| {
                    stale.binary_search(&node).is_ok() || gone.contains(&node)
                });
                changed[index] |= make_changes(list, changes);
            }
            changed
        })
        .await
}

/// What a merge makes of the merged tree's lists.
struct Edits {
    /// The edit of each node's lists.
    nodes: HashMap<NodeID, NodeEdit>,
    /// The nodes no entry of a list edited names but one the edit adds.
    gone: HashSet<NodeID>,
}

/// What a merge makes of the lists of one node of the merged tree.
#[derive(Default)]
struct NodeEdit {
    /// What the changes are made to.
    start: Start,
    /// The nodes whose entries leave each list first.
    stale: Stale,
    /// The changes to each list, with the node at the dependency's other end.
    changes: [Vec<(NodeID, EdgeChange)>; 2],
}

/// The lists a [`NodeEdit`] starts from.
#[derive(Default)]
enum Start {
    /// Those the node holds.
    #[default]
    Held,
    /// Those of this metadata.
    Lists(Hash),
    /// None.
    Empty,
}

impl Start {
    /// The metadata that holds the lists, zero for none, where they aren't those the node holds.
    fn metadata(&self) -> Option<Hash> {
        match *self {
            Self::Held => None,
            Self::Lists(metadata) => Some(metadata),
            Self::Empty => Some(Hash::default()),
        }
    }
}

/// What the merged side made of each entry of one list, from `before`, the base's, to `held`, its
/// own, answered by the nodes in the merged tree of the files the entries name, which `from_base` and
/// `from_source` give by their nodes in the base revision and in the merged side. An entry whose file
/// the merged tree lacks is left out.
fn list_changes(
    before: DependencyData,
    held: DependencyData,
    (from_base, from_source): (&NodeMap, &NodeMap),
) -> impl Iterator<Item = (NodeID, EdgeChange)> {
    let mut changes: HashMap<NodeID, (Option<Tags>, Option<Tags>)> = HashMap::new();
    for entry in before.entries {
        if let Some(&other) = from_base.get(&entry.node) {
            changes.entry(other).or_default().0 = Some(entry.tags);
        }
    }
    for entry in held.entries {
        if let Some(&other) = from_source.get(&entry.node) {
            changes.entry(other).or_default().1 = Some(entry.tags);
        }
    }
    changes
        .into_iter()
        .filter_map(|(other, (before, held))| Some((other, EdgeChange::between(before, held)?)))
}
