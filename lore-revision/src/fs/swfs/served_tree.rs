//! What an SWFS mount serves at each path of the working tree (ADR-00036): the parent's current
//! revision, and below each link and layer mount path the repository mounted there. The mount's
//! callbacks, an operation's reads and the thaw's descriptions all resolve paths through it, so
//! they cannot disagree about what a path is.
use std::sync::Arc;

use lore_error_set::ForwardStrict;
use lore_storage::hash;

use crate::fs::filesystem_provider::FileInfo;
use crate::fs::linked::EnteredNode;
use crate::fs::linked::LinkedStates;
use crate::fs::linked::open_link;
use crate::fs::swfs::paths::rest_below;
use crate::fs::swfs::paths::rest_below_exactly;
use crate::layer::Layer;
use crate::lore_warn;
use crate::node::Node;
use crate::node::NodeID;
use crate::node::ROOT_NODE;
use crate::node::SiblingCycleGuard;
use crate::repository::MountKind;
use crate::repository::RepositoryContext;
use crate::repository::is_reserved_node_name;
use crate::state::FoundNode;
use crate::state::State;
use crate::state::StateError;
use crate::state::file_modified_time;
use crate::util::path::RelativePath;

/// A link or layer the mount serves: the subtree of `state`, of `repository`, from `source` down,
/// at `path` in the working tree.
#[derive(Clone)]
pub struct ServedMount {
    pub path: RelativePath,
    pub repository: Arc<RepositoryContext>,
    pub state: Arc<State>,
    pub source: NodeID,
}

impl ServedMount {
    /// Whether `other` serves what this does: the same repository's revision, from the same node.
    pub fn serves_as(&self, other: &ServedMount) -> bool {
        self.repository.id == other.repository.id
            && self.state.revision() == other.state.revision()
            && self.source == other.source
    }

    /// What is served at the mount path itself: the directory the link or layer mounts.
    async fn root(&self) -> Result<Served, StateError> {
        let node = self
            .state
            .node(self.repository.clone(), self.source)
            .await?;
        Ok(Served::Node {
            repository: self.repository.clone(),
            state: self.state.clone(),
            node_id: self.source,
            node,
            mount: Some(self.path.clone()),
        })
    }
}

/// What the mount serves at a path.
#[derive(Clone)]
pub enum Served {
    /// The node `node_id` of `state`, of `repository`. A link is entered, so what is served at a
    /// link's path is the directory it mounts. `mount` is the path of the link or layer the node
    /// lies under, `None` for the parent's own tree.
    Node {
        repository: Arc<RepositoryContext>,
        state: Arc<State>,
        node_id: NodeID,
        node: Node,
        mount: Option<RelativePath>,
    },
    /// A directory no state holds, which leads to a link or layer mount path, such as the new
    /// directory a staged link was added under.
    Leading,
}

impl Served {
    pub fn is_directory(&self) -> bool {
        match self {
            Served::Node { node, .. } => node.is_directory(),
            Served::Leading => true,
        }
    }

    /// What is served at `path`, as SWFS and a listing are told of it: a file with the time its
    /// repository recorded for it, or a directory.
    pub async fn file_info(&self, path: &RelativePath) -> FileInfo {
        match self {
            Served::Node {
                repository, node, ..
            } if !node.is_directory() => FileInfo::from_node_and_mtime(
                node,
                file_modified_time(repository.clone(), path).await,
            ),
            _ => FileInfo::Directory,
        }
    }
}

/// A child of a served directory, by the name it is listed under.
pub struct ServedChild {
    pub name: String,
    pub served: Served,
}

/// Maps each path of the working tree to what serves it.
pub struct ServedTree {
    repository: Arc<RepositoryContext>,
    current: Option<Arc<State>>,
    /// The links of the parent and its layers, which are served in place of what the parent's
    /// current revision holds at and below their paths.
    mounts: Vec<ServedMount>,
    /// The states of nested links, by linked repository and pin, entered once.
    entered: LinkedStates,
}

