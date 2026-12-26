// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A file's own unmergeability decision, staged in its node's mode, and its unmergeability as
//! [`crate::unmergeable::decide`] resolves it, for the files a list of paths names.
//!
//! A path names a file, or a directory standing for every file below it in the staged revision.
//! Only files carry a decision; a directory or a link has none of its own, and the files below a
//! link's mount belong to the linked repository, so a walk passes them by.

use std::sync::Arc;
use std::sync::LazyLock;

use lore_base::lore_warn;
use lore_error_set::prelude::*;
use serde::Serialize;

use crate::errors::AddressNotFound;
use crate::errors::Disconnected;
use crate::errors::InvalidArguments;
use crate::errors::InvalidPath;
use crate::errors::Maintenance;
use crate::errors::NoRemote;
use crate::errors::NodeNotFound;
use crate::errors::NotAuthenticated;
use crate::errors::NotAuthorized;
use crate::errors::NotConnected;
use crate::errors::NotFound;
use crate::errors::NotSupported;
use crate::errors::PayloadNotFound;
use crate::errors::SlowDown;
use crate::errors::WriteRequired;
use crate::file::OutsideLinks;
use crate::filter::Filter;
use crate::filter::FilterMode;
use crate::filter::FilterStates;
use crate::interface::LoreString;
use crate::lore::execution_context;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeFileMode;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::state::Mark;
use crate::state::State;
use crate::state::StateError;
use crate::state::StateNodeChildrenWithNameIterator;
use crate::unmergeable::UnmergeableExtensions;
use crate::unmergeable::UnmergeableSource;
use crate::unmergeable::decide_named;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;
use crate::util::serde::u8_as_bool;

#[error_set]
pub enum UnmergeableError {
    InvalidArguments,
    InvalidPath,
    NodeNotFound,
    NotFound,
    WriteRequired,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    SlowDown,
    Maintenance,
    NotConnected,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotSupported,
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// The unmergeability decision to give a file. There is deliberately no zero value: a
/// zero-initialized field has chosen no decision and must not be passed as one.
#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreUnmergeableDecision {
    /// The file is unmergeable, whatever the repository's extension list says.
    Unmergeable = 1,
    /// The file is mergeable, whatever the repository's extension list says.
    Mergeable = 2,
    /// The file carries no decision of its own, and the repository's extension list decides.
    Auto = 3,
}

lore_base::carries_no_text!(LoreUnmergeableDecision);

impl LoreUnmergeableDecision {
    /// The flags of [`NodeFileMode::UNMERGEABLE`] a file's mode holds for this decision.
    pub const fn mode_bits(self) -> u16 {
        match self {
            Self::Unmergeable => NodeFileMode::UNMERGEABLE,
            Self::Mergeable => NodeFileMode::UnmergeableSet.bits(),
            Self::Auto => 0,
        }
    }
}

/// cbindgen:prefix-with-name
/// cbindgen:rename-all=ScreamingSnakeCase
#[repr(C)]
/// What decided a file's unmergeability.
#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum LoreUnmergeableSource {
    /// Neither the file nor the extension list: the file is mergeable.
    Neither = 0,
    /// The file's own decision.
    File = 1,
    /// An entry of the repository's extension list, matched by the file's name.
    ExtensionList = 2,
    /// The file carries no decision of its own and the repository's extension list could not be
    /// read, so the file's unmergeability is unknown.
    ListUnavailable = 3,
}

impl From<UnmergeableSource> for LoreUnmergeableSource {
    fn from(source: UnmergeableSource) -> Self {
        match source {
            UnmergeableSource::File => Self::File,
            UnmergeableSource::ExtensionList => Self::ExtensionList,
            UnmergeableSource::Neither => Self::Neither,
        }
    }
}

/// One file's unmergeability, and what decided it, in the staged revision: for a file given a
/// decision, the state the call leaves.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreFileUnmergeableEventData {
    /// The file's path, relative to the repository root.
    pub path: LoreString,
    /// Set where the file is unmergeable. Clear where it is mergeable, and where `source` says
    /// the extension list the file is left to can't be read.
    #[serde(with = "u8_as_bool")]
    pub unmergeable: u8,
    /// What decided it.
    pub source: LoreUnmergeableSource,
}

