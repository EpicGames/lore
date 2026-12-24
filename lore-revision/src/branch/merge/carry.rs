// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Carrying the changes one branch made inside a folder into the link the other branch replaced
//! the folder with.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Display;
use std::sync::Arc;
use std::sync::LazyLock;

use futures::StreamExt;
use futures::TryStreamExt;
use lore_error_set::prelude::*;

use super::FirstReaches;
use super::IncomingLinks;
use super::IncomingMerge;
use super::MergeError;
use super::MergeSource;
use super::PendingConflictRealize;
use super::PendingConflicts;
use super::PreparedDiff;
use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::branch;
use crate::change;
use crate::change::NodeChange;
use crate::event;
use crate::filter::FilterMode;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::with_write_operation;
use crate::fs::realize;
use crate::immutable;
use crate::link;
use crate::link::Mount;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::merge::StoredSide;
use crate::merge::TextRules;
use crate::node::Node;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::repository::BASE_SUFFIX;
use crate::repository::MINE_SUFFIX;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::repository::THEIRS_SUFFIX;
use crate::revision::CarriedFolder;
use crate::revision::sync::LoreRevisionSyncProgressEventData;
use crate::stage;
use crate::state;
use crate::state::LinkMergeEntry;
use crate::state::LinkReference;
use crate::state::NodeMapping;
use crate::state::State;
use crate::util::path::RelativePath;

/// The repository holding links that replaced folders: the main repository, or a linked
/// repository the merge merges.
#[derive(Clone, Copy)]
pub(super) struct Holder<'a> {
    pub(super) repository: &'a Arc<RepositoryContext>,
    /// The revision the merge starts from, at the path the working tree holds it, which the
    /// carry is checked against. `None` where the working tree holds none of it.
    pub(super) current: Option<&'a NodeMapping>,
    /// Where the working tree shows it.
    pub(super) mounts: &'a [Mount],
    /// The path the merge reports it at where no mount shows a path of it.
    pub(super) shown_path: &'a str,
}

impl<'a> Holder<'a> {
    /// The main repository, which the working tree shows whole at its root.
    pub(super) fn root(
        repository: &'a Arc<RepositoryContext>,
        current: Option<&'a NodeMapping>,
    ) -> Self {
        static ROOT: LazyLock<[Mount; 1]> = LazyLock::new(|| [Mount::root()]);
        Self {
            repository,
            current,
            mounts: &*ROOT,
            shown_path: "",
        }
    }

    /// The path the merge reports `path`, a path of the holder, at: where the working tree shows
    /// it, or below the holder's own path.
    fn shown(&self, path: &RelativePath) -> RelativePath {
        super::shown_in(self.mounts, self.shown_path, path)
    }

    /// Where the working tree shows `path`, a path of the holder, at the mount `current` maps.
    fn held(&self, path: &RelativePath) -> Option<RelativePath> {
        self.current?;
        self.mounts.first()?.spell(path)
    }

    /// Whether it is the repository the working tree holds, whose carries realize the links
    /// they pin. A linked repository's carries are staged in its state alone, and realized with
    /// its pin.
    fn is_root(&self) -> bool {
        !self.repository.is_link()
    }
}

/// What every carry of a merge reads: the sides of the merge of the repository the working tree
/// holds, from which it reads the links each repository holds once a carry needs them, the branch
/// the merge merges, and whether the merge is a dry run.
pub(super) struct CarryScope {
    repository: Arc<RepositoryContext>,
    sides: (Arc<State>, Option<Arc<State>>),
    branch: BranchId,
    /// The one repository whose links the merge merges, where it merges no other's.
    merges_only: Option<RepositoryId>,
    holders: tokio::sync::OnceCell<HashMap<RepositoryId, HashSet<RepositoryId>>>,
    pub(super) dry_run: bool,
}

impl CarryScope {
    /// The scope of a merge of `branch` in `repository`, the repository the working tree holds,
    /// whose sides are `sides`: the revision the merge starts from and, where it merges the
    /// repository, the revision it takes in. The merge merges the links of `repository`, or, where
    /// `merges_only` names a repository, the links to it alone.
    pub(super) fn new(
        repository: Arc<RepositoryContext>,
        sides: (Arc<State>, Option<Arc<State>>),
        (branch, merges_only): (BranchId, Option<RepositoryId>),
        dry_run: bool,
    ) -> Self {
        Self {
            repository,
            sides,
            branch,
            merges_only,
            holders: tokio::sync::OnceCell::new(),
            dry_run,
        }
    }

    /// Whether a repository other than `holder` holds a link to `linked` on a side of the merge,
    /// of the repositories the caller can read.
    async fn linked_elsewhere(
        &self,
        holder: RepositoryId,
        linked: RepositoryId,
    ) -> Result<bool, MergeError> {
        let holders = self
            .holders
            .get_or_try_init(|| Box::pin(self.read_holders()))
            .await?;
        Ok(holders
            .get(&linked)
            .is_some_and(|holders| holders.iter().any(|other| *other != holder)))
    }

    /// The repositories holding links to each linked repository, read through every link of the
    /// merge's sides, each revision once. A link the merge merges, one that follows its branches
    /// in a repository the merge merges, holds its repository at the revisions each side pins and
    /// at the latest of the merged branch, every revision planning can merge it from, so the
    /// result doesn't depend on the order planning runs in. A repository the caller can't read,
    /// which the walk records as refused, or a revision missing, holds links the carry moves none
    /// of, so the walk enters neither.
    async fn read_holders(
        &self,
    ) -> Result<HashMap<RepositoryId, HashSet<RepositoryId>>, MergeError> {
        let mut holders: HashMap<RepositoryId, HashSet<RepositoryId>> = HashMap::new();
        let mut latests: HashMap<RepositoryId, Latest> = HashMap::new();
        let mut queued: HashSet<(RepositoryId, Hash, bool)> = HashSet::new();
        let mut entered: HashSet<(RepositoryId, Hash, bool)> = HashSet::new();
        let (current, source) = &self.sides;
        let mut level: Vec<_> = [Some(current), source.as_ref()]
            .into_iter()
            .flatten()
            .map(|state| {
                (
                    self.repository.clone(),
                    state.clone(),
                    self.merges_only.is_none(),
                )
            })
            .collect();
        for depth in 0..state::MAX_LINK_DEPTH {
            if level.is_empty() {
                break;
            }
            let listed = link::try_join_links(
                level
                    .into_iter()
                    .map(async |(repository, state, merged)| {
                        let rows = state
                            .link_list(repository.clone())
                            .await
                            .forward::<MergeError>("listing the links of the merge")?;
                        Ok::<_, MergeError>((repository, merged, rows))
                    })
                    .collect(),
            )
            .await?;
            let mut reads = Vec::new();
            for (repository, merged, rows) in listed {
                for row in rows {
                    let linked = row.repository();
                    holders.entry(linked).or_default().insert(repository.id);
                    let merged = (merged || self.merges_only == Some(linked)) && row.auto_follows();
                    if depth + 1 < state::MAX_LINK_DEPTH
                        && link::can_read(&repository, linked)
                        && queued.insert((linked, row.signature, merged))
                    {
                        let latest = merged
                            .then(|| (self.branch, latests.entry(linked).or_default().clone()));
                        reads.push(read_linked(repository.clone(), row, latest));
                    }
                }
            }
            level = link::try_join_links(reads)
                .await?
                .into_iter()
                .flatten()
                .filter(|(repository, state, merged)| {
                    entered.insert((repository.id, state.revision(), *merged))
                })
                .collect();
        }
        Ok(holders)
    }
}

/// The latest of the merged branch of a linked repository, looked up once, `None` where the caller
/// can't read the repository.
type Latest = Arc<tokio::sync::OnceCell<Option<Hash>>>;

/// How the walk names a link of the merge it reads, as reading its path would cost a read of each.
const LINK_OF_THE_MERGE: &str = "a link of the merge";

