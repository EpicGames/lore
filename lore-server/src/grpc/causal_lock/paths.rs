// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The files behind the branches and paths a client names them by: each in the repository that owns
//! it, through the links its path crosses, as the causal lock store keys its lock.

use std::collections::HashMap;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use futures::StreamExt;
use futures::TryFutureExt;
use futures::TryStreamExt;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::link::link_loop;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::node::NodeID;
use lore_revision::node::NodeLink;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_revision::state::LinkReference;
use lore_revision::state::MAX_LIVE_PATH;
use lore_revision::state::State;
use lore_revision::state::Stop;
use tonic::Code;
use tonic::Status;
use tonic::codegen::http::Extensions;

use super::acquire::branch_metadata;
use super::acquire::file_block;
use super::acquire::internal_as_unavailable;
use super::acquire::read_status;
use super::trees::TreePlace;
use crate::authnz::repository_authorizer::Action;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::check_request_cancelled;
use crate::grpc::handlers::branch_push::PushAccess;
use crate::grpc::handlers::branch_push::check_push_access;
use crate::grpc::handlers::branch_push::ensure_name_maps_to_branch;

/// The bytes of a path a refusal names, so that its message fits a response's headers.
const MAX_SHOWN_PATH: usize = 1_024;

/// Why a path gives no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoFile {
    /// The repository doesn't have the branch: the one named with the path, or the one the
    /// innermost link on the path resolves to in the repository it links.
    BranchMissing,
    /// That branch is archived.
    BranchArchived,
    /// The branch's latest revision has nothing at the path, or doesn't have the file a link on the
    /// path shows there, or has it at a path with a name no read answers or longer than a call takes
    /// ([`MAX_LIVE_PATH`]), or the path named is longer in one tree than a call follows it.
    NotInBranch,
    /// The path is a directory or a link.
    NotAFile,
    /// A link on the path doesn't follow its parent's branches, or its repository's list of links
    /// doesn't record it, so that its repository has no branch to hold a lock.
    PinnedLink,
    /// The links on the path loop, or nest deeper than a walk follows them
    /// ([`LinkLoop`](lore_revision::link::LinkLoop)).
    LinkLoop,
}

/// A file a path leads to, in the repository that owns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedFile {
    /// The file's id.
    pub file: Context,
    /// The file's node at the owning branch's latest revision.
    pub node: NodeID,
    /// The file's path there, from the root of the owning repository, as its tree spells it.
    pub path: String,
}

/// A branch that owns files the paths of a call lead to.
pub struct OwningBranch {
    /// The repository, through the view its trees are read by.
    pub repository: Arc<RepositoryContext>,
    pub branch: BranchId,
    pub metadata: Metadata,
    pub scope: ScopeId,
    /// The branch's latest revision, which each file's node and path are of. Other calls share it.
    pub latest: Arc<State>,
    /// The files, in ascending order of file id, each once however many paths lead to it.
    pub files: Vec<OwnedFile>,
}

/// Where the file of a path is in [`ResolvedPaths::branches`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilePlace {
    /// The index of its branch.
    pub branch: usize,
    /// Its index among the branch's files.
    pub file: usize,
}

/// What a path of a call leads to.
#[derive(Debug)]
pub struct ResolvedPath<'p> {
    /// The path, as the call names it.
    pub path: &'p str,
    /// The file, or why there is none.
    pub file: Result<FilePlace, NoFile>,
    /// The index of the path's way in [`ResolvedPaths::ways`].
    way: usize,
}

/// What the paths of a call lead to, whether or not the caller may read the linked repositories
/// they lead into: [`Self::covered`] says for which paths the caller may learn of it.
pub struct ResolvedPaths<'p> {
    /// Each path's, in the order the call names them.
    pub paths: Vec<ResolvedPath<'p>>,
    /// The branches that own the files, in ascending order of repository and branch.
    pub branches: Vec<OwningBranch>,
    /// The repositories the paths lead through, a list for each way some of them take: that of the
    /// call, then that of each link below which they go on.
    ways: Vec<Vec<RepositoryId>>,
}

