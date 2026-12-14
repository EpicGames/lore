// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Carrying the changes one branch made inside a folder into the link the other branch replaced
//! the folder with.

use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use futures::TryStreamExt;
use lore_error_set::prelude::*;

use super::FirstReaches;
use super::IncomingLinks;
use super::IncomingMerge;
use super::MergeError;
use super::MergeSource;
use super::PreparedDiff;
use crate::MAX_CONCURRENT_TREE_TASKS;
use crate::branch;
use crate::change;
use crate::change::NodeChange;
use crate::event;
use crate::filter::FilterMode;
use crate::fs::filesystem_provider::InstanceOperation;
use crate::fs::filesystem_provider::InstanceOperationImpl;
use crate::fs::filesystem_provider::with_operation;
use crate::fs::realize;
use crate::immutable;
use crate::link;
use crate::link::Mount;
use crate::lore::Hash;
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
use crate::state::NodeMapping;
use crate::state::State;
use crate::util::path::RelativePath;

/// A folder whose changes the merge carries into the link that replaced it.
pub(super) struct Carry {
    mount: RelativePath,
    link_on_source: bool,
    link_context: Arc<RepositoryContext>,
    planned: Planned,
}

/// What a revision of the linked repository holds where the changes of a folder go.
struct Planned {
    link_state: Arc<State>,
    /// The directories the changes need that the revision lacks, by path in the linked
    /// repository.
    directories: Vec<RelativePath>,
    files: Vec<CarriedFile>,
}