/// The revisions of its repository `row`, a link of `repository`, holds: the one it pins and,
/// where the merge merges the link, the latest of the branch `latest` names. Each comes with
/// whether the merge merges the links it holds. Neither where the caller can't read the
/// repository, which [`link::skip_denied`] records, and none that is missing.
async fn read_linked(
    repository: Arc<RepositoryContext>,
    row: LinkReference,
    latest: Option<(BranchId, Latest)>,
) -> Result<Vec<(Arc<RepositoryContext>, Arc<State>, bool)>, MergeError> {
    let linked = row.repository();
    let link_context = repository.to_link_context(linked).await;
    let merged = latest.is_some();
    let mut revisions = vec![row.signature];
    if let Some((branch, latest)) = latest {
        let looked_up = latest
            .get_or_try_init(|| {
                link::skip_denied((linked, LINK_OF_THE_MERGE), async {
                    branch::load_latest_preferring_remote(&link_context, branch)
                        .await
                        .forward::<MergeError>("reading the merged branch of a link")
                })
            })
            .await?;
        let Some(latest) = *looked_up else {
            return Ok(Vec::new());
        };
        if !latest.is_zero() && latest != row.signature {
            revisions.push(latest);
        }
    }
    let read = futures::future::try_join_all(
        revisions
            .iter()
            .map(|revision| read_pin(&link_context, LINK_OF_THE_MERGE, *revision)),
    )
    .await?;
    Ok(read
        .into_iter()
        .filter_map(|pin| match pin {
            Pin::Read(state) => Some((link_context.clone(), state, merged)),
            Pin::Denied | Pin::Missing => None,
        })
        .collect())
}

/// A revision of a linked repository, as [`read_pin`] reads it.
enum Pin {
    Read(Arc<State>),
    /// The caller can't read the repository, which [`link::skip_denied`] records so that the merge
    /// asks it once.
    Denied,
    Missing,
}

impl Pin {
    /// The revision read, `None` where it is missing. A repository refusing the caller refuses the
    /// merge.
    fn readable(self) -> Result<Option<Arc<State>>, MergeError> {
        match self {
            Pin::Read(state) => Ok(Some(state)),
            Pin::Missing => Ok(None),
            Pin::Denied => {
                link::refuse_unread_merge().forward::<MergeError>("reading the link's pin")
            }
        }
    }
}

/// The revision `pin` of the repository of `link_context`, linked at `path`.
async fn read_pin(
    link_context: &Arc<RepositoryContext>,
    path: &(impl Display + ?Sized),
    pin: Hash,
) -> Result<Pin, MergeError> {
    let read = link::skip_denied(
        (link_context.id, path),
        State::deserialize(link_context.clone(), pin),
    )
    .await
    .forward::<MergeError>("reading a revision of a linked repository");
    match read {
        Ok(Some(state)) => Ok(Pin::Read(state)),
        Ok(None) => Ok(Pin::Denied),
        Err(err) if is_missing(&err) => Ok(Pin::Missing),
        Err(err) => Err(err),
    }
}

/// The folders whose changes the merge carries into the links to one repository that replaced
/// them, at one revision of it.
pub(super) struct Carry {
    link_context: Arc<RepositoryContext>,
    /// The revision the links land at, where every folder's changes are planned.
    link_state: Arc<State>,
    folders: Vec<FolderCarry>,
    /// The links to the repository the revision the merge starts from holds, which every mount
    /// checks the carry against.
    mounts: Vec<link::LinkMount>,
}

/// What [`carried_folders`] decides: the carries, and the folders the merge leaves in conflict at
/// their mounts.
pub(super) struct CarriedFolders {
    pub(super) carries: Vec<Carry>,
    /// The folders left in conflict, by their paths in the holder.
    pub(super) kept_mounts: Vec<RelativePath>,
    /// The conflicts at those folders, checked at each mount showing the holder.
    kept_conflicts: Vec<(NodeChange, NodeChange)>,
}

impl CarriedFolders {
    /// Whether the carries can leave a conflict: a folder left in conflict at its mount, or a file
    /// the folder and the revision its link lands at changed apart. Planning runs no text merge,
    /// so a file whose text would merge counts too, and a merge that couldn't show its conflict is
    /// refused though it would merge cleanly.
    pub(super) fn can_conflict(&self) -> bool {
        !self.kept_mounts.is_empty()
            || self
                .carries
                .iter()
                .flat_map(|carry| &carry.folders)
                .flat_map(|folder| &folder.planned.files)
                .any(|file| {
                    changed_apart(
                        side_node(&file.base),
                        side_node(&file.folder),
                        side_node(&file.link),
                    )
                })
    }

    /// Refuses the merge where the working tree holds a local change the carries would write
    /// over, or, unless `kept_checked`, one inside a folder left in conflict, where it shows
    /// `holder` at the mount `holder.current` maps, a mapping of the revision the merge starts
    /// from.
    pub(super) async fn verify_at(
        &mut self,
        holder: Holder<'_>,
        kept_checked: bool,
    ) -> Result<(), MergeError> {
        let Some(current) = holder.current else {
            return Ok(());
        };
        for carry in &self.carries {
            verify_mounts(holder, carry).await?;
        }
        if !kept_checked && !self.kept_conflicts.is_empty() {
            super::verify_working_tree(
                holder.repository,
                current,
                None,
                &mut [],
                &mut self.kept_conflicts,
            )
            .await?;
        }
        Ok(())
    }

    /// Carries each carry into its links as [`carry_into_repository`] does, adding the nodes of
    /// the links whose pins it settles to `merged_nodes`. Returns whether a conflict is left, and
    /// the conflicts to write once the working tree realizes the pin of a linked holder.
    pub(super) async fn carry_into(
        self,
        holder: Holder<'_>,
        token: &RepositoryWriteToken,
        state_staged: &Arc<State>,
        (entries, merged_nodes): (&mut Vec<LinkMergeEntry>, &mut Vec<NodeID>),
        dry_run: bool,
    ) -> Result<(bool, Vec<PendingConflictRealize>), MergeError> {
        let (mut conflicted, mut pending) = (false, Vec::new());
        for carry in self.carries {
            let (carry_conflicted, carry_pending) = Box::pin(carry_into_repository(
                holder,
                token,
                state_staged,
                carry,
                (&mut *entries, &mut *merged_nodes),
                dry_run,
            ))
            .await?;
            conflicted |= carry_conflicted;
            pending.extend(carry_pending);
        }
        Ok((conflicted, pending))
    }
}

impl PreparedDiff {
    /// Adds `changes` and `conflicts`, which settling the folders replaced with links gives, each
    /// list kept sorted by path.
    pub(super) fn settle_carried(
        &mut self,
        changes: Vec<NodeChange>,
        conflicts: Vec<(NodeChange, NodeChange)>,
    ) {
        if !changes.is_empty() {
            self.changes.extend(changes);
            change::sort_by_path(&mut self.changes);
        }
        if !conflicts.is_empty() {
            self.conflicts.extend(conflicts);
            change::sort_conflict_by_path(&mut self.conflicts);
        }
    }
}

/// Whether a file whose sides are `base`, `folder` and `link` changed apart in the folder and the
/// link, so that carrying it can conflict.
fn changed_apart(base: Option<&Node>, folder: Option<&Node>, link: Option<&Node>) -> bool {
    !Node::alike(base, folder) && !Node::alike(base, link) && !Node::alike(folder, link)
}

/// A folder whose changes the merge carries into the link that replaced it.
struct FolderCarry {
    mount: RelativePath,
    link_on_source: bool,
    planned: Planned,
}

/// What a revision of the linked repository holds where the changes of a folder go.
struct Planned {
    /// The directories the changes need that the revision lacks, by path in the linked
    /// repository.
    directories: Vec<RelativePath>,
    files: Vec<CarriedFile>,
}

/// A file the folder changed, at its path in the working tree and in the linked repository.
struct CarriedFile {
    path: RelativePath,
    /// Whether the view excludes the file at every mount showing it, which the carry works out.
    excluded: bool,
    link_path: RelativePath,
    base: Option<Side>,
    folder: Option<Side>,
    /// The folder's side as the change holds it, for the check of the working tree.
    incoming: change::NodeChangeState,
    link: Option<Side>,
    /// The node of `link` in the planned revision.
    link_id: NodeID,
}

/// A file of one side of a carried file's merge, with the repository storing it.
type Side = (Arc<RepositoryContext>, Node);

/// A folder of the merge, with the link that replaced it: its node and row, and the context of
/// its repository.
struct Replaced {
    folder: CarriedFolder,
    node: Node,
    row: LinkReference,
    link_context: Arc<RepositoryContext>,
}

/// Why a merge leaves a folder a link replaced in conflict at the link's mount, rather than carry
/// its changes into the linked repository.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kept {
    /// The link does not follow its parent's branches.
    NotFollowing,
    /// The linked repository holds no revision for the changes to go onto.
    NoLanding,
    /// The merge merges the linked repository other than as the link brings it in.
    MergedApart,
    /// The links to the linked repository stand or land at different revisions.
    LandingsDiffer,
    /// The revision the link pins is missing.
    PinMissing,
    /// Two links mount the same folder of the linked repository, or one inside the other.
    MountsOverlap,
    /// The linked revision holds a file where the changes need a directory, or a directory, a
    /// link or a conflict where they need a file.
    NotTaken,
    /// The merge of the linked repository leaves other files than the merged side's where the
    /// changes go.
    MergeDrops,
    /// Another repository of the merge links the linked repository too, which carrying the
    /// changes would leave on another revision of it.
    LinkedElsewhere,
}