impl std::fmt::Debug for ServedTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServedTree")
            .field(
                "current",
                &self.current.as_ref().map(|state| state.revision()),
            )
            .field(
                "mounts",
                &self
                    .mounts
                    .iter()
                    .map(|mount| mount.path.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ServedTree {
    /// The tree of `repository`, serving `current` with `mounts` in place of what it holds at
    /// their paths.
    pub fn new(
        repository: Arc<RepositoryContext>,
        current: Option<Arc<State>>,
        mounts: Vec<ServedMount>,
    ) -> Self {
        Self {
            repository,
            current,
            mounts,
            entered: LinkedStates::default(),
        }
    }

    /// The tree a working tree on `current` holds: each link at the pin `staged` holds, or
    /// `current` where nothing is staged, as a plain working tree has it after `link add`,
    /// `link update` or a sync; and each of `layers` at its current revision, where `current`
    /// holds nothing at its path. A link or layer whose state cannot be read is left out, and
    /// what lies at its path with it.
    pub async fn load(
        repository: Arc<RepositoryContext>,
        current: Option<Arc<State>>,
        staged: Option<Arc<State>>,
        layers: &[Layer],
    ) -> Result<Self, StateError> {
        let mut mounts = Vec::new();
        if let Some(links_state) = staged.as_ref().or(current.as_ref()) {
            for reference in links_state.link_list(repository.clone()).await? {
                match link_mount(&repository, links_state, reference.local_node()).await {
                    Ok(Some(mount)) => mounts.push(mount),
                    Ok(None) => {}
                    Err(error) => lore_warn!(
                        "SWFS: not serving the link at node {}: {error}",
                        reference.local_node()
                    ),
                }
            }
        }
        for layer in layers {
            match layer_mount(&repository, current.as_ref(), layer).await {
                Ok(Some(mount)) => mounts.push(mount),
                Ok(None) => {}
                Err(error) => lore_warn!(
                    "SWFS: not serving the layer at {}: {error}",
                    layer.target_path
                ),
            }
        }
        Ok(Self::new(repository, current, mounts))
    }

    pub fn repository(&self) -> &Arc<RepositoryContext> {
        &self.repository
    }

    pub fn current(&self) -> Option<&Arc<State>> {
        self.current.as_ref()
    }

    pub fn mounts(&self) -> &[ServedMount] {
        &self.mounts
    }

    /// The mount at exactly `path`, in any spelling.
    pub fn mount_at(&self, path: &RelativePath) -> Option<&ServedMount> {
        self.mounts
            .iter()
            .find(|mount| mount.path.as_str().eq_ignore_ascii_case(path.as_str()))
    }

    /// Whether `path` lies at or below a mount path.
    pub fn is_mounted(&self, path: &RelativePath) -> bool {
        self.mount_of(path).is_some()
    }

    /// The innermost mount `path` lies at or below, with the rest of the path below it.
    fn mount_of(&self, path: &RelativePath) -> Option<(&ServedMount, RelativePath)> {
        self.mounts
            .iter()
            .filter_map(|mount| Some((mount, rest_below(path.as_str(), mount.path.as_str())?)))
            .max_by_key(|(mount, _)| mount.path.as_str().len())
            .map(|(mount, rest)| {
                (
                    mount,
                    RelativePath::new_from_initial_path(rest).unwrap_or_default(),
                )
            })
    }

    /// Whether the tree serves any link or layer.
    pub fn has_mounts(&self) -> bool {
        !self.mounts.is_empty()
    }

    /// What the mount serves at `path`, or `None` where it serves nothing.
    pub async fn resolve(&self, path: &RelativePath) -> Result<Option<Served>, StateError> {
        if let Some((mount, rest)) = self.mount_of(path) {
            let node = mount
                .state
                .node(mount.repository.clone(), mount.source)
                .await?;
            return self
                .walk(
                    mount.repository.clone(),
                    mount.state.clone(),
                    mount.source,
                    node,
                    &rest,
                    Some(mount.path.clone()),
                )
                .await;
        }
        let Some(current) = &self.current else {
            return Ok(if path.is_empty() {
                Some(Served::Leading)
            } else {
                self.leading(path.as_str(), None)
            });
        };
        let root = current.node(self.repository.clone(), ROOT_NODE).await?;
        match self
            .walk(
                self.repository.clone(),
                current.clone(),
                ROOT_NODE,
                root,
                path,
                None,
            )
            .await?
        {
            Some(served) => Ok(Some(served)),
            None => Ok(self.leading(path.as_str(), None)),
        }
    }

    /// What the mount serves at `path`, the child `name` of the directory at `parent`, given what
    /// it serves there: what [`Self::resolve`] of `path` answers, without walking down to the
    /// parent again. `path` holds no empty name.
    ///
    /// The first child asked of a directory is found as a walk finds it. From the second, the
    /// directory is listed into `parent.children`, each child with its record, ordered by name
    /// hash, and names are looked up in the listing: a find walks the directory's chain, and reads
    /// the block of the child it finds, for each name.
    ///
    /// A mount path is resolved from the top, boxed as it comes once for each mount.
    async fn resolve_child(
        &self,
        parent: &mut ServedAbove,
        path: &str,
        name: &str,
    ) -> Result<Option<Served>, StateError> {
        // A mount path is served from its mount, whatever the parent's tree holds there.
        if self
            .mounts
            .iter()
            .any(|mount| mount.path.as_str().eq_ignore_ascii_case(path))
        {
            let path = RelativePath::new_from_initial_path(path)
                .forward::<StateError>("Parsing a mount path to resolve")?;
            return Box::pin(self.resolve(&path)).await;
        }
        let (repository, state, node_id, node, mount) = match &parent.served {
            // Nothing is served below a path nothing is served at.
            None => return Ok(None),
            // No state holds the directory, so what is below it either leads to a mount or is
            // nothing.
            Some(Served::Leading) => return Ok(self.leading(path, None)),
            Some(Served::Node {
                repository,
                state,
                node_id,
                node,
                mount,
            }) => (repository, state, *node_id, node, mount),
        };
        if is_reserved_node_name(name) || !node.is_directory() {
            return Ok(self.leading(path, mount.as_ref()));
        }
        let name_hash = hash::hash_string(name);
        let found = if parent.asked {
            if parent.children.is_none() {
                let mut listed = state
                    .node_children_with_node(repository.clone(), node_id)
                    .await?;
                // Stable, so the children of one name hash stay in sibling order and the
                // first of them is the one `State::find_subnode` finds.
                listed.sort_by_key(|(_, child)| child.name_hash);
                parent.children = Some(listed);
            }
            let listed = parent.children.as_deref().unwrap_or_default();
            let first = listed.partition_point(|(_, child)| child.name_hash < name_hash);
            listed
                .get(first)
                .filter(|(_, child)| child.name_hash == name_hash)
                .copied()
        } else {
            parent.asked = true;
            match state
                .find_subnode(repository.clone(), node_id, name_hash)
                .await
            {
                Ok(child_id) => Some((child_id, state.node(repository.clone(), child_id).await?)),
                Err(error) if error.is_node_not_found() => None,
                Err(error) => return Err(error),
            }
        };
        let Some((child_id, child)) = found else {
            return Ok(self.leading(path, mount.as_ref()));
        };
        if child.is_staged_delete() || (child.is_link() && mount.is_none()) {
            return Ok(self.leading(path, mount.as_ref()));
        }
        let Some(EnteredNode {
            repository,
            state,
            node_id,
            node,
            ..
        }) = self
            .entered
            .enter(repository.clone(), state.clone(), child_id, child)
            .await?
        else {
            return Ok(self.leading(path, mount.as_ref()));
        };
        Ok(Some(Served::Node {
            repository,
            state,
            node_id,
            node,
            mount: mount.clone(),
        }))
    }

    /// What is served at `path` where no state holds a node there: a directory leading to a mount
    /// path in the parent's own tree, and nothing below `mount`, the link or layer the path lies
    /// under.
    fn leading(&self, path: &str, mount: Option<&RelativePath>) -> Option<Served> {
        let leads = mount.is_none()
            && self.mounts.iter().any(|mount| {
                rest_below(mount.path.as_str(), path).is_some_and(|rest| !rest.is_empty())
            });
        leads.then_some(Served::Leading)
    }

    /// The children of the served directory at `path`, or `None` where the mount serves no
    /// directory there. A link is listed as the directory it mounts, and a directory leading to a
    /// link or layer mount path is listed whether or not a state holds it.
    pub async fn children(
        &self,
        path: &RelativePath,
    ) -> Result<Option<Vec<ServedChild>>, StateError> {
        let Some(served) = self.resolve(path).await? else {
            return Ok(None);
        };
        let mut children = Vec::new();
        if let Served::Node {
            repository,
            state,
            node_id,
            node,
            mount,
        } = served
        {
            if !node.is_directory() {
                return Ok(None);
            }
            let mut child_id = node.child();
            let mut cycle = SiblingCycleGuard::new(node_id);
            while let Some(id) = child_id {
                let child = state.node(repository.clone(), id).await?;
                child.walk_step(id, node_id, &mut cycle)?;
                child_id = child.sibling();
                if child.is_staged_delete() {
                    continue;
                }
                let Some(name) = state.node_name_ref_or_skip(repository.clone(), id).await? else {
                    continue;
                };
                let name: String = AsRef::<str>::as_ref(&name).to_owned();
                // The parent's own links are listed from the mounts, which leave out one the
                // staged state removed. A link nested in a mounted tree is entered.
                if child.is_link() && mount.is_none() {
                    continue;
                }
                let Some(EnteredNode {
                    repository,
                    state,
                    node_id: id,
                    node,
                    ..
                }) = self
                    .entered
                    .enter(repository.clone(), state.clone(), id, child)
                    .await?
                else {
                    continue;
                };
                children.push(ServedChild {
                    name,
                    served: Served::Node {
                        repository,
                        state,
                        node_id: id,
                        node,
                        mount: mount.clone(),
                    },
                });
            }
        }
        for mount in &self.mounts {
            let Some(name) = next_component(path, &mount.path) else {
                continue;
            };
            if children
                .iter()
                .any(|child| child.name.eq_ignore_ascii_case(name))
            {
                continue;
            }
            let served = if mount.path.as_str().len() == path.join(name).as_str().len() {
                mount.root().await?
            } else {
                Served::Leading
            };
            children.push(ServedChild {
                name: name.to_owned(),
                served,
            });
        }
        Ok(Some(children))
    }

    /// Walks `path` down from `node_id` in `state`. Within a mount (`mount` set) a link is
    /// entered, at the pin its containing revision holds; in the parent's own tree a link is
    /// served only as a mount, so reaching one serves nothing.
    async fn walk(
        &self,
        mut repository: Arc<RepositoryContext>,
        mut state: Arc<State>,
        mut node_id: NodeID,
        mut node: Node,
        path: &RelativePath,
        mount: Option<RelativePath>,
    ) -> Result<Option<Served>, StateError> {
        for name in path.as_str().split('/').filter(|name| !name.is_empty()) {
            if is_reserved_node_name(name) {
                return Ok(None);
            }
            // In the parent's own tree a link is served only as a mount.
            if node.is_link() && mount.is_none() {
                return Ok(None);
            }
            let Some(entered) = self.entered.enter(repository, state, node_id, node).await? else {
                return Ok(None);
            };
            EnteredNode {
                repository,
                state,
                node_id,
                node,
                ..
            } = entered;
            if !node.is_directory() {
                return Ok(None);
            }
            node_id = match state
                .find_subnode(repository.clone(), node_id, hash::hash_string(name))
                .await
            {
                Ok(id) => id,
                Err(error) if error.is_node_not_found() => return Ok(None),
                Err(error) => return Err(error),
            };
            node = state.node(repository.clone(), node_id).await?;
            // A link or layer served at a staged revision keeps what the stage deletes as a node
            // flagged for it, which a working tree no longer holds.
            if node.is_staged_delete() {
                return Ok(None);
            }
        }
        if node.is_link() && mount.is_none() {
            return Ok(None);
        }
        let Some(entered) = self.entered.enter(repository, state, node_id, node).await? else {
            return Ok(None);
        };
        EnteredNode {
            repository,
            state,
            node_id,
            node,
            ..
        } = entered;
        Ok(Some(Served::Node {
            repository,
            state,
            node_id,
            node,
            mount,
        }))
    }
}

/// Resolves paths of one served tree, each from the deepest directory it shares with the path
/// resolved before it, so paths taken in sorted order cost a walk of the tree rather than a walk
/// from the root each. Answers what [`ServedTree::resolve`] does, in any order.
///
/// Holds a listing of each directory on the way to the last path that more than one child was
/// asked of, 104 bytes a child, until a path outside the directory is resolved.
pub struct ServedCursor<'a> {
    tree: &'a ServedTree,
    /// What is served at the root, once a path was resolved.
    root: Option<ServedAbove>,
    /// The path of the deepest of `above`.
    last: String,
    /// What is served at a path and at each directory leading to it, the deepest last, each
    /// with where its path ends in `last`.
    above: Vec<(usize, ServedAbove)>,
}

/// What is served at a path later paths may lie below, with what is known of its children.
struct ServedAbove {
    served: Option<Served>,
    /// Whether a child was asked for.
    asked: bool,
    /// The children with their records, ordered by name hash, those of one hash in sibling order:
    /// listed when a second child is asked for.
    children: Option<Vec<(NodeID, Node)>>,
}

impl<'a> ServedCursor<'a> {
    /// A cursor on `tree` that has resolved nothing.
    pub fn new(tree: &'a ServedTree) -> Self {
        Self {
            tree,
            root: None,
            last: String::new(),
            above: Vec::new(),
        }
    }

    /// What the tree serves at `path`, or `None` where it serves nothing.
    pub async fn resolve(&mut self, path: &RelativePath) -> Result<Option<Served>, StateError> {
        let Self {
            tree,
            root,
            last,
            above,
        } = self;
        // A walk passes over an empty name, which has no place among the directories kept here.
        let spelling = path.as_str();
        if spelling.starts_with('/') || spelling.ends_with('/') || spelling.contains("//") {
            return tree.resolve(path).await;
        }
        let path = spelling;
        let root = match root {
            Some(root) => root,
            None => root.insert(ServedAbove {
                served: tree.resolve(&RelativePath::default()).await?,
                asked: false,
                children: None,
            }),
        };
        while let Some(&(end, _)) = above.last() {
            if rest_below_exactly(path, &last[..end]).is_some() {
                break;
            }
            above.pop();
        }
        let mut end = above.last().map_or(0, |&(end, _)| end);
        last.truncate(end);
        while end < path.len() {
            let from = if end == 0 { 0 } else { end + 1 };
            let name_end = path[from..].find('/').map_or(path.len(), |at| from + at);
            let parent = match above.last_mut() {
                Some((_, parent)) => parent,
                None => &mut *root,
            };
            let served = tree
                .resolve_child(parent, &path[..name_end], &path[from..name_end])
                .await?;
            last.push_str(&path[end..name_end]);
            above.push((
                name_end,
                ServedAbove {
                    served,
                    asked: false,
                    children: None,
                },
            ));
            end = name_end;
        }
        Ok(match above.last() {
            Some((_, at)) => at.served.clone(),
            None => root.served.clone(),
        })
    }
}

/// How a link or layer mount path changed between two served trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountChange {
    /// Only the later tree mounts something there.
    Added,
    /// Both do, from another repository, revision or source node.
    Repinned,
    /// Only the earlier tree mounts something there.
    Removed,
}