impl ResolvedPaths<'_> {
    /// Whether the caller behind `extensions` may read each linked repository a path leads into,
    /// for each path: all of them, as a link in one the caller can't read is itself not for the
    /// caller to know of. A path that leads into none is covered. Asks `authorizer` once for each
    /// linked repository, at most [`IN_FLIGHT`] at once, and nothing where no path crosses a link.
    pub async fn covered(
        &self,
        authorizer: &Arc<dyn RepositoryAuthorizer>,
        extensions: &Extensions,
    ) -> Result<Vec<bool>, Status> {
        let mut linked: Vec<RepositoryId> = self
            .ways
            .iter()
            .flat_map(|way| &way[1..])
            .copied()
            .collect();
        linked.sort_unstable();
        linked.dedup();
        let readable = linked
            .iter()
            .map(|&repository| authorizer.permits(extensions, repository, Action::Read));
        let readable = read_all(readable.collect()).await?;
        let covered = |repository| {
            linked
                .binary_search(repository)
                .is_ok_and(|at| readable[at])
        };
        Ok(self
            .paths
            .iter()
            .map(|path| self.ways[path.way][1..].iter().all(covered))
            .collect())
    }

    /// Refuses a lock on the paths for the caller behind `extensions` where one leads into a linked
    /// repository the caller can't read, with one answer whatever is there ([`Self::covered`]):
    /// `FAILED_PRECONDITION`, as a client that sends the access token of each repository to it can
    /// take the lock.
    async fn refuse_uncovered(
        &self,
        authorizer: &Arc<dyn RepositoryAuthorizer>,
        extensions: &Extensions,
    ) -> Result<(), Status> {
        let covered = self.covered(authorizer, extensions).await?;
        match self.paths.iter().zip(covered).find(|(_, covered)| !covered) {
            Some((path, _)) => {
                let shown = &path.path[..path.path.floor_char_boundary(MAX_SHOWN_PATH)];
                let cut = if shown.len() < path.path.len() {
                    "..."
                } else {
                    ""
                };
                Err(Status::failed_precondition(format!(
                    "{shown}{cut} is in a linked repository, where this version of Lore can't lock \
                     files. Update Lore to lock it"
                )))
            }
            None => Ok(()),
        }
    }

    /// Whether the caller behind `extensions` may lock the files: refused as
    /// [`Self::refuse_uncovered`] says, and otherwise with `PERMISSION_DENIED` where the caller
    /// lacks the access a push to a branch that owns some of them takes. Asks `authorizer` twice for
    /// each owning repository, for at most [`IN_FLIGHT`] of them at once.
    pub async fn check_lock(
        &self,
        authorizer: &Arc<dyn RepositoryAuthorizer>,
        extensions: &Extensions,
    ) -> Result<(), Status> {
        self.refuse_uncovered(authorizer, extensions).await?;
        let access = self
            .by_repository()
            .map(|branches| PushAccess::of(authorizer, extensions, branches[0].repository.id));
        let access = read_all(access.collect()).await?;
        for (branches, access) in self.by_repository().zip(access) {
            for branch in branches {
                check_push_access(&branch.metadata, access)?;
            }
        }
        Ok(())
    }

    /// Whether the caller behind `extensions` may lock the files for another user: refused as
    /// [`Self::refuse_uncovered`] says, and otherwise with `PERMISSION_DENIED` where the caller lacks
    /// [`Action::Migrate`] in a repository that owns some of them. Asks `authorizer` once for each
    /// owning repository, for at most [`IN_FLIGHT`] of them at once.
    pub async fn check_admin_lock(
        &self,
        authorizer: &Arc<dyn RepositoryAuthorizer>,
        extensions: &Extensions,
    ) -> Result<(), Status> {
        self.refuse_uncovered(authorizer, extensions).await?;
        let permitted = self.by_repository().map(|branches| {
            authorizer.permits(extensions, branches[0].repository.id, Action::Migrate)
        });
        if read_all(permitted.collect()).await?.contains(&false) {
            return Err(Status::permission_denied("Permission denied"));
        }
        Ok(())
    }

    /// The owning branches of each repository, one slice for each.
    fn by_repository(&self) -> impl Iterator<Item = &[OwningBranch]> {
        self.branches
            .chunk_by(|a, b| a.repository.id == b.repository.id)
    }
}