/// Why planning carries nothing of a group of folders: it leaves them in conflict, or refuses
/// the merge.
enum Stop {
    Kept(Kept),
    Failed(MergeError),
}

impl From<Kept> for Stop {
    fn from(kept: Kept) -> Self {
        Self::Kept(kept)
    }
}

impl From<MergeError> for Stop {
    fn from(err: MergeError) -> Self {
        Self::Failed(err)
    }
}

/// The folders of `diff`, the merge of `holder`, whose changes the merge carries into the links
/// that replaced them, grouped by linked repository and taken out of it. Each of the rest stands
/// as the conflict at its mount. Refused where the caller cannot read a link's repository.
///
/// The links to one repository carry their folders' changes where:
/// - [`landing`] finds one revision for all of them, at which every other link to the repository
///   the merge's sides hold stands too, but those the merge brings in;
/// - no other repository on the merge's sides holds a link to it, as `scope` reads;
/// - that revision holds a file or nothing at each file a folder changed, and a directory or
///   nothing at each directory a folder adds and above each change, and the revision each link
///   pins is there;
/// - no two of the links mount overlapping folders of the repository.
///
/// Where the merge merges the link's repository, the revision is the merged side of that merge,
/// which must leave that side's files there, as [`takes_merged`] checks.
///
/// `sides` are the merge's current and merged sides, one of which holds each link. The working
/// tree is checked here, where it holds the holder, before the merge writes anything. Where the
/// merged side holds the link, the diff replaces the folder with it, but on a dry run.
pub(super) async fn carried_folders(
    holder: Holder<'_>,
    diff: &mut PreparedDiff,
    sides: (&Arc<State>, &Arc<State>),
    (incoming, reached): (&[IncomingLinks], &FirstReaches),
    scope: &CarryScope,
) -> Result<CarriedFolders, MergeError> {
    let repository = holder.repository;
    let mut carried = CarriedFolders {
        carries: Vec::new(),
        kept_mounts: Vec::new(),
        kept_conflicts: Vec::new(),
    };
    let folders = std::mem::take(&mut diff.carried_folders);
    if folders.is_empty() {
        return Ok(carried);
    }
    let held = tokio::try_join!(
        link::link_mounts(repository, sides.0),
        link::link_mounts(repository, sides.1)
    )
    .forward::<MergeError>("listing the links of the merge")?;
    let rows: (Vec<_>, Vec<_>) = (
        held.0.iter().map(|mount| mount.row).collect(),
        held.1.iter().map(|mount| mount.row).collect(),
    );
    let replaced_folders = link::try_join_links(
        folders
            .into_iter()
            .map(async |folder| -> Result<Replaced, MergeError> {
                let held_by = if folder.link_on_source {
                    &held.1
                } else {
                    &held.0
                };
                let &link::LinkMount { node, row, .. } = held_by
                    .iter()
                    .find(|mount| mount.path == folder.mount)
                    .ok_or_else(|| {
                        MergeError::internal(format!("link not found: {}", folder.mount))
                    })?;
                // A pin missing keeps the folder in conflict, as `group_mounts` finds.
                match link::require_readable(
                    repository,
                    (row.repository(), row.signature),
                    folder.mount.as_str(),
                )
                .await
                .forward::<MergeError>("merging a folder a link replaced")
                {
                    Err(err) if !is_missing(&err) => return Err(err),
                    _ => {}
                }
                let link_context = repository.to_link_context(row.repository()).await;
                Ok(Replaced {
                    folder,
                    node,
                    row,
                    link_context,
                })
            })
            .collect(),
    )
    .await?;
    let groups = link::group_by(replaced_folders, |replaced| replaced.row.repository());
    let mut changes = Vec::new();
    for (linked, mut group) in groups {
        let planned = async {
            let links: Vec<_> = group
                .iter()
                .map(|replaced| (&replaced.row, replaced.folder.link_on_source))
                .collect();
            let brought_in = incoming
                .iter()
                .find(|links| links.link_context.id == linked)
                .map(|links| (&links.merge, links.mounts.as_slice()));
            let landing = landing_of(&links, (&rows.0, &rows.1), brought_in, reached)?;
            if scope.linked_elsewhere(repository.id, linked).await? {
                return Err(Kept::LinkedElsewhere.into());
            }
            plan_repository(&mut group, landing).await
        }
        .await;
        let (link_state, planned) = match planned {
            Ok(planned) => planned,
            Err(Stop::Failed(err)) => return Err(err),
            Err(Stop::Kept(kept)) => {
                lore_debug!(
                    "Leaving the folders replaced with links to {linked} in conflict at their mounts: \
                     {kept:?}"
                );
                for Replaced { folder, .. } in group {
                    carried.kept_mounts.push(folder.mount);
                    carried.kept_conflicts.push(folder.conflict);
                }
                continue;
            }
        };
        let link_context = group[0].link_context.clone();
        let mut folders = Vec::with_capacity(group.len());
        for (Replaced { folder, .. }, planned) in group.into_iter().zip(planned) {
            if folder.link_on_source {
                let replacing = replacing_folder(holder, sides, &folder.mount).await?;
                if !scope.dry_run {
                    changes.extend(replacing);
                }
            }
            folders.push(FolderCarry {
                mount: folder.mount,
                link_on_source: folder.link_on_source,
                planned,
            });
        }
        let mounts = held
            .0
            .iter()
            .filter(|mount| mount.row.repository() == linked)
            .map(|mount| link::LinkMount {
                path: mount.path.clone(),
                ..*mount
            })
            .collect();
        carried.carries.push(Carry {
            link_context,
            link_state,
            folders,
            mounts,
        });
    }
    carried.verify_at(holder, false).await?;
    diff.settle_carried(changes, carried.kept_conflicts.clone());
    Ok(carried)
}

/// Settles the folders of `diff`, the merge of `repository` worked out again to be written, as
/// `carried`, what [`carried_folders`] decided for the same merge, says: a folder whose changes
/// it carries into a link the merged side holds is replaced with the link, but on a `dry_run`, and
/// each other folder it carries nothing of conflicts at its mount, as every folder does where
/// `carried` is `None`.
pub(super) async fn settle_written(
    repository: &Arc<RepositoryContext>,
    diff: &mut PreparedDiff,
    carried: Option<&CarriedFolders>,
    dry_run: bool,
) -> Result<(), MergeError> {
    let folders = std::mem::take(&mut diff.carried_folders);
    if folders.is_empty() {
        return Ok(());
    }
    let carry = |folder: &CarriedFolder| {
        carried.and_then(|carried| {
            carried
                .carries
                .iter()
                .flat_map(|carry| &carry.folders)
                .find(|carry| carry.mount == folder.mount)
        })
    };
    let (mut sides, mut changes, mut conflicts) = (None, Vec::new(), Vec::new());
    for folder in folders {
        match carry(&folder) {
            None => conflicts.push(folder.conflict),
            Some(carry) if carry.link_on_source && !dry_run => {
                if sides.is_none() {
                    sides = Some(
                        tokio::try_join!(
                            State::deserialize(repository.clone(), diff.target),
                            State::deserialize(repository.clone(), diff.source),
                        )
                        .forward::<MergeError>("reading the sides of the merge")?,
                    );
                }
                if let Some((current, source)) = &sides {
                    changes.extend(
                        stage::mount_changes(repository, current, source, &folder.mount)
                            .await
                            .forward::<MergeError>("replacing the folder with the link")?,
                    );
                }
            }
            Some(_) => {}
        }
    }
    diff.settle_carried(changes, conflicts);
    Ok(())
}

/// Where `links`, which replaced folders with links to one repository, each with whether the
/// merged side holds it, land: the one revision [`landing`] finds for each of them, at which each
/// other row of the repository on the merge's sides, `rows`, but those the merge brings in, stands
/// too. `brought_in` holds how the merge brings the repository in, its merge and the links
/// bringing it in.
fn landing_of(
    links: &[(&LinkReference, bool)],
    rows: (&[LinkReference], &[LinkReference]),
    brought_in: Option<(&IncomingMerge, &[link::IncomingLink])>,
    reached: &FirstReaches,
) -> Result<Landing, Kept> {
    let merge = brought_in.map(|(merge, _)| merge);
    let landings = links
        .iter()
        .map(|(link, link_on_source)| landing(link, *link_on_source, merge, reached))
        .collect::<Result<Vec<_>, _>>()?;
    let landing = landings[0];
    if landings.iter().any(|other| *other != landing) {
        return Err(Kept::LandingsDiffer);
    }
    let pin = match landing {
        Landing::At(pin) => Some(pin),
        Landing::Merge { .. } => None,
    };
    let linked = links[0].0.repository();
    let is_brought_in = |row: &LinkReference| {
        brought_in.is_some_and(|(_, mounts)| {
            mounts
                .iter()
                .any(|mount| mount.link_reference.local_node == row.local_node)
        })
    };
    // A link the merge brings in pins no revision of its own yet, and the carry pins it at the
    // landing with the rest.
    let agree = rows
        .0
        .iter()
        .chain(rows.1.iter().filter(|row| !is_brought_in(row)))
        .filter(|row| row.repository() == linked)
        .all(|row| Some(row.signature) == pin);
    if agree {
        Ok(landing)
    } else {
        Err(Kept::LandingsDiffer)
    }
}