/// The link and layer mount paths whose mount differs between `old` and `new`, each spelled as
/// the tree that mounts it spells it, the later one where both do.
pub fn mount_changes(old: &ServedTree, new: &ServedTree) -> Vec<(RelativePath, MountChange)> {
    let mut changes = Vec::new();
    for mount in new.mounts() {
        match old.mount_at(&mount.path) {
            None => changes.push((mount.path.clone(), MountChange::Added)),
            Some(before) if !before.serves_as(mount) => {
                changes.push((mount.path.clone(), MountChange::Repinned));
            }
            Some(_) => {}
        }
    }
    for mount in old.mounts() {
        if new.mount_at(&mount.path).is_none() {
            changes.push((mount.path.clone(), MountChange::Removed));
        }
    }
    changes
}

/// The name of the child of `directory` that leads to `mount_path`, where `mount_path` lies
/// strictly below `directory`.
fn next_component<'a>(directory: &RelativePath, mount_path: &'a RelativePath) -> Option<&'a str> {
    let rest = rest_below(mount_path.as_str(), directory.as_str())?;
    let name = rest.split('/').next()?;
    (!name.is_empty()).then_some(name)
}

/// The link at node `local_node` of `state`, served from its pin.
async fn link_mount(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    local_node: NodeID,
) -> Result<Option<ServedMount>, StateError> {
    let node = state.node(repository.clone(), local_node).await?;
    if !node.is_link() {
        return Ok(None);
    }
    let path = state.node_path(repository.clone(), local_node).await?;
    let path = RelativePath::new_from_initial_path(&path).forward_with::<StateError, _>(|| {
        format!("Parsing the path of the link at node {local_node}")
    })?;
    let link = node.linked_node();
    let (linked, linked_state) = open_link(repository, link.repository, link.revision).await?;
    Ok(Some(ServedMount {
        path,
        repository: linked,
        state: linked_state,
        source: link.node,
    }))
}