/// The files `paths` name, each by its branch in `repository` and its path at the branch's latest
/// revision, with the trees read through `place`.
///
/// Each path is followed through the links it crosses, at the revisions they pin, to the repository
/// that owns its file, and the file is looked up at the latest revision of the branch the innermost
/// link resolves to there: by its node where the node still holds it, and by its path otherwise. A
/// name matches whatever its case, and a path no tree can hold, such as one with an empty name, is
/// [`NoFile::NotInBranch`]. Every path is followed to its end, also where the caller can't read a
/// repository on the way ([`ResolvedPaths::covered`]), except one that goes on past about
/// [`MAX_LIVE_PATH`] bytes in one tree.
///
/// A read that fails is never why a path gives no file: it fails the call, as [`read_status`] maps
/// it, and so does a revision or a block the store doesn't hold. A cancelled request fails with
/// `CANCELLED` before it reads its next branch, link or path, or part of a long path.
///
/// Each branch, and each link in a tree, is read once, however many paths need it: a branch costs
/// the reads of its metadata, its name's mapping and its latest revision, a tree whose links the
/// paths cross one read of its list of links at each number of links they reach it through, and
/// each of those links the read of the revision it pins. A revision `place` keeps the tree of isn't
/// read. Each path costs one lookup by name for each of its names, one node read, and the names on
/// the way to its file, from blocks the trees keep, and where the innermost link pins another
/// revision than its branch's latest, one node read there. Up to [`IN_FLIGHT`] branches, paths or
/// links are read at once; the links of one path are followed one after another. A call allocates
/// its lists, and per path one read under way in each tree it leads through, one for its file, and
/// what building the file's path takes. The caller bounds `paths`, as a request's limit does: a
/// call holds a future of about 500 bytes for each at once, and of about 2 KB for each branch and
/// link, and compares each path with the branches and the links the others need. A path through a
/// directory of more than 262,144 entries, which a State doesn't index, costs a walk of them, a few
/// milliseconds for 300,000, in every call.
///
/// This walk is apart from [`resolve_link_chain`](lore_revision::link::resolve_link_chain), which
/// follows one path and opens a state for each link the path crosses: following a call's paths one
/// after another would wait for the reads of each in turn. The two share [`link_loop`].
pub async fn resolve_paths<'p>(
    place: &TreePlace<'_>,
    repository: RepositoryId,
    paths: &[(BranchId, &'p str)],
) -> Result<ResolvedPaths<'p>, Status> {
    let mut resolution = Resolution {
        place,
        branches: Vec::new(),
        mounts: Vec::new(),
        ways: vec![vec![repository]],
    };
    let mut ends = resolution.follow(repository, paths).await?;
    resolution.locate(&mut ends).await?;
    Ok(resolution.answer(paths, ends))
}

/// A branch a call reads, or why it gives no file.
struct ReadBranch {
    repository: RepositoryId,
    branch: BranchId,
    read: Result<OwningBranch, NoFile>,
}

/// A tree a call looks paths up in: that of a branch's latest revision, or what a link mounts.
struct Mount {
    repository: Arc<RepositoryContext>,
    /// The branch of the repository the tree is of.
    branch: BranchId,
    state: Arc<State>,
    /// The node of `state` the paths go on from.
    node: NodeID,
    /// The index in [`Resolution::ways`] of the repositories passed through on the way here.
    way: usize,
}

/// A path on its way: what is left of it below a mount, or below a link.
struct Walk<'p> {
    /// The path's index among the call's.
    path: usize,
    /// The index of the mount or the link.
    at: usize,
    rest: &'p str,
}

/// A link that paths of the call go on below.
struct CrossedLink {
    /// The index of the mount whose tree the link is in.
    mount: usize,
    /// The link's node there.
    node: NodeID,
    link: NodeLink,
}

/// What the names of a path lead to within one tree.
enum Reached {
    File(Context, NodeID),
    /// The link at the node, below which the path goes on after its first `usize` bytes.
    Link(NodeID, NodeLink, usize),
    Nothing(NoFile),
}

/// Where the names of a path end.
#[derive(Clone, Copy)]
struct End {
    /// The index in [`Resolution::ways`] of the path's way.
    way: usize,
    file: Result<FoundFile, NoFile>,
}

/// A file in the tree of a mount.
#[derive(Clone, Copy)]
struct FoundFile {
    /// The index of the mount.
    mount: usize,
    file: Context,
    node: NodeID,
}