/// The revision of the linked repository the links of `group` land at, at `landing`, with what it
/// holds where the changes of each folder go, in the order of `group`, as [`group_mounts`] and
/// [`plan`] decide. A repository refusing the caller refuses the merge.
async fn plan_repository(
    group: &mut [Replaced],
    landing: Landing,
) -> Result<(Arc<State>, Vec<Planned>), Stop> {
    let link_context = group[0].link_context.clone();
    let shown = group[0].folder.mount.clone();
    let linked = (&link_context, &shown);
    let (pin, merge) = landed_revision(&link_context, landing).await?;
    let link_state = read_pin(&link_context, &shown, pin)
        .await?
        .readable()?
        .ok_or(Kept::NoLanding)?;
    let merged = match merge {
        Some((onto, base)) => {
            let (onto, base) = tokio::try_join!(
                read_pin(&link_context, &shown, onto),
                read_pin(&link_context, &shown, base)
            )?;
            // Both checked for a refusal before either keeps the folders, as a refusal refuses the
            // merge.
            let (onto, base) = (onto.readable()?, base.readable()?);
            Some((onto.ok_or(Kept::NoLanding)?, base.ok_or(Kept::NoLanding)?))
        }
        None => None,
    };
    let mounts = group_mounts(group, linked, link_state.clone()).await?;
    let changes: Vec<Vec<NodeChange>> = group
        .iter_mut()
        .map(|replaced| std::mem::take(&mut replaced.folder.changes))
        .collect();
    let planned = link::try_join_links(
        changes
            .into_iter()
            .zip(&mounts)
            .map(
                async |(mut changes, mounted)| -> Result<Result<Planned, Kept>, MergeError> {
                    let added = added_below(&changes).await?;
                    changes.extend(added);
                    let Some(one) = plan(&link_context, &link_state, mounted, &changes).await?
                    else {
                        return Ok(Err(Kept::NotTaken));
                    };
                    if let Some(merged) = &merged {
                        let takes = Box::pin(takes_merged(
                            &link_context,
                            merged,
                            (mounted, &changes),
                            &one,
                        ));
                        if !takes.await? {
                            return Ok(Err(Kept::MergeDrops));
                        }
                    }
                    Ok(Ok(one))
                },
            )
            .collect(),
    )
    .await?;
    // Every folder is planned before one keeps the group, so that a failure of any refuses the
    // merge.
    let planned = planned.into_iter().collect::<Result<_, _>>()?;
    Ok((link_state, planned))
}

/// The subtree of the linked repository each link of `group` mounts, in its order, or why the
/// group carries nothing: a link pins a missing revision, or two of the subtrees overlap. A link
/// names its subtree by a node of the revision it pins, which is read once, unless it is
/// `landed`.
async fn group_mounts(
    group: &[Replaced],
    linked: (&Arc<RepositoryContext>, &RelativePath),
    landed: Arc<State>,
) -> Result<Vec<Mount>, Stop> {
    let mut pinned = vec![landed];
    let mut mounts: Vec<Mount> = Vec::with_capacity(group.len());
    for Replaced {
        folder, node, row, ..
    } in group
    {
        let own = pinned_state(linked, row.signature, &mut pinned).await?;
        let mounted = Mount::of_link(linked.0, &own, node.child, folder.mount.clone())
            .await
            .forward::<MergeError>("resolving the path the link exposes")?;
        if mounts
            .iter()
            .any(|other| other.source.overlaps_ignore_case(&mounted.source))
        {
            return Err(Kept::MountsOverlap.into());
        }
        mounts.push(mounted);
    }
    Ok(mounts)
}

/// The revision `pin` of the linked repository, read once into `pinned`, the revisions read
/// before, or [`Kept::PinMissing`] where it is missing.
async fn pinned_state(
    (link_context, mount): (&Arc<RepositoryContext>, &RelativePath),
    pin: Hash,
    pinned: &mut Vec<Arc<State>>,
) -> Result<Arc<State>, Stop> {
    if let Some(state) = pinned.iter().find(|state| state.revision() == pin) {
        return Ok(state.clone());
    }
    let state = read_pin(link_context, mount, pin)
        .await?
        .readable()?
        .ok_or(Kept::PinMissing)?;
    pinned.push(state.clone());
    Ok(state)
}

/// Where a link that replaced a folder lands.
#[derive(Clone, Copy, PartialEq)]
enum Landing {
    At(Hash),
    /// At the merge of its repository the merge plans, which merges the links that repository
    /// holds where `nested`.
    Merge {
        source: MergeSource,
        nested: bool,
    },
}

/// Where `link`, the row of a link that replaced a folder, lands, or why it takes the folder's
/// changes in no revision the merge plans: it doesn't follow its parent onto branches, or its
/// repository is merged other than as the link brings it in, `brought_in` planning that, `reached`
/// the others. A link joining a link planned before that takes no merge lands at that link's pin.
fn landing(
    link: &LinkReference,
    link_on_source: bool,
    brought_in: Option<&IncomingMerge>,
    reached: &FirstReaches,
) -> Result<Landing, Kept> {
    if !link.follows_parent() {
        return Err(Kept::NotFollowing);
    }
    let linked = link.repository();
    let merged_apart = || {
        reached
            .get(&linked)
            .is_some_and(|first| first.skipped.is_none())
    };
    if !link_on_source {
        if merged_apart() {
            return Err(Kept::MergedApart);
        }
        return Ok(Landing::At(link.signature));
    }
    match brought_in.ok_or(Kept::NoLanding)? {
        IncomingMerge::Latest(pin) | IncomingMerge::MissingBranch(pin) => Ok(Landing::At(*pin)),
        IncomingMerge::Merge(source, nested) => Ok(Landing::Merge {
            source: *source,
            nested: nested.is_some(),
        }),
        IncomingMerge::Joins if merged_apart() => Err(Kept::MergedApart),
        IncomingMerge::Joins => reached
            .get(&linked)
            .map(|first| Landing::At(first.signature))
            .ok_or(Kept::NoLanding),
    }
}

/// The changes that replace the folder at `mount` with the link the merged side holds there,
/// checked against the working tree where it holds `holder`.
async fn replacing_folder(
    holder: Holder<'_>,
    (state_current, state_source): (&Arc<State>, &Arc<State>),
    mount: &RelativePath,
) -> Result<Vec<NodeChange>, MergeError> {
    let repository = holder.repository;
    let mut changes = stage::mount_changes(repository, state_current, state_source, mount)
        .await
        .forward::<MergeError>("replacing the folder with the link")?;
    if let Some(current) = holder.current {
        super::verify_working_tree(repository, current, None, &mut changes, &mut []).await?;
    }
    Ok(changes)
}

/// Refuses the merge where the working tree holds a local change to a file that `carry` writes,
/// at any mount of the links to its repository the revision of `holder` the working tree holds:
/// the carry pins every link to the repository there, and writes the conflicts it leaves at every
/// mount showing them.
async fn verify_mounts(holder: Holder<'_>, carry: &Carry) -> Result<(), MergeError> {
    for link::LinkMount { path, node, .. } in &carry.mounts {
        let Some(mount) = holder.held(path) else {
            continue;
        };
        verify_link_files(
            holder.repository,
            (&carry.link_context, &carry.link_state, node.child),
            &mount,
            &carry.folders,
        )
        .await?;
    }
    Ok(())
}

