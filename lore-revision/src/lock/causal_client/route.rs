// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Resolving the paths a lock command names to the entries of the causal lock service, each in the
//! repository that owns its file.
use std::sync::Arc;

use lore_base::types::Context;
use lore_error_set::prelude::*;

use crate::branch;
use crate::errors::*;
use crate::filter::FilterMode;
use crate::link::resolve_link_chain;
use crate::lock::util::lock_path_filtered;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_trace;
use crate::metadata::branch::remote_metadata_hash;
use crate::node::Node;
use crate::node::NodeID;
use crate::repository::RepositoryContext;
use crate::runtime::check_cancelled;
use crate::scope::ScopeId;
use crate::state::NodeMapping;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;

/// What resolving the paths of a lock command can fail with.
#[error_set]
pub enum RouteError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    AddressNotFound,
    PayloadNotFound,
    InvalidPath,
    InvalidNodeHierarchy,
    NodeNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    RevisionNotFound,
    BranchNotFound,
}

/// A file a lock command names, as the causal lock service addresses it in the repository that
/// owns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockEntry {
    /// The file's id, which orders the entries of an acquisition.
    pub file_id: Context,
    /// The file's node in the revision the entry was resolved against.
    pub node_id: NodeID,
    /// The path the command named the file by.
    pub path: String,
}

/// The files a lock command names that one repository owns, and what a request about them to
/// that repository carries.
pub struct OwningRepository {
    /// The repository.
    pub repository: Arc<RepositoryContext>,
    /// The revision of the repository every entry's node was resolved against.
    pub revision: Hash,
    /// The branch of the repository that holds the locks: the command's branch, or the branch a
    /// link crossed on the way resolves to.
    pub branch: BranchId,
    /// The scope of `branch` in the repository; zero where [`route_files`] routed the files, which
    /// reads none.
    pub scope: ScopeId,
    /// The entries, in ascending order of their file ids compared as bytes, each file once.
    pub entries: Vec<LockEntry>,
}

/// Why a path a lock command names has no entry, which the client answers as `NOT_IN_BRANCH`
/// itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoEntry {
    /// The path is behind the link mounted at `mount`, pinned to `pin`, which doesn't follow its
    /// parent's branches, so its repository has no branch that holds the lock.
    Unfollowed { mount: String, pin: Hash },
    /// The instance's committed revision doesn't hold the path.
    NotInRevision,
}

/// The paths of a lock command, routed to the repositories that own their files.
#[derive(Default)]
pub struct Routes {
    /// One for each repository that owns a file the paths name, in the order the paths first
    /// reach them.
    pub repositories: Vec<OwningRepository>,
    /// The paths that have no entry, and why.
    pub no_entry: Vec<(String, NoEntry)>,
}

impl Routes {
    /// Whether the paths name any file, for a command that needs each path to have an entry: not
    /// where a filter left every path out. Fails for the first path with none.
    pub fn names_any_file(&self) -> Result<bool, FileNotFound> {
        match self.no_entry.first() {
            Some((path, _)) => Err(FileNotFound {
                resource: path.clone(),
            }),
            None => Ok(!self.repositories.is_empty()),
        }
    }
}

/// Where the working tree shows a repository, and what an entry below it is resolved against.
struct Mount {
    /// The mount path, empty for the repository the command runs in.
    path: RelativePath,
    /// How many names `path` has.
    names: usize,
    repository: Arc<RepositoryContext>,
    state: Arc<State>,
    current: Arc<State>,
    /// The node of `state` the working tree shows at `path`: the root for the repository the
    /// command runs in, and the node its link exposes for a linked repository.
    node: NodeID,
    branch: BranchId,
    /// The first link crossed on the way to the mount that doesn't follow its parent's branches,
    /// as its mount path and pin.
    unfollowed: Option<(String, Hash)>,
    /// The repositories the mount is reached through, the command's first and its own last: a
    /// walk resumed from the mount counts their links toward the link depth and the cycle check,
    /// as the walk that reached it did.
    ancestors: Vec<RepositoryId>,
}