/// What a call has read on the way of its paths.
struct Resolution<'a> {
    place: &'a TreePlace<'a>,
    /// The branches read, each once.
    branches: Vec<ReadBranch>,
    /// The trees the paths lead through, each once.
    mounts: Vec<Mount>,
    /// The repositories passed through on each way the paths take, as [`ResolvedPaths::ways`].
    ways: Vec<Vec<RepositoryId>>,
}

impl Resolution<'_> {
    /// Follows `paths`, each on its branch of `repository`, to where their names end, in the order
    /// given: all of them through the trees they have reached, then through the links they cross
    /// there, until none crosses another.
    async fn follow(
        &mut self,
        repository: RepositoryId,
        paths: &[(BranchId, &str)],
    ) -> Result<Vec<End>, Status> {
        let context = self.place.trees().repository(repository);
        let named = paths.iter().map(|(branch, _)| (&context, *branch));
        let named = read_branches(self.place, &mut self.branches, named).await?;
        let mut roots = Vec::with_capacity(self.branches.len());
        for read in &self.branches {
            roots.push(read.read.as_ref().map_err(|why| *why).map(|branch| {
                self.mounts.push(Mount {
                    repository: branch.repository.clone(),
                    branch: branch.branch,
                    state: branch.latest.clone(),
                    node: ROOT_NODE,
                    way: 0,
                });
                self.mounts.len() - 1
            }));
        }
        let mut ends = Vec::with_capacity(paths.len());
        let mut walks = Vec::with_capacity(paths.len());
        for (path, ((_, rest), branch)) in paths.iter().zip(named).enumerate() {
            let root = roots[branch];
            ends.push(End {
                way: 0,
                file: Err(root.err().unwrap_or(NoFile::NotInBranch)),
            });
            if let Ok(at) = root {
                walks.push(Walk { path, at, rest });
            }
        }
        while !walks.is_empty() {
            walks = self.follow_through_trees(walks, &mut ends).await?;
        }
        Ok(ends)
    }

    /// Follows each of `walks` through the tree of its mount: records in `ends` where a path ends,
    /// and answers the walks that go on below a link, from the mounts of those links, which it adds.
    async fn follow_through_trees<'p>(
        &mut self,
        walks: Vec<Walk<'p>>,
        ends: &mut [End],
    ) -> Result<Vec<Walk<'p>>, Status> {
        let mut links = Vec::new();
        let mut below = Vec::new();
        for walks in in_rounds(walks) {
            let reads = walks.iter().map(|walk| {
                let mount = &self.mounts[walk.at];
                reach(&mount.repository, &mount.state, mount.node, walk.rest)
            });
            let reached = read_all(reads.collect()).await?;
            for (walk, reached) in walks.into_iter().zip(reached) {
                let (path, mount) = (walk.path, walk.at);
                let file = match reached {
                    Reached::Nothing(why) => Err(why),
                    Reached::File(file, node) => Ok(FoundFile { mount, file, node }),
                    Reached::Link(node, link, length) => {
                        below.push(Walk {
                            path,
                            at: cross_at(&mut links, CrossedLink { mount, node, link }),
                            rest: &walk.rest[length + 1..],
                        });
                        continue;
                    }
                };
                let way = self.mounts[mount].way;
                ends[path] = End { way, file };
            }
        }
        let mounts = self.mount_links(&links).await?;
        below.retain_mut(|walk| {
            let (way, mount) = mounts[walk.at];
            match mount {
                Ok(at) => walk.at = at,
                Err(why) => {
                    ends[walk.path] = End {
                        way,
                        file: Err(why),
                    };
                }
            }
            mount.is_ok()
        });
        Ok(below)
    }

    /// Crosses each of `links`, and answers for each the way through it, which it adds, and the
    /// index of what it mounts, which it adds too, or why no path below it gives a file. Reads the
    /// links of each tree they are in once.
    async fn mount_links(
        &mut self,
        links: &[CrossedLink],
    ) -> Result<Vec<(usize, Result<usize, NoFile>)>, Status> {
        let tree = |crossed: &CrossedLink| {
            let mount = &self.mounts[crossed.mount];
            (mount.repository.id, mount.state.revision())
        };
        let mut by_tree: Vec<_> = links
            .iter()
            .map(|link| (tree(link), link.node, link.mount))
            .collect();
        by_tree.sort_unstable();
        let trees: Vec<_> = by_tree.chunk_by(|a, b| a.0 == b.0).collect();
        let lists = trees.iter().map(|crossed| {
            let nodes = crossed.iter().map(|(_, node, _)| *node).collect();
            link_rows(&self.mounts[crossed[0].2], nodes)
        });
        let lists = read_all(lists.collect()).await?;
        let crossed = links.iter().map(|crossed| {
            let list = &lists[trees.partition_point(|links| links[0].0 < tree(crossed))];
            self.cross(crossed, list)
        });
        let crossed = read_all(crossed.collect()).await?;
        let mut mounts = Vec::with_capacity(links.len());
        for (CrossedLink { mount, link, .. }, crossed) in links.iter().zip(crossed) {
            let passed = &self.ways[self.mounts[*mount].way];
            let way = self.ways.len();
            self.ways
                .push(passed.iter().copied().chain([link.repository]).collect());
            mounts.push((
                way,
                crossed.map(|mount| {
                    self.mounts.push(Mount { way, ..mount });
                    self.mounts.len() - 1
                }),
            ));
        }
        Ok(mounts)
    }

    /// What `crossed`, one of the links `list` of its tree, mounts at the revision it pins, on the
    /// branch it resolves to, or why no path below it gives a file.
    async fn cross(
        &self,
        crossed: &CrossedLink,
        list: &[LinkReference],
    ) -> Result<Result<Mount, NoFile>, Status> {
        let CrossedLink { mount, node, link } = *crossed;
        let from = &self.mounts[mount];
        if link_loop(&self.ways[from.way], link.repository).is_some() {
            return Ok(Err(NoFile::LinkLoop));
        }
        let row = list
            .iter()
            .find(|row| row.registers(link.repository, node))
            .filter(|row| row.auto_follows());
        let Some(row) = row else {
            return Ok(Err(NoFile::PinnedLink));
        };
        let repository = from.repository.to_link_context(link.repository).await;
        let state = self.place.open(&repository, link.revision).await?;
        Ok(Ok(Mount {
            repository,
            branch: row.resolve_branch(from.branch),
            state,
            node: link.node,
            way: from.way,
        }))
    }

    /// Looks each file of `ends` up at the latest revision of the branch that owns it, and adds it
    /// to that branch's files, or records in `ends` why the path gives none.
    async fn locate(&mut self, ends: &mut [End]) -> Result<(), Status> {
        let found: Vec<(usize, FoundFile)> = ends
            .iter()
            .enumerate()
            .filter_map(|(path, end)| Some((path, end.file.ok()?)))
            .collect();
        let owners = found.iter().map(|(_, found)| {
            let mount = &self.mounts[found.mount];
            (&mount.repository, mount.branch)
        });
        let owners = read_branches(self.place, &mut self.branches, owners).await?;
        let located = found.iter().zip(&owners).map(|((_, found), owner)| {
            let owner = self.branches[*owner].read.as_ref();
            at_latest(&self.mounts[found.mount], *found, owner)
        });
        let located = read_all(located.collect()).await?;
        for (((path, _), owner), located) in found.into_iter().zip(owners).zip(located) {
            let owned = match &mut self.branches[owner].read {
                Ok(branch) => located.map(|file| branch.files.push(file)),
                Err(why) => Err(*why),
            };
            if let Err(why) = owned {
                ends[path].file = Err(why);
            }
        }
        Ok(())
    }

    /// What `paths`, which end at `ends`, lead to.
    fn answer<'p>(self, paths: &[(BranchId, &'p str)], ends: Vec<End>) -> ResolvedPaths<'p> {
        let mut branches: Vec<OwningBranch> = self
            .branches
            .into_iter()
            .filter_map(|branch| branch.read.ok())
            .filter(|branch| !branch.files.is_empty())
            .collect();
        branches.sort_unstable_by_key(|branch| (branch.repository.id, branch.branch));
        for branch in &mut branches {
            branch.files.sort_by_key(|file| file.file);
            branch.files.dedup_by_key(|file| file.file);
        }
        let place = |found: FoundFile| {
            let mount = &self.mounts[found.mount];
            let owner = (mount.repository.id, mount.branch);
            let branch =
                branches.partition_point(|branch| (branch.repository.id, branch.branch) < owner);
            let file = branches[branch]
                .files
                .partition_point(|file| file.file < found.file);
            FilePlace { branch, file }
        };
        let paths = paths
            .iter()
            .zip(ends)
            .map(|((_, path), end)| ResolvedPath {
                path,
                file: end.file.map(place),
                way: end.way,
            })
            .collect();
        ResolvedPaths {
            paths,
            branches,
            ways: self.ways,
        }
    }
}