/// Refuses the merge where the working tree holds a local change to a file below the node
/// `link_node` of `link_state`, the revision of `link_context` the carry of `folders` is planned
/// at, which the working tree shows at `mount`, that the carry writes.
async fn verify_link_files(
    repository: &Arc<RepositoryContext>,
    (link_context, link_state, link_node): (&Arc<RepositoryContext>, &Arc<State>, NodeID),
    mount: &RelativePath,
    folders: &[FolderCarry],
) -> Result<(), MergeError> {
    let link_mapping = |path: &RelativePath, node| NodeMapping {
        repository: link_context.clone(),
        state: link_state.clone(),
        path: path.clone(),
        node,
    };
    let mut changes: Vec<NodeChange> = folders
        .iter()
        .flat_map(|folder| &folder.planned.files)
        .filter(|file| !Node::alike(side_node(&file.folder), side_node(&file.link)))
        .map(|file| {
            let from = match &file.link {
                Some((_, node)) => {
                    change::NodeChangeState::of(link_mapping(&file.link_path, file.link_id), node)
                }
                None => file.incoming.invalid(file.link_path.clone()),
            };
            let action = match (&file.link, &file.folder) {
                (None, _) => change::FileAction::Add,
                (Some(_), None) => change::FileAction::Delete,
                (Some(_), Some(_)) => change::FileAction::Keep,
            };
            let mut to = file.incoming.clone();
            to.mapping.path = file.link_path.clone();
            NodeChange {
                action,
                flags: if action == change::FileAction::Keep {
                    change::Flags::Modify
                } else {
                    change::Flags::empty()
                },
                from,
                to,
            }
        })
        .collect();
    let current = link_mapping(mount, link_node);
    super::verify_working_tree(repository, &current, None, &mut changes, &mut []).await
}

/// The revision of the linked repository a link lands at, at `landing`, with the revisions the
/// merge it lands at runs onto and from: the merged side of that merge.
async fn landed_revision(
    link_context: &Arc<RepositoryContext>,
    landing: Landing,
) -> Result<(Hash, Option<(Hash, Hash)>), MergeError> {
    match landing {
        Landing::At(pin) => Ok((pin, None)),
        Landing::Merge { source, nested } => {
            // Boxed, as is the check of the merge: a cold path, run at most once per repository.
            let base = Box::pin(branch::resolve_diff3_base(
                link_context.clone(),
                source.source_branch,
                source.revision,
                source.current_branch,
                source.current_signature,
            ))
            .await
            .forward::<MergeError>("finding the base of the merge of the link's repository")?;
            // A merged side that changed nothing leaves the link at the side it lands on, unless
            // merging the links the repository holds writes the merge anyway.
            Ok(if base == source.revision && !nested {
                (source.current_signature, None)
            } else {
                (source.revision, Some((source.current_signature, base)))
            })
        }
    }
}

/// Whether a merge of the linked repository landing on `onto` from `base` takes the side
/// `planned` holds where `changes` go: where `onto` holds what that side or `base` does, so a
/// resolve to the link's side, the merge's other parent, restores the file the carry merged with.
async fn takes_merged(
    link_context: &Arc<RepositoryContext>,
    (onto, base): &(Arc<State>, Arc<State>),
    (mounted, changes): (&Mount, &[NodeChange]),
    planned: &Planned,
) -> Result<bool, MergeError> {
    let (onto, base) = tokio::try_join!(
        plan(link_context, onto, mounted, changes),
        plan(link_context, base, mounted, changes)
    )?;
    Ok(onto.is_some_and(|onto| {
        base.is_some_and(|base| onto.holds_alike(&base)) || onto.holds_alike(planned)
    }))
}

/// Whether `err` says the revision read is missing.
fn is_missing(err: &MergeError) -> bool {
    err.is_not_found()
        || err.is_revision_not_found()
        || err.is_address_not_found()
        || err.is_payload_not_found()
}

/// What `link_state`, a revision of the linked repository `mounted` exposes, holds where
/// `changes` go, `None` where it holds a directory, a link or a conflict at a file they change, a
/// file or a link at a directory they add, or other than a directory above one.
async fn plan(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    mounted: &Mount,
    changes: &[NodeChange],
) -> Result<Option<Planned>, MergeError> {
    // Collected first, as a stream mapping borrowed changes isn't `Send` for every lifetime.
    let located: Vec<_> = changes
        .iter()
        .map(async |change| {
            let link_path = mounted
                .source_of(change.path())
                .ok_or_else(|| MergeError::internal("carrying a change outside the folder"))?;
            let (held, base, folder) = tokio::try_join!(
                held_at(link_context, link_state, &link_path),
                file_of(&change.from),
                file_of(&change.to)
            )?;
            Ok::<_, MergeError>((link_path, held, base, folder))
        })
        .collect();
    let located: Vec<_> = futures::stream::iter(located)
        .buffered(MAX_CONCURRENT_TREE_TASKS)
        .try_collect()
        .await?;

    let mut checked = HashSet::new();
    let mut directories = Vec::new();
    let mut files = Vec::with_capacity(changes.len());
    for (change, (link_path, held, base, folder)) in changes.iter().zip(located) {
        let below = (link_context, link_state, &link_path);
        if !below_directories(below, &mut checked, &mut directories).await? {
            return Ok(None);
        }
        if change.to.is_directory() {
            match held {
                Held::Nothing if change.action == change::FileAction::Add => {
                    if checked.insert(link_path.as_str().to_owned()) {
                        directories.push(link_path);
                    }
                }
                Held::Nothing | Held::Directory => {}
                Held::File(..) | Held::Other => return Ok(None),
            }
            continue;
        }
        let (link, link_id) = match held {
            Held::Nothing => (None, NodeID::default()),
            Held::File(id, node) => (Some((link_context.clone(), node)), id),
            Held::Directory | Held::Other => return Ok(None),
        };
        files.push(CarriedFile {
            path: change.path().clone(),
            excluded: false,
            link_path,
            base,
            folder,
            incoming: change.to.clone(),
            link,
            link_id,
        });
    }
    directories.sort_by(|one, other| one.as_str().cmp(other.as_str()));
    Ok(Some(Planned { directories, files }))
}

impl Planned {
    /// Whether `other`, planned for the same changes, holds the same where they go.
    fn holds_alike(&self, other: &Planned) -> bool {
        self.directories.len() == other.directories.len()
            && self
                .directories
                .iter()
                .zip(&other.directories)
                .all(|(one, other)| one.as_str() == other.as_str())
            && self
                .files
                .iter()
                .zip(&other.files)
                .all(|(one, other)| Node::alike(side_node(&one.link), side_node(&other.link)))
    }
}

/// The nodes below each directory `changes` add, which a diff reports as the directory's add
/// alone.
async fn added_below(changes: &[NodeChange]) -> Result<Vec<NodeChange>, MergeError> {
    let mut added = Vec::new();
    let mut listed = HashSet::new();
    for change in changes {
        if change.action != change::FileAction::Add || !change.to.is_directory() {
            continue;
        }
        if listed.is_empty() {
            listed.extend(changes.iter().map(|change| change.path().as_str()));
        }
        let below = state::diff_subtree_paths(
            change.from.clone(),
            change.to.clone(),
            change.path().clone(),
            FilterMode::empty(),
        )
        .await
        .forward::<MergeError>("listing a folder the folder adds")?;
        added.extend(
            below
                .into_iter()
                .filter(|below| !listed.contains(below.path().as_str())),
        );
    }
    Ok(added)
}

/// What a linked repository's state holds at a path.
enum Held {
    /// Nothing, or a node reached through a link, which [`below_directories`] refuses at the link.
    Nothing,
    File(NodeID, Node),
    Directory,
    /// A link, or a file its repository's merge left in conflict.
    Other,
}

async fn held_at(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &RelativePath,
) -> Result<Held, MergeError> {
    let Some((id, node)) = state
        .own_node_at(repository.clone(), path.as_str())
        .await
        .forward::<MergeError>("reading a node of the link")?
    else {
        return Ok(Held::Nothing);
    };
    Ok(if node.is_file() && !node.is_staged_merge_conflict() {
        Held::File(id, node)
    } else if node.is_directory() {
        Held::Directory
    } else {
        Held::Other
    })
}

/// Whether each node `state` holds above `path` is a directory, adding those it lacks to
/// `missing`. The paths in `checked`, checked before, are left out.
async fn below_directories(
    (repository, state, path): (&Arc<RepositoryContext>, &Arc<State>, &RelativePath),
    checked: &mut HashSet<String>,
    missing: &mut Vec<RelativePath>,
) -> Result<bool, MergeError> {
    let mut parent = path.parent_path();
    while !parent.is_empty() && checked.insert(parent.as_str().to_owned()) {
        match held_at(repository, state, &parent).await? {
            Held::Directory => return Ok(true),
            Held::Nothing => missing.push(parent.clone()),
            Held::File(..) | Held::Other => return Ok(false),
        }
        parent = parent.parent_path();
    }
    Ok(true)
}

/// The file a side of a change holds, with the repository it is stored in.
async fn file_of(side: &change::NodeChangeState) -> Result<Option<Side>, MergeError> {
    if !side.mapping.node.is_valid_node_id() || !side.flags.contains(NodeFlags::File) {
        return Ok(None);
    }
    let node = side
        .get_node()
        .await
        .forward::<MergeError>("reading a file of the folder")?;
    Ok(Some((side.mapping.repository.clone(), node)))
}