/// Gives each file the paths name the decision `decision`, staged as [`State::staged_edit_flags`]
/// stages an edit of it, and calls `report` with each file's path, the unmergeability the call
/// leaves it with and what decided it, as [`show`] reports them: the file's own decision for
/// [`LoreUnmergeableDecision::Unmergeable`] and [`LoreUnmergeableDecision::Mergeable`], and the
/// repository's extension list for [`LoreUnmergeableDecision::Auto`], read as [`show`] reads it,
/// from the local store where `local` is set. A file whose decision already is `decision` is left
/// as it is.
///
/// A call reaches the files the view leaves out only when forced, as a forced stage does: a walk
/// passes them by otherwise, and a path the view leaves out is refused, so a plain unstage, which
/// follows the view, can take back every decision a plain call stages.
///
/// Of a file's record, only the mode changes, and nothing on disk changes. The moves a staged file
/// promotes are staged with it ([`crate::file::stage::stage_queued_promoted_moves`]). Committing
/// reads the file from the working tree as it does for any staged file, a deletion included. A
/// file the view leaves out, with no file in the working tree at its path, keeps its committed
/// content where only decisions are staged for it ([`crate::commit::keeps_committed_content`]).
/// Every path is resolved before any file is staged or reported.
///
/// # Errors
///
/// [`InvalidArguments`] for a path outside the repository, one the staged revision doesn't hold, a
/// deleted one, a file the staged revision doesn't track, one naming a link, its mount or a path
/// inside it, and, unless the call is forced, one the view leaves out.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn set(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    paths: &[LoreString],
    decision: LoreUnmergeableDecision,
    local: bool,
    mut report: impl FnMut(&str, bool, LoreUnmergeableSource) + Send,
) -> impl Future<Output = Result<(), UnmergeableError>> {
    async move {
        let (current_revision, _) =
            crate::instance::load_current_anchor(&repository)
                .await
                .forward::<UnmergeableError>("reading the current revision anchor")?;
        let staged_revision = crate::instance::load_staged_revision(&repository)
            .await
            .forward::<UnmergeableError>("reading the staged revision anchor")?
            .unwrap_or(current_revision);
        let state =
            State::deserialize_staged(repository.clone(), staged_revision, current_revision)
                .await
                .forward_any::<UnmergeableError>("reading the staged revision")?;

        let bits = decision.mode_bits();
        let view: &Filter = if execution_context().globals().force() {
            &NO_VIEW
        } else {
            &repository.filter
        };
        let mut extensions = ExtensionList::Unread;
        let mut files = Files::new(view);
        for named in resolve(&state, &repository, paths, view).await? {
            files.start(named);
            loop {
                let Some((node_id, mut node)) = files.next(&state, &repository).await? else {
                    break;
                };
                stage_decision(&state, &repository, node_id, &node, bits)
                    .await
                    .forward_any::<UnmergeableError>("staging the file's decision")?;
                node.mode = (node.mode & !NodeFileMode::UNMERGEABLE) | bits;
                let (unmergeable, source) =
                    unmergeability(&repository, local, &mut extensions, &node, files.name()).await;
                report(files.path(), unmergeable, source);
            }
        }

        crate::file::stage::stage_queued_promoted_moves(&repository, &state)
            .await
            .forward_any::<UnmergeableError>("staging the moves the files' staging promoted")?;
        if state.is_dirty() {
            state.reparent_onto(current_revision);
            let signature = state
                .serialize(repository.clone(), token)
                .await
                .forward_any::<UnmergeableError>("storing the staged revision")?;
            crate::instance::store_staged_anchor(&repository, signature)
                .await
                .forward::<UnmergeableError>("storing the staged revision anchor")?;
        }
        Ok(())
    }
}

/// What a stacked form reports each file's unmergeability to.
pub type Report = fn(&str, bool, LoreUnmergeableSource);

/// [`set`] at the argument types of [`set_stacked_in_debug`], whose future's size is that of the
/// future it stores.
#[cfg(debug_assertions)]
fn static_set(
    repository: Arc<RepositoryContext>,
    token: &'static RepositoryWriteToken,
    paths: &'static [LoreString],
    decision: LoreUnmergeableDecision,
    local: bool,
    report: Report,
) -> impl Future<Output = Result<(), UnmergeableError>> {
    set(repository, token, paths, decision, local, report)
}