/// The index of `crossed` in `links`, which it joins as the last where they don't hold it yet.
fn cross_at(links: &mut Vec<CrossedLink>, crossed: CrossedLink) -> usize {
    let place = (crossed.mount, crossed.node);
    let at = links
        .iter()
        .position(|link| (link.mount, link.node) == place);
    at.unwrap_or_else(|| {
        links.push(crossed);
        links.len() - 1
    })
}

/// How many lookups go through a wide directory of a State before it has it indexed by name.
const LOOKUPS_TO_INDEX: usize = 2;

/// `walks` in the rounds to follow them in: the first path in each directory of a mount, by how the
/// paths spell it, then the second, then the others. A State indexes a wide directory, unless it
/// has more than 262,144 entries, once [`LOOKUPS_TO_INDEX`] lookups have each gone past its first
/// few nodes, and a lookup under way by then goes on through the others: in these rounds, that many
/// of a call's lookups go through a directory rather than [`IN_FLIGHT`]. As many still do where the
/// first two find their files at once, and where the paths part in the directory, each into another
/// one below it: rounds for those too would make the calls that have no wide directory on their way
/// wait for more reads in turn.
fn in_rounds(walks: Vec<Walk<'_>>) -> [Vec<Walk<'_>>; LOOKUPS_TO_INDEX + 1] {
    let mut met: HashMap<(usize, &str), usize> = HashMap::new();
    let mut rounds = [const { Vec::new() }; LOOKUPS_TO_INDEX + 1];
    for walk in walks {
        let directory = walk.rest.rsplit_once('/').map_or("", |(above, _)| above);
        let before = met.entry((walk.at, directory)).or_default();
        rounds[*before].push(walk);
        *before = LOOKUPS_TO_INDEX.min(*before + 1);
    }
    rounds
}