/// Routes `paths` as [`route_files`] does, and reads the scope of each repository's branch.
///
/// Beside what [`route_files`] costs, each repository costs one read of the branch's metadata for
/// its scope, at most [`SCOPE_LOOKUPS`] at once, in the repositories' order ([`in_order_bounded`]),
/// and one repository's read in place. Where the local store holds no metadata for the branch, as
/// for a branch the instance never synchronized, the scope is the one the remote's metadata records
/// ([`routed_scope`]): that miss costs one `BranchMetadataGet`, one read of the metadata blob and
/// one local write; a branch the remote doesn't hold either fails as `BranchNotFound`, and a
/// failure to reach the remote or to read from it fails with that failure's error.
pub async fn route(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    branch: BranchId,
    paths: &[RelativePath],
    filters: FilterMode,
) -> Result<Routes, RouteError> {
    let mut routes = route_files(repository, tree, branch, paths, filters).await?;
    match &mut routes.repositories[..] {
        [owning] => {
            owning.scope = Box::pin(routed_scope(owning.repository.clone(), owning.branch))
                .await
                .forward_any::<RouteError>(
                    "reading the scope of the branch that holds the locks",
                )?;
        }
        repositories => {
            let mut scopes = Vec::with_capacity(repositories.len());
            in_order_bounded(
                repositories.len(),
                |at| routed_scope(repositories[at].repository.clone(), repositories[at].branch),
                |_, scope| scopes.push(scope),
            )
            .await
            .forward_any::<RouteError>("reading the scope of the branch that holds the locks")?;
            for (owning, scope) in repositories.iter_mut().zip(scopes) {
                owning.scope = scope;
            }
        }
    }
    Ok(routes)
}

/// Routes `paths`, which name files of `repository` through `tree`, a committed revision of it on
/// `branch`, to the repositories that own the files, for requests that name no scope: each path's
/// links are followed down to the innermost repository, whose committed revision its node is read
/// in, and the path routed there as [`route_path`] describes. A path one of `filters` leaves out has
/// no route.
///
/// Each link on the way to a repository is resolved for the first path that crosses it, and its
/// mount recorded: a later path starts at the deepest mount recorded that it is below. Each path
/// then costs one walk of its names below that mount and one node read.
///
/// Two mounts of one repository whose revisions or branches differ fail as [`LinkPinsDiverge`]: the
/// entries of one repository are resolved against one revision and name locks of one branch.
pub async fn route_files(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    branch: BranchId,
    paths: &[RelativePath],
    filters: FilterMode,
) -> Result<Routes, RouteError> {
    let mut mounts = vec![Mount {
        path: RelativePath::new(),
        names: 0,
        repository: repository.clone(),
        state: tree.clone(),
        current: tree.clone(),
        node: crate::node::ROOT_NODE,
        branch,
        unfollowed: None,
        ancestors: vec![repository.id],
    }];
    let mut index = MountIndex::new();
    let mut routes = Routes::default();
    for path in paths {
        check_cancelled()?;
        let mount = deepest_mount(&index, path);
        let (owner, node) = resolve_below(&mut mounts, &mut index, mount, path).await?;
        let owner = &mounts[owner];
        match route_path(repository, tree, owner, node, path, filters).await? {
            PathRoute::Entry(entry) => {
                let at = owning_repository(&mut routes, &mounts, owner)?;
                routes.repositories[at].entries.push(entry);
            }
            PathRoute::NoEntry(why) => routes.no_entry.push((path.as_str().to_owned(), why)),
            PathRoute::Excluded => lore_trace!("Path excluded by filter: {}", path.as_str()),
        }
    }
    for owning in &mut routes.repositories {
        in_file_order(&mut owning.entries);
    }
    Ok(routes)
}

/// The most scope lookups [`route`] runs at once: on a cold cache each costs a `BranchMetadataGet`
/// and a write to the local store.
#[lore_macro::test_pub]
const SCOPE_LOOKUPS: usize = 8;

/// Runs `lookup` for each index below `count`, at most [`SCOPE_LOOKUPS`] at once, and hands each
/// result to `done` with its index, in index order. After a failure it starts no more, and once
/// the lookups in flight have finished it returns the first failure. Allocates one task per lookup
/// and the queue that orders them.
#[lore_macro::test_pub]
async fn in_order_bounded<T, E, Fut>(
    count: usize,
    mut lookup: impl FnMut(usize) -> Fut,
    mut done: impl FnMut(usize, T),
) -> Result<(), E>
where
    Fut: Future<Output = Result<T, E>>,
{
    let mut lookups = futures::stream::FuturesOrdered::new();
    let mut next = 0;
    let mut failure = None;
    loop {
        while failure.is_none() && next < count && lookups.len() < SCOPE_LOOKUPS {
            let at = next;
            lookups.push_back(futures::FutureExt::map(lookup(at), move |found| {
                (at, found)
            }));
            next += 1;
        }
        match futures::StreamExt::next(&mut lookups).await {
            Some((at, Ok(found))) => done(at, found),
            Some((_, Err(error))) => {
                failure.get_or_insert(error);
            }
            None => return failure.map_or(Ok(()), Err),
        }
    }
}

