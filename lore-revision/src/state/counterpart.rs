// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The node of one tree that is a given node of another, for trees that may not share node IDs.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::prelude::*;

use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::change::FileAction;
use crate::change::NodeChange;
use crate::change::NodeChangeState;
use crate::lore::TypedBytes;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeDelta;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::state::BlockCursor;
use crate::state::ChangeStream;
use crate::state::PathStop;
use crate::state::State;
use crate::state::StateError;
use crate::state::Stop;

/// Finds the node of `to`, whose tree has `block_count` blocks, that is node `node_id` of `from`,
/// for trees that may not share node IDs. The answer carries the file ID of node `node_id` too
/// ([`Counterpart`]). The first of these steps that finds a node answers:
///
/// 1. The node with the same ID, where both are the same file ([`same_file_counterpart`]), which
///    keeps a file renamed since the two trees diverged.
/// 2. For a file, by its file ID, the files at hand ([`MovedFiles::Known`]), such as those the
///    change between the two trees moved, added or put in place of another file, which finds a file
///    both renamed and given another ID before any other file at the path it left. They cost less
///    to look up than the path.
/// 3. For a file, the node at the path `from` holds it at ([`path_counterpart`]) where that node
///    holds the file's ID: a tree holds one node per file ID, so it is the node a search by file ID
///    finds.
/// 4. For a file, by its file ID, the files read from `to` one by one ([`MovedFiles::Delta`]).
/// 5. The node at the path, whatever it holds, found at the path alone ([`Matched::Path`]): such
///    as a directory, a link, and a file whose file ID changed alone.
pub(crate) async fn find_counterpart_node(
    repository: &Arc<RepositoryContext>,
    from: &State,
    node_id: NodeID,
    to: &State,
    block_count: u32,
    files: &MovedFiles<'_>,
) -> Result<Counterpart, StateError> {
    let file_id = {
        let from_node = from
            .node(repository.clone(), node_id)
            .await
            .forward::<StateError>("Failed reading a node to find its counterpart")?;
        let file_id = (from_node.is_file() && !from_node.address.context.is_zero())
            .then_some(from_node.address.context);
        if let Some(same) =
            same_file_counterpart(repository, &from_node, node_id, to, block_count).await?
        {
            return Ok(Counterpart::same(same, file_id));
        }
        file_id
    };
    if let Some(found) = file_id.and_then(|file_id| files.at_hand(file_id)) {
        return Ok(Counterpart::same(found, file_id));
    }
    let at_path = path_counterpart(repository, from, node_id, to).await?;
    if let Some(file_id) = file_id {
        if let Some(found) = at_path
            && holds_file(repository, to, block_count, found, file_id).await?
        {
            return Ok(Counterpart::same(found, Some(file_id)));
        }
        if let Some(found) = files.read(repository, to, file_id).await? {
            return Ok(Counterpart::same(found, Some(file_id)));
        }
    }
    Ok(Counterpart {
        found: at_path.map(|found| (found, Matched::Path)),
        file_id,
    })
}

/// What [`find_counterpart_node`] answers for a node of another tree.
#[derive(Clone, Copy)]
pub(crate) struct Counterpart {
    /// The counterpart and how it was found, if any.
    pub(crate) found: Option<(NodeID, Matched)>,
    /// The file ID of the node searched for, where it is a file with one.
    pub(crate) file_id: Option<Context>,
}

impl Counterpart {
    /// `node`, found as the same file as the node searched for, whose file ID is `file_id`.
    fn same(node: NodeID, file_id: Option<Context>) -> Self {
        Self {
            found: Some((node, Matched::Identity)),
            file_id,
        }
    }
}

/// How [`find_counterpart_node`] found a node's counterpart.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Matched {
    /// As the same file: by its node ID, or by its file ID, at the path or among the files
    /// searched.
    Identity,
    /// At the same path, not found as the same file.
    Path,
}

/// Files by their file ID, with a node ID each.
pub(crate) type FileIds = HashMap<Context, NodeID>;