/// What each of `reads` answers, in their order, with at most [`IN_FLIGHT`] of them under way at
/// once, and none begun once the request is cancelled. Takes the reads as made, so that a caller's
/// future proves `Send` for what they borrow.
#[lore_macro::test_pub]
async fn read_all<T>(
    reads: Vec<impl Future<Output = Result<T, Status>>>,
) -> Result<Vec<T>, Status> {
    futures::stream::iter(reads)
        .map(unless_cancelled_before)
        .buffered(IN_FLIGHT)
        .try_collect()
        .await
}

/// `read`, unless the request is cancelled before it begins.
///
/// Not an `async fn`, which would hold `read` twice.
fn unless_cancelled_before<T>(
    read: impl Future<Output = Result<T, Status>>,
) -> impl Future<Output = Result<T, Status>> {
    futures::future::lazy(|_| check_request_cancelled()).and_then(|()| read)
}

/// Reads each of `wanted`, a branch and the view of its repository, that `branches` doesn't hold
/// yet into it, at most [`IN_FLIGHT`] at once, and answers the index of each in `branches`.
async fn read_branches<'r>(
    place: &TreePlace<'_>,
    branches: &mut Vec<ReadBranch>,
    wanted: impl Iterator<Item = (&'r Arc<RepositoryContext>, BranchId)>,
) -> Result<Vec<usize>, Status> {
    let mut unread: Vec<(Arc<RepositoryContext>, BranchId)> = Vec::new();
    let mut indices = Vec::new();
    for (repository, branch) in wanted {
        let held = branches.iter().map(|held| (held.repository, held.branch));
        let index = held
            .chain(unread.iter().map(|(held, branch)| (held.id, *branch)))
            .position(|held| held == (repository.id, branch));
        indices.push(index.unwrap_or(branches.len() + unread.len()));
        if index.is_none() {
            unread.push((repository.clone(), branch));
        }
    }
    let read = unread
        .into_iter()
        .map(|(repository, branch)| read_branch(place, repository, branch));
    branches.extend(read_all(read.collect()).await?);
    Ok(indices)
}