/// The scope of `branch` in `repository`, as its metadata in the local store records it, or, where
/// the local store holds no metadata for the branch, as the remote's metadata records it
/// ([`remote_scope`]).
pub(crate) async fn routed_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ScopeId, branch::BranchError> {
    match branch::scope_of(repository.clone(), branch).await? {
        Some(scope) => Ok(scope),
        None => Box::pin(remote_scope(repository, branch)).await,
    }
}

/// The scope the remote's metadata of `branch` records, its hash read with `BranchMetadataGet` and
/// cached in the local store ([`remote_metadata_hash`]). A branch the remote doesn't hold either
/// fails as `BranchNotFound`, and a failure to reach the remote or to read from it fails with that
/// failure's error. Boxed at its caller, a cold path, so that a scope the local store holds awaits
/// no future this large.
async fn remote_scope(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ScopeId, branch::BranchError> {
    let hash = remote_metadata_hash(repository.clone(), branch).await?;
    scope_at(&repository, hash).await?.ok_or_else(|| {
        BranchNotFound {
            branch: branch.to_string(),
        }
        .into()
    })
}

/// The scope the branch metadata at `hash` records, the default scope where it records none, and
/// `None` for a zero hash, a branch with no metadata.
pub(super) async fn scope_at(
    repository: &Arc<RepositoryContext>,
    hash: Hash,
) -> Result<Option<ScopeId>, branch::BranchError> {
    if hash.is_zero() {
        return Ok(None);
    }
    let metadata = branch::load_metadata(repository.clone(), hash).await?;
    branch::scope(&metadata, repository.id).map(Some)
}

/// Puts `entries` in ascending order of file id compared as bytes, the order an acquisition sends
/// its entries in, each file once: a file named twice, through two mounts or by two spellings,
/// keeps its first path.
#[lore_macro::test_pub]
pub(super) fn in_file_order(entries: &mut Vec<LockEntry>) {
    entries.sort_by_key(|entry| <[u8; 16]>::from(entry.file_id));
    entries.dedup_by_key(|entry| entry.file_id);
}

/// What routing one path of a lock command gives.
enum PathRoute {
    /// The path's file, in the repository its mount shows.
    Entry(LockEntry),
    /// The path has no entry, for the reason given.
    NoEntry(NoEntry),
    /// A filter leaves the path out.
    Excluded,
}

/// Routes `path`, whose links resolve to `owner` and, where its names resolve, `node` there.
///
/// Where `filters` names any, the path's node is read first and the path checked against them, which
/// needs the read. A path behind a link that doesn't follow its parent's branches is then a
/// [`NoEntry::Unfollowed`], as the link alone decides it, and with no filter it costs no read.
/// Otherwise the node is read where the check didn't read it: a node the revision doesn't have is
/// a [`NoEntry::NotInRevision`], any other read failure fails the routing, and a node other than a
/// file fails as [`InvalidPath`].
async fn route_path(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    owner: &Mount,
    node: Option<NodeID>,
    path: &RelativePath,
    filters: FilterMode,
) -> Result<PathRoute, RouteError> {
    let filtered = if filters.is_empty() {
        None
    } else {
        let found = read_node(owner, node).await;
        let Some(found) = lock_path_filtered(repository, tree, path, found, filters)
            .await
            .forward_any::<RouteError>("checking a lock path against the filter")?
        else {
            return Ok(PathRoute::Excluded);
        };
        Some(found)
    };
    if let Some((mount, pin)) = &owner.unfollowed {
        return Ok(PathRoute::NoEntry(NoEntry::Unfollowed {
            mount: mount.clone(),
            pin: *pin,
        }));
    }
    let found = match filtered {
        Some(found) => found,
        None => read_node(owner, node).await,
    };
    let (found, node) = match (found, node) {
        (Ok(found), Some(node)) => (found, node),
        (Err(err), _) if !err.is_node_not_found() => {
            return Err::<PathRoute, _>(err)
                .forward_any::<RouteError>("reading a lock path's node");
        }
        _ => return Ok(PathRoute::NoEntry(NoEntry::NotInRevision)),
    };
    if !found.is_file() {
        return Err(InvalidPath {
            path: path.as_str().to_owned(),
        }
        .into());
    }
    Ok(PathRoute::Entry(LockEntry {
        file_id: found.address.context,
        node_id: node,
        path: path.as_str().to_owned(),
    }))
}

/// Reads `node` in the committed revision of `owner`, failing as [`NodeNotFound`] where the path's
/// names didn't resolve to one.
async fn read_node(owner: &Mount, node: Option<NodeID>) -> Result<Node, StateError> {
    match node {
        Some(node) => owner.state.node(owner.repository.clone(), node).await,
        None => Err(StateError::from(NodeNotFound)),
    }
}

/// The mounts a routing recorded below the root, each by its path's lowercase form, to its index
/// in the routing's mounts.
type MountIndex = std::collections::HashMap<Box<str>, usize>;

/// The index of the deepest mount of `index` that `path` is below, the root, 0, where it is below
/// none. Looks each proper ancestor of `path` up in `index`, the deepest first, by a slice of the
/// path's lowercase form: one hash and lookup per ancestor up to the first found, with no
/// allocation, whatever the number of mounts. A path naming a mount itself is below that mount's
/// parent.
fn deepest_mount(index: &MountIndex, path: &RelativePath) -> usize {
    let lower = path.as_lowercase_str();
    lower
        .rmatch_indices('/')
        .find_map(|(at, _)| index.get(&lower[..at]).copied())
        .unwrap_or(0)
}

/// Resolves `path` below `mounts[mount]` through the links it crosses, recording in `mounts` the
/// mount of each link crossed, and in `index` its path, and answers the index of the mount of the
/// repository that owns it and its node there, `None` where a name of the path doesn't resolve.
/// Allocates the lowercase path of each mount it records.
async fn resolve_below(
    mounts: &mut Vec<Mount>,
    index: &mut MountIndex,
    mount: usize,
    path: &RelativePath,
) -> Result<(usize, Option<NodeID>), RouteError> {
    let base = &mounts[mount];
    let mut remainder = path.clone();
    remainder.pop_root_repeat(base.names);
    let chain = resolve_link_chain(
        NodeMapping {
            repository: base.repository.clone(),
            state: base.state.clone(),
            path: base.path.clone(),
            node: base.node,
        },
        base.current.clone(),
        remainder,
        base.branch,
        &base.ancestors,
    )
    .await
    .forward_any::<RouteError>("resolving the links on a lock path")?;
    if chain.levels.is_empty() {
        return Ok((mount, chain.node));
    }
    let mut unfollowed = base.unfollowed.clone();
    let mut ancestors = base.ancestors.clone();
    let children = chain.holders().skip(1);
    for (level, (repository, state)) in chain.levels.iter().zip(children) {
        if unfollowed.is_none() && !level.auto_follows {
            unfollowed = Some((level.mount.as_str().to_owned(), level.old_signature));
        }
        ancestors.push(repository.id);
        index
            .entry(level.mount.as_lowercase_str().into())
            .or_insert(mounts.len());
        mounts.push(Mount {
            path: level.mount.clone(),
            names: level.mount.as_str().split('/').count(),
            repository: repository.clone(),
            state: state.clone(),
            current: level.current_child.clone(),
            node: level.child_node,
            branch: level.branch,
            unfollowed: unfollowed.clone(),
            ancestors: ancestors.clone(),
        });
    }
    Ok((mounts.len() - 1, chain.node))
}

/// The index in `routes.repositories` of the repository `owner`, one of `mounts`, shows, added where
/// no path reached it before. The scan compares the 16-byte repository ID of each repository
/// routed so far and allocates nothing: for the few repositories a command reaches, that costs
/// less per file than hashing the ID into a map would.
fn owning_repository(
    routes: &mut Routes,
    mounts: &[Mount],
    owner: &Mount,
) -> Result<usize, RouteError> {
    let revision = owner.state.revision();
    if let Some(at) = routes
        .repositories
        .iter()
        .position(|owning| owning.repository.id == owner.repository.id)
    {
        let owning = &routes.repositories[at];
        if owning.revision != revision || owning.branch != owner.branch {
            return Err(diverging(mounts, owning, owner).into());
        }
        return Ok(at);
    }
    routes.repositories.push(OwningRepository {
        repository: owner.repository.clone(),
        revision,
        branch: owner.branch,
        scope: ScopeId::default(),
        entries: Vec::new(),
    });
    Ok(routes.repositories.len() - 1)
}

/// The error of `owner`, a mount of the repository of `owning` at another revision or branch: it
/// names the first of `mounts` that shows `owning`'s revision and branch, and `owner`.
fn diverging(mounts: &[Mount], owning: &OwningRepository, owner: &Mount) -> LinkPinsDiverge {
    let first = mounts.iter().find(|mount| {
        mount.repository.id == owning.repository.id
            && mount.state.revision() == owning.revision
            && mount.branch == owning.branch
    });
    LinkPinsDiverge {
        repository: owner.repository.id.to_string(),
        mounts: match first {
            Some(first) => format!("{}, {}", first.path.as_str(), owner.path.as_str()),
            None => owner.path.as_str().to_owned(),
        },
    }
}