/// Where [`find_counterpart_node`] finds a file by its file ID: files of the tree searched that a
/// change between the two trees names.
pub(crate) enum MovedFiles<'a> {
    /// No files: the search goes from the same ID to the path.
    None,
    /// These files, by their IDs in the tree searched.
    Known(&'a FileIds),
    /// The files the entries of this delta of the tree searched name other than deletions, read in
    /// its tree one by one until one holds the file ID.
    Delta(&'a [NodeDelta]),
}

impl MovedFiles<'_> {
    /// The node among these files that holds `file_id`, where they are at hand
    /// ([`MovedFiles::Known`]). `None` for files read from the tree searched.
    fn at_hand(&self, file_id: Context) -> Option<NodeID> {
        match self {
            MovedFiles::Known(files) => files.get(&file_id).copied(),
            MovedFiles::None | MovedFiles::Delta(_) => None,
        }
    }

    /// The node of `to` among these files that holds `file_id`, where they are read from `to`
    /// ([`MovedFiles::Delta`]). `None` for files at hand. The entries are read through one
    /// [`BlockCursor`], so that an entry in the block read last takes no lock of the tree to find
    /// it.
    async fn read(
        &self,
        repository: &Arc<RepositoryContext>,
        to: &State,
        file_id: Context,
    ) -> Result<Option<NodeID>, StateError> {
        match self {
            MovedFiles::None | MovedFiles::Known(_) => Ok(None),
            MovedFiles::Delta(delta) => {
                let mut cursor = None;
                for entry in *delta {
                    if entry.action == FileAction::Delete as u16 {
                        continue;
                    }
                    let held = match &mut cursor {
                        Some(held) => held,
                        slot @ None => slot.insert(
                            BlockCursor::open(to, repository, entry.node)
                                .await
                                .forward::<StateError>("Failed reading a file a delta names")?,
                        ),
                    };
                    let node = held
                        .node(to, repository, entry.node)
                        .await
                        .forward::<StateError>("Failed reading a file a delta names")?;
                    if node.is_file() && node.address.context == file_id {
                        return Ok(Some(entry.node));
                    }
                }
                Ok(None)
            }
        }
    }
}

/// What [`find_files_by_id`] found.
#[derive(Default)]
pub(crate) struct FilesFound {
    /// The files of the first tree, with their nodes in it.
    pub(crate) from: FileIds,
    /// The files of the second tree, with their nodes in it.
    pub(crate) to: FileIds,
    /// Whether every file was found, which stopped the diff there.
    pub(crate) every: bool,
}

/// Looks for files by their file ID in one diff of the whole of `from` against the whole of `to`,
/// two trees of `repository`, that stops once it found every one: those `in_from` names on the side
/// of `from`, and those `in_to` names on the side of `to`. A tree holds one node per file ID, so a
/// file the two trees hold at different paths is at a path where the other tree holds another node
/// or nothing, which the diff names. A file both trees hold at one path isn't found, nor is a node of
/// `to` staged for deletion.
pub(crate) async fn find_files_by_id(
    repository: &Arc<RepositoryContext>,
    from: &Arc<State>,
    to: &Arc<State>,
    mut in_from: HashSet<Context>,
    mut in_to: HashSet<Context>,
) -> Result<FilesFound, StateError> {
    let mut found = FilesFound {
        from: FileIds::with_capacity(in_from.len()),
        to: FileIds::with_capacity(in_to.len()),
        every: in_from.is_empty() && in_to.is_empty(),
    };
    if found.every {
        return Ok(found);
    }
    #[cfg(feature = "test-util")]
    test_util::count_file_diff(repository.id);
    let (walk_repository, from, to) = (repository.clone(), from.clone(), to.clone());
    let mut walk = ChangeStream::spawn(async move |changes| {
        super::diff_for_delta(walk_repository, from, to, &changes).await
    });
    loop {
        let Some(change) = walk.next().await else {
            walk.finish().await?;
            return Ok(found);
        };
        // A node of `to` staged for deletion is on the side of `from` in the change that names it.
        if let Some((file_id, node)) = side_file(&change.from)
            && !change.from.flags.contains(NodeFlags::StagedDelete)
            && in_from.remove(&file_id)
        {
            found.from.insert(file_id, node);
        }
        if let Some((file_id, node)) = side_file(&change.to)
            && !change.to.flags.contains(NodeFlags::StagedDelete)
            && in_to.remove(&file_id)
        {
            found.to.insert(file_id, node);
        }
        if in_from.is_empty() && in_to.is_empty() {
            found.every = true;
            walk.abandon().await;
            return Ok(found);
        }
    }
}

/// What [`look_at_hand`] answers of the nodes it looks for.
#[derive(Default)]
#[lore_macro::test_pub]
pub(crate) struct AtHand {
    /// Those it finds, by their nodes in the first tree.
    pub(crate) found: HashMap<NodeID, NodeID>,
    /// The files it doesn't find, by their file IDs, with their nodes in the first tree.
    pub(crate) missed: FileIds,
}