/// The conflicts a carry staged in `link_state`, the linked repository's staged state.
pub(super) struct CarriedConflicts {
    link_state: Arc<State>,
    conflicts: Vec<CarriedConflict>,
}

/// Carries the folders of `carry` into the links to one repository `state_staged`, the staged
/// state of the merge of `holder`, holds at their mounts: three-way merges each file a folder
/// changed with the file its link holds at the same path below the subtree it mounts, the folder
/// at the merge's base as the base, stages the result in the linked repository once, and pins
/// every link to it at the result. A file both changed apart is staged in conflict, with its sides
/// beside it at every mount showing it and markers where it is text. Adds the links' rollback rows
/// to `entries` where they hold none, the nodes of the links whose pins it settles to
/// `merged_nodes`, and reports the files as a merge of the linked repository does. A `dry_run`
/// only reports them. Returns whether a conflict is left.
///
/// The main repository's carry realizes the links and their conflicts in the working tree, and
/// records `entries` first, so that abort rolls the links back. A linked repository's carry stages
/// the links in its state alone, which records `entries` with its merge, and returns the
/// conflicts to write once the working tree realizes the repository's pin.
async fn carry_into_repository(
    holder: Holder<'_>,
    token: &RepositoryWriteToken,
    state_staged: &Arc<State>,
    carry: Carry,
    (entries, merged_nodes): (&mut Vec<LinkMergeEntry>, &mut Vec<NodeID>),
    dry_run: bool,
) -> Result<(bool, Vec<PendingConflictRealize>), MergeError> {
    let repository = holder.repository;
    let Carry {
        link_context,
        mut link_state,
        mut folders,
        ..
    } = carry;
    // Spelled here, where every mount of a linked holder is known: a file is reported at one
    // mount, and resolved at any mount whose view includes it.
    for folder in &mut folders {
        for file in &mut folder.planned.files {
            file.excluded = holder
                .mounts
                .iter()
                .filter_map(|mount| mount.spell(&file.path))
                .all(|path| {
                    link_context
                        .filter
                        .excludes_tree(&path, false, FilterMode::View)
                });
            file.path = holder.shown(&file.path);
        }
    }
    if dry_run {
        let carried = carry_files(&link_context, &link_state, &folders, true).await?;
        for conflict in &carried.conflicts {
            super::report_conflict_file(conflict.path.as_str());
        }
        report_counts(&carried, link_state.revision());
        return Ok((!carried.conflicts.is_empty(), Vec::new()));
    }
    let mounts = link::mounts_of(repository, state_staged, link_context.id)
        .await
        .forward::<MergeError>("reading the links carrying a folder")?;
    let landed = mounts
        .iter()
        .find(|mount| mount.path == folders[0].mount)
        .ok_or_else(|| MergeError::internal(format!("link not found: {}", folders[0].mount)))?
        .row
        .signature;
    // A link whose repository the merge merged lands at that merge, which holds what the plans
    // do where the folders' changes go, as `takes_merged` checked.
    if landed != link_state.revision() {
        link_state = State::deserialize(link_context.clone(), landed)
            .await
            .forward::<MergeError>("reading the merge of the link's repository")?;
    }
    link_state.reparent_onto(link_state.committed_revision());
    let mut directories: Vec<&RelativePath> = folders
        .iter()
        .flat_map(|folder| &folder.planned.directories)
        .collect();
    directories.sort_by(|one, other| one.as_str().cmp(other.as_str()));
    directories.dedup_by(|one, other| one.as_str() == other.as_str());
    for directory in &directories {
        stage_node(
            &link_context,
            &link_state,
            directory,
            Node {
                flags: NodeFlags::StagedMerge.bits(),
                ..Node::default()
            },
        )
        .await?;
    }
    let carried = carry_files(&link_context, &link_state, &folders, false).await?;
    let conflicted = !carried.conflicts.is_empty();
    let writes = carried.staged() || !directories.is_empty();
    let settled = mounts
        .iter()
        .filter(|mount| writes || folders.iter().any(|folder| folder.mount == mount.path));
    for mount in settled {
        if !merged_nodes.contains(&mount.row.local_node) {
            merged_nodes.push(mount.row.local_node);
        }
    }
    if !writes {
        return Ok((conflicted, Vec::new()));
    }
    if conflicted {
        link_state.set_merge_conflict();
    }
    let signature = link_state
        .serialize(link_context.clone(), token)
        .await
        .forward::<MergeError>("serializing the link's staged state")?;
    for mount in &mounts {
        if !entries
            .iter()
            .any(|entry| !entry.is_conflict() && entry.local_node == mount.row.local_node)
        {
            entries.push(LinkMergeEntry::rollback(mount.row));
        }
    }
    let realize = if holder.is_root() {
        // Recorded before the links are realized, so that a failure from here leaves abort the
        // rows to roll the links back through. The link's anchor follows the merge's, which names
        // the links.
        super::store_checkpoint(
            repository,
            token,
            state_staged.revision(),
            state_staged.parent_self(),
            entries,
        )
        .await?;
        crate::instance::store_staged_anchor(&link_context, signature)
            .await
            .forward::<MergeError>("storing the staged anchor of a link carrying a folder")?;
        link::LinkPinRealize::WorkingTree
    } else {
        link::LinkPinRealize::StateOnly
    };
    let mut shown = Vec::with_capacity(mounts.len());
    for link::LinkMount { path, node, row } in &mounts {
        let staged = link::stage_link_pin(
            repository.clone(),
            state_staged,
            &link_context,
            path.clone(),
            *node,
            row.signature,
            signature,
            row.branch,
            link::LinkMountSource::SamePath,
            realize.with_token(token),
        )
        .await
        .forward_with::<MergeError, _>(|| format!("pinning the link at {}", holder.shown(path)))?;
        shown.push((path, staged));
    }
    report_counts(&carried, signature);
    if !conflicted {
        return Ok((false, Vec::new()));
    }
    let conflicts = Arc::new(CarriedConflicts {
        link_state,
        conflicts: carried.conflicts,
    });
    let mut pending = Vec::new();
    for (path, staged) in shown {
        let link_node = state_staged
            .node(repository.clone(), staged)
            .await
            .forward::<MergeError>("reading a link carrying a folder")?;
        for at in holder.mounts.iter().filter_map(|mount| mount.spell(path)) {
            // The main repository's links are realized already, so their conflicts are written
            // with the carry, ahead of the conflicts of the merges the merge lands.
            if holder.is_root() {
                realize_carried_at(&link_context, token, (&at, &link_node), &conflicts).await?;
            } else {
                pending.push(PendingConflictRealize {
                    link_context: link_context.clone(),
                    link_path: at.to_string(),
                    link_node,
                    context: PendingConflicts::Carried(conflicts.clone()),
                });
            }
        }
    }
    Ok((true, pending))
}

/// Writes `conflicts`, which a carry staged in the linked repository, in the working tree below
/// the mount at `path` of the link `link_node`, where the view includes them. `token` is the
/// write token for the instance's repository.
pub(super) async fn realize_carried_at(
    link_context: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    (path, link_node): (&RelativePath, &Node),
    conflicts: &CarriedConflicts,
) -> Result<(), MergeError> {
    if link_context
        .filter
        .excludes_tree(path, true, FilterMode::View)
    {
        return Ok(());
    }
    let at = shown_below(
        link_context,
        (link_context, &conflicts.link_state),
        (path, link_node.child),
        &conflicts.conflicts,
    )
    .await?;
    realize_carried_conflicts(link_context, token, &at).await
}

/// Each of `conflicts`, staged in `link_state` of the linked repository, at its path in the
/// working tree below the mount at `path` of the subtree whose root is `node`, where the mount
/// exposes it and the view of `repository` includes it.
async fn shown_below<'a>(
    repository: &RepositoryContext,
    (link_context, link_state): (&Arc<RepositoryContext>, &Arc<State>),
    (path, node): (&RelativePath, NodeID),
    conflicts: &'a [CarriedConflict],
) -> Result<Vec<(RelativePath, &'a CarriedConflict)>, MergeError> {
    let mount = Mount::of_link(link_context, link_state, node, path.clone())
        .await
        .forward::<MergeError>("resolving the path a link carrying a folder exposes")?;
    Ok(conflicts
        .iter()
        .filter_map(|conflict| Some((mount.spell(&conflict.link_path)?, conflict)))
        .filter(|(path, _)| {
            !repository
                .filter
                .excludes_tree(path, false, FilterMode::View)
        })
        .collect())
}