/// Reads `branch` of `repository`: its metadata, whether its name still maps to it, as an archived
/// branch's doesn't, and at the same time its latest revision and that revision's tree.
async fn read_branch(
    place: &TreePlace<'_>,
    repository: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<ReadBranch, Status> {
    let id = repository.id;
    let (metadata, latest) = futures::join!(
        live_metadata(&repository, branch),
        latest_tree(place, &repository, branch)
    );
    let read = match metadata? {
        Err(why) => Err(why),
        Ok(metadata) => Ok(OwningBranch {
            scope: branch::scope(&metadata, id).map_err(|error| {
                Status::internal(format!("Failed to read the branch's scope: {error}"))
            })?,
            repository,
            branch,
            metadata,
            latest: latest?,
            files: Vec::new(),
        }),
    };
    Ok(ReadBranch {
        repository: id,
        branch,
        read,
    })
}

/// The metadata of `branch`, or why it gives no file: the repository doesn't have it, or its name
/// maps to another branch or to none, as an archive leaves it.
async fn live_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Result<Metadata, NoFile>, Status> {
    let metadata = match branch_metadata(repository, branch).await {
        Ok(metadata) => metadata,
        Err(status) if status.code() == Code::NotFound => return Ok(Err(NoFile::BranchMissing)),
        Err(status) => return Err(status),
    };
    let name = branch::name(&metadata).unwrap_or_default();
    match ensure_name_maps_to_branch(repository.clone(), branch, name).await {
        Ok(()) => Ok(Ok(metadata)),
        Err(status) => match status.code() {
            Code::NotFound | Code::AlreadyExists => Ok(Err(NoFile::BranchArchived)),
            _ => Err(internal_as_unavailable(status)),
        },
    }
}

/// The rows the tree of `mount` lists of the links at `nodes`, in ascending order. The list is held
/// whole only as it is read.
async fn link_rows(mount: &Mount, nodes: Vec<NodeID>) -> Result<Vec<LinkReference>, Status> {
    let rows = mount.state.link_list(mount.repository.clone()).await;
    let rows = rows.map_err(|error| read_status(&error))?.into_iter();
    let crossed = |row: &LinkReference| nodes.binary_search(&row.local_node()).is_ok();
    let mut kept = Vec::with_capacity(nodes.len());
    kept.extend(rows.filter(crossed));
    Ok(kept)
}

/// The tree of the latest revision of `branch`, an empty one where it has none.
async fn latest_tree(
    place: &TreePlace<'_>,
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Arc<State>, Status> {
    let latest = match branch::load_latest_local(repository.clone(), branch).await {
        Ok(latest) => latest,
        Err(error) if error.is_branch_not_found() => Hash::default(),
        Err(error) => return Err(read_status(&error)),
    };
    place.open(repository, latest).await
}

/// How long a lookup takes before the call's other lookups yield to the worker's other tasks.
const LONG_LOOKUP: Duration = Duration::from_millis(1);

/// Yields where a lookup that began at `began` took [`LONG_LOOKUP`] or more, as one does in a
/// directory too wide for a State to index: from blocks in memory, a call's lookups would otherwise
/// run one after another without the worker serving anything else. It wakes its task as it is
/// polled, which [`tokio::task::yield_now`] puts off: [`read_all`]'s stream gives the worker back
/// only for reads that do, and otherwise polls all that are under way first.
#[lore_macro::test_pub]
async fn yield_after_long(began: Instant) {
    if began.elapsed() < LONG_LOOKUP {
        return;
    }
    let mut yielded = false;
    std::future::poll_fn(|context| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// How many names of a path one lookup goes through before the call checks for a cancel and lets the
/// worker's other tasks run: no fewer than most paths have, which then take one lookup. The names of a
/// longer path can lead through one wide directory again and again, in a stored tree that loops.
const LOOKUP_NAMES: usize = 16;

/// The first [`LOOKUP_NAMES`] names of `path`, or all of it where nothing follows those but a
/// separator.
fn names_of_a_lookup(path: &str) -> &str {
    match path.match_indices('/').nth(LOOKUP_NAMES - 1) {
        Some((end, _)) if end + 1 < path.len() => &path[..end],
        _ => path,
    }
}

/// Where the names of `path` lead below `node` of `state`, a state of `repository`: to its end, or
/// to the first link it goes below. It leads to nothing where it goes on after a lookup that takes it
/// past [`MAX_LIVE_PATH`] bytes: a file this tree has there has a path a call takes only where the tree
/// spells it shorter.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn reach<'a>(
    repository: &'a Arc<RepositoryContext>,
    state: &'a State,
    mut node: NodeID,
    path: &'a str,
) -> impl Future<Output = Result<Reached, Status>> + 'a {
    async move {
        let mut passed = 0;
        let stop = loop {
            let names = names_of_a_lookup(&path[passed..]);
            let more = passed + names.len() < path.len();
            let began = Instant::now();
            let stop = state
                .find_to_link::<true>(repository, node, names, more)
                .await
                .map_err(|error| read_status(&error))?;
            yield_after_long(began).await;
            if !(more && matches!(stop.at, Stop::End)) {
                break stop;
            }
            check_request_cancelled()?;
            node = stop.node;
            passed += stop.length + 1;
            if passed > MAX_LIVE_PATH {
                return Ok(Reached::Nothing(NoFile::NotInBranch));
            }
        };
        match stop.at {
            Stop::Missing => Ok(Reached::Nothing(NoFile::NotInBranch)),
            Stop::Link(link) => Ok(Reached::Link(stop.node, link, passed + stop.length)),
            Stop::End if path.ends_with('/') => Ok(Reached::Nothing(NoFile::NotInBranch)),
            Stop::End => {
                let found = state
                    .node(repository.clone(), stop.node)
                    .await
                    .map_err(|error| read_status(&error))?;
                Ok(if found.is_file() {
                    Reached::File(found.address.context, stop.node)
                } else {
                    Reached::Nothing(NoFile::NotAFile)
                })
            }
        }
    }
}

/// `found`, a file in the tree of `mount`, at the latest revision of `owner`, the branch that owns
/// it: at its node where that still holds the file and is part of the tree, as across most
/// revisions, and otherwise at the path it has in the mount's tree.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn at_latest<'a>(
    mount: &'a Mount,
    found: FoundFile,
    owner: Result<&'a OwningBranch, &'a NoFile>,
) -> impl Future<Output = Result<Result<OwnedFile, NoFile>, Status>> + 'a {
    async move {
        let OwningBranch {
            repository, latest, ..
        } = match owner {
            Ok(owner) => owner,
            Err(why) => return Ok(Err(*why)),
        };
        let began = Instant::now();
        let kept = mount.state.revision() == latest.revision()
            || file_block(latest, repository, found.node, found.file)
                .await
                .map_err(|error| read_status(&error))?
                .is_some();
        let path = if kept {
            latest
                .live_node_path(repository.clone(), found.node)
                .await
                .map_err(|error| read_status(&error))?
        } else {
            None
        };
        let at = match path {
            Some(path) => Some((found.node, path)),
            None => Box::pin(by_path(mount, found, repository, latest)).await?,
        };
        yield_after_long(began).await;
        Ok(match at {
            Some((node, path)) => Ok(OwnedFile {
                file: found.file,
                node,
                path,
            }),
            None => Err(NoFile::NotInBranch),
        })
    }
}

/// The node and the path of `found`, a file in the tree of `mount`, at the path it has there, in
/// `latest`, a state of `repository`, where that is the file. Its caller boxes it, a cold path.
async fn by_path(
    mount: &Mount,
    found: FoundFile,
    repository: &Arc<RepositoryContext>,
    latest: &State,
) -> Result<Option<(NodeID, String)>, Status> {
    let live_path = async |state: &State, node: NodeID| {
        let path = state.live_node_path(repository.clone(), node).await;
        path.map_err(|error| read_status(&error))
    };
    let Some(path) = live_path(&mount.state, found.node).await? else {
        return Ok(None);
    };
    match reach(repository, latest, ROOT_NODE, &path).await? {
        Reached::File(file, node) if file == found.file => {
            Ok(live_path(latest, node).await?.map(|path| (node, path)))
        }
        _ => Ok(None),
    }
}