/// The nodes of the second tree that are `nodes` of the first, two trees of `repository` that may
/// not share node IDs, each by its node in the first, for those at their node ID or their path
/// there. A node the second tree doesn't hold, or has staged for deletion, or whose slot the first
/// has freed, is left out.
///
/// A file is known by its file ID. A node with no file ID, such as a directory, is found at its node
/// ID, and else at its path, where the node there is of its kind.
///
/// Looks for the first node of each node block before the rest: searches that start at once in a
/// block whose name table isn't in memory each read it. Those of the first nodes can still each read
/// the names of a directory above them.
///
/// A cancel of the call fails it with `Cancelled` before each node. A cancel or a failure drops the
/// searches in flight, which only read.
#[lore_macro::test_pub]
pub(crate) async fn look_at_hand(
    repository: &Arc<RepositoryContext>,
    (from, to): (&Arc<State>, &Arc<State>),
    mut nodes: Vec<NodeID>,
) -> Result<AtHand, StateError> {
    let mut at_hand = AtHand {
        found: HashMap::with_capacity(nodes.len()),
        ..AtHand::default()
    };
    if nodes.is_empty() {
        return Ok(at_hand);
    }
    from.tree(repository.clone()).await?;
    let to_blocks = to.tree(repository.clone()).await?.block_count;
    nodes.sort_unstable();
    let mut block = None;
    let (first_of_each, rest): (Vec<NodeID>, Vec<NodeID>) = nodes.into_iter().partition(|&node| {
        let index = NodeBlock::index(node);
        block.replace(index) != Some(index)
    });
    let cancellation = CancellationCheck::current();
    for nodes in [first_of_each, rest] {
        let mut searches = futures::stream::iter(
            nodes
                .into_iter()
                .map(|node| find_live_counterpart(repository, (from, to), to_blocks, node)),
        )
        .buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
        while let Some(search) = searches.next().await {
            cancellation.check()?;
            match search? {
                (node, LiveCounterpart::Node(counterpart)) => {
                    at_hand.found.insert(node, counterpart);
                }
                (node, LiveCounterpart::MissedFile(file_id)) => {
                    at_hand.missed.insert(file_id, node);
                }
                (_, LiveCounterpart::None) => {}
            }
        }
    }
    Ok(at_hand)
}

/// What [`find_live_counterpart`] finds of a node in another tree.
enum LiveCounterpart {
    /// Its node there.
    Node(NodeID),
    /// Not the file of this file ID, at its node ID or its path.
    MissedFile(Context),
    /// Nothing: the node is no live node, or a node with no file ID the other tree lacks.
    None,
}

/// The node of `to` that is node `node` of `from`, by its node ID or its path, for
/// [`look_at_hand`]. `to_blocks` is the block count of `to`.
async fn find_live_counterpart(
    repository: &Arc<RepositoryContext>,
    (from, to): (&Arc<State>, &Arc<State>),
    to_blocks: u32,
    node: NodeID,
) -> Result<(NodeID, LiveCounterpart), StateError> {
    let Some(from_node) = from.live_node(repository, node).await? else {
        return Ok((node, LiveCounterpart::None));
    };
    let counterpart =
        find_counterpart_node(repository, from, node, to, to_blocks, &MovedFiles::None).await?;
    let mut found = match counterpart.found {
        Some((found, Matched::Identity)) => Some(found),
        Some((found, Matched::Path)) if counterpart.file_id.is_none() => {
            let held = to.node(repository.clone(), found).await?;
            (held.node_type() == from_node.node_type()).then_some(found)
        }
        Some((_, Matched::Path)) | None => None,
    };
    if counterpart.file_id.is_none() && found != Some(node) {
        let held = to.live_node(repository, node).await?;
        let held = held
            .filter(|held| held.node_type() == from_node.node_type() && !held.is_staged_delete());
        found = held.map(|_| node).or(found);
    }
    if let Some(node_found) = found
        && to
            .node(repository.clone(), node_found)
            .await?
            .is_staged_delete()
    {
        // The node at the path of the file, which the deleted one's ID kept from being looked up.
        found = path_counterpart(repository, from, node, to).await?;
        if let Some(at_path) = found {
            let held = to.node(repository.clone(), at_path).await?;
            let is_file = held.is_file()
                && counterpart.file_id == Some(held.address.context)
                && !held.is_staged_delete();
            found = is_file.then_some(at_path);
        }
    }
    let live = match (found, counterpart.file_id) {
        (Some(found), _) => LiveCounterpart::Node(found),
        (None, Some(file_id)) => LiveCounterpart::MissedFile(file_id),
        (None, None) => LiveCounterpart::None,
    };
    Ok((node, live))
}