/// What carrying the files of a folder into a link did.
#[derive(Default)]
struct CarriedFiles {
    taken: usize,
    deleted: usize,
    merged: usize,
    conflicts: Vec<CarriedConflict>,
}

impl CarriedFiles {
    /// Whether any file was staged in the link.
    fn staged(&self) -> bool {
        self.taken + self.deleted + self.merged > 0 || !self.conflicts.is_empty()
    }
}

/// Reports the files the carry staged in the linked repository at `signature`, as the merge of a
/// repository does.
fn report_counts(carried: &CarriedFiles, signature: Hash) {
    event::LoreEvent::BranchMergeStartEnd(super::LoreBranchMergeStartEndEventData {
        stats: LoreRevisionSyncProgressEventData {
            file_update: carried.taken,
            file_update_total: carried.taken,
            file_delete: carried.deleted,
            file_delete_total: carried.deleted,
            file_automerge: carried.merged,
            file_conflict: carried.conflicts.len(),
            bytes_update: 0,
            bytes_update_total: 0,
            discovery_complete: 1,
        },
        signature,
        has_conflicts: u8::from(!carried.conflicts.is_empty()),
    })
    .send();
}

/// Carries each file of `folders` into `link_state`, the linked repository's staged state,
/// staging nothing on a `dry_run`, and returns what it did, the conflicts in the order of the
/// files.
async fn carry_files(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    folders: &[FolderCarry],
    dry_run: bool,
) -> Result<CarriedFiles, MergeError> {
    // Collected first, as `plan` does.
    let carrying: Vec<_> = folders
        .iter()
        .flat_map(|folder| {
            folder.planned.files.iter().map(move |file| {
                carry_file(
                    link_context,
                    link_state,
                    file,
                    folder.link_on_source,
                    dry_run,
                )
            })
        })
        .collect();
    let mut carrying = futures::stream::iter(carrying).buffered(MAX_CONCURRENT_TREE_TASKS);
    let mut carried = CarriedFiles::default();
    while let Some(file) = carrying.try_next().await? {
        match file {
            Carried::Nothing => {}
            Carried::Taken { deleted: false } => carried.taken += 1,
            Carried::Taken { deleted: true } => carried.deleted += 1,
            Carried::Merged => carried.merged += 1,
            Carried::Conflict(conflict) => carried.conflicts.push(*conflict),
        }
    }
    Ok(carried)
}

/// What carrying a file the folder changed into the link did.
enum Carried {
    /// The link holds the folder's side, or keeps its own.
    Nothing,
    /// The link takes the folder's side, `deleted` where the folder holds none.
    Taken {
        deleted: bool,
    },
    Merged,
    Conflict(Box<CarriedConflict>),
}

/// A file the folder and the link changed apart, at its path in the working tree and in the
/// linked repository, with the sides of its merge, this branch's as mine.
struct CarriedConflict {
    path: RelativePath,
    link_path: RelativePath,
    base: Option<Side>,
    mine: Option<Side>,
    theirs: Option<Side>,
    /// The file merged as text with markers, stored in the link, `None` where a side is no text
    /// or on a dry run.
    marked: Option<Side>,
}

/// Carries `file` into `link_state`, the linked repository's staged state: the folder's side
/// where the link holds the base's, the text merge where both changed it and that merges, or a
/// conflict, staged as this branch's side, otherwise. A file the view excludes at every mount
/// takes the merged branch's side, as the working tree holds no file to resolve. A `dry_run`
/// stages nothing.
async fn carry_file(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    file: &CarriedFile,
    link_on_source: bool,
    dry_run: bool,
) -> Result<Carried, MergeError> {
    let link = side_node(&file.link);
    if Node::alike(side_node(&file.folder), link) {
        return Ok(Carried::Nothing);
    }
    let taken = Node::alike(side_node(&file.base), link) || (file.excluded && !link_on_source);
    if file.excluded && !taken {
        return Ok(Carried::Nothing);
    }

    let (mine, theirs) = if link_on_source {
        (file.folder.clone(), file.link.clone())
    } else {
        (file.link.clone(), file.folder.clone())
    };
    let merged = match (&mine, &theirs) {
        (Some(mine), Some(theirs)) if !taken => {
            let base = file.base.as_ref().map(stored);
            crate::merge::merge3_stored(base, stored(mine), stored(theirs), TextRules::Exact)
                .await
                .forward::<MergeError>("merging a carried file as text")?
                .map(|merged| (merged, (mine.1.mode, theirs.1.mode)))
        }
        _ => None,
    };
    let mut carried = match &merged {
        _ if taken => Carried::Taken {
            deleted: file.folder.is_none(),
        },
        Some((Ok(_), _)) => Carried::Merged,
        _ => Carried::Conflict(Box::new(CarriedConflict {
            path: file.path.clone(),
            link_path: file.link_path.clone(),
            base: file.base.clone(),
            mine,
            theirs,
            marked: None,
        })),
    };
    if !dry_run {
        stage_carried(link_context, link_state, file, &mut carried, merged).await?;
    }
    Ok(carried)
}

/// Stages `carried`, what carrying `file` does, in `link_state`, with `merged`, the text merge of
/// its sides with the modes they merge, or the text merged with markers, stored in the link.
async fn stage_carried(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    file: &CarriedFile,
    carried: &mut Carried,
    merged: Option<(Result<String, String>, (u16, u16))>,
) -> Result<(), MergeError> {
    match (carried, merged) {
        (Carried::Taken { .. }, _) => take_folder(link_context, link_state, file).await,
        (Carried::Merged, Some((Ok(merged), modes))) => {
            stage_merged(link_context, link_state, file, merged, modes).await
        }
        (Carried::Conflict(conflict), merged) => {
            // Stored, so the merge holds no conflict's text in memory until it is written.
            if let Some((Err(marked), _)) = merged {
                let like = conflict
                    .mine
                    .as_ref()
                    .map_or_else(Node::default, |(_, node)| *node);
                let node = crate::merge::store_text(link_context, like, marked)
                    .await
                    .forward::<MergeError>("storing a carried conflict in the link")?;
                conflict.marked = Some((link_context.clone(), node));
            }
            let (staged, flags) = match (&conflict.mine, &conflict.theirs) {
                (Some(mine), _) => (mine, NodeFlags::StagedMergeConflict),
                (None, Some(theirs)) => (
                    theirs,
                    NodeFlags::StagedMergeConflict | NodeFlags::StagedDelete,
                ),
                (None, None) => return Ok(()),
            };
            let node = into_link(link_context, staged, side_node(&file.link)).await?;
            stage_file(link_context, link_state, &file.link_path, node, flags).await
        }
        (Carried::Nothing | Carried::Merged, _) => Ok(()),
    }
}

fn stored((repository, node): &Side) -> StoredSide<'_> {
    (repository, node)
}

fn side_node(side: &Option<Side>) -> Option<&Node> {
    side.as_ref().map(|(_, node)| node)
}

/// Stages the folder's side of `file` in the link: its file, or the delete of the link's.
async fn take_folder(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    file: &CarriedFile,
) -> Result<(), MergeError> {
    match (&file.folder, &file.link) {
        (Some(folder), link) => {
            let node = into_link(link_context, folder, side_node(link)).await?;
            stage_file(
                link_context,
                link_state,
                &file.link_path,
                node,
                NodeFlags::empty(),
            )
            .await
        }
        (None, Some(_)) => {
            // Found again, as the revision the link landed at numbers its nodes apart from the
            // planned one.
            let (node_id, _) = link_state
                .own_node_at(link_context.clone(), file.link_path.as_str())
                .await
                .forward::<MergeError>("finding a file the folder deleted in the link")?
                .ok_or_else(|| MergeError::internal("deleting a file the link holds none of"))?;
            stage::stage_delete(
                link_context.clone(),
                link_state.clone(),
                file.link_path.clone(),
                node_id,
                NodeFlags::StagedMerge,
                Arc::default(),
                None,
            )
            .await
            .forward::<MergeError>("staging a delete in the link")?;
            Ok(())
        }
        (None, None) => Ok(()),
    }
}

/// Stages `merged`, the text merge of `file`, in the link, with the mode its sides' modes, this
/// branch's and the merged branch's, merge to.
async fn stage_merged(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    file: &CarriedFile,
    merged: String,
    (mine, theirs): (u16, u16),
) -> Result<(), MergeError> {
    let Some((_, mut node)) = file.link.clone() else {
        return Err(MergeError::internal(
            "merging a carried file the link holds none of",
        ));
    };
    let base = file.base.as_ref().map_or(node.mode, |(_, base)| base.mode);
    node.mode = change::merge_modes((base, theirs), (base, mine));
    let node = crate::merge::store_text(link_context, node, merged)
        .await
        .forward::<MergeError>("storing a merged file in the link")?;
    stage_file(
        link_context,
        link_state,
        &file.link_path,
        node,
        NodeFlags::StagedMergeResolved,
    )
    .await
}