/// A file the folder changed, at its path in the working tree and in the linked repository.
struct CarriedFile {
    path: RelativePath,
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

/// The folders of `diff` whose changes the merge carries into the link that replaced them, taken
/// out of it. Each of the rest stands as the conflict at its mount. Refused where the caller cannot
/// read the link's repository.
///
/// A link carries them where:
/// - [`landing`] finds the revision it lands at, and it is the merge's one link to its repository;
/// - that revision can be read, and holds a file or nothing at each file the folder changed, and a
///   directory or nothing at each directory the folder adds and above each change.
///
/// Where the merge merges the link's repository, the revision is the merged side of that merge,
/// which must leave that side's files there, as [`plan_carry`] checks.
///
/// `sides` are the merge's current and merged sides, one of which holds each link. The working
/// tree is checked here, before the merge writes anything. Where the merged side holds the link,
/// the diff replaces the folder with it, but on a `dry_run`.
pub(super) async fn carried_folders(
    repository: &Arc<RepositoryContext>,
    diff: &mut PreparedDiff,
    sides: (&Arc<State>, &Arc<State>),
    (incoming, reached): (&[IncomingLinks], &FirstReaches),
    dry_run: bool,
) -> Result<Vec<Carry>, MergeError> {
    let folders = std::mem::take(&mut diff.carried_folders);
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let (current_links, source_links) = tokio::try_join!(
        sides.0.link_list(repository.clone()),
        sides.1.link_list(repository.clone())
    )
    .forward::<MergeError>("listing the links of the merge")?;
    let mut carried = Vec::new();
    let (mut replaced, mut conflicted) = (false, false);
    for folder in folders {
        let CarriedFolder {
            mount,
            link_on_source,
            changes,
            conflict,
        } = folder;
        let held_by = if link_on_source { sides.1 } else { sides.0 };
        let link = link::resolve_link_at_path(held_by, repository.clone(), mount.as_str())
            .await
            .forward::<MergeError>("resolving the link that replaced a folder")?;
        let linked = link.link_reference.repository();
        link::require_readable(
            repository,
            (linked, link.link_reference.signature),
            mount.as_str(),
        )
        .await
        .forward::<MergeError>("merging a folder a link replaced")?;
        let alone = current_links
            .iter()
            .chain(&source_links)
            .filter(|row| row.repository() == linked)
            .count()
            == 1;
        let planned = match landing(&link, link_on_source, incoming, reached).filter(|_| alone) {
            Some(landing) => plan_carry(&link, &mount, changes, landing).await?,
            None => None,
        };
        let Some(planned) = planned else {
            lore_debug!("{mount} stays a conflict at the mount");
            diff.conflicts.push(conflict);
            conflicted = true;
            continue;
        };
        if link_on_source {
            let replacing = replacing_folder(repository, sides, &mount).await?;
            if !dry_run {
                diff.changes.extend(replacing);
                replaced = true;
            }
        } else {
            verify_link_files(repository, &link, &mount, &planned).await?;
        }
        carried.push(Carry {
            mount,
            link_on_source,
            link_context: link.link_context,
            planned,
        });
    }
    if replaced {
        change::sort_by_path(&mut diff.changes);
    }
    if conflicted {
        change::sort_conflict_by_path(&mut diff.conflicts);
    }
    Ok(carried)
}

/// Where a link that replaced a folder lands.
#[derive(Clone, Copy)]
enum Landing {
    At(Hash),
    /// At the merge of its repository the merge plans, which merges the links that repository
    /// holds where `nested`.
    Merge {
        source: MergeSource,
        nested: bool,
    },
}

/// Where `link`, which replaced a folder, lands. `None` where it takes the folder's changes in no
/// revision the merge plans: it doesn't follow its parent onto branches, or its repository is
/// merged other than as the link brings it in, `incoming` planning that, `reached` the others.
fn landing(
    link: &link::ResolvedLink,
    link_on_source: bool,
    incoming: &[IncomingLinks],
    reached: &FirstReaches,
) -> Option<Landing> {
    if !link.link_reference.follows_parent() {
        return None;
    }
    let linked = link.link_reference.repository();
    if !link_on_source {
        let merged = reached
            .get(&linked)
            .is_some_and(|first| first.skipped.is_none());
        return (!merged).then_some(Landing::At(link.link_reference.signature));
    }
    match &incoming
        .iter()
        .find(|links| links.link_context.id == linked)?
        .merge
    {
        IncomingMerge::Latest(pin) | IncomingMerge::MissingBranch(pin) => Some(Landing::At(*pin)),
        IncomingMerge::Merge(source, nested) => Some(Landing::Merge {
            source: *source,
            nested: nested.is_some(),
        }),
        IncomingMerge::Joins => None,
    }
}

/// The changes that replace the folder at `mount` with the link the merged side holds there,
/// checked against the working tree.
async fn replacing_folder(
    repository: &Arc<RepositoryContext>,
    (state_current, state_source): (&Arc<State>, &Arc<State>),
    mount: &RelativePath,
) -> Result<Vec<NodeChange>, MergeError> {
    let mut changes = stage::mount_changes(repository, state_current, state_source, mount)
        .await
        .forward::<MergeError>("replacing the folder with the link")?;
    let current = NodeMapping::root(repository.clone(), state_current.clone());
    super::verify_working_tree(repository, &current, None, &mut changes, &mut []).await?;
    Ok(changes)
}

/// Refuses the merge where the working tree holds a local change to a file of `link` that
/// `planned` writes.
async fn verify_link_files(
    repository: &Arc<RepositoryContext>,
    link: &link::ResolvedLink,
    mount: &RelativePath,
    planned: &Planned,
) -> Result<(), MergeError> {
    let link_mapping = |path: &RelativePath, node| NodeMapping {
        repository: link.link_context.clone(),
        state: planned.link_state.clone(),
        path: path.clone(),
        node,
    };
    let mut changes: Vec<NodeChange> = planned
        .files
        .iter()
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
    let current = NodeMapping {
        path: mount.clone(),
        ..link_mapping(mount, link.link_node.child)
    };
    super::verify_working_tree(repository, &current, None, &mut changes, &mut []).await
}

/// What the revision of the linked repository `link` lands at holds where `changes` go, those of
/// the folder it replaced at `mount`, with the nodes below each folder they add: the merged side
/// of a merge it lands at. `None` where a revision can't be read or doesn't take them, or the merge
/// leaves other than its merged side's files there.
async fn plan_carry(
    link: &link::ResolvedLink,
    mount: &RelativePath,
    mut changes: Vec<NodeChange>,
    landing: Landing,
) -> Result<Option<Planned>, MergeError> {
    let link_context = &link.link_context;
    let (pin, merge) = match landing {
        Landing::At(pin) => (pin, None),
        Landing::Merge { source, nested } => {
            // Boxed, as is the check below: a cold path, run once a carried folder.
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
            if base == source.revision && !nested {
                (source.current_signature, None)
            } else {
                (source.revision, Some((source.current_signature, base)))
            }
        }
    };
    let own_pin = link.link_reference.signature;
    let Some(link_state) = readable(link_context, pin).await? else {
        return Ok(None);
    };
    // The link names the subtree it mounts by a node of its own pin.
    let pinned = if pin == own_pin {
        Some(link_state.clone())
    } else {
        readable(link_context, own_pin).await?
    };
    let Some(pinned) = pinned else {
        return Ok(None);
    };
    let mounted = Mount::of_link(link_context, &pinned, link.link_node.child, mount.clone())
        .await
        .forward::<MergeError>("resolving the path the link exposes")?;
    let added = added_below(&changes).await?;
    changes.extend(added);
    let Some(planned) = plan(link_context, link_state, &mounted, &changes).await? else {
        return Ok(None);
    };
    let Some((onto, base)) = merge else {
        return Ok(Some(planned));
    };
    let takes_merged = Box::pin(takes_merged(
        link_context,
        (onto, base),
        (&mounted, &changes),
        &planned,
    ))
    .await?;
    Ok(takes_merged.then_some(planned))
}

/// Whether a merge of the linked repository landing on `onto` from `base` takes the side
/// `planned` holds where `changes` go: where `onto` holds what that side or `base` does, so a
/// resolve to the link's side, the merge's other parent, restores the file the carry merged with.
async fn takes_merged(
    link_context: &Arc<RepositoryContext>,
    (onto, base): (Hash, Hash),
    (mounted, changes): (&Mount, &[NodeChange]),
    planned: &Planned,
) -> Result<bool, MergeError> {
    let (onto, base) =
        tokio::try_join!(readable(link_context, onto), readable(link_context, base))?;
    let (Some(onto), Some(base)) = (onto, base) else {
        return Ok(false);
    };
    let (onto, base) = tokio::try_join!(
        plan(link_context, onto, mounted, changes),
        plan(link_context, base, mounted, changes)
    )?;
    Ok(onto.is_some_and(|onto| {
        base.is_some_and(|base| onto.holds_alike(&base)) || onto.holds_alike(planned)
    }))
}

/// The linked repository's revision `pin`, `None` where it holds no revision there the merge can
/// read, rather than for a fault the merge reports.
async fn readable(
    link_context: &Arc<RepositoryContext>,
    pin: Hash,
) -> Result<Option<Arc<State>>, MergeError> {
    match State::deserialize(link_context.clone(), pin).await {
        Ok(state) => Ok(Some(state)),
        Err(err)
            if err.is_revision_not_found()
                || err.is_address_not_found()
                || err.is_payload_not_found()
                || err.is_not_authorized()
                || err.is_not_authenticated() =>
        {
            Ok(None)
        }
        Err(err) => Err(err).forward::<MergeError>("reading the link's pin"),
    }
}

/// What `link_state`, a revision of the linked repository `mounted` exposes, holds where
/// `changes` go, `None` where it holds a directory, a link or a conflict at a file they change, a
/// file or a link at a directory they add, or other than a directory above one.
async fn plan(
    link_context: &Arc<RepositoryContext>,
    link_state: Arc<State>,
    mounted: &Mount,
    changes: &[NodeChange],
) -> Result<Option<Planned>, MergeError> {
    // Collected first, as a stream mapping borrowed changes isn't `Send` for every lifetime.
    let located: Vec<_> = changes
        .iter()
        .map(|change| locate(link_context, &link_state, mounted, change))
        .collect();
    let located: Vec<Located> = futures::stream::iter(located)
        .buffered(MAX_CONCURRENT_TREE_TASKS)
        .try_collect()
        .await?;

    let mut checked = HashSet::new();
    let mut directories = Vec::new();
    let mut files = Vec::with_capacity(changes.len());
    for (change, located) in changes.iter().zip(located) {
        let Located {
            link_path,
            held,
            base,
            folder,
        } = located;
        let below = (link_context, &link_state, &link_path);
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
            link_path,
            base,
            folder,
            incoming: change.to.clone(),
            link,
            link_id,
        });
    }
    directories.sort_by(|one, other| one.as_str().cmp(other.as_str()));
    Ok(Some(Planned {
        link_state,
        directories,
        files,
    }))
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