/// Tells whether a node ID names the same node in two stored trees of one repository, for the
/// entries of lists both trees hold alike.
pub(crate) struct SameNodes<'a> {
    repository: &'a Arc<RepositoryContext>,
    one: &'a State,
    other: &'a State,
    /// The addresses of the node blocks of each tree.
    blocks: (Bytes, Bytes),
}

impl<'a> SameNodes<'a> {
    /// Reads the block address lists of `one` and `other`.
    pub(crate) async fn new(
        repository: &'a Arc<RepositoryContext>,
        one: &'a State,
        other: &'a State,
    ) -> Result<Self, StateError> {
        let blocks = tokio::try_join!(
            one.node_block_address_list(repository.clone()),
            other.node_block_address_list(repository.clone()),
        )?;
        Ok(Self {
            repository,
            one,
            other,
            blocks,
        })
    }

    /// Whether `node` names the same node in both trees: one in a block both store at one address,
    /// which is not read, or a file holding the same file ID in each. `false` for a node with no
    /// file ID in a block the trees don't share, and for one a tree has no block for.
    pub(crate) async fn holds(&self, node: NodeID) -> Result<bool, StateError> {
        let index = NodeBlock::index(node);
        let (Some(one), Some(other)) = (
            self.blocks.0.as_type_slice::<Hash>().get(index),
            self.blocks.1.as_type_slice::<Hash>().get(index),
        ) else {
            return Ok(false);
        };
        if one == other {
            return Ok(true);
        }
        let (one, other) = tokio::try_join!(
            self.one.node(self.repository.clone(), node),
            self.other.node(self.repository.clone(), node),
        )?;
        Ok(one.is_file()
            && other.is_file()
            && !one.address.context.is_zero()
            && one.address.context == other.address.context)
    }
}

/// The files both trees of a change, from an earlier tree to a later one, hold at different paths,
/// by file ID, with their node IDs in each tree: those the change moved, and those on either side
/// of a path where it put one file in place of another that the other tree holds at another path.
/// A file a tree lacks can't be found in it by its file ID, so a file the change only added,
/// deleted or put in place of another is left out.
#[lore_macro::test_pub]
#[derive(Default)]
pub(crate) struct ChangedFiles {
    /// The files, by their IDs in the later tree.
    pub(crate) later: FileIds,
    /// The files, by their IDs in the earlier tree.
    pub(crate) earlier: FileIds,
}

impl ChangedFiles {
    /// Of `changes`, a diff of the earlier tree against the later one whose adds and deletes of one
    /// file are paired into moves ([`super::detect_and_coalesce_moves`]). Besides a moved file, a
    /// file both trees hold at different paths is on a side of a path where the diff replaced a
    /// file, and added, deleted or on a side of another such path. The diff replaced a file where
    /// the two sides of a path it kept, or of a move, hold different file IDs: it pairs two names
    /// spelled alike but for case as a move whatever files they hold. The adds and deletes are read
    /// again only where the diff replaced a file, and the files it only added or deleted are never
    /// held.
    #[lore_macro::test_pub]
    pub(crate) fn of_changes(changes: &[NodeChange]) -> Self {
        let mut files = Self::default();
        let mut replaced = Self::default();
        for change in changes {
            let one_file = change.from.address.context == change.to.address.context;
            let (later, earlier) = match change.action {
                FileAction::Move if one_file => (&mut files.later, &mut files.earlier),
                FileAction::Move | FileAction::Keep if !one_file => {
                    (&mut replaced.later, &mut replaced.earlier)
                }
                _ => continue,
            };
            insert_file(later, &change.to);
            insert_file(earlier, &change.from);
        }
        if replaced.later.is_empty() && replaced.earlier.is_empty() {
            return files;
        }
        for change in changes {
            let (side, other, (here, there)) = match change.action {
                FileAction::Add => (
                    &change.to,
                    &replaced.earlier,
                    (&mut files.later, &mut files.earlier),
                ),
                FileAction::Delete => (
                    &change.from,
                    &replaced.later,
                    (&mut files.earlier, &mut files.later),
                ),
                _ => continue,
            };
            if let Some((file_id, node)) = side_file(side)
                && let Some(&other_node) = other.get(&file_id)
            {
                here.insert(file_id, node);
                there.insert(file_id, other_node);
            }
        }
        for (&file_id, &node) in &replaced.later {
            if let Some(&other_node) = replaced.earlier.get(&file_id) {
                files.later.insert(file_id, node);
                files.earlier.insert(file_id, other_node);
            }
        }
        files
    }
}

/// Adds the file `side` holds, where it holds one with a file ID ([`side_file`]), to `files`.
fn insert_file(files: &mut FileIds, side: &NodeChangeState) {
    if let Some((file_id, node)) = side_file(side) {
        files.insert(file_id, node);
    }
}