/// [`set`] for cross-crate use.
#[lore_macro::stacked_in_debug(returned_size_of = static_set)]
pub extern "C" fn set_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    token: &'a RepositoryWriteToken,
    paths: &'a [LoreString],
    decision: LoreUnmergeableDecision,
    local: bool,
    report: Report,
) -> impl Future<Output = Result<(), UnmergeableError>> + Send + 'a {
    set(repository, token, paths, decision, local, report)
}

/// Calls `report` with the path of each file the paths name, the view or not, its unmergeability
/// and what decided it, read from the staged revision: from the file's node where it carries a
/// decision, and from the repository's extension list otherwise. The list is read once, the first
/// time a file needs it, as `lore repository metadata get` reads it: from the local store where
/// `local` is set, and from the remote otherwise, or the local store where the remote can't be
/// reached. Where it can't be read, each file that needs it reports
/// [`LoreUnmergeableSource::ListUnavailable`]. A stored value that isn't text reads as an empty
/// list, as the server reads it.
///
/// # Errors
///
/// [`InvalidArguments`] for a path a forced [`set`] refuses, before any file is reported.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn show(
    repository: Arc<RepositoryContext>,
    paths: &[LoreString],
    local: bool,
    mut report: impl FnMut(&str, bool, LoreUnmergeableSource) + Send,
) -> impl Future<Output = Result<(), UnmergeableError>> {
    async move {
        let (current, staged, _) = State::deserialize_current_and_staged(repository.clone())
            .await
            .forward_any::<UnmergeableError>("reading the staged revision")?;
        let state = staged.unwrap_or(current);

        let mut extensions = ExtensionList::Unread;
        let mut files = Files::new(&NO_VIEW);
        for named in resolve(&state, &repository, paths, &NO_VIEW).await? {
            files.start(named);
            loop {
                let Some((_, node)) = files.next(&state, &repository).await? else {
                    break;
                };
                let (unmergeable, source) =
                    unmergeability(&repository, local, &mut extensions, &node, files.name()).await;
                report(files.path(), unmergeable, source);
            }
        }
        Ok(())
    }
}

/// [`show`] at the argument types of [`show_stacked_in_debug`], whose future's size is that of the
/// future it stores.
#[cfg(debug_assertions)]
fn static_show(
    repository: Arc<RepositoryContext>,
    paths: &'static [LoreString],
    local: bool,
    report: Report,
) -> impl Future<Output = Result<(), UnmergeableError>> {
    show(repository, paths, local, report)
}

/// [`show`] for cross-crate use.
#[lore_macro::stacked_in_debug(returned_size_of = static_show)]
pub extern "C" fn show_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    paths: &'a [LoreString],
    local: bool,
    report: Report,
) -> impl Future<Output = Result<(), UnmergeableError>> + Send + 'a {
    show(repository, paths, local, report)
}

/// The unmergeability of the file `node`, named `name`, and what decided it: the file's own
/// decision where its record carries one, and otherwise the repository's extension list, read into
/// `extensions` the first time a file needs it ([`extension_list`]), or
/// [`LoreUnmergeableSource::ListUnavailable`] where it can't be read.
async fn unmergeability(
    repository: &Arc<RepositoryContext>,
    local: bool,
    extensions: &mut ExtensionList,
    node: &Node,
    name: &str,
) -> (bool, LoreUnmergeableSource) {
    let decided = if NodeFileMode::unmergeable(node.mode).is_some() {
        decide_named(node, name, &UnmergeableExtensions::default())
    } else {
        if let ExtensionList::Unread = extensions {
            *extensions = extension_list(repository, local).await;
        }
        let ExtensionList::Read(list) = &*extensions else {
            return (false, LoreUnmergeableSource::ListUnavailable);
        };
        decide_named(node, name, list)
    };
    (decided.unmergeable, decided.source.into())
}

/// The repository's extension list, as [`set`] and [`show`] hold it.
enum ExtensionList {
    /// Not read yet: no file has needed it.
    Unread,
    /// The list, empty where the repository sets none.
    Read(UnmergeableExtensions),
    /// Not readable.
    Unavailable,
}