/// `side`'s file as the link stores it, with the identity of `link`, the file it replaces there,
/// where there is one.
async fn into_link(
    link_context: &Arc<RepositoryContext>,
    (repository, file): &Side,
    link: Option<&Node>,
) -> Result<Node, MergeError> {
    if Arc::ptr_eq(repository, link_context) {
        return Ok(*file);
    }
    let mut node = *file;
    node.address = match link {
        Some(link) if link.address.hash == file.address.hash => link.address,
        _ => {
            let context = link.map_or(file.address.context, |link| link.address.context);
            immutable::write_from_file(
                link_context.clone(),
                &immutable::stored_content(repository, file),
                context,
                immutable::write_options_from_repository(link_context.clone()).no_remote_write(),
            )
            .await
            .forward::<MergeError>("storing a carried file in the link")?
            .0
        }
    };
    Ok(node)
}

/// Stages the file `node` at `path` in `link_state` as a merge stages a file, flagged with
/// `flags` beside.
async fn stage_file(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    path: &RelativePath,
    mut node: Node,
    flags: NodeFlags,
) -> Result<(), MergeError> {
    node.flags = (NodeFlags::File | NodeFlags::StagedMerge | flags).bits();
    stage_node(link_context, link_state, path, node).await
}

/// Stages `node` at `path` in `link_state`. The view filters what the working tree holds of it,
/// not what is staged.
async fn stage_node(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    path: &RelativePath,
    node: Node,
) -> Result<(), MergeError> {
    stage::stage_single_node(
        link_context.clone(),
        link_state.clone(),
        path.clone(),
        node,
        Arc::default(),
        None,
        FilterMode::empty(),
    )
    .await
    .forward::<MergeError>("staging a carried node in the link")?;
    Ok(())
}

/// Writes each of `conflicts` in the working tree at its path as a merge leaves a conflict: the
/// sides beside the file, the file merged with markers where it is text, and removed where this
/// branch holds none.
async fn realize_carried_conflicts(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    conflicts: &[(RelativePath, &CarriedConflict)],
) -> Result<(), MergeError> {
    if conflicts.is_empty() {
        return Ok(());
    }
    with_write_operation(repository, token, async |operation| {
        for (path, conflict) in conflicts {
            realize_sides(&operation, path, conflict).await?;
            match &conflict.marked {
                Some(marked) => realize_side(&operation, path, marked).await?,
                None if conflict.mine.is_none() => match operation.remove(path).await {
                    Err(err) if !err.is_file_not_found() => {
                        return Err(err).forward::<MergeError>("removing a carried conflict");
                    }
                    _ => {}
                },
                None => {}
            }
            super::report_conflict_file(path.as_str());
        }
        Ok::<_, MergeError>(())
    })
    .await
}

/// Writes the sides of `conflict` beside its file at `path`, the base empty where the text
/// conflicts and the base holds none.
async fn realize_sides(
    operation: &Arc<InstanceWriteOperationImpl>,
    path: &RelativePath,
    conflict: &CarriedConflict,
) -> Result<(), MergeError> {
    for (side, suffix) in [
        (&conflict.base, BASE_SUFFIX),
        (&conflict.mine, MINE_SUFFIX),
        (&conflict.theirs, THEIRS_SUFFIX),
    ] {
        let path = path.append_into_buf(suffix).freeze();
        match side {
            Some(side) => realize_side(operation, &path, side).await?,
            None if suffix == BASE_SUFFIX && conflict.marked.is_some() => operation
                .write_file(&path, bytes::Bytes::new())
                .await
                .forward::<MergeError>("writing the base of a carried conflict")?,
            None => {}
        }
    }
    Ok(())
}

async fn realize_side(
    operation: &Arc<InstanceWriteOperationImpl>,
    path: &RelativePath,
    (repository, node): &Side,
) -> Result<(), MergeError> {
    realize::realize_sidecar_file(
        repository.clone(),
        operation.clone(),
        path,
        *node,
        Arc::default(),
    )
    .await
    .forward::<MergeError>("writing a side of a carried conflict")
}

/// Where the links that replaced folders land, for the tests of each reason a folder stays in
/// conflict.
#[cfg(feature = "test-util")]
pub mod test_util {
    use std::sync::Arc;

    use super::super::FirstReach;
    use super::super::LinkMergeSkipReason;
    use super::FirstReaches;
    use super::IncomingMerge;
    pub use super::Kept;
    use super::Landing;
    use super::MergeError;
    use super::MergeSource;
    use crate::link;
    use crate::lore::Hash;
    use crate::node::Node;
    use crate::repository::RepositoryContext;
    use crate::state::LinkReference;
    use crate::util::path::RelativePath;

    /// How the merge brings in the repository the links link to.
    #[derive(Clone, Copy)]
    pub enum BroughtIn {
        /// At this revision of the branch the links land on.
        Latest(Hash),
        /// At this revision, the branch made for the links to land on.
        MissingBranch(Hash),
        /// Merged, as the links bring it in.
        Merge,
        /// Where a link planned before lands.
        Joins,
    }

    /// The first link of the merge reaching the repository, pinning `signature`, which the merge
    /// merges where `merged`.
    #[derive(Clone, Copy)]
    pub struct Reach {
        pub signature: Hash,
        pub merged: bool,
    }

    /// Where the links land.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Landed {
        At(Hash),
        Merge,
    }

    /// Where `links`, each with whether the merged side holds it, land, as the carry decides. The
    /// merge's sides hold `rows`, brings the repository in by the rows of `brought_in`, and
    /// reaches it as `reach` does.
    pub fn group_landing(
        links: &[(LinkReference, bool)],
        rows: (&[LinkReference], &[LinkReference]),
        brought_in: Option<(BroughtIn, &[LinkReference])>,
        reach: Option<Reach>,
    ) -> Result<Landed, Kept> {
        let merge = brought_in.map(|(merge, rows)| {
            let merge = match merge {
                BroughtIn::Latest(pin) => IncomingMerge::Latest(pin),
                BroughtIn::MissingBranch(pin) => IncomingMerge::MissingBranch(pin),
                BroughtIn::Merge => IncomingMerge::Merge(
                    MergeSource {
                        source_branch: Default::default(),
                        current_branch: Default::default(),
                        revision: Hash::default(),
                        revision_number: 0,
                        current_signature: Hash::default(),
                    },
                    None,
                ),
                BroughtIn::Joins => IncomingMerge::Joins,
            };
            let mounts: Vec<_> = rows
                .iter()
                .map(|row| link::IncomingLink {
                    link_path: String::new(),
                    link_reference: *row,
                    source: link::LinkSource {
                        revision: Hash::default(),
                        node: 0,
                    },
                })
                .collect();
            (merge, mounts)
        });
        let mut reached = FirstReaches::new();
        if let (Some(reach), Some((first, _))) = (reach, links.first()) {
            reached.insert(
                first.repository(),
                FirstReach {
                    holder: None,
                    signature: reach.signature,
                    skipped: (!reach.merged).then_some(LinkMergeSkipReason::AlreadyAtSource),
                    brought_in: false,
                    ..FirstReach::brought_in(String::new())
                },
            );
        }
        let links: Vec<_> = links.iter().map(|(row, on)| (row, *on)).collect();
        super::landing_of(
            &links,
            rows,
            merge
                .as_ref()
                .map(|(merge, mounts)| (merge, mounts.as_slice())),
            &reached,
        )
        .map(|landing| match landing {
            Landing::At(pin) => Landed::At(pin),
            Landing::Merge { .. } => Landed::Merge,
        })
    }

    /// Whether carrying a file whose sides are `base`, `folder` and `link` can conflict.
    pub fn can_conflict(base: Option<&Node>, folder: Option<&Node>, link: Option<&Node>) -> bool {
        super::changed_apart(base, folder, link)
    }

    /// Why a link pinning `pin` of the repository of `link_context` carries nothing, where it
    /// carries nothing for its pin alone.
    pub async fn pin_kept(
        link_context: &Arc<RepositoryContext>,
        pin: Hash,
    ) -> Result<Option<Kept>, MergeError> {
        let mount = RelativePath::new();
        match super::pinned_state((link_context, &mount), pin, &mut Vec::new()).await {
            Ok(_) => Ok(None),
            Err(super::Stop::Kept(kept)) => Ok(Some(kept)),
            Err(super::Stop::Failed(err)) => Err(err),
        }
    }
}