/// `layer`, served from its current revision, unless `current` holds its target path: the
/// parent's tree is served there, as a status of the working tree reports it.
pub(crate) async fn layer_mount(
    repository: &Arc<RepositoryContext>,
    current: Option<&Arc<State>>,
    layer: &Layer,
) -> Result<Option<ServedMount>, StateError> {
    let path = RelativePath::new_from_initial_path(&layer.target_path)
        .forward::<StateError>("Parsing a layer's target path")?;
    let source_path = RelativePath::new_from_initial_path(&layer.source_path)
        .forward::<StateError>("Parsing a layer's source path")?;
    if path.is_empty() {
        return Err(StateError::internal("A layer's target path is the root"));
    }
    if let Some(current) = current {
        match current.find_node(repository.clone(), path.as_str()).await {
            Ok(_) => return Ok(None),
            Err(error) if error.is_node_not_found() => {}
            Err(error) => return Err(error),
        }
    }
    let layered = repository.to_mounted_context_on_first_use(layer.repository, MountKind::Layer);
    let layered_state = State::deserialize(layered.clone(), layer.current).await?;
    let source = if source_path.is_empty() {
        ROOT_NODE
    } else {
        layered_state
            .locate_node(layered.clone(), source_path.as_str())
            .await
            .and_then(FoundNode::into_own_node)?
    };
    Ok(Some(ServedMount {
        path,
        repository: layered,
        state: layered_state,
        source,
    }))
}