/// The repository's extension list, read as [`show`] describes, or
/// [`ExtensionList::Unavailable`] where the metadata can't be read, the reason logged. A stored
/// value of the key that isn't text reads as an empty list, as the server reads it, with a warning.
async fn extension_list(repository: &Arc<RepositoryContext>, local: bool) -> ExtensionList {
    match crate::metadata::repository::load(repository.clone(), local).await {
        Ok(metadata) => ExtensionList::Read(metadata.map_or_else(
            UnmergeableExtensions::default,
            |metadata| {
                UnmergeableExtensions::from_metadata(&metadata).unwrap_or_else(|err| {
                    lore_warn!(
                        "The unmergeable key holds no text, read as an empty extension list: {err}"
                    );
                    UnmergeableExtensions::default()
                })
            },
        )),
        Err(err) => {
            lore_warn!("The repository's unmergeable extension list can't be read: {err}");
            ExtensionList::Unavailable
        }
    }
}

/// Gives the file `node_id`, whose record is `node`, the decision whose flags are `bits`, and
/// stages it, where its decision is another.
async fn stage_decision(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node_id: NodeID,
    node: &Node,
    bits: u16,
) -> Result<(), StateError> {
    if node.mode & NodeFileMode::UNMERGEABLE == bits {
        return Ok(());
    }
    let block = state
        .block(repository.clone(), NodeBlock::index(node_id))
        .await?;
    let changed =
        state.node_change_in_place(&block, node_id, (node.parent, node.name_hash), |held| {
            held.set_mode((held.mode & !NodeFileMode::UNMERGEABLE) | bits);
            true
        });
    if !changed {
        return Err(NodeNotFound.into());
    }
    let (staged, _) = State::staged_edit_flags(node);
    state
        .node_mark(repository, node_id, Mark::staged(staged, true))
        .await?;
    Ok(())
}

/// A path a call names, resolved in the staged revision.
struct Named {
    /// The node at the path.
    node_id: NodeID,
    /// Whether the node is a file.
    is_file: bool,
    /// The path, relative to the repository root, as the staged revision spells it.
    path: RelativePath,
}

/// An empty filter, which keeps every file: the view of a walk past the view.
static NO_VIEW: LazyLock<Filter> = LazyLock::new(Filter::default);

/// Each of the user paths `paths` resolved in `state`, the staged revision, all of them before any
/// file is staged or reported, refused as [`set`] describes, a path `view` leaves out included.
/// A path names a node whatever the case of its letters, and resolves to the tree's spelling.
async fn resolve(
    state: &State,
    repository: &Arc<RepositoryContext>,
    paths: &[LoreString],
    view: &Filter,
) -> Result<Vec<Named>, UnmergeableError> {
    let repository_path = repository.require_path()?;
    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path.as_str();
        let invalid = |reason: &str| InvalidArguments {
            reason: format!("`{path}` {reason}"),
        };
        let relative = RelativePath::new_from_user_path(repository_path, path).map_err(|err| {
            UnmergeableError::InvalidArguments(
                invalid("is not a path in the repository")
                    .chain_err_from(err, "resolving the path"),
            )
        })?;
        let stop = state
            .find_to_link::<true>(repository, ROOT_NODE, relative.as_str(), true)
            .await
            .forward_any::<UnmergeableError>("finding the path's node")?;
        let node_id = match OutsideLinks::of(&stop) {
            OutsideLinks::Node(node) => node,
            OutsideLinks::Missing => return Err(invalid("is not in the staged revision").into()),
            OutsideLinks::Link => {
                return Err(invalid(
                    "names a link, or a path inside one, which belongs to another repository",
                )
                .into());
            }
        };
        let node = state
            .node(repository.clone(), node_id)
            .await
            .forward_any::<UnmergeableError>("reading the path's node")?;
        if node.is_deleted() {
            return Err(invalid("is deleted").into());
        }
        if !holds(state, repository, node_id, &node)
            .await
            .forward_any::<UnmergeableError>("reading the path's node")?
        {
            return Err(invalid("is not in the staged revision").into());
        }
        let Some(spelled) = state
            .node_path_below(repository.clone(), node_id, ROOT_NODE)
            .await
            .forward_any::<UnmergeableError>("reading the path's names")?
        else {
            return Err(invalid("is not in the staged revision").into());
        };
        if view.excludes_tree(&spelled, node.is_directory_or_link(), FilterMode::View) {
            return Err(invalid("is outside the view, which only a forced call reaches").into());
        }
        resolved.push(Named {
            node_id,
            is_file: node.is_file(),
            path: spelled,
        });
    }
    Ok(resolved)
}