/// A change of the folder, with where it goes in the linked repository and what is there.
struct Located {
    link_path: RelativePath,
    held: Held,
    base: Option<Side>,
    folder: Option<Side>,
}

async fn locate(
    link_context: &Arc<RepositoryContext>,
    link_state: &Arc<State>,
    mounted: &Mount,
    change: &NodeChange,
) -> Result<Located, MergeError> {
    let link_path = mounted
        .source_of(change.path())
        .ok_or_else(|| MergeError::internal("carrying a change outside the folder"))?;
    let (held, base, folder) = tokio::try_join!(
        held_at(link_context, link_state, &link_path),
        file_of(&change.from),
        file_of(&change.to)
    )?;
    Ok(Located {
        link_path,
        held,
        base,
        folder,
    })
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

/// What [`carry_into_link`] did: the link's node, `None` on a dry run, and whether a conflict is
/// left.
pub(super) struct CarriedInto {
    pub(super) node: Option<NodeID>,
    pub(super) conflicted: bool,
}

/// Carries `carry` into the link `state_staged`, the merge's staged state, holds at its mount:
/// three-way merges each file the folder changed with the file the link holds at the same path
/// below the subtree it mounts, the folder at the merge's base as the base, stages the result in
/// the linked repository, and pins the link at it, realized in the working tree. A file both
/// changed apart is staged in conflict, with its sides beside it and markers where it is text.
/// Adds the link's rollback row to `entries` where it holds none, and reports the files as a
/// merge of the linked repository does. A `dry_run` only reports them.
pub(super) async fn carry_into_link(
    repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_staged: &Arc<State>,
    carry: Carry,
    entries: &mut Vec<LinkMergeEntry>,
    dry_run: bool,
) -> Result<CarriedInto, MergeError> {
    let Carry {
        mount,
        link_on_source,
        link_context,
        mut planned,
    } = carry;
    let mount = &mount;
    if dry_run {
        let carried = carry_files(&link_context, &planned, link_on_source, true).await?;
        for conflict in &carried.conflicts {
            super::report_conflict_file(conflict.path.as_str());
        }
        report_counts(&carried, planned.link_state.revision());
        return Ok(CarriedInto {
            node: None,
            conflicted: !carried.conflicts.is_empty(),
        });
    }
    let link::ResolvedLink {
        link_node,
        link_reference,
        local_node,
        ..
    } = link::resolve_link_at_path(state_staged, repository.clone(), mount.as_str())
        .await
        .forward_with::<MergeError, _>(|| format!("link not found: {mount}"))?;
    // A link whose repository the merge merged lands at that merge, which holds what `planned`
    // does where the folder's changes go, as `plan_carry` checked.
    if link_reference.signature != planned.link_state.revision() {
        planned.link_state = State::deserialize(link_context.clone(), link_reference.signature)
            .await
            .forward::<MergeError>("reading the merge of the link's repository")?;
    }
    let link_state = &planned.link_state;
    link_state.reparent_onto(link_state.committed_revision());
    for directory in &planned.directories {
        stage_node(
            &link_context,
            link_state,
            directory,
            Node {
                flags: NodeFlags::StagedMerge.bits(),
                ..Node::default()
            },
        )
        .await?;
    }
    let carried = carry_files(&link_context, &planned, link_on_source, false).await?;
    let conflicted = !carried.conflicts.is_empty();
    if !carried.staged() && planned.directories.is_empty() {
        return Ok(CarriedInto {
            node: Some(local_node),
            conflicted,
        });
    }
    if conflicted {
        link_state.set_merge_conflict();
    }
    let signature = link_state
        .serialize(link_context.clone(), token)
        .await
        .forward::<MergeError>("serializing the link's staged state")?;
    // Recorded before the link is realized, so that a failure from here leaves abort the row to
    // roll the link back through. The link's anchor follows the merge's, which names the link.
    if !entries
        .iter()
        .any(|entry| !entry.is_conflict() && entry.local_node == local_node)
    {
        entries.push(LinkMergeEntry::rollback(link_reference));
    }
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
    link::stage_link_pin(
        repository.clone(),
        state_staged,
        &link_context,
        mount.clone(),
        link_node,
        link_reference.signature,
        signature,
        link_reference.branch,
        link::LinkMountSource::SamePath,
        link::LinkPinRealize::WorkingTree,
    )
    .await
    .forward_with::<MergeError, _>(|| format!("pinning the link at {mount}"))?;
    report_counts(&carried, signature);
    realize_carried_conflicts(repository, carried.conflicts).await?;
    Ok(CarriedInto {
        node: Some(local_node),
        conflicted,
    })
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

/// Reports the files a carry staged in the linked repository at `signature`, as a merge of it
/// does.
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

/// Carries each file of `planned` into its link, staging nothing on a `dry_run`.
async fn carry_files(
    link_context: &Arc<RepositoryContext>,
    planned: &Planned,
    link_on_source: bool,
    dry_run: bool,
) -> Result<CarriedFiles, MergeError> {
    // Collected first, as `plan` does.
    let carrying: Vec<_> = planned
        .files
        .iter()
        .map(|file| {
            carry_file(
                link_context,
                &planned.link_state,
                file,
                link_on_source,
                dry_run,
            )
        })
        .collect();
    let mut carrying = futures::stream::iter(carrying).buffer_unordered(MAX_CONCURRENT_TREE_TASKS);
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

/// A file the folder and the link changed apart, at its path in the working tree, with the sides
/// of its merge, this branch's as mine.
struct CarriedConflict {
    path: RelativePath,
    base: Option<Side>,
    mine: Option<Side>,
    theirs: Option<Side>,
    /// The file merged as text with markers, stored in the link, `None` where a side is no text
    /// or on a dry run.
    marked: Option<Side>,
}

/// Carries `file` into `link_state`, the linked repository's staged state: the folder's side
/// where the link holds the base's, the text merge where both changed it and that merges, or a
/// conflict, staged as this branch's side, otherwise. A path the view excludes takes the merged
/// branch's side, as the working tree holds no file to resolve. A `dry_run` stages nothing.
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
    let excluded = link_context
        .filter
        .excludes_tree(&file.path, false, FilterMode::View);
    if Node::alike(side_node(&file.base), link) || (excluded && !link_on_source) {
        if !dry_run {
            take_folder(link_context, link_state, file).await?;
        }
        return Ok(Carried::Taken {
            deleted: file.folder.is_none(),
        });
    }
    if excluded {
        return Ok(Carried::Nothing);
    }

    let (mine, theirs) = if link_on_source {
        (file.folder.clone(), file.link.clone())
    } else {
        (file.link.clone(), file.folder.clone())
    };
    let merged = match (&mine, &theirs) {
        (Some(mine), Some(theirs)) => {
            let base = file.base.as_ref().map(stored);
            crate::merge::merge3_stored(base, stored(mine), stored(theirs), TextRules::Exact)
                .await
                .forward::<MergeError>("merging a carried file as text")?
                .map(|merged| (merged, (mine.1.mode, theirs.1.mode)))
        }
        _ => None,
    };
    let marked = match merged {
        Some((Ok(merged), modes)) => {
            if !dry_run {
                stage_merged(link_context, link_state, file, merged, modes).await?;
            }
            return Ok(Carried::Merged);
        }
        // Stored, so the merge holds no conflict's text in memory until it is written.
        Some((Err(marked), _)) if !dry_run => {
            let like = mine.as_ref().map_or_else(Node::default, |(_, node)| *node);
            let node = crate::merge::store_text(link_context, like, marked)
                .await
                .forward::<MergeError>("storing a carried conflict in the link")?;
            Some((link_context.clone(), node))
        }
        Some((Err(_), _)) | None => None,
    };
    if !dry_run {
        let (staged, flags) = match (&mine, &theirs) {
            (Some(mine), _) => (mine, NodeFlags::StagedMergeConflict),
            (None, Some(theirs)) => (
                theirs,
                NodeFlags::StagedMergeConflict | NodeFlags::StagedDelete,
            ),
            (None, None) => return Ok(Carried::Nothing),
        };
        let node = into_link(link_context, staged, side_node(&file.link)).await?;
        stage_file(link_context, link_state, &file.link_path, node, flags).await?;
    }
    Ok(Carried::Conflict(Box::new(CarriedConflict {
        path: file.path.clone(),
        base: file.base.clone(),
        mine,
        theirs,
        marked,
    })))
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
            .forward::<MergeError>("staging a delete in the link")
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

/// Writes each of `conflicts` in the working tree as a merge leaves a conflict: the sides beside
/// the file, the file merged with markers where it is text, and removed where this branch holds
/// none.
async fn realize_carried_conflicts(
    repository: &Arc<RepositoryContext>,
    conflicts: Vec<CarriedConflict>,
) -> Result<(), MergeError> {
    if conflicts.is_empty() {
        return Ok(());
    }
    with_operation(repository.file_system(), async |operation| {
        for conflict in &conflicts {
            realize_sides(&operation, conflict).await?;
            match &conflict.marked {
                Some(marked) => realize_side(&operation, &conflict.path, marked).await?,
                None if conflict.mine.is_none() => match operation.remove(&conflict.path).await {
                    Err(err) if !err.is_file_not_found() => {
                        return Err(err).forward::<MergeError>("removing a carried conflict");
                    }
                    _ => {}
                },
                None => {}
            }
            super::report_conflict_file(conflict.path.as_str());
        }
        Ok::<_, MergeError>(())
    })
    .await
}

/// Writes the sides of `conflict` beside its file, the base empty where the text conflicts and
/// the base holds none.
async fn realize_sides(
    operation: &Arc<InstanceOperationImpl>,
    conflict: &CarriedConflict,
) -> Result<(), MergeError> {
    for (side, suffix) in [
        (&conflict.base, BASE_SUFFIX),
        (&conflict.mine, MINE_SUFFIX),
        (&conflict.theirs, THEIRS_SUFFIX),
    ] {
        let path = conflict.path.append_into_buf(suffix).freeze();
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
    operation: &Arc<InstanceOperationImpl>,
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