/// The file ID and the node of the file `side`, a side of a change, holds, where it holds a file
/// with a file ID.
pub(crate) fn side_file(side: &NodeChangeState) -> Option<(Context, NodeID)> {
    (side.flags.contains(NodeFlags::File)
        && !side.address.context.is_zero()
        && side.mapping.node.is_valid_node_id())
    .then_some((side.address.context, side.mapping.node))
}

/// `node_id` where node `node_id` of `to`, whose tree has `block_count` blocks, is the same file as
/// `from_node`, a node of another tree: both files with the same file ID ([`holds_file`]).
pub(crate) async fn same_file_counterpart(
    repository: &Arc<RepositoryContext>,
    from_node: &Node,
    node_id: NodeID,
    to: &State,
    block_count: u32,
) -> Result<Option<NodeID>, StateError> {
    if !from_node.is_file() || from_node.address.context.is_zero() {
        return Ok(None);
    }
    Ok(holds_file(
        repository,
        to,
        block_count,
        node_id,
        from_node.address.context,
    )
    .await?
    .then_some(node_id))
}

/// Whether node `node_id` of `state`, whose tree has `block_count` blocks, is a file holding
/// `file_id`. A slot `state` freed holds no file, as its flags are exactly `Discarded`.
async fn holds_file(
    repository: &Arc<RepositoryContext>,
    state: &State,
    block_count: u32,
    node_id: NodeID,
    file_id: Context,
) -> Result<bool, StateError> {
    if NodeBlock::index(node_id) >= block_count as usize {
        return Ok(false);
    }
    let node = state
        .node(repository.clone(), node_id)
        .await
        .forward::<StateError>("Failed reading a node to compare its file ID")?;
    Ok(node.is_file() && node.address.context == file_id)
}

/// The node of `to` at the path `from` holds node `node_id` at ([`node_at_path`]).
pub(crate) async fn path_counterpart(
    repository: &Arc<RepositoryContext>,
    from: &State,
    node_id: NodeID,
    to: &State,
) -> Result<Option<NodeID>, StateError> {
    let path = from
        .node_path(repository.clone(), node_id)
        .await
        .forward::<StateError>("Failed reading the path of a node to find its counterpart")?;
    node_at_path(repository, to, ROOT_NODE, path.as_str()).await
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use crate::lore::RepositoryId;

    /// The diffs of two whole trees that looked for files by their file ID
    /// ([`super::find_files_by_id`]), for each repository [`count_file_diffs_in`] names.
    static FILE_DIFFS: LazyLock<parking_lot::Mutex<HashMap<RepositoryId, usize>>> =
        LazyLock::new(Default::default);

    /// Whether [`count_file_diffs_in`] has named a repository.
    static COUNTING: AtomicBool = AtomicBool::new(false);

    /// Counts the diffs of two whole trees that look for files by their file ID in `repository`
    /// from now on.
    pub fn count_file_diffs_in(repository: RepositoryId) {
        FILE_DIFFS.lock().entry(repository).or_default();
        COUNTING.store(true, Ordering::Release);
    }

    /// The diffs in `repository` since [`count_file_diffs_in`] named it.
    pub fn file_diffs(repository: RepositoryId) -> usize {
        let diffs = FILE_DIFFS.lock();
        diffs.get(&repository).copied().unwrap_or_default()
    }

    /// Counts a diff in `repository`, where [`count_file_diffs_in`] named it.
    pub(super) fn count_file_diff(repository: RepositoryId) {
        if COUNTING.load(Ordering::Relaxed)
            && let Some(diffs) = FILE_DIFFS.lock().get_mut(&repository)
        {
            *diffs += 1;
        }
    }
}

/// The node of `state` at `path` below its node `root`. `None` where `state` holds nothing there,
/// or holds it in a linked repository, whose history belongs to that repository's revisions: the
/// walk stops at the link, and reads nothing of the linked revision.
pub(crate) async fn node_at_path(
    repository: &Arc<RepositoryContext>,
    state: &State,
    root: NodeID,
    path: &str,
) -> Result<Option<NodeID>, StateError> {
    match state
        .find_to_link::<true>(repository, root, path, false)
        .await
    {
        Ok(PathStop {
            node,
            at: Stop::End,
            ..
        }) => Ok(Some(node).filter(NodeIDExt::is_valid_node_id)),
        Ok(PathStop {
            at: Stop::Link(_) | Stop::Missing,
            ..
        })
        | Err(StateError::NodeNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}