/// The files one path names after another, each with its path: the file itself, or each file
/// below a directory that [`Self::view`] keeps, walked with a worklist of the directories still
/// to read, each directory's children read with their records and names in one pass.
struct Files<'a> {
    /// The view the walk follows, passing by a file it leaves out and a directory below which
    /// nothing can be in it, as realize decides what it writes. An empty filter keeps every file.
    view: &'a Filter,
    /// The path of the file last answered, relative to the repository root.
    path: RelativePathBuf,
    /// The file a path names, until it is answered.
    file: Option<NodeID>,
    /// The directories still to read, each with its path and the view's states there.
    directories: Vec<(NodeID, String, FilterStates)>,
    /// The walk of the children of the directory being read.
    children: Option<StateNodeChildrenWithNameIterator>,
    /// The path of the directory whose children `children` walks.
    parent: String,
    /// The view's states at [`Self::parent`].
    parent_states: FilterStates,
}

impl<'a> Files<'a> {
    /// A walk following `view`, started on no path.
    fn new(view: &'a Filter) -> Self {
        Self {
            view,
            path: RelativePathBuf::new(),
            file: None,
            directories: Vec::new(),
            children: None,
            parent: String::new(),
            parent_states: FilterStates::ROOT,
        }
    }

    /// Starts on the path `named` resolves.
    fn start(&mut self, named: Named) {
        self.path.clear();
        self.path.push(named.path.as_str());
        if named.is_file {
            self.file = Some(named.node_id);
        } else {
            let states = self.view.exclusion_states(&named.path);
            self.directories
                .push((named.node_id, named.path.as_str().to_owned(), states));
        }
    }

    /// The next file, its path in [`Self::path`], or `None` once the path is done. Each record is
    /// read as its file is answered, so it holds what an earlier path staged.
    async fn next(
        &mut self,
        state: &Arc<State>,
        repository: &Arc<RepositoryContext>,
    ) -> Result<Option<(NodeID, Node)>, UnmergeableError> {
        if let Some(file) = self.file.take() {
            let node = state
                .node(repository.clone(), file)
                .await
                .forward_any::<UnmergeableError>("reading the path's node")?;
            return Ok(Some((file, node)));
        }
        loop {
            let Some(children) = &mut self.children else {
                let Some((directory, path, states)) = self.directories.pop() else {
                    return Ok(None);
                };
                self.children = Some(
                    StateNodeChildrenWithNameIterator::new(
                        state.clone(),
                        repository.clone(),
                        directory,
                    )
                    .await
                    .forward_any::<UnmergeableError>("listing a directory")?,
                );
                self.parent = path;
                self.parent_states = states;
                continue;
            };
            let Some((child, node, name)) = children
                .next()
                .await
                .forward_any::<UnmergeableError>("reading a directory's children")?
            else {
                self.children = None;
                continue;
            };
            self.path.clear();
            self.path.push(&self.parent);
            self.path.push(&*name);
            drop(name);
            if node.is_link() {
                continue;
            }
            let (states, passed_by) = self.view.child_excludes_tree(
                self.parent_states,
                &self.path,
                node.is_directory_or_link(),
                FilterMode::View,
            );
            if passed_by
                || !holds(state, repository, child, &node)
                    .await
                    .forward_any::<UnmergeableError>("reading a node")?
            {
                continue;
            }
            if node.is_file() {
                return Ok(Some((child, node)));
            }
            self.directories
                .push((child, self.path.as_str().to_owned(), states));
        }
    }

    /// The path of the file [`Self::next`] answered last.
    fn path(&self) -> &str {
        self.path.as_str()
    }

    /// The name of the file [`Self::next`] answered last.
    fn name(&self) -> &str {
        self.path.name()
    }
}

/// Whether the staged revision holds the node `node_id`, whose record is `node`: it is live, carries
/// no deletion, staged or only marked dirty, and, as a file, the tree tracks it
/// ([`State::tracks`]). Only a file marked dirty as added or copied and not staged can be
/// untracked, so only such a file asks the revision the tree is built on. A directory is held
/// whether tracked or not: a move marks a directory it creates as added, and the tracked files
/// moved into it are held.
async fn holds(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node_id: NodeID,
    node: &Node,
) -> Result<bool, StateError> {
    if node.is_discarded() || node.is_deleted() {
        return Ok(false);
    }
    if !node.is_file() || node.is_staged() || !(node.is_dirty_add() || node.is_dirty_copy()) {
        return Ok(true);
    }
    state
        .tracks(repository, node_id, NodeFlags::from_bits_retain(node.flags))
        .await
}
