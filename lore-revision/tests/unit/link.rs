// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use lore_base::error::Cancelled;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::link::*;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::diff3_collect;
use lore_revision::state::Clear;
use lore_revision::state::LinkMergeEntry;
use lore_revision::state::LinkPin;
use lore_revision::state::LinkReference;
use lore_revision::state::MAX_LINK_COUNT;
use lore_revision::state::Mark;
use lore_revision::state::NodeMapping;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::util::path::RelativePath;
use lore_storage::StoreError;
use lore_storage::hash::hash_string;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::TempDir;
use crate::helper::cancellable_test_execution;
use crate::helper::committed_repository;
use crate::helper::default_repository_creation_args;
use crate::helper::in_memory;
use crate::helper::in_memory::Linked;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::link_node;
use crate::helper::in_memory::linked_revision;
use crate::helper::in_memory::linked_revision_storing;
use crate::helper::listed_paths;
use crate::helper::node_at;
use crate::helper::recorded;
use crate::helper::relative_path;
use crate::helper::stage_mounts;
use crate::helper::store_list_of_one_hole;
use crate::helper::test_filter;
use crate::helper::warning_messages;

fn link(link_repository_id: RepositoryId, link_node_id: NodeID) -> LinkContext {
    LinkContext {
        link_repository_id,
        link_node_id,
        parent_repository_id: RepositoryId::from([9; 16]),
        link_state: State::new(),
    }
}

/// A node change marks the links into the linked repository it is in, and
/// nothing when it is in the top-level repository, even for a link whose
/// target has the top-level repository's id.
#[tokio::test]
async fn only_a_node_change_in_a_linked_repository_marks_links() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let top_level = RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            );
            let linked = top_level.to_link_context(RepositoryId::from([1; 16])).await;

            let tracker = LinkTracker::new();
            tracker.add_link(link(top_level.id, 10));
            tracker.add_link(link(linked.id, 20));

            tracker.on_node_changed(&top_level);
            assert!(
                !tracker.has_modifications(),
                "a change in the top-level repository marked a link"
            );

            tracker.on_node_changed(&linked);
            assert_eq!(
                tracker.get_links_needing_rehash(),
                vec![link(linked.id, 20)]
            );
        })
        .await;
}

/// Per-link work past the limit runs at most the limit at a time, and every result comes back in
/// order.
#[tokio::test]
async fn link_work_past_the_limit_runs_the_limit_at_a_time() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let in_flight = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let count = MAX_CONCURRENT_LINK_TASKS * 2 + 1;
    let work = (0..count)
        .map(|index| {
            let (in_flight, peak) = (&in_flight, &peak);
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::task::yield_now().await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, ()>(index)
            }
        })
        .collect();

    let results = try_join_links(work).await.expect("no work fails");

    assert_eq!(results, (0..count).collect::<Vec<_>>());
    assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_LINK_TASKS);
}

/// The first error starts no more link work and is returned once the work in flight finishes.
#[tokio::test]
async fn link_work_failing_finishes_the_work_in_flight_and_starts_no_more() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    let (started, finished) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let work = (0..MAX_CONCURRENT_LINK_TASKS * 2)
        .map(|index| {
            let (started, finished) = (&started, &finished);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                if index == 0 {
                    return Err(index);
                }
                tokio::task::yield_now().await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(index)
            }
        })
        .collect();

    assert_eq!(try_join_links(work).await, Err(0));
    assert_eq!(started.load(Ordering::SeqCst), MAX_CONCURRENT_LINK_TASKS);
    assert_eq!(
        finished.load(Ordering::SeqCst),
        MAX_CONCURRENT_LINK_TASKS - 1
    );
}

/// The repository the merged link points at.
fn merged() -> RepositoryId {
    RepositoryId::from([1; 16])
}

/// The branch a row following the parent's branch stores.
fn tracking() -> BranchId {
    BranchId::default()
}

/// A state holding each of `links`: its path, the repository it links, the branch its row
/// stores, and whether the merge staged its delete, which leaves the node without a row. Answers
/// the state and each link's node.
async fn state_linking(
    repository: &Arc<RepositoryContext>,
    links: &[(&str, RepositoryId, BranchId, bool)],
) -> (Arc<State>, Vec<NodeID>) {
    let state = State::new();
    let mut nodes = Vec::with_capacity(links.len());
    for &(path, link_repository, branch, deleted) in links {
        let (directory_name, name) = path.split_once('/').expect("a link below a directory");
        let parent = match state
            .find_node_link(repository.clone(), directory_name)
            .await
        {
            Ok(found) if found.is_valid() => found.node,
            _ => {
                add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    directory(directory_name),
                    directory_name,
                )
                .await
            }
        };
        let node = link_node(name, link_repository, Hash::from_u64(0x11));
        if deleted {
            let node = state
                .node_add(repository.clone(), parent, node, name)
                .await
                .expect("adding the link node");
            state
                .node_mark(
                    repository,
                    node,
                    Mark::staged(NodeFlags::StagedDelete, true),
                )
                .await
                .expect("staging the delete of the link node");
            nodes.push(node);
            continue;
        }
        let node = add(&state, repository.clone(), parent, node, name).await;
        state
            .link_add(
                repository.clone(),
                link_repository,
                branch,
                Hash::from_u64(0x11),
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
        nodes.push(node);
    }
    (state, nodes)
}

/// Where a merge leaving `staged` holds the link to [`merged`] at the node of `staged`'s first
/// link, merged on `branch`, or on the parent's branch where `None`, once the merge renames the
/// node at `moved.0` to `moved.1`, where given.
async fn merged_link_stands(
    staged: &[(&str, RepositoryId, BranchId, bool)],
    branch: Option<BranchId>,
    moved: Option<(&str, &str)>,
) -> Option<String> {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let parent_branch = branch_id();
    let (state, nodes) = state_linking(&repository, staged).await;
    if let Some((path, name)) = moved {
        let node = node_at(&repository, &state, path).await;
        let parent = state
            .node(repository.clone(), node)
            .await
            .expect("loading the moved node")
            .parent;
        let permit = state.moves_permit().await.expect("the moves permit");
        state
            .node_move_staged(
                repository.clone(),
                node,
                parent,
                (name, hash_string(name)),
                &permit,
                false,
            )
            .await
            .expect("moving the node");
    }
    merged_link_path(
        &repository,
        &LinkRows::read(&state, repository.clone())
            .await
            .expect("listing the links"),
        nodes[0],
        merged(),
        branch.unwrap_or(parent_branch),
        parent_branch,
    )
    .await
    .expect("looking up the merged link")
    .map(|path| path.as_str().to_string())
}

/// A merged link, tracking or pinned, that the merge leaves at its path stands there, and one the
/// merge renames, or carries along with the directory above it, stands where the move put it.
#[tokio::test]
async fn a_merged_link_stands_where_the_merge_leaves_its_node() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let pinned = branch_id();
            for (moved, path) in [
                (None, "libs/old"),
                (Some(("libs/old", "Old")), "libs/Old"),
                (Some(("libs", "vendor")), "vendor/old"),
            ] {
                for (stored, branch) in [(tracking(), None), (pinned, Some(pinned))] {
                    assert_eq!(
                        merged_link_stands(
                            &[
                                ("libs/old", merged(), stored, false),
                                ("libs/new", merged(), tracking(), false),
                            ],
                            branch,
                            moved,
                        )
                        .await
                        .as_deref(),
                        Some(path),
                        "a merged link on {branch:?} must stand at {path}"
                    );
                }
            }
        })
        .await;
}

/// A merged link whose delete the merge staged, whose row the merge left on another branch,
/// tracking or pinned, or whose node now links another repository, stands nowhere.
#[tokio::test]
async fn a_merged_link_the_merge_removes_or_replaces_stands_nowhere() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let pinned = branch_id();
            for (staged, branch) in [
                (vec![("libs/old", merged(), tracking(), true)], None),
                (vec![("libs/old", merged(), pinned, true)], Some(pinned)),
                (vec![("libs/old", merged(), branch_id(), false)], None),
                (
                    vec![("libs/old", merged(), tracking(), false)],
                    Some(pinned),
                ),
                (
                    vec![("libs/old", RepositoryId::from([2; 16]), tracking(), false)],
                    None,
                ),
            ] {
                assert_eq!(
                    merged_link_stands(&staged, branch, None).await,
                    None,
                    "a merged link on {branch:?} must stand nowhere in {staged:?}"
                );
            }
        })
        .await;
}

/// A merge brings in each following link of the merged side at a path where neither the side it
/// merges into nor the base links the same repository, grouped by repository.
#[tokio::test]
async fn a_merge_brings_in_the_following_links_only_the_merged_side_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let other = RepositoryId::from([2; 16]);
            let (target, _) = state_linking(
                &repository,
                &[
                    ("libs/kept", merged(), tracking(), false),
                    ("libs/replaced", merged(), tracking(), false),
                ],
            )
            .await;
            let (base, _) = state_linking(
                &repository,
                &[
                    ("libs/kept", merged(), tracking(), false),
                    ("libs/removed", merged(), tracking(), false),
                ],
            )
            .await;
            let (source, _) = state_linking(
                &repository,
                &[
                    ("libs/kept", merged(), tracking(), false),
                    ("libs/removed", merged(), tracking(), false),
                    ("libs/replaced", other, tracking(), false),
                    ("libs/pinned", merged(), branch_id(), false),
                    ("libs/new", merged(), tracking(), false),
                    ("vendor/new", merged(), tracking(), false),
                ],
            )
            .await;
            let libs = node_at(&repository, &source, "libs").await;
            let vendored = add(
                &source,
                repository.clone(),
                libs,
                link_node("vendored", merged(), Hash::from_u64(0x11)),
                "vendored",
            )
            .await;
            source
                .link_add(
                    repository.clone(),
                    merged(),
                    tracking(),
                    Hash::from_u64(0x11),
                    vendored,
                    LinkFlags::DisableAutoFollow,
                )
                .await
                .expect("registering the link");

            let mut incoming: Vec<(RepositoryId, Vec<String>)> =
                incoming_following_links(&repository, &target, &base, &source)
                    .await
                    .expect("finding the incoming links")
                    .into_iter()
                    .map(|(link_id, mounts)| {
                        let mut paths: Vec<String> =
                            mounts.into_iter().map(|mount| mount.link_path).collect();
                        paths.sort();
                        (link_id, paths)
                    })
                    .collect();
            incoming.sort();

            let mut expected = vec![
                (
                    merged(),
                    vec!["libs/new".to_string(), "vendor/new".to_string()],
                ),
                (other, vec!["libs/replaced".to_string()]),
            ];
            expected.sort();
            assert_eq!(incoming, expected);
        })
        .await;
}

/// A merge keeps each repository the side it merges into links, at the pin it holds there, but at a
/// path where the base links it and the merged side removed it.
#[tokio::test]
async fn a_merge_keeps_the_repositories_linked_but_where_the_merged_side_removes_them() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (removed, added) = (RepositoryId::from([2; 16]), RepositoryId::from([3; 16]));
            let (target, nodes) = state_linking(
                &repository,
                &[
                    ("libs/kept", merged(), tracking(), false),
                    ("libs/removed", removed, tracking(), false),
                    ("libs/added", added, tracking(), false),
                ],
            )
            .await;
            target
                .link_update(
                    repository.clone(),
                    merged(),
                    tracking(),
                    Hash::from_u64(0x22),
                    nodes[0],
                )
                .await
                .expect("repinning the kept link");
            let (base, _) = state_linking(
                &repository,
                &[
                    ("libs/kept", merged(), tracking(), false),
                    ("libs/removed", removed, tracking(), false),
                ],
            )
            .await;
            let (source, _) =
                state_linking(&repository, &[("libs/kept", merged(), tracking(), false)]).await;

            let kept = repositories_the_merge_keeps(&repository, &target, &base, &source)
                .await
                .expect("finding the repositories the merge keeps");

            assert_eq!(
                kept,
                [
                    (merged(), Hash::from_u64(0x22)),
                    (added, Hash::from_u64(0x11))
                ]
                .into()
            );
        })
        .await;
}

/// How the merged branch changes the revision holding a link at `libs/old`.
#[derive(Debug, Clone, Copy)]
enum SourceEdit {
    /// Deletes the link.
    DeleteLink,
    /// Deletes the link and links another repository at its path.
    ReplaceLink,
    /// Deletes `libs`.
    DeleteDirectory,
    /// Moves `libs` to `vendor`.
    MoveDirectory,
    /// Renames `libs` to `Libs`.
    RenameDirectoryInCase,
    /// Renames the link to `libs/Old`.
    RenameLinkInCase,
    /// Adds a file beside the link.
    AddFile,
}

/// Whether the diff of a merge whose merged branch makes `edit` on a base linking a repository at
/// `libs/old`, and whose current branch links it again at `libs/new`, deletes the link at `path`.
///
/// The linked repositories are new to each call: content committed to the same repository and
/// address from two stores at once shares one upload, which the store that didn't take it lacks.
async fn diff_deletes(edit: SourceEdit, path: &'static str) -> bool {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let merged = RepositoryId::from(uuid::Uuid::now_v7());
    let other = RepositoryId::from(uuid::Uuid::now_v7());
    let pin = linked_revision(&repository, merged).await;
    let base_state = State::new();
    let libs = add(
        &base_state,
        repository.clone(),
        ROOT_NODE,
        directory("libs"),
        "libs",
    )
    .await;
    add(
        &base_state,
        repository.clone(),
        libs,
        link_node("old", merged, pin),
        "old",
    )
    .await;
    let base = in_memory::commit(&repository, &base_state, Hash::default(), branch_id()).await;

    let source_state = in_memory::revision_state(&repository, base).await;
    let link = node_at(&repository, &source_state, "libs/old").await;
    let libs = node_at(&repository, &source_state, "libs").await;
    match edit {
        SourceEdit::DeleteLink | SourceEdit::ReplaceLink => {
            source_state
                .node_delete(repository.clone(), link)
                .await
                .expect("deleting the link");
            if let SourceEdit::ReplaceLink = edit {
                let other_pin = linked_revision(&repository, other).await;
                add(
                    &source_state,
                    repository.clone(),
                    libs,
                    link_node("old", other, other_pin),
                    "old",
                )
                .await;
            }
        }
        SourceEdit::DeleteDirectory => {
            source_state
                .node_delete(repository.clone(), libs)
                .await
                .expect("deleting the directory");
        }
        SourceEdit::MoveDirectory
        | SourceEdit::RenameDirectoryInCase
        | SourceEdit::RenameLinkInCase => {
            let (node, parent, name) = match edit {
                SourceEdit::MoveDirectory => (libs, ROOT_NODE, "vendor"),
                SourceEdit::RenameDirectoryInCase => (libs, ROOT_NODE, "Libs"),
                _ => (link, libs, "Old"),
            };
            let permit = source_state.moves_permit().await.expect("the moves permit");
            source_state
                .node_move_staged(
                    repository.clone(),
                    node,
                    parent,
                    (name, hash_string(name)),
                    &permit,
                    false,
                )
                .await
                .expect("moving the node");
        }
        SourceEdit::AddFile => {
            add(
                &source_state,
                repository.clone(),
                libs,
                in_memory::file("beside.txt"),
                "beside.txt",
            )
            .await;
        }
    }
    let source = in_memory::commit(&repository, &source_state, base, branch_id()).await;

    let target_state = in_memory::revision_state(&repository, base).await;
    let libs = node_at(&repository, &target_state, "libs").await;
    add(
        &target_state,
        repository.clone(),
        libs,
        link_node("new", merged, pin),
        "new",
    )
    .await;
    let target = in_memory::commit(&repository, &target_state, base, branch_id()).await;

    let mut changes = diff3_collect(repository.clone(), base, source, target, None, true)
        .await
        .expect("diffing the revisions")
        .changes;
    lore_revision::change::sort_by_path(&mut changes);
    merge_deletes_link(&changes, path, merged)
}

/// A link deleted, deleted and replaced at its path by a link to another repository, or below a
/// directory deleted or moved elsewhere is one the merge's diff deletes: a move carries no
/// identity of a link below the moved directory, so the diff deletes it and adds another.
#[tokio::test]
async fn a_link_the_merged_branch_deletes_is_deleted_by_the_diff() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for edit in [
                SourceEdit::DeleteLink,
                SourceEdit::ReplaceLink,
                SourceEdit::DeleteDirectory,
                SourceEdit::MoveDirectory,
            ] {
                assert!(
                    diff_deletes(edit, "libs/old").await,
                    "the diff must delete the link after {edit:?}"
                );
            }
        })
        .await;
}

/// A link the merged branch renames in case, or that moves with a directory it renames in case,
/// moves; one beside which it adds a file stays; and one the current branch added after branching
/// is no change of the merged branch: the diff deletes none of them.
#[tokio::test]
async fn a_link_the_merged_branch_moves_keeps_or_never_held_is_not_deleted_by_the_diff() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for (edit, path) in [
                (SourceEdit::RenameDirectoryInCase, "libs/old"),
                (SourceEdit::RenameLinkInCase, "libs/old"),
                (SourceEdit::AddFile, "libs/old"),
                (SourceEdit::AddFile, "libs/new"),
            ] {
                assert!(
                    !diff_deletes(edit, path).await,
                    "the diff must not delete the link at {path} after {edit:?}"
                );
            }
        })
        .await;
}

/// How a side of a merge changes the link at `libs/old` of a base linking it.
#[derive(Debug, Clone, Copy)]
enum LinkEdit {
    /// Adds a file at the root and leaves the link.
    Keep,
    Remove,
    /// Deletes `libs`, the directory holding the link.
    RemoveDirectory,
    /// Removes the link and links its repository at `libs/new`.
    MoveElsewhere,
    /// Pins the link to another revision of its repository.
    Repin,
    /// Has the link's row name another branch, at the same pin.
    ChangeBranch,
    /// Has the link's row stop following its parent's branch.
    ChangeFlags,
}

/// Commits `edit` on a revision of `base`, where `link` and `libs` are the link and the directory
/// holding it.
async fn commit_link_edit(
    repository: &Arc<RepositoryContext>,
    base: Hash,
    (link, libs): (NodeID, NodeID),
    (merged, pin): (RepositoryId, Hash),
    edit: LinkEdit,
) -> Hash {
    let state = in_memory::revision_state(repository, base).await;
    let remove = async |node| {
        state
            .node_delete(repository.clone(), node)
            .await
            .expect("deleting the node");
        state
            .link_remove(repository.clone(), merged, link)
            .await
            .expect("removing the link's row");
    };
    match edit {
        LinkEdit::Keep => {
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::file("beside.txt"),
                "beside.txt",
            )
            .await;
        }
        LinkEdit::Remove => remove(link).await,
        LinkEdit::RemoveDirectory => remove(libs).await,
        LinkEdit::MoveElsewhere => {
            remove(link).await;
            let moved = add(
                &state,
                repository.clone(),
                libs,
                link_node("new", merged, pin),
                "new",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    merged,
                    tracking(),
                    pin,
                    moved,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering the moved link");
        }
        LinkEdit::Repin => {
            let linked = repository.to_link_context(merged).await;
            let linked_state = in_memory::revision_state(&linked, pin).await;
            add(
                &linked_state,
                linked.clone(),
                ROOT_NODE,
                in_memory::file("m.txt"),
                "m.txt",
            )
            .await;
            let repin = in_memory::commit(&linked, &linked_state, pin, branch_id()).await;
            state
                .node_set_link_target(
                    repository,
                    link,
                    LinkPin::Whole {
                        address: Address {
                            hash: repin,
                            context: Context::from(merged),
                        },
                        child: ROOT_NODE,
                    },
                )
                .await
                .expect("repinning the link");
            state
                .link_update(repository.clone(), merged, tracking(), repin, link)
                .await
                .expect("repinning the link's row");
        }
        LinkEdit::ChangeBranch => {
            state
                .link_update(repository.clone(), merged, branch_id(), pin, link)
                .await
                .expect("naming another branch in the link's row");
        }
        LinkEdit::ChangeFlags => {
            let row = state
                .link_find(repository.clone(), merged, link)
                .await
                .expect("the link's row");
            state
                .link_replace(
                    repository.clone(),
                    LinkReference {
                        flags: LinkFlags::DisableAutoFollow.bits(),
                        ..row
                    },
                )
                .await
                .expect("fixing the link's row");
        }
    }
    in_memory::commit(repository, &state, base, branch_id()).await
}

/// The diff, at `path` or of the whole trees, of a merge whose merged branch makes `source` and
/// whose current branch makes `target` on a base linking a repository at `libs/old`. Answers the
/// diff and the linked repository.
async fn diff_of_link_edits(
    source: LinkEdit,
    target: LinkEdit,
    path: Option<&str>,
) -> (
    lore_revision::revision::DiffResult,
    RepositoryId,
    Arc<RepositoryContext>,
) {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let merged = RepositoryId::from(uuid::Uuid::now_v7());
    let pin = linked_revision(&repository, merged).await;
    let base_state = State::new();
    let libs = add(
        &base_state,
        repository.clone(),
        ROOT_NODE,
        directory("libs"),
        "libs",
    )
    .await;
    let link = add(
        &base_state,
        repository.clone(),
        libs,
        link_node("old", merged, pin),
        "old",
    )
    .await;
    add(
        &base_state,
        repository.clone(),
        libs,
        in_memory::file("beside.txt"),
        "beside.txt",
    )
    .await;
    base_state
        .link_add(
            repository.clone(),
            merged,
            tracking(),
            pin,
            link,
            LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
    let base = in_memory::commit(&repository, &base_state, Hash::default(), branch_id()).await;
    let nodes = (link, libs);
    let source = commit_link_edit(&repository, base, nodes, (merged, pin), source).await;
    let target = commit_link_edit(&repository, base, nodes, (merged, pin), target).await;

    let path = path.map(|path| RelativePath::from_str(path).expect("a valid path"));
    let diff = diff3_collect(repository.clone(), base, source, target, path, true)
        .await
        .expect("diffing the revisions");
    (diff, merged, repository)
}

/// A link one side removes, also with the directory holding it, conflicts at its mount where the
/// other side repinned it or changed its row, whichever side removes it, within the path the diff
/// covers. Otherwise it is removed, and moved where the removing side links its repository
/// elsewhere. Removing the directory still deletes what it holds beside the conflict.
#[tokio::test]
async fn a_link_removed_on_one_side_conflicts_where_the_other_side_changed_it() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use FileAction::Add;
            use FileAction::Delete;
            use LinkEdit::*;
            for (source, target, path, conflicted, changed) in [
                (Remove, Repin, None, &["libs/old"][..], &[][..]),
                (Repin, Remove, None, &["libs/old"], &[]),
                (Remove, ChangeBranch, None, &["libs/old"], &[]),
                (Remove, ChangeFlags, None, &["libs/old"], &[]),
                (
                    RemoveDirectory,
                    ChangeBranch,
                    None,
                    &["libs/old"],
                    &[(Delete, "libs/beside.txt")],
                ),
                (Remove, Repin, Some("libs"), &["libs/old"], &[]),
                (Remove, Repin, Some("other"), &[], &[]),
                (
                    MoveElsewhere,
                    Repin,
                    None,
                    &[],
                    &[(Add, "libs/new"), (Delete, "libs/old")],
                ),
                (Remove, Remove, None, &[], &[(Delete, "libs/old")]),
                (Remove, Keep, None, &[], &[(Delete, "libs/old")]),
            ] {
                let (diff, merged, _) = diff_of_link_edits(source, target, path).await;
                let case = format!("{source:?} against {target:?} at {path:?}");
                let paths: Vec<_> = diff
                    .conflicts
                    .iter()
                    .map(|(source, _)| source.path().as_str())
                    .collect();
                assert_eq!(paths, conflicted, "{case}");
                let mut changes = diff.changes;
                lore_revision::change::sort_by_path(&mut changes);
                let under_libs: Vec<_> = changes
                    .iter()
                    .filter(|change| change.path().as_str().starts_with("libs"))
                    .map(|change| (change.action, change.path().as_str()))
                    .collect();
                assert_eq!(under_libs, changed, "{case}");
                if !conflicted.is_empty() {
                    continue;
                }
                assert_eq!(
                    merge_deletes_link(&changes, "libs/old", merged),
                    !changed.is_empty(),
                    "{case}"
                );
            }
        })
        .await;
}

/// A merge by a caller the linked repository refuses is refused where one side removes the link the
/// other repinned, which it cannot settle without reading the repository, and a caller who reads
/// it holds the conflict.
#[tokio::test]
async fn a_link_removed_against_a_repin_refuses_a_merge_without_access() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            use LinkEdit::*;
            for (source, target, readable, refused) in [
                (Remove, Repin, false, true),
                (Repin, Remove, false, true),
                (Remove, Keep, false, false),
                (Remove, Repin, true, false),
            ] {
                let (diff, _, repository) = diff_of_link_edits(source, target, None).await;
                let caller = if readable {
                    repository
                } else {
                    Arc::new(
                        repository
                            .to_filter_context(repository.filter.clone())
                            .with_link_read(Arc::new(|_| false)),
                    )
                };
                let (mut changes, mut conflicts) = (diff.changes, diff.conflicts);
                let left = lore_revision::branch::merge::leave_unread_repins_to_rows(
                    &caller,
                    &mut changes,
                    &mut conflicts,
                );
                let case = format!("{source:?} against {target:?}, readable: {readable}");
                assert_eq!(
                    left.as_ref().err().map(|error| error.is_not_authorized()),
                    refused.then_some(true),
                    "{case}"
                );
            }
        })
        .await;
}

/// A change taking `action` at `path` from a node of `from` to one of `to`, each addressed in
/// [`merged`], in states holding nothing.
fn change_of(
    repository: &Arc<RepositoryContext>,
    action: FileAction,
    path: &str,
    from: NodeFlags,
    to: NodeFlags,
) -> NodeChange {
    let side = |flags: NodeFlags| NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: State::new(),
            path: RelativePath::new_from_initial_path(path).expect("the path"),
            node: 1,
        },
        observed: None,
        flags,
        address: Address {
            hash: Hash::default(),
            context: Context::from(merged()),
        },
        mode: 0,
    };
    NodeChange {
        action,
        flags: lore_revision::change::Flags::None,
        from: side(from),
        to: side(to),
    }
}

/// Reversing a conflicted delete the staged state holds adds back the node the from side holds,
/// and adds nothing where the merge staged a node the from side never held, added and deleted at
/// once.
#[tokio::test]
async fn reversing_a_conflicted_delete_adds_back_only_a_node_the_from_side_holds() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            for (held, reversed) in [(true, FileAction::Add), (false, FileAction::Delete)] {
                let mut change = change_of(
                    &repository,
                    FileAction::Delete,
                    "a.txt",
                    NodeFlags::File,
                    NodeFlags::File | NodeFlags::StagedDelete | NodeFlags::StagedMergeConflict,
                );
                change.flags = lore_revision::change::Flags::Conflict;
                if !held {
                    change.from = change.from.invalid(change.from.mapping.path.clone());
                }
                change.reverse();
                assert_eq!(change.action, reversed, "held by the from side: {held}");
            }
        })
        .await;
}

/// A change replacing a link, or a directory above it, with a file takes the link with it, and
/// one leaving a link to the same repository, or a directory, there does not.
#[tokio::test]
async fn a_link_or_directory_replaced_by_a_file_deletes_the_link() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            for (path, from, to, deleted) in [
                ("libs", NodeFlags::NoFlags, NodeFlags::File, true),
                ("libs", NodeFlags::NoFlags, NodeFlags::NoFlags, false),
                ("libs/old", NodeFlags::Link, NodeFlags::File, true),
                ("libs/old", NodeFlags::Link, NodeFlags::Link, false),
            ] {
                assert_eq!(
                    merge_deletes_link(
                        &[change_of(&repository, FileAction::Keep, path, from, to)],
                        "libs/old",
                        merged(),
                    ),
                    deleted,
                    "a change of {path} to {to:?}"
                );
            }
        })
        .await;
}

/// A delete takes the link with it where it deletes a link to the same repository at its path,
/// or a directory above it, and not where it deletes a node of another kind, as a change of the
/// current branch replacing that node with the link or its directory would.
#[tokio::test]
async fn a_delete_takes_the_link_only_with_its_node_or_a_directory_above_it() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let delete = |path, from| {
                change_of(
                    &repository,
                    FileAction::Delete,
                    path,
                    from,
                    NodeFlags::NoFlags,
                )
            };
            let mut other_link = delete("libs/old", NodeFlags::Link);
            other_link.from.address.context = Context::from(RepositoryId::from([2; 16]));
            let link_added = change_of(
                &repository,
                FileAction::Add,
                "libs/old",
                NodeFlags::NoFlags,
                NodeFlags::Link,
            );
            for (changes, deleted) in [
                (vec![delete("libs/old", NodeFlags::Link)], true),
                (vec![delete("libs", NodeFlags::NoFlags)], true),
                (vec![other_link], false),
                (
                    vec![delete("libs/old", NodeFlags::NoFlags), link_added],
                    false,
                ),
                (vec![delete("libs", NodeFlags::File)], false),
            ] {
                assert_eq!(
                    merge_deletes_link(&changes, "libs/old", merged()),
                    deleted,
                    "the diff {:?}",
                    changes
                        .iter()
                        .map(|change| (change.path().to_string(), change.from.flags))
                        .collect::<Vec<_>>()
                );
            }
        })
        .await;
}

/// A state holding the link `lib` to a new repository, which pins a state of that repository
/// holding `d/f.txt`, staged and dirty as an add where `dirty` says and clean otherwise. Answers
/// the repository, the state and the link.
pub(crate) async fn state_linking_a_tree(
    dirty: bool,
) -> (Arc<RepositoryContext>, Arc<State>, NodeID) {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let link_repository = RepositoryId::from(uuid::Uuid::now_v7());
    let linked = repository.to_link_context(link_repository).await;
    let linked_state = State::new();
    let place = async |parent, node, name| {
        if dirty {
            add(&linked_state, linked.clone(), parent, node, name).await
        } else {
            linked_state
                .node_add(linked.clone(), parent, node, name)
                .await
                .expect("adding the node")
        }
    };
    let d = place(ROOT_NODE, directory("d"), "d").await;
    place(d, in_memory::file("f.txt"), "f.txt").await;
    let pin = linked_state
        .serialize(linked, &in_memory::token())
        .await
        .expect("storing the linked state");
    let state = State::new();
    let link = add(
        &state,
        repository.clone(),
        ROOT_NODE,
        link_node("lib", link_repository, pin),
        "lib",
    )
    .await;
    (repository, state, link)
}

/// The dirty paths collected at a link are those of the state it pins, spelled from the link's
/// path, as they are where the collection meets the link below the root.
#[tokio::test]
async fn the_dirty_paths_collected_at_a_link_are_those_of_the_state_it_pins() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (repository, state, link) = state_linking_a_tree(true).await;
            let lib: RelativePath = "lib".parse().expect("a path");

            let at_link = state
                .collect_dirty_paths(repository.clone(), link, lib)
                .await
                .expect("collecting at the link");
            let at_root = state
                .collect_dirty_paths(repository, ROOT_NODE, RelativePath::new())
                .await
                .expect("collecting at the root");

            let spelled = |paths: &[RelativePath]| {
                paths
                    .iter()
                    .map(|path| path.as_str().to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(spelled(&at_link.paths), ["lib/d", "lib/d/f.txt"]);
            assert_eq!(spelled(&at_root.paths), spelled(&at_link.paths));
            assert_eq!(spelled(&at_root.directories), spelled(&at_link.directories));
        })
        .await;
}

/// A link has no child in the state holding it, however staged and dirty the tree it pins.
#[tokio::test]
async fn a_link_has_no_child_in_the_state_holding_it() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (repository, state, link) = state_linking_a_tree(true).await;

            for (read, held) in [
                (
                    "staged",
                    state
                        .node_has_staged_children(repository.clone(), link)
                        .await,
                ),
                (
                    "dirty",
                    state
                        .node_has_dirty_children(repository.clone(), link)
                        .await,
                ),
                (
                    "staged or dirty",
                    state
                        .node_has_staged_or_dirty_children(repository.clone(), link)
                        .await,
                ),
            ] {
                assert!(!held.expect("reading the link"), "a {read} child");
            }
        })
        .await;
}

/// A link at `path` of [`merged`] pinned at `signature` with `flags`.
fn link_at(path: &str, signature: u64, flags: LinkFlags) -> LinkAtPath {
    LinkAtPath {
        path: path.to_string(),
        reference: LinkReference {
            repository: merged(),
            signature: Hash::from_u64(signature),
            local_node: 2,
            flags: flags.bits(),
            ..Default::default()
        },
        mount_source: None,
    }
}

/// A link whose row changed only its flags is touched.
#[test]
fn a_link_with_other_flags_is_touched() {
    let from = [link_at("libs/a", 1, LinkFlags::NoFlags)];
    let to = [link_at("libs/a", 1, LinkFlags::DisableAutoFollow)];
    assert_eq!(
        touched_link_repositories(&from, &to).collect::<Vec<_>>(),
        [merged(), merged()]
    );
}

/// The same links in another order touch nothing, as a link removed and added back moves its row
/// to the end of the registry.
#[test]
fn the_same_links_in_another_order_touch_nothing() {
    let from = [
        link_at("libs/a", 1, LinkFlags::NoFlags),
        link_at("libs/b", 2, LinkFlags::DisableAutoFollow),
    ];
    let to = [
        link_at("libs/b", 2, LinkFlags::DisableAutoFollow),
        link_at("libs/a", 1, LinkFlags::NoFlags),
    ];
    assert_eq!(touched_link_repositories(&from, &to).count(), 0);
}

/// A link of a test's revision: its mount, at the root, and the repository and revision it pins.
type Row<'a> = (&'a str, RepositoryId, Hash);

/// A state of the repository of `context` holding each of `links`, on its parent's branch.
async fn pinning_state(context: &Arc<RepositoryContext>, links: &[Row<'_>]) -> Arc<State> {
    state_pinning_on(context, links, BranchId::default()).await
}

/// A state of the repository of `context` holding each of `links`, which name `branch`, or are on
/// their parent's where it's zero.
async fn state_pinning_on(
    context: &Arc<RepositoryContext>,
    links: &[Row<'_>],
    branch: BranchId,
) -> Arc<State> {
    let state = State::new();
    for &(name, repository, pin) in links {
        let node = add(
            &state,
            context.clone(),
            ROOT_NODE,
            link_node(name, repository, pin),
            name,
        )
        .await;
        state
            .link_add(
                context.clone(),
                repository,
                branch,
                pin,
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
    }
    state
}

/// A revision of `holder` linking each of `links`.
async fn revision_linking(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    links: &[Row<'_>],
) -> Hash {
    let context = root.to_link_context(holder).await;
    let state = pinning_state(&context, links).await;
    in_memory::commit(&context, &state, Hash::default(), branch_id()).await
}

/// A revision of `holder` on `parent` linking each of `links`, which the store records as held by
/// the remote, on a branch that isn't ahead of it.
async fn held_revision(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    parent: Hash,
    links: &[Row<'_>],
) -> Hash {
    held_revision_on(root, holder, parent, links, BranchId::default()).await
}

/// [`held_revision`], whose links name `branch`, or are on their parent's where it's zero.
async fn held_revision_on(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    parent: Hash,
    links: &[Row<'_>],
    branch: BranchId,
) -> Hash {
    let context = root.to_link_context(holder).await;
    let state = state_pinning_on(&context, links, branch).await;
    let revision = in_memory::commit(&context, &state, parent, branch_id()).await;
    record_pushed(&context, revision).await;
    revision
}

/// Records in the store of `context` that the remote holds `revision`, the latest of the branch it
/// was committed on, and that the branch isn't ahead of the remote.
async fn record_pushed(context: &Arc<RepositoryContext>, revision: Hash) {
    branch::push::mark_present_durable(context, vec![Address::zero_context_hash(revision)]).await;
    let state = in_memory::revision_state(context, revision).await;
    let committed_on = state.branch(context.clone()).await;
    branch::clear_divergent_status(context.clone(), committed_on, revision)
        .await
        .expect("recording the branch as pushed");
}

/// Uncommitted changes to the revision `base` of `holder` that leave it linking each of `links`.
async fn changed_revision(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    base: Hash,
    links: &[Row<'_>],
) -> Hash {
    changed_revision_on(root, holder, base, links, BranchId::default()).await
}

/// [`changed_revision`], whose links name `branch`, or are on their parent's where it's zero.
async fn changed_revision_on(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    base: Hash,
    links: &[Row<'_>],
    branch: BranchId,
) -> Hash {
    let context = root.to_link_context(holder).await;
    let state = state_pinning_on(&context, links, branch).await;
    state.set_parent_self(base);
    state
        .serialize(context, &in_memory::token())
        .await
        .expect("storing the changes")
}

/// Where a branch create over `committed`, the links of the instance's revision, and `staged`,
/// those of the state staged on it, starts its branch in each repository, with the links it
/// reports. A link of `merging` held that pin before a merge pending in it.
async fn branch_starts(
    root: &Arc<RepositoryContext>,
    committed: &[Row<'_>],
    staged: &[Row<'_>],
    merging: &[Row<'_>],
) -> Result<Vec<(RepositoryId, Hash, String)>, branch::BranchError> {
    let committed = pinning_state(root, committed).await;
    let staged = pinning_state(root, staged).await;
    let mut entries = Vec::new();
    for row in staged
        .link_list(root.clone())
        .await
        .expect("listing the links")
    {
        let before = merging
            .iter()
            .find(|(_, repository, _)| *repository == row.repository);
        entries.extend(before.map(|&(_, _, signature)| {
            LinkMergeEntry::rollback(LinkReference { signature, ..row })
        }));
    }
    if !entries.is_empty() {
        staged
            .serialize_link_merge_state(root.clone(), &entries)
            .await
            .expect("recording the merges");
    }
    branch_starts_over(root, &committed, &staged, RootBranch::Pushed).await
}

/// The branch a branch create of these tests is made on.
const ROOT_BRANCH: [u8; 16] = [200; 16];

/// What the local store holds of the branch the instance is on.
#[derive(Clone, Copy, Debug)]
enum RootBranch {
    /// It's at the instance's revision, and not ahead of the remote.
    Pushed,
    /// It's at the instance's revision, and ahead of the remote.
    Ahead,
    /// It's at another revision, and not ahead of the remote.
    Moved,
}

/// [`branch_starts`] over the states `committed` and `staged`, neither of them stored yet, on a
/// branch as `on` says.
async fn branch_starts_over(
    root: &Arc<RepositoryContext>,
    committed: &Arc<State>,
    staged: &Arc<State>,
    on: RootBranch,
) -> Result<Vec<(RepositoryId, Hash, String)>, branch::BranchError> {
    let revision = in_memory::commit(root, committed, Hash::default(), branch_id()).await;
    let before = branch::load_latest_local(root.clone(), ROOT_BRANCH.into()).await;
    let (latest, status) = match on {
        RootBranch::Pushed => (revision, branch::BranchLatestStatus::Convergent),
        RootBranch::Ahead => (revision, branch::BranchLatestStatus::Divergent),
        RootBranch::Moved => (Hash::from_u64(7), branch::BranchLatestStatus::Convergent),
    };
    branch::store_latest(
        root.clone(),
        ROOT_BRANCH.into(),
        before.unwrap_or_default(),
        latest,
        status,
    )
    .await
    .expect("storing the branch's latest");
    let state = in_memory::revision_state(root, revision).await;
    staged.set_parent_self(revision);
    let staged = staged
        .serialize(root.clone(), &in_memory::token())
        .await
        .expect("storing the staged state");
    let staged = in_memory::revision_state(root, staged).await;

    let started = branch::test_util::linked_starts(
        root,
        &in_memory::token(),
        (&state, Some(&staged)),
        ROOT_BRANCH.into(),
    )
    .await?;
    Ok(started
        .iter()
        .map(|linked| (linked.reached.repository, linked.revision, linked.mounts()))
        .collect())
}

/// The revision `starts` gives for `repository`, `None` where it gets no branch.
fn start_in(starts: &[(RepositoryId, Hash, String)], repository: RepositoryId) -> Option<Hash> {
    let mut starts = starts.iter().filter(|(id, _, _)| *id == repository);
    starts.next().map(|&(_, start, _)| start)
}

fn first_reach(repository: RepositoryId, pin: Hash, mount_path: &str) -> LinkReach {
    LinkReach {
        repository,
        pin,
        branch: branch_id(),
        names_branch: false,
        source: LinkSource {
            revision: pin,
            node: ROOT_NODE,
        },
        place: LinkPlace::Mounted(mount_path.parse().expect("a path")),
        holder: (RepositoryId::default(), Hash::default()),
        depth: 1,
        merged_onto: None,
        kept: true,
        leads: true,
        undone: false,
    }
}

/// The places a walk reached `repository` at.
fn reached_places(reached: &[ReachedRepository], repository: RepositoryId) -> Vec<String> {
    reached
        .iter()
        .find(|linked| linked.repository == repository)
        .expect("the repository is reached")
        .reaches
        .iter()
        .map(|reach| reach.place.to_string())
        .collect()
}

/// A walk reaches a repository through a cycle once, reads each distinct pin of it, and never lists
/// the root, even where a linked revision links it back.
#[tokio::test]
async fn a_link_walk_reads_each_pin_once_and_skips_the_root() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let (a, b) = (RepositoryId::from([1; 16]), RepositoryId::from([2; 16]));
            let a_unlinked = revision_linking(&root, a, &[]).await;
            let b_pin = revision_linking(&root, b, &[("a", a, a_unlinked)]).await;
            let a_pin = revision_linking(
                &root,
                a,
                &[("b", b, b_pin), ("up", root.id, Hash::from_u64(7))],
            )
            .await;

            let reached = collect_with_context(&root, vec![first_reach(a, a_pin, "a")])
                .await
                .expect("walking the links");

            let listed: Vec<_> = reached.iter().map(|linked| linked.repository).collect();
            assert_eq!(listed, [a, b]);
            assert_eq!(reached_places(&reached, a), ["a", "a/b/a"]);
            let a_pins: Vec<_> = reached[0].pins.iter().map(|walked| walked.pin).collect();
            assert_eq!(a_pins, [a_pin, a_unlinked]);
            assert_eq!(reached[0].pins[0].linked, [b]);
            assert_eq!(reached[1].reaches[0].depth, 2);
        })
        .await;
}

/// A walk answers, for a pin holding uncommitted changes, the committed revision they build on: a
/// merge's first parent, or its second where the link held that pin before the merge, as a merge of
/// diverged history leaves it. A committed pin, a merge or not, is its own.
#[tokio::test]
async fn a_link_walk_answers_the_committed_revision_each_pin_builds_on() {
    in_memory::run(async |root| {
        let a = RepositoryId::from([1; 16]);
        let context = root.to_link_context(a).await;
        let committed = revision_linking(&root, a, &[]).await;
        let merged = Hash::from_u64(9);
        let stored = async |number: u64, parents: [Hash; 2]| {
            let state = in_memory::revision_state(&context, committed).await;
            state.set_revision_number(number);
            state.set_parent_self(parents[0]);
            state.set_parent_other(parents[1]);
            state
                .serialize(context.clone(), &in_memory::token())
                .await
                .expect("storing the state")
        };
        let edited = stored(0, [committed, Hash::default()]).await;
        let merge = stored(0, [committed, merged]).await;
        let reconciling = stored(0, [merged, committed]).await;
        let committed_merge = stored(3, [merged, committed]).await;

        for (pin, merged_onto, base, reconciles) in [
            (committed, None, committed, false),
            (edited, None, committed, false),
            (merge, Some(committed), committed, false),
            (reconciling, Some(committed), committed, true),
            (reconciling, None, merged, false),
            (committed_merge, Some(committed), committed_merge, false),
        ] {
            let link = LinkReach {
                merged_onto,
                ..first_reach(a, pin, "a")
            };
            let reached = collect_with_context(&root, vec![link])
                .await
                .expect("walking the link");
            let [walked] = &reached[0].pins[..] else {
                panic!("the walk reads one pin");
            };
            assert_eq!((walked.base, walked.reconciles), (base, reconciles));
        }
    })
    .await;
}

/// A walk follows the links of a repository mounted from two of its folders through each mount: a
/// link inside a mount's folder is reached where that mount holds it, and one outside both at its
/// path in the repository holding it.
#[tokio::test]
async fn a_link_walk_names_nested_links_where_each_mount_holds_them() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let [holder, b, c, d] = [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
            let mut entries = Vec::new();
            for (path, linked) in [("f/b", b), ("g/c", c), ("x/d", d)] {
                let pin = revision_linking(&root, linked, &[]).await;
                entries.push((path, Linked::Link(linked, pin)));
            }
            let pin = linked_revision_storing(&root, holder, &entries).await;
            let context = root.to_link_context(holder).await;
            let state = State::deserialize(context.clone(), pin)
                .await
                .expect("reading the holder's revision");
            let mut first_level = Vec::new();
            for (mount, folder) in [("m1", "f"), ("m2", "g")] {
                let source = state
                    .find_subnode(context.clone(), ROOT_NODE, hash_string(folder))
                    .await
                    .expect("finding the mounted folder");
                first_level.push(LinkReach {
                    source: LinkSource {
                        revision: pin,
                        node: source,
                    },
                    ..first_reach(holder, pin, mount)
                });
            }

            let reached = collect_with_context(&root, first_level)
                .await
                .expect("walking the links");

            assert_eq!(reached_places(&reached, b), ["m1/b"]);
            assert_eq!(reached_places(&reached, c), ["m2/c"]);
            assert_eq!(
                reached_places(&reached, d),
                [format!("x/d in linked repository {holder}")]
            );
        })
        .await;
}

/// A walk follows the links of a repository reached at two depths through both places.
#[tokio::test]
async fn a_link_walk_follows_a_repository_reached_at_two_depths_through_both() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let [a, b, c] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
            let c_pin = revision_linking(&root, c, &[]).await;
            let b_pin = revision_linking(&root, b, &[("c", c, c_pin)]).await;
            let a_pin = revision_linking(&root, a, &[("b", b, b_pin)]).await;

            let reached = collect_with_context(
                &root,
                vec![first_reach(a, a_pin, "a"), first_reach(b, b_pin, "b")],
            )
            .await
            .expect("walking the links");

            assert_eq!(reached_places(&reached, b), ["b", "a/b"]);
            assert_eq!(reached_places(&reached, c), ["b/c", "a/b/c"]);
        })
        .await;
}

/// A walk reads the revision a link at the depth limit pins, and goes no deeper.
#[tokio::test]
async fn a_link_walk_stops_at_the_depth_limit() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let chain: Vec<RepositoryId> = (1..=lore_revision::state::MAX_LINK_DEPTH as u8 + 1)
                .map(|byte| RepositoryId::from([byte; 16]))
                .collect();
            let mut pin = revision_linking(&root, chain[chain.len() - 1], &[]).await;
            for pair in chain.windows(2).rev() {
                pin = revision_linking(&root, pair[0], &[("next", pair[1], pin)]).await;
            }

            let reached = collect_with_context(&root, vec![first_reach(chain[0], pin, "first")])
                .await
                .expect("walking the links");

            let listed: Vec<_> = reached.iter().map(|linked| linked.repository).collect();
            assert_eq!(listed, chain[..lore_revision::state::MAX_LINK_DEPTH]);
            let deepest = reached.last().expect("the deepest repository");
            assert_eq!(deepest.pins.len(), 1, "the deepest pin must be read");
            assert!(deepest.pins[0].linked.is_empty());
        })
        .await;
}

/// Whether mounting `pin` of `link` below `holders` is refused as a link cycle.
async fn closes_a_cycle(
    root: &Arc<RepositoryContext>,
    link: RepositoryId,
    pin: Hash,
    holders: &[RepositoryId],
) -> bool {
    let context = root.to_link_context(link).await;
    let state = State::deserialize(context.clone(), pin)
        .await
        .expect("reading the pinned revision");
    match refuse_link_cycle(&context, &state, holders, "mount").await {
        Ok(()) => false,
        Err(err) => {
            assert!(err.is_invalid_arguments(), "{err:?}");
            true
        }
    }
}

/// A revision linking any repository holding the mount, the outermost or the innermost, is
/// refused, and one linking back only to itself is not.
#[tokio::test]
async fn a_link_cycle_is_refused_through_any_holder_of_the_mount() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let [outer, inner, linked, other] =
                [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
            let holders = [outer, inner];
            let outer_pin = revision_linking(&root, outer, &[]).await;
            let inner_pin = revision_linking(&root, inner, &[]).await;
            let linking_outer = revision_linking(&root, linked, &[("o", outer, outer_pin)]).await;
            let linking_inner = revision_linking(&root, linked, &[("i", inner, inner_pin)]).await;
            let linked_unlinked = revision_linking(&root, linked, &[]).await;
            let other_pin = revision_linking(&root, other, &[("l", linked, linked_unlinked)]).await;
            let linking_a_cycle = revision_linking(&root, linked, &[("o", other, other_pin)]).await;

            assert!(closes_a_cycle(&root, linked, linking_outer, &holders).await);
            assert!(closes_a_cycle(&root, linked, linking_inner, &holders).await);
            assert!(!closes_a_cycle(&root, linked, linking_a_cycle, &holders).await);
        })
        .await;
}

/// A holder linked `MAX_LINK_DEPTH` links below the mount is refused, and one a link deeper is not.
#[tokio::test]
async fn a_link_cycle_is_refused_up_to_the_depth_limit() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let root = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let holder = RepositoryId::from([99; 16]);
            let holder_pin = revision_linking(&root, holder, &[]).await;
            // The chain of revisions down to the one linking the holder, the deepest last.
            let chain_to_holder = async |links: usize| {
                let chain: Vec<RepositoryId> = (1..=links as u8)
                    .map(|byte| RepositoryId::from([byte; 16]))
                    .collect();
                let mut next = (holder, holder_pin);
                for &repository in chain.iter().rev() {
                    next = (
                        repository,
                        revision_linking(&root, repository, &[("next", next.0, next.1)]).await,
                    );
                }
                next
            };
            let limit = lore_revision::state::MAX_LINK_DEPTH;

            let (link, pin) = chain_to_holder(limit).await;
            assert!(closes_a_cycle(&root, link, pin, &[holder]).await);
            let (link, pin) = chain_to_holder(limit + 1).await;
            assert!(!closes_a_cycle(&root, link, pin, &[holder]).await);
        })
        .await;
}

/// A revision of `linked` holding a directory for each of `names`, added in that order.
async fn revision_with_directories(linked: &Arc<RepositoryContext>, names: &[&str]) -> Hash {
    let state = State::new();
    for &name in names {
        add(&state, linked.clone(), ROOT_NODE, directory(name), name).await;
    }
    in_memory::commit(linked, &state, Hash::default(), branch_id()).await
}

/// A revision of `linked` holding the directory `foo` and the file `bar`.
async fn revision_with_a_file_at_bar(linked: &Arc<RepositoryContext>) -> Hash {
    let state = State::new();
    add(&state, linked.clone(), ROOT_NODE, directory("foo"), "foo").await;
    add(&state, linked.clone(), ROOT_NODE, file("bar"), "bar").await;
    in_memory::commit(linked, &state, Hash::default(), branch_id()).await
}

/// A State linking `linked` at `a`, exposing `foo`, and at `b`, exposing `bar`, both of the
/// revision `pin`, with the nodes of the two mounts.
async fn mounting_foo_and_bar(
    repository: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    pin: Hash,
) -> (Arc<State>, NodeID, NodeID) {
    mounting(
        repository,
        linked,
        pin,
        [("a", "foo"), ("b", "bar")],
        LinkFlags::NoFlags,
    )
    .await
}

/// A State linking `linked` at each of `mounts`, a link's name and the folder it exposes, all of
/// the revision `pin` with `flags`, with the nodes of the two mounts.
async fn mounting(
    repository: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    pin: Hash,
    mounts: [(&str, &str); 2],
    flags: LinkFlags,
) -> (Arc<State>, NodeID, NodeID) {
    let pinned = in_memory::revision_state(linked, pin).await;
    let state = State::new();
    let mut nodes = Vec::new();
    for (name, source) in mounts {
        let child = node_at(linked, &pinned, source).await;
        let node = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            lore_revision::node::Node {
                child,
                ..link_node(name, linked.id, pin)
            },
            name,
        )
        .await;
        state
            .link_add(
                repository.clone(),
                linked.id,
                BranchId::default(),
                pin,
                node,
                flags,
            )
            .await
            .expect("registering the mount");
        nodes.push(node);
    }
    (state, nodes[0], nodes[1])
}

/// One row of a repository left to the user leaves every row of it to the user: the merged branch
/// moves the pin of both mounts, and this branch remounts `a` at a folder the new pin lacks, so
/// `a` conflicts, and `b`, which only the merged branch changed, conflicts with it rather than
/// take a pin `a` does not.
#[tokio::test]
async fn a_conflicting_row_leaves_its_sibling_rows_to_the_user() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar", "qux"]).await;
            let new = revision_with_directories(&linked, &["foo", "bar"]).await;
            let fixed = LinkFlags::DisableAutoFollow;
            let (base, _, _) = mounting(
                &repository,
                &linked,
                old,
                [("a", "foo"), ("b", "bar")],
                fixed,
            )
            .await;
            let (current, a, b) = mounting(
                &repository,
                &linked,
                old,
                [("a", "qux"), ("b", "bar")],
                fixed,
            )
            .await;
            let (incoming, _, _) = mounting(
                &repository,
                &linked,
                new,
                [("a", "foo"), ("b", "bar")],
                fixed,
            )
            .await;

            let LinkPinClassification { planned, conflicts } = classify_link_pins(
                repository.clone(),
                &current,
                BranchId::default(),
                &incoming,
                LinkPinResolution::ThreeWay(base),
                (&[], &[]),
            )
            .await
            .expect("classifying the rows");

            assert!(planned.is_empty());
            let mut rows: Vec<_> = conflicts
                .iter()
                .map(|conflict| {
                    (
                        conflict.target.local_node,
                        conflict.target.signature,
                        conflict.source.signature,
                    )
                })
                .collect();
            rows.sort();
            assert_eq!(rows, [(a, old, new), (b, old, new)]);
        })
        .await;
}

/// `a` conflicts, and `b`, which only this branch holds, conflicts with it rather than keep a pin
/// `a` may leave.
#[tokio::test]
async fn a_conflicting_row_leaves_a_sibling_row_only_this_branch_holds_to_the_user() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar", "old"]).await;
            let mine = revision_with_directories(&linked, &["foo", "bar", "mine"]).await;
            let theirs = revision_with_directories(&linked, &["foo", "bar"]).await;
            let fixed = LinkFlags::DisableAutoFollow;
            let shared = [("a", "foo"), ("c", "bar")];
            let (base, _, _) = mounting(&repository, &linked, old, shared, fixed).await;
            let (incoming, _, _) = mounting(&repository, &linked, theirs, shared, fixed).await;
            let (current, a, b) = mounting(
                &repository,
                &linked,
                mine,
                [("a", "foo"), ("b", "bar")],
                fixed,
            )
            .await;

            let LinkPinClassification { planned, conflicts } = classify_link_pins(
                repository.clone(),
                &current,
                BranchId::default(),
                &incoming,
                LinkPinResolution::ThreeWay(base),
                (&[], &[]),
            )
            .await
            .expect("classifying the rows");

            assert!(planned.is_empty());
            let mut rows: Vec<_> = conflicts
                .iter()
                .map(|conflict| {
                    (
                        conflict.target.local_node,
                        conflict.target.signature,
                        conflict.source.signature,
                    )
                })
                .collect();
            rows.sort();
            assert_eq!(rows, [(a, mine, theirs), (b, mine, theirs)]);
        })
        .await;
}

/// Repinning a repository rewrites the row and the node of every mount: a mount whose folder keeps
/// its node in the new revision keeps it, and one whose node the new revision gives another folder
/// exposes its folder again.
#[tokio::test]
async fn repinning_a_repository_moves_every_mount_to_the_folder_it_exposed() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar"]).await;
            let new = revision_with_directories(&linked, &["other", "bar", "foo"]).await;
            let (old_state, new_state) = (
                in_memory::revision_state(&linked, old).await,
                in_memory::revision_state(&linked, new).await,
            );
            let old_foo = node_at(&linked, &old_state, "foo").await;
            let (new_foo, new_bar) = (
                node_at(&linked, &new_state, "foo").await,
                node_at(&linked, &new_state, "bar").await,
            );
            assert_eq!(node_at(&linked, &new_state, "other").await, old_foo);
            assert_eq!(node_at(&linked, &old_state, "bar").await, new_bar);
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, old).await;

            let moved = repin_repository(&state, repository.clone(), linked.id, new, branch_id())
                .await
                .expect("repinning the repository");

            assert_eq!(
                moved
                    .iter()
                    .map(|mount| (mount.link_node, mount.child))
                    .collect::<Vec<_>>(),
                [(a, new_foo), (b, new_bar)]
            );
            for (mount, child) in [(a, new_foo), (b, new_bar)] {
                let node = state
                    .node(repository.clone(), mount)
                    .await
                    .expect("reading the mount");
                assert_eq!((node.address.hash, node.child), (new, child));
            }
            let rows = state
                .link_list(repository.clone())
                .await
                .expect("reading the registry");
            assert!(rows.iter().all(|row| row.signature() == new));
        })
        .await;
}

/// Repinning a repository at a revision lacking the folder a mount exposes, or holding a file at
/// its path, fails as an invalid path.
#[tokio::test]
async fn repinning_a_repository_refuses_a_revision_lacking_a_mounted_folder() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar"]).await;
            let lacking = revision_with_directories(&linked, &["foo"]).await;
            let holding_a_file = revision_with_a_file_at_bar(&linked).await;

            for new in [lacking, holding_a_file] {
                let (state, _, _) = mounting_foo_and_bar(&repository, &linked, old).await;
                let refused =
                    repin_repository(&state, repository.clone(), linked.id, new, branch_id())
                        .await
                        .err()
                        .expect("bar is no folder of the new revision");

                assert!(refused.is_invalid_path(), "{refused:?}");
            }
        })
        .await;
}

/// Staging a mount's pin at a revision holding a file at the path of the folder it exposes, as a
/// merge stages a pin, fails as an invalid path.
#[tokio::test]
async fn staging_a_pin_refuses_a_revision_holding_a_file_at_the_mounted_folder() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar"]).await;
            let new = revision_with_a_file_at_bar(&linked).await;
            let (state, _, b) = mounting_foo_and_bar(&repository, &linked, old).await;
            let node = state
                .node(repository.clone(), b)
                .await
                .expect("reading the mount");

            let refused = stage_link_pin(
                repository.clone(),
                &state,
                &linked,
                relative_path("b"),
                node,
                old,
                new,
                BranchId::default(),
                LinkMountSource::SamePath,
                LinkPinWrite::StateOnly,
            )
            .await
            .expect_err("bar is no folder of the new revision");

            assert!(refused.is_invalid_path(), "{refused:?}");
        })
        .await;
}

/// Repinning a repository whose mounts carry different flags fails before any mount moves.
#[tokio::test]
async fn repinning_a_repository_refuses_mounts_with_different_flags() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let old = revision_with_directories(&linked, &["foo", "bar"]).await;
            let new = revision_with_directories(&linked, &["foo", "bar", "baz"]).await;
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, old).await;
            let row = state
                .link_find(repository.clone(), linked.id, b)
                .await
                .expect("finding the mount's row");
            state
                .link_replace(
                    repository.clone(),
                    LinkReference {
                        flags: LinkFlags::DisableAutoFollow.bits(),
                        ..row
                    },
                )
                .await
                .expect("changing one mount's flags");

            let refused = repin_repository(&state, repository.clone(), linked.id, new, branch_id())
                .await
                .err()
                .expect("the mounts carry different flags");

            assert!(refused.is_link_pins_diverge(), "{refused:?}");
            for mount in [a, b] {
                let node = state
                    .node(repository.clone(), mount)
                    .await
                    .expect("reading the mount");
                assert_eq!(node.address.hash, old);
            }
        })
        .await;
}

/// A revision of `linked` staged on `pin`, which no commit holds, with a directory `name` added.
async fn staged_on(linked: &Arc<RepositoryContext>, pin: Hash, name: &str) -> Hash {
    let staged = in_memory::revision_state(linked, pin).await;
    staged.reparent_onto(pin);
    add(&staged, linked.clone(), ROOT_NODE, directory(name), name).await;
    staged
        .serialize(linked.clone(), &in_memory::token())
        .await
        .expect("serializing the staged revision")
}

/// The mounts of one repository in one parent stage into one state, and a mount of it in another
/// parent into another.
#[tokio::test]
async fn tracking_shares_one_linked_state_per_parent_and_repository() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let other_parent = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let pin = revision_with_directories(&linked, &["foo", "bar"]).await;
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, pin).await;
            let (other_state, other_a, _) = mounting_foo_and_bar(&other_parent, &linked, pin).await;
            let tracker = LinkTracker::new();

            let mut tracked = Vec::new();
            for (parent, mount) in [
                ((&repository, &state), a),
                ((&repository, &state), b),
                ((&other_parent, &other_state), other_a),
            ] {
                tracked.push(
                    tracker
                        .track(parent, mount, linked.id, pin)
                        .await
                        .expect("tracking the mount"),
                );
            }

            assert!(Arc::ptr_eq(&tracked[0], &tracked[1]));
            assert!(!Arc::ptr_eq(&tracked[0], &tracked[2]));
            assert_eq!(tracker.all_links().len(), 3);
        })
        .await;
}

/// A mount at the committed pin, tracked first, stages into the uncommitted revision another
/// mount of its repository pins.
#[tokio::test]
async fn tracking_a_mount_at_the_committed_pin_shares_the_uncommitted_revision() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let pin = revision_with_directories(&linked, &["foo", "bar"]).await;
            let staged = staged_on(&linked, pin, "baz").await;
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, pin).await;
            state
                .link_update(
                    repository.clone(),
                    linked.id,
                    BranchId::default(),
                    staged,
                    a,
                )
                .await
                .expect("pinning one mount at the staged revision");

            let tracked = LinkTracker::new()
                .track((&repository, &state), b, linked.id, pin)
                .await
                .expect("tracking the mount at the committed pin");

            assert_eq!(tracked.revision(), staged);
        })
        .await;
}

/// A change to a shared state moves the mounts holding it and those pinning the uncommitted
/// revision it was opened at, each keeping the node it exposes, and leaves a mount at the
/// committed pin there.
#[tokio::test]
async fn repinning_staged_mounts_moves_the_mounts_sharing_the_change() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let pin = revision_with_directories(&linked, &["foo", "bar"]).await;
            let staged = staged_on(&linked, pin, "baz").await;
            let restaged = staged_on(&linked, pin, "qux").await;
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, pin).await;
            state
                .link_update(
                    repository.clone(),
                    linked.id,
                    BranchId::default(),
                    staged,
                    a,
                )
                .await
                .expect("pinning one mount at the staged revision");
            let opened = in_memory::revision_state(&linked, staged).await;
            let children = [a, b].map(async |mount| {
                state
                    .node(repository.clone(), mount)
                    .await
                    .expect("reading the mount")
                    .child
            });
            let children = futures::future::join_all(children).await;

            let moved = repin_staged_mounts(
                &state,
                &repository,
                linked.id,
                BranchId::default(),
                restaged,
                sharing_mounts(&opened, &[]),
                None,
            )
            .await
            .expect("repinning the mounts sharing the state");
            assert_eq!(moved, [a]);
            let held = repin_staged_mounts(
                &state,
                &repository,
                linked.id,
                BranchId::default(),
                restaged,
                sharing_mounts(&opened, &[b]),
                None,
            )
            .await
            .expect("repinning the mount holding the change");
            assert_eq!(held, [b]);

            for (mount, child) in [a, b].into_iter().zip(children) {
                let node = state
                    .node(repository.clone(), mount)
                    .await
                    .expect("reading the mount");
                assert_eq!((node.address.hash, node.child), (restaged, child));
            }
        })
        .await;
}

/// Mounts pinning two uncommitted revisions, as staging wrote before every mount shared one, each
/// stage into the state of their own revision, which every task tracking that mount shares.
#[tokio::test]
async fn tracking_mounts_on_unrelated_revisions_keeps_a_state_for_each() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let pin = revision_with_directories(&linked, &["foo", "bar"]).await;
            let (state, a, b) = mounting_foo_and_bar(&repository, &linked, pin).await;
            let mut staged = Vec::new();
            for (mount, name) in [(a, "baz"), (b, "qux")] {
                let revision = staged_on(&linked, pin, name).await;
                state
                    .link_update(
                        repository.clone(),
                        linked.id,
                        BranchId::default(),
                        revision,
                        mount,
                    )
                    .await
                    .expect("pinning the mount at its staged revision");
                staged.push(revision);
            }
            let tracker = LinkTracker::new();

            let mut tracked = Vec::new();
            for (mount, revision) in [(a, staged[0]), (b, staged[1]), (b, staged[1])] {
                tracked.push(
                    tracker
                        .track((&repository, &state), mount, linked.id, revision)
                        .await
                        .expect("tracking the mount"),
                );
            }

            assert_eq!(
                tracked
                    .iter()
                    .map(|state| state.revision())
                    .collect::<Vec<_>>(),
                [staged[0], staged[1], staged[1]]
            );
            assert!(Arc::ptr_eq(&tracked[1], &tracked[2]));
        })
        .await;
}

/// A State of `repository` mounting `linked` at `a`, exposing `foo`, staged at `new`, a revision
/// holding `foo` and no folder `bar`, and at `b`, exposing `bar`, pinned at a revision before, as
/// mounts that disagree from before every mount shared one pin can hold.
async fn mounting_a_revision_lacking_a_mounted_folder(
    repository: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    new: Hash,
) -> Arc<State> {
    let old = revision_with_directories(linked, &["foo", "bar"]).await;
    let state = State::new();
    for (name, source, pin, staged) in [("a", "foo", new, true), ("b", "bar", old, false)] {
        let pinned = in_memory::revision_state(linked, pin).await;
        let node = lore_revision::node::Node {
            child: node_at(linked, &pinned, source).await,
            ..link_node(name, linked.id, pin)
        };
        let node = if staged {
            add(&state, repository.clone(), ROOT_NODE, node, name).await
        } else {
            state
                .node_add(repository.clone(), ROOT_NODE, node, name)
                .await
                .expect("adding the mount")
        };
        state
            .link_add(
                repository.clone(),
                linked.id,
                BranchId::default(),
                pin,
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("registering the mount");
    }
    state
}

/// A commit through a mount staged at a revision lacking the folder another mount exposes, or
/// holding a file at its path, is refused before anything is committed, whether the parent mounts
/// the repository or a repository the parent links does.
#[tokio::test]
async fn a_commit_refuses_a_staged_revision_lacking_a_folder_another_mount_exposes() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let lacking = revision_with_directories(&linked, &["foo"]).await;
            let holding_a_file = revision_with_a_file_at_bar(&linked).await;

            for new in [lacking, holding_a_file] {
                let top_level =
                    mounting_a_revision_lacking_a_mounted_folder(&repository, &linked, new).await;

                let holder = repository
                    .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                    .await;
                let holder_state =
                    mounting_a_revision_lacking_a_mounted_folder(&holder, &linked, new).await;
                let staged = holder_state
                    .serialize(holder.clone(), &in_memory::token())
                    .await
                    .expect("storing the holder's staged state");
                let nested = State::new();
                let node = add(
                    &nested,
                    repository.clone(),
                    ROOT_NODE,
                    link_node("holder", holder.id, staged),
                    "holder",
                )
                .await;
                nested
                    .link_add(
                        repository.clone(),
                        holder.id,
                        BranchId::default(),
                        staged,
                        node,
                        LinkFlags::NoFlags,
                    )
                    .await
                    .expect("registering the holder");

                for state in [top_level, nested] {
                    let refused = lore_revision::commit::reject_unmovable_link_mounts(
                        &repository,
                        &state,
                        None,
                    )
                    .await
                    .expect_err("bar is no folder of the staged revision");
                    assert!(refused.is_invalid_arguments(), "{refused:?}");
                }
            }
        })
        .await;
}

/// A row of the link registry is stale where its link node is staged for deletion or discarded, or
/// where its local node holds something other than a link node to the row's repository. A live
/// link node's row is not.
#[tokio::test]
async fn a_row_is_stale_where_its_local_node_is_no_live_link_node() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (state, linked, a, _) =
                in_memory::linking_twice(&repository, Hash::from_u64(1)).await;
            state
                .node_mark(&repository, a, Mark::staged(NodeFlags::StagedDelete, true))
                .await
                .expect("staging the delete of the link node");
            let file = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                in_memory::file("f"),
                "f",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(1),
                    file,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering a row at the file");
            let other = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                link_node("other", RepositoryId::from([3; 16]), Hash::from_u64(1)),
                "other",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(1),
                    other,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering a row at a link to another repository");
            let discarded = add(
                &state,
                repository.clone(),
                ROOT_NODE,
                link_node("d", linked, Hash::from_u64(1)),
                "d",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(1),
                    discarded,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering the link at d");
            lore_revision::state::node_discard_fused(state.clone(), repository.clone(), discarded)
                .await
                .expect("discarding the link node at d");
            let stale_row_at = async |path: &str| {
                resolve_link_chain(
                    NodeMapping::root(repository.clone(), state.clone()),
                    state.clone(),
                    RelativePath::new_from_initial_path(path).expect("a valid path"),
                    BranchId::default(),
                    &[],
                )
                .await
                .expect("resolving the path")
                .stale_row()
                .await
                .expect("reading the registry")
                .map(|row| row.local_node)
            };

            assert_eq!(
                [
                    stale_row_at("a").await,
                    stale_row_at("f").await,
                    stale_row_at("other").await,
                    stale_row_at("d").await,
                    stale_row_at("b").await
                ],
                [Some(a), Some(file), Some(other), Some(discarded), None]
            );
        })
        .await;
}

/// Staging the delete of a directory takes each link below it out of the link registry, at any
/// depth, and leaves a link beside the directory registered.
#[tokio::test]
async fn a_staged_directory_delete_takes_the_links_below_it_out_of_the_registry() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (inside, beside) = (RepositoryId::from([4; 16]), RepositoryId::from([5; 16]));
            let state = State::new();
            mount_registered_link(&state, &repository, "d", inside).await;
            let d = state
                .find_node_link(repository.clone(), "d")
                .await
                .expect("d")
                .node;
            let sub = add(&state, repository.clone(), d, directory("sub"), "sub").await;
            let deep = add(
                &state,
                repository.clone(),
                sub,
                link_node("deep", inside, Hash::from_u64(0x11)),
                "deep",
            )
            .await;
            state
                .link_add(
                    repository.clone(),
                    inside,
                    tracking(),
                    Hash::from_u64(0x11),
                    deep,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("registering the deeper link");
            let kept = mount_registered_link(&state, &repository, "m", beside).await;

            lore_revision::stage::stage_delete(
                repository.clone(),
                state.clone(),
                RelativePath::new_from_initial_path("d").expect("a valid path"),
                d,
                NodeFlags::NoFlags,
                Arc::default(),
                None,
            )
            .await
            .expect("staging the delete of d");

            let rows = state
                .link_list(repository.clone())
                .await
                .expect("reading the registry");
            assert_eq!(
                rows.iter()
                    .map(|row| (row.repository, row.local_node))
                    .collect::<Vec<_>>(),
                [(beside, kept)]
            );
        })
        .await;
}

/// Mounts a link to `link_id` at `<directory_name>/lib` in `state` and registers it.
async fn mount_registered_link(
    state: &State,
    repository: &Arc<RepositoryContext>,
    directory_name: &str,
    link_id: RepositoryId,
) -> NodeID {
    let parent = add(
        state,
        repository.clone(),
        ROOT_NODE,
        directory(directory_name),
        directory_name,
    )
    .await;
    let node = add(
        state,
        repository.clone(),
        parent,
        link_node("lib", link_id, Hash::from_u64(0x11)),
        "lib",
    )
    .await;
    state
        .link_add(
            repository.clone(),
            link_id,
            tracking(),
            Hash::from_u64(0x11),
            node,
            LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
    node
}

/// A link staged for add and one staged for delete both count as mounts a path overlaps, the
/// latter staged as `lore link remove` stages it: its node staged for delete and its row gone
/// from the staged registry, so only the current registry still lists it.
#[tokio::test]
async fn overlapping_link_mount_reports_staged_links() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let removed_id = RepositoryId::from([2; 16]);

            // Both states build `gone` alike, so its link node has one ID in each.
            let state_current = State::new();
            mount_registered_link(&state_current, &repository, "gone", removed_id).await;
            let state_staged = State::new();
            let removed =
                mount_registered_link(&state_staged, &repository, "gone", removed_id).await;
            state_staged
                .node_mark(
                    &repository,
                    removed,
                    Mark::staged(NodeFlags::StagedDelete, true),
                )
                .await
                .expect("staging the delete of the link node");
            state_staged
                .link_remove(repository.clone(), removed_id, removed)
                .await
                .expect("removing the link from the staged registry");
            mount_registered_link(&state_staged, &repository, "vendor", merged()).await;

            for (path, expected) in [
                ("vendor", Some("vendor/lib")),
                ("gone/lib/x", Some("gone/lib")),
                ("gone", Some("gone/lib")),
                ("other", None),
            ] {
                let path = RelativePath::new_from_initial_path(path).expect("the path");
                let found = overlapping_link_mount(
                    &state_current,
                    &state_staged,
                    repository.clone(),
                    &path,
                )
                .await
                .expect("listing the link mounts");
                assert_eq!(
                    found.as_ref().map(RelativePath::as_str),
                    expected,
                    "the link mount overlapping {path}"
                );
            }
        })
        .await;
}

/// The merged branch's rows give each repository they follow their branch to its pin, none where
/// two such rows pin it differently, and nothing for a row naming another branch.
#[test]
fn followed_pins_are_one_per_repository_and_none_where_rows_disagree() {
    let parent = BranchId::from([1; 16]);
    let (alike, split, named) = (
        RepositoryId::from([3; 16]),
        RepositoryId::from([4; 16]),
        RepositoryId::from([5; 16]),
    );
    let row = |repository, pin: &str, branch| LinkReference {
        repository,
        signature: lore_storage::hash::hash_slice(pin.as_bytes()),
        branch,
        ..LinkReference::default()
    };
    let rows = [
        row(alike, "one", BranchId::default()),
        row(alike, "one", parent),
        row(split, "one", BranchId::default()),
        row(split, "two", BranchId::default()),
        row(named, "one", BranchId::from([2; 16])),
    ];

    let pins = lore_revision::branch::merge::followed_pins(&rows, parent);

    assert_eq!(
        pins,
        HashMap::from([
            (alike, Some(lore_storage::hash::hash_slice(b"one"))),
            (split, None)
        ])
    );
}

/// The changes a mount conflict's resolve realizes at a folder holding a parent file and a link
/// whose two pins hold different files at the top of the mount are the parent file's alone.
#[tokio::test]
async fn the_changes_at_a_mount_are_the_parents_own_where_a_link_below_it_is_repinned() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let target = RepositoryId::from(uuid::Uuid::now_v7());
            let holding = async |names: &[&str]| {
                in_memory::linked_revision_holding(&repository, target, names).await
            };
            let first = holding(&["x.txt", "y.txt"]).await;
            let second = holding(&["x.txt", "z.txt"]).await;
            let parent = async |pin: Hash| {
                let state = State::new();
                let shared = add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    directory("shared"),
                    "shared",
                )
                .await;
                add(
                    &state,
                    repository.clone(),
                    shared,
                    in_memory::file("p.txt"),
                    "p.txt",
                )
                .await;
                let lib = add(
                    &state,
                    repository.clone(),
                    shared,
                    link_node("lib", target, pin),
                    "lib",
                )
                .await;
                state
                    .link_add(
                        repository.clone(),
                        target,
                        tracking(),
                        pin,
                        lib,
                        LinkFlags::NoFlags,
                    )
                    .await
                    .expect("registering the link");
                let revision =
                    in_memory::commit(&repository, &state, Hash::default(), branch_id()).await;
                in_memory::revision_state(&repository, revision).await
            };
            let (held, chosen) = (parent(first).await, parent(second).await);

            let changes = lore_revision::stage::mount_changes(
                &repository,
                &held,
                &chosen,
                &RelativePath::new_from_initial_path("shared").expect("a valid path"),
            )
            .await
            .expect("diffing the mount");

            assert_eq!(
                crate::helper::test_reported(&changes),
                [("M".to_string(), "shared/p.txt".to_string())]
            );
        })
        .await;
}

/// Remote storage holding the revisions `held`, which it answers a query for as full matches and
/// every other as not found, or refusing every query and get with `refusal`. It serves no get, and
/// counts the addresses it is asked about or for.
#[derive(Default)]
struct HoldingStorage {
    held: Vec<Hash>,
    refusal: Option<lore_transport::ProtocolError>,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl lore_transport::Storage for HoldingStorage {
    async fn session_start(
        &self,
        _: lore_base::types::Partition,
        _: &str,
    ) -> Result<u32, lore_transport::ProtocolError> {
        Ok(1)
    }

    async fn session_stop(&self, _: u32) -> Result<(), lore_transport::ProtocolError> {
        Ok(())
    }

    async fn get(
        &self,
        _: u32,
        _: &Address,
    ) -> Result<(lore_base::types::Fragment, bytes::Bytes), lore_transport::ProtocolError> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(self.refusal.clone().unwrap_or_else(|| {
            lore_transport::ProtocolError::internal("the holding remote serves no gets")
        }))
    }

    async fn put(
        &self,
        _: u32,
        _: Address,
        _: lore_base::types::Fragment,
        _: Option<bytes::Bytes>,
    ) -> Result<(), lore_transport::ProtocolError> {
        Err(lore_transport::ProtocolError::internal(
            "the holding remote takes no puts",
        ))
    }

    async fn query(
        &self,
        _: u32,
        addresses: &[Address],
    ) -> Result<bytes::Bytes, lore_transport::ProtocolError> {
        use lore_transport::quic::storage_service::QueryStatus;
        self.asked
            .fetch_add(addresses.len(), std::sync::atomic::Ordering::SeqCst);
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        Ok(addresses
            .iter()
            .map(|address| {
                if self.held.contains(&address.hash) {
                    QueryStatus::ExistFullMatch as u8
                } else {
                    QueryStatus::NotFound as u8
                }
            })
            .collect())
    }

    async fn verify(
        &self,
        _: u32,
        _: &Address,
        _: bool,
    ) -> Result<lore_base::types::VerifyResult, lore_transport::ProtocolError> {
        Err(lore_transport::ProtocolError::internal(
            "the holding remote verifies nothing",
        ))
    }

    async fn copy(
        &self,
        _: u32,
        _: lore_base::types::Partition,
        _: Address,
        _: Context,
    ) -> Result<(), lore_transport::ProtocolError> {
        Err(lore_transport::ProtocolError::internal(
            "the holding remote copies nothing",
        ))
    }
}

/// Whether `revision` is a revision of a repository whose local store holds a line of `count`
/// revisions, oldest first, where the mounts pin `held(line)` and the remote holds `storage(line)`,
/// with the line and the addresses the remote was asked about.
async fn revision_of_a_line(
    count: u64,
    revision: impl FnOnce(&[Hash]) -> Hash,
    held: impl FnOnce(&[Hash]) -> Vec<Hash>,
    storage: impl FnOnce(&[Hash]) -> HoldingStorage,
) -> (Result<bool, LinkError>, usize) {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = crate::paged_remote::client_stores().await;
            let line = crate::branch::write_line(&stores.writer, Hash::default(), 1, count).await;
            let storage = Arc::new(storage(&line));
            let link = crate::paged_remote::client_on_storage(
                &stores,
                Arc::new(crate::paged_remote::PagedRemote::new(
                    BranchId::default(),
                    Hash::default(),
                )),
                vec![storage.clone()],
            );

            let answer = is_revision_of(&link, revision(&line), &held(&line)).await;

            (
                answer,
                storage.asked.load(std::sync::atomic::Ordering::SeqCst),
            )
        })
        .await
}

/// A walk reads what a nested link held before a merge pending in it from the staged state holding
/// that link, and so knows a merge of diverged history there by its second parent.
#[tokio::test]
async fn a_link_walk_knows_a_pending_merge_of_a_nested_link() {
    in_memory::run(async |root| {
        let (a, b) = (RepositoryId::from([1; 16]), RepositoryId::from([2; 16]));
        let before = revision_linking(&root, b, &[]).await;
        let nested = root.to_link_context(b).await;
        let merge = in_memory::revision_state(&nested, before).await;
        merge.set_revision_number(0);
        merge.set_parent_self(Hash::from_u64(9));
        merge.set_parent_other(before);
        let merge = merge
            .serialize(nested, &in_memory::token())
            .await
            .expect("storing the merge");
        let holder = root.to_link_context(a).await;
        let committed = revision_linking(&root, a, &[("b", b, merge)]).await;
        let staged = in_memory::revision_state(&holder, committed).await;
        let mut row = staged
            .link_list(holder.clone())
            .await
            .expect("listing the link")[0];
        row.signature = before;
        staged
            .serialize_link_merge_state(holder.clone(), &[LinkMergeEntry::rollback(row)])
            .await
            .expect("recording the merge");
        staged.reparent_onto(committed);
        let staged = staged
            .serialize(holder, &in_memory::token())
            .await
            .expect("storing the staged state");

        let reached = collect_with_context(&root, vec![first_reach(a, staged, "a")])
            .await
            .expect("walking the links");

        let walked = &reached[1].pins[0];
        assert_eq!(walked.pin, merge);
        assert_eq!((walked.base, walked.reconciles), (before, true));
    })
    .await;
}

/// A nested link that an uncommitted change removed from a link the user added gets its branch at the
/// pin the revision the change was made on holds, as does one a merge pending in the link removed,
/// of the history of another branch or of the link's own.
#[tokio::test]
async fn a_branch_reaches_a_nested_link_an_uncommitted_change_removed() {
    in_memory::run(async |root| {
        let [linked, nested] = [1, 2].map(|byte| RepositoryId::from([byte; 16]));
        let nested_pin = held_revision(&root, nested, Hash::default(), &[]).await;
        let base = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("nested", nested, nested_pin)],
        )
        .await;
        let edited = changed_revision(&root, linked, base, &[]).await;
        let context = root.to_link_context(linked).await;
        let merge = State::new();
        merge.set_parent_self(Hash::from_u64(9));
        merge.set_parent_other(base);
        let own_history = merge
            .serialize(context, &in_memory::token())
            .await
            .expect("storing the merge");
        let expected = vec![
            (linked, base, "vendor".to_string()),
            (nested, nested_pin, "vendor/nested".to_string()),
        ];

        let before = [("vendor", linked, base)];
        for (staged, merging) in [
            (edited, &[][..]),
            (edited, &before[..]),
            (own_history, &before[..]),
        ] {
            let starts = branch_starts(&root, &[], &[("vendor", linked, staged)], merging)
                .await
                .expect("every start is held");
            assert_eq!(starts, expected);
        }
    })
    .await;
}

/// A repository whose links uncommitted changes removed from two linked repositories starts where
/// the branches made in those two link it: at the newest of the pins, whichever link comes first,
/// and nowhere where the pins diverged. The pin of a revision neither branch starts at doesn't
/// count.
#[tokio::test]
async fn a_branch_starts_a_removed_nested_link_where_the_linked_branches_link_it() {
    in_memory::run(async |root| {
        let [first, second, nested] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let older = held_revision(&root, nested, Hash::default(), &[]).await;
        let newer = held_revision(&root, nested, older, &[]).await;
        let context = root.to_link_context(nested).await;
        let diverged = in_memory::child(&context, older, "diverged").await;
        let holding = async |holder, pin| {
            let base =
                held_revision(&root, holder, Hash::default(), &[("nested", nested, pin)]).await;
            (base, changed_revision(&root, holder, base, &[]).await)
        };
        // `first` is committed and `second` only added, and each lost its nested link.
        let starts = async |first_pin, second_pin, replaced: Option<Hash>| {
            let (first_base, first_changed) = holding(first, first_pin).await;
            let (second_base, second_changed) = holding(second, second_pin).await;
            let committed = match replaced {
                Some(pin) => holding(first, pin).await.0,
                None => first_base,
            };
            let starts = branch_starts(
                &root,
                &[("first", first, committed)],
                &[
                    ("first", first, first_changed),
                    ("second", second, second_changed),
                ],
                &[],
            )
            .await?;
            assert_eq!(
                starts[..2],
                [
                    (first, first_base, "first".to_string()),
                    (second, second_base, "second".to_string())
                ]
            );
            let [(repository, start, mounts)] = &starts[2..] else {
                panic!("one nested repository, got {starts:?}");
            };
            assert_eq!(*repository, nested);
            Ok::<_, branch::BranchError>((*start, mounts.clone()))
        };
        let both = "first/nested, second/nested".to_string();

        for (first_pin, second_pin) in [(older, newer), (newer, older)] {
            let start = starts(first_pin, second_pin, None).await;
            assert_eq!(start.expect("one line"), (newer, both.clone()));
        }
        let start = starts(newer, newer, Some(diverged)).await;
        assert_eq!(start.expect("one start"), (newer, both));
        let refused = starts(newer, diverged, None)
            .await
            .expect_err("pins on diverged lines");
        assert!(refused.is_invalid_arguments(), "{refused}");
    })
    .await;
}

/// A link removed below another that an uncommitted change repinned gets its branch by the revision
/// the repinned one starts at, and is reported once: the pins of the revision the outer change was
/// made on, whose nested link diverged, don't count. Where that revision's link was removed too, the
/// branch follows its pins down.
#[tokio::test]
async fn a_branch_settles_three_levels_of_links_from_the_outermost_inward() {
    in_memory::run(async |root| {
        let [outer, middle, inner] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let kept = held_revision(&root, inner, Hash::default(), &[]).await;
        let other = held_revision(&root, inner, Hash::default(), &[]).await;
        let linking = async |pin| {
            held_revision(&root, middle, Hash::default(), &[("inner", inner, pin)]).await
        };
        let (middle_base, middle_replaced) = (linking(kept).await, linking(other).await);
        let outer_base = held_revision(
            &root,
            outer,
            Hash::default(),
            &[("middle", middle, middle_replaced)],
        )
        .await;
        let middle_changed = changed_revision(&root, middle, middle_base, &[]).await;

        for (links, middle_start, inner_start) in [
            (&[("middle", middle, middle_changed)][..], middle_base, kept),
            (&[][..], middle_replaced, other),
        ] {
            let outer_changed = changed_revision(&root, outer, outer_base, links).await;
            let starts = branch_starts(&root, &[], &[("outer", outer, outer_changed)], &[])
                .await
                .expect("one start for each repository");
            assert_eq!(
                starts,
                [
                    (outer, outer_base, "outer".to_string()),
                    (middle, middle_start, "outer/middle".to_string()),
                    (inner, inner_start, "outer/middle/inner".to_string()),
                ]
            );
        }
    })
    .await;
}

/// A link that an uncommitted change removed counts beside one the next commit keeps, since the branch
/// made where it was removed still holds it: the repository starts at the newer of their pins, and at
/// neither where they diverged. A link that the change only repins doesn't count at its old pin. The
/// outcome is reported under the kept link.
#[tokio::test]
async fn a_branch_counts_a_removed_link_beside_a_kept_one() {
    in_memory::run(async |root| {
        let [first, second, nested] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let older = held_revision(&root, nested, Hash::default(), &[]).await;
        let newer = held_revision(&root, nested, older, &[]).await;
        let diverged = held_revision(&root, nested, Hash::default(), &[]).await;
        let keeping =
            held_revision(&root, first, Hash::default(), &[("nested", nested, older)]).await;
        // The change to `second`, committed or only added, leaves it linking `left`.
        let start = async |pin, committed: bool, left: &[Row<'_>]| {
            let base =
                held_revision(&root, second, Hash::default(), &[("nested", nested, pin)]).await;
            let changed = changed_revision(&root, second, base, left).await;
            let rows = [("first", first, keeping), ("second", second, base)];
            let starts = branch_starts(
                &root,
                &rows[..1 + usize::from(committed)],
                &[("first", first, keeping), ("second", second, changed)],
                &[],
            )
            .await?;
            let reached = starts.iter().find(|(id, _, _)| *id == nested);
            Ok::<_, branch::BranchError>(reached.map(|(_, start, mounts)| (*start, mounts.clone())))
        };

        for committed in [false, true] {
            let removed = start(newer, committed, &[]).await;
            assert_eq!(
                removed.expect("one line"),
                Some((newer, "first/nested".to_string())),
                "committed {committed}"
            );
            let refused = start(diverged, committed, &[])
                .await
                .expect_err("pins on diverged lines");
            assert!(refused.is_invalid_arguments(), "{refused}");
            for pin in [newer, diverged] {
                let repinned = start(pin, committed, &[("nested", nested, older)]).await;
                assert_eq!(
                    repinned.expect("one pin"),
                    Some((older, "first/nested, second/nested".to_string())),
                    "committed {committed}"
                );
            }
        }
    })
    .await;
}

/// Where two uncommitted changes to one revision remove a link of it and repin it, it counts at the
/// revision's pin as well.
#[tokio::test]
async fn a_branch_counts_a_link_that_one_of_two_changes_removed() {
    in_memory::run(async |root| {
        let [first, second, shared, nested] =
            [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
        let older = held_revision(&root, nested, Hash::default(), &[]).await;
        let newer = held_revision(&root, nested, older, &[]).await;
        let base =
            held_revision(&root, shared, Hash::default(), &[("nested", nested, newer)]).await;
        let mut staged = Vec::new();
        for (name, holder, left) in [
            ("first", first, &[][..]),
            ("second", second, &[("nested", nested, older)][..]),
        ] {
            let changed = changed_revision(&root, shared, base, left).await;
            let held =
                held_revision(&root, holder, Hash::default(), &[("shared", shared, base)]).await;
            let holding =
                changed_revision(&root, holder, held, &[("shared", shared, changed)]).await;
            staged.push((name, holder, holding));
        }

        let starts = branch_starts(&root, &[], &staged, &[])
            .await
            .expect("one line");

        assert_eq!(start_in(&starts, nested), Some(newer));
    })
    .await;
}

/// A repository that only replaced links reach gets its branch at their pin: below a link the root
/// replaced, however deep, or one that an uncommitted change did. Of two such repositories the outer
/// one's start chooses the inner one's, whatever else links the inner one.
#[tokio::test]
async fn a_branch_reaches_what_only_replaced_links_do_from_the_outermost_inward() {
    in_memory::run(async |root| {
        let [holder, middle, other, inner] =
            [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
        let pin = held_revision(&root, inner, Hash::default(), &[]).await;
        let newer = held_revision(&root, inner, pin, &[]).await;
        let diverged = held_revision(&root, inner, Hash::default(), &[]).await;
        let linking = async |holder, links: &[Row<'_>]| {
            let old = held_revision(&root, holder, Hash::default(), links).await;
            (old, held_revision(&root, holder, old, &[]).await)
        };
        let (middle_old, middle_new) = linking(middle, &[("inner", inner, pin)]).await;
        let (holder_old, holder_new) = linking(holder, &[("middle", middle, middle_old)]).await;

        let deep = branch_starts(
            &root,
            &[
                ("holder", holder, holder_old),
                ("middle", middle, middle_new),
            ],
            &[
                ("holder", holder, holder_new),
                ("middle", middle, middle_new),
            ],
            &[],
        )
        .await;
        assert_eq!(start_in(&deep.expect("one pin"), inner), Some(pin));

        let repinning =
            changed_revision(&root, holder, holder_old, &[("middle", middle, middle_new)]).await;
        let repinned = branch_starts(&root, &[], &[("holder", holder, repinning)], &[]).await;
        assert_eq!(start_in(&repinned.expect("one pin"), inner), Some(pin));

        for elsewhere in [newer, diverged] {
            let (other_old, other_new) = linking(other, &[("inner", inner, elsewhere)]).await;
            let (holder_old, holder_new) = linking(
                holder,
                &[("middle", middle, middle_old), ("other", other, other_old)],
            )
            .await;
            let starts = branch_starts(
                &root,
                &[("holder", holder, holder_old), ("other", other, other_new)],
                &[("holder", holder, holder_new), ("other", other, other_new)],
                &[],
            )
            .await;
            assert_eq!(start_in(&starts.expect("one start"), inner), Some(pin));
        }
    })
    .await;
}

/// A revision of `holder`, which the store records as held by the remote, with the folder `art`,
/// answered beside it, and next to that the link `row`.
async fn revision_beside_a_folder(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    row: Option<Row<'_>>,
) -> (Hash, NodeID) {
    let mut entries = vec![("art/a.txt", Linked::File(b"a"))];
    let path = row.map(|(name, _, _)| format!("libs/{name}"));
    entries.extend(
        path.iter()
            .zip(row)
            .map(|(path, (_, linked, pin))| (path.as_str(), Linked::Link(linked, pin))),
    );
    let revision = linked_revision_storing(root, holder, &entries).await;
    let context = root.to_link_context(holder).await;
    record_pushed(&context, revision).await;
    let state = in_memory::revision_state(&context, revision).await;
    let folder = state
        .find_subnode(context, ROOT_NODE, hash_string("art"))
        .await
        .expect("finding the folder");
    (revision, folder)
}

/// Adds the link `row` to `state`, a state of the repository of `context`, mounting `folder`.
async fn mount_folder(
    context: &Arc<RepositoryContext>,
    state: &Arc<State>,
    (name, linked, pin): Row<'_>,
    folder: NodeID,
) {
    let node = lore_revision::node::Node {
        child: folder,
        ..link_node(name, linked, pin)
    };
    let node = add(state, context.clone(), ROOT_NODE, node, name).await;
    let (branch, flags) = (BranchId::default(), LinkFlags::NoFlags);
    state
        .link_add(context.clone(), linked, branch, pin, node, flags)
        .await
        .expect("registering the link");
}

/// A kept link counts where a mount exposes another folder than the one holding it, though a replaced
/// link reaches the same revision, at a mount that exposes it or at the same place outside the
/// mounts.
#[tokio::test]
async fn a_branch_counts_a_kept_link_outside_the_mounted_folders() {
    in_memory::run(async |root| {
        let [replaced, kept, middle, nested, inner] =
            [1, 2, 3, 4, 5].map(|byte| RepositoryId::from([byte; 16]));
        let older = held_revision(&root, inner, Hash::default(), &[]).await;
        let newer = held_revision(&root, inner, older, &[]).await;
        let nested_pin =
            held_revision(&root, nested, Hash::default(), &[("inner", inner, newer)]).await;
        let nesting = [("nested", nested, nested_pin)];
        let middle_old = held_revision(&root, middle, Hash::default(), &nesting).await;
        let middle_new = held_revision(&root, middle, middle_old, &nesting).await;
        let holding = async |holder, pin: Option<Hash>| {
            let row = pin.map(|pin| ("middle", middle, pin));
            revision_beside_a_folder(&root, holder, row).await
        };
        let updated = holding(replaced, None).await;
        for (whole, replaced_pin, kept_pin) in [
            (true, middle_old, middle_old),
            (false, middle_old, middle_old),
            (false, middle_old, middle_new),
        ] {
            let before = holding(replaced, Some(replaced_pin)).await;
            let beside = holding(kept, Some(kept_pin)).await;
            let state_of = async |(pin, folder): (Hash, NodeID)| {
                let state = pinning_state(&root, &[("inner", inner, older)]).await;
                let folder = if whole { ROOT_NODE } else { folder };
                mount_folder(&root, &state, ("replaced", replaced, pin), folder).await;
                mount_folder(&root, &state, ("kept", kept, beside.0), beside.1).await;
                state
            };

            let starts = branch_starts_over(
                &root,
                &state_of(before).await,
                &state_of(updated).await,
                RootBranch::Pushed,
            )
            .await
            .expect("one line");

            assert_eq!(
                start_in(&starts, inner),
                Some(newer),
                "whole mount: {whole}"
            );
        }
    })
    .await;
}

/// The links of the revision an uncommitted change was made on count only where the branch starts
/// there: a repository another link pins at a newer revision starts at that one, and what only the
/// older one links gets no branch, whether the next commit keeps the other link or a change removed
/// it.
#[tokio::test]
async fn a_branch_follows_no_revision_a_change_was_made_on_but_the_one_it_starts_at() {
    in_memory::run(async |root| {
        let [linked, other, nested, inner] =
            [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
        let inner_pin = held_revision(&root, inner, Hash::default(), &[]).await;
        let nested_pin = held_revision(
            &root,
            nested,
            Hash::default(),
            &[("inner", inner, inner_pin)],
        )
        .await;
        let older = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("nested", nested, nested_pin)],
        )
        .await;
        let newer = held_revision(&root, linked, older, &[]).await;
        let changed = changed_revision(&root, linked, older, &[]).await;
        let other_base =
            held_revision(&root, other, Hash::default(), &[("linked", linked, newer)]).await;
        let other_changed = changed_revision(&root, other, other_base, &[]).await;

        for (other_pin, mounts) in [
            (other_base, "linked, other/linked"),
            (other_changed, "linked"),
        ] {
            let starts = branch_starts(
                &root,
                &[],
                &[("linked", linked, changed), ("other", other, other_pin)],
                &[],
            )
            .await
            .expect("one line");

            assert_eq!(
                starts,
                [
                    (linked, newer, mounts.to_string()),
                    (other, other_base, "other".to_string()),
                ]
            );
        }
    })
    .await;
}

/// A revision a walk first reads at the depth limit is followed where the revision an uncommitted
/// change was made on links it further out, down to the limit from there.
#[tokio::test]
async fn a_branch_follows_a_removed_link_to_a_revision_the_walk_met_at_the_depth_limit() {
    in_memory::run(async |root| {
        let limit = lore_revision::state::MAX_LINK_DEPTH;
        let repositories: Vec<RepositoryId> = (1..=2 * limit as u8)
            .map(|byte| RepositoryId::from([byte; 16]))
            .collect();
        let mut pin = held_revision(&root, repositories[2 * limit - 1], Hash::default(), &[]).await;
        let mut pins = vec![pin];
        for pair in repositories.windows(2).rev() {
            pin = held_revision(&root, pair[0], Hash::default(), &[("next", pair[1], pin)]).await;
            pins.insert(0, pin);
        }
        let linked = RepositoryId::from([99; 16]);
        let deepest = (repositories[limit - 1], pins[limit - 1]);
        let base = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("deep", deepest.0, deepest.1)],
        )
        .await;
        let changed = changed_revision(&root, linked, base, &[]).await;

        let starts = branch_starts(
            &root,
            &[],
            &[
                ("chain", repositories[0], pins[0]),
                ("linked", linked, changed),
            ],
            &[],
        )
        .await
        .expect("every start is held");

        let mut reached: Vec<_> = starts.iter().map(|&(id, start, _)| (id, start)).collect();
        reached.sort_unstable_by_key(|&(id, _start)| id);
        let mut expected: Vec<_> = repositories.into_iter().zip(pins).collect();
        // The removed link reaches the deepest at two links from the root, not at the limit.
        expected.truncate(limit - 1 + limit - 1);
        expected.push((linked, base));
        assert_eq!(reached, expected);
    })
    .await;
}

/// A revision that uncommitted changes to links at two depths build on, and what it links, are read
/// once each.
#[tokio::test]
async fn a_branch_reads_a_revision_changed_at_two_depths_once() {
    let (immutable, mutable, execution) = test_store_create().await.expect("making test stores");
    crate::helper::in_place(LORE_CONTEXT.scope(execution, async move {
        let (_stores, counting) =
            crate::paged_remote::counted_stores_over(immutable, mutable.clone());
        let root = in_memory::repository(counting.clone(), mutable);
        let [linked, outer, nested] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let nested_pin = held_revision(&root, nested, Hash::default(), &[]).await;
        let base = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("nested", nested, nested_pin)],
        )
        .await;
        let changed = changed_revision(&root, linked, base, &[]).await;
        let outer_base =
            held_revision(&root, outer, Hash::default(), &[("linked", linked, base)]).await;
        let outer_changed =
            changed_revision(&root, outer, outer_base, &[("linked", linked, changed)]).await;
        let read = [base, nested_pin];
        for revision in read {
            counting.count_reads_of(revision);
        }
        let before = read.map(|revision| counting.reads_of(revision));

        let starts = branch_starts(
            &root,
            &[],
            &[("linked", linked, changed), ("outer", outer, outer_changed)],
            &[],
        )
        .await
        .expect("every start is held");

        assert_eq!(starts.len(), 3);
        let after = read.map(|revision| counting.reads_of(revision));
        assert_eq!([after[0] - before[0], after[1] - before[1]], [1, 1]);
    }))
    .await;
}

/// Two repositories that have linked each other at different revisions start where the linked branches
/// link them, whichever repository comes first: a pin that only a revision no branch starts at holds
/// doesn't count, diverged or not, and one that a revision found last to be a start holds does.
#[tokio::test]
async fn a_branch_settles_repositories_that_link_each_other_in_any_order() {
    in_memory::run(async |root| {
        for ids in [[1, 2, 3, 4], [2, 1, 4, 3]] {
            let [other, outer, first, second] = ids.map(|byte| RepositoryId::from([byte; 16]));
            let first_old = held_revision(&root, first, Hash::default(), &[]).await;
            let removing = async |holder, row: Row<'_>| {
                let base = held_revision(&root, holder, Hash::default(), &[row]).await;
                (base, changed_revision(&root, holder, base, &[]).await)
            };
            let second_start = async |committed: &[Row<'_>], staged: &[Row<'_>]| {
                let starts = branch_starts(&root, committed, staged, &[]).await?;
                let reached = starts.iter().find(|(id, _, _)| *id == second);
                Ok::<_, branch::BranchError>(reached.map(|(_, start, _)| *start))
            };

            let old = held_revision(&root, second, Hash::default(), &[]).await;
            let first_new =
                held_revision(&root, first, first_old, &[("second", second, old)]).await;
            let (_, outer_changed) = removing(outer, ("first", first, first_new)).await;
            for parent in [old, Hash::default()] {
                let new =
                    held_revision(&root, second, parent, &[("first", first, first_old)]).await;
                let replaced =
                    held_revision(&root, other, Hash::default(), &[("second", second, new)]).await;
                let updated = held_revision(&root, other, replaced, &[]).await;
                let start = second_start(
                    &[("other", other, replaced)],
                    &[("other", other, updated), ("outer", outer, outer_changed)],
                )
                .await;
                assert_eq!(start.expect("one start"), Some(old), "{ids:?}");
            }

            let old = held_revision(
                &root,
                second,
                Hash::default(),
                &[("first", first, first_old)],
            )
            .await;
            let (_, other_changed) = removing(other, ("second", second, old)).await;
            for parent in [old, Hash::default()] {
                let new = held_revision(&root, second, parent, &[]).await;
                let first_new =
                    held_revision(&root, first, first_old, &[("second", second, new)]).await;
                let (_, outer_changed) = removing(outer, ("first", first, first_new)).await;
                let start = second_start(
                    &[],
                    &[
                        ("other", other, other_changed),
                        ("outer", outer, outer_changed),
                    ],
                )
                .await;
                if parent == old {
                    assert_eq!(start.expect("one line"), Some(new), "{ids:?}");
                } else {
                    let refused = start.expect_err("pins on diverged lines");
                    assert!(refused.is_invalid_arguments(), "{ids:?}: {refused}");
                }
            }
        }
    })
    .await;
}

/// Starts that move many times over pins on one line settle: repositories that only replaced links
/// reach, each one link deeper than the last, each move the first of a long chain of repositories to
/// a newer revision, and so every repository of the chain to its other one.
#[tokio::test]
async fn a_branch_settles_a_long_chain_that_starts_found_later_move_again() {
    in_memory::run(async |root| {
        const ROUNDS: usize = 5;
        const CHAIN: usize = 14;
        let id = |kind: usize, index: usize| RepositoryId::from([(16 * kind + index) as u8; 16]);
        let chained = |index| id(1, index);
        // `below[side]` is the link each revision of a side of the chain holds to the next one.
        let mut below: [Vec<Row<'_>>; 2] = [Vec::new(), Vec::new()];
        let mut sides: [Vec<Row<'_>>; 2] = [Vec::new(), Vec::new()];
        for index in (1..CHAIN).rev() {
            let mut parent = Hash::default();
            for side in 0..2 {
                parent = held_revision(&root, chained(index), parent, &below[side]).await;
                below[side] = vec![("next", chained(index), parent)];
                sides[side].push(("next", chained(index), parent));
            }
        }
        let last = [sides[0][0].2, sides[1][0].2];
        let mut line = vec![held_revision(&root, chained(0), Hash::default(), &below[0]).await];
        for round in 1..=ROUNDS {
            let parent = line[round - 1];
            line.push(held_revision(&root, chained(0), parent, &below[round % 2]).await);
        }

        let mut committed = Vec::new();
        let mut staged = vec![("first".to_string(), chained(0), line[0])];
        let mut replace = async |repository, links: &[Row<'_>], in_root: bool| {
            let old = held_revision(&root, repository, Hash::default(), links).await;
            let new = held_revision(&root, repository, old, &[]).await;
            if in_root {
                committed.push((repository.to_string(), repository, old));
            }
            staged.push((repository.to_string(), repository, new));
            old
        };
        let mut deeper: Option<Row<'_>> = None;
        for round in (1..=ROUNDS).rev() {
            let moving = [("first", chained(0), line[round])];
            let moving = held_revision(&root, id(2, round), Hash::default(), &moving).await;
            let mut links = vec![("moving", id(2, round), moving)];
            links.extend(deeper);
            let replaced = id(3, round);
            deeper = Some((
                "deeper",
                replaced,
                replace(replaced, &links, round == 1).await,
            ));
        }
        // Reaches the whole chain near the root, as the depth limit cuts it off elsewhere.
        for (side, links) in sides.iter_mut().enumerate() {
            let names: Vec<String> = (0..links.len()).map(|index| index.to_string()).collect();
            let named = links.iter().zip(&names);
            let links: Vec<Row<'_>> = named
                .map(|(row, name)| (name.as_str(), row.1, row.2))
                .collect();
            replace(id(4, side), &links, true).await;
        }
        let [committed, staged] = [&committed, &staged].map(|links| -> Vec<Row<'_>> {
            let rows = links
                .iter()
                .map(|(name, id, pin)| (name.as_str(), *id, *pin));
            rows.collect()
        });

        let starts = branch_starts(&root, &committed, &staged, &[])
            .await
            .expect("no pins diverged");

        assert_eq!(start_in(&starts, chained(0)), Some(line[ROUNDS]));
        assert_eq!(
            start_in(&starts, chained(CHAIN - 1)),
            Some(last[ROUNDS % 2])
        );
    })
    .await;
}

/// Links that form a cycle over pins that diverged, so that each start would undo the other, refuse
/// the create.
#[tokio::test]
async fn a_branch_over_a_cycle_of_diverged_pins_is_refused() {
    in_memory::run(async |root| {
        let [outer, other, first, second] = [1, 2, 3, 4].map(|byte| RepositoryId::from([byte; 16]));
        let diverged = held_revision(&root, first, Hash::default(), &[]).await;
        let diverged = held_revision(&root, first, diverged, &[]).await;
        let second_old = held_revision(&root, second, Hash::default(), &[]).await;
        let second_new =
            held_revision(&root, second, second_old, &[("first", first, diverged)]).await;
        let first_pin = held_revision(
            &root,
            first,
            Hash::default(),
            &[("second", second, second_new)],
        )
        .await;
        let mut staged = Vec::new();
        for (name, holder, row) in [
            ("outer", outer, ("first", first, first_pin)),
            ("other", other, ("second", second, second_old)),
        ] {
            let base = held_revision(&root, holder, Hash::default(), &[row]).await;
            staged.push((
                name,
                holder,
                changed_revision(&root, holder, base, &[]).await,
            ));
        }

        let refused = branch_starts(&root, &[], &staged, &[])
            .await
            .expect_err("no start holds");
        assert!(refused.is_invalid_arguments(), "{refused}");
    })
    .await;
}

/// A chain of `links` repositories with IDs from one on, each linking the next, the last of them
/// `row`: the row of the root's link to the first. With `below`, the row the last links at the
/// revision its change was made on, each holds an uncommitted change that leads down to `row`.
async fn chain_to<'a>(
    root: &Arc<RepositoryContext>,
    links: usize,
    mut row: Row<'a>,
    mut below: Option<Row<'a>>,
) -> Row<'a> {
    for byte in 1..=links as u8 {
        let holder = RepositoryId::from([byte; 16]);
        let held = below.unwrap_or(row);
        let held = held_revision(root, holder, Hash::default(), &[held]).await;
        if below.is_some() {
            row = (
                "next",
                holder,
                changed_revision(root, holder, held, &[row]).await,
            );
            below = Some(("next", holder, held));
        } else {
            row = ("next", holder, held);
        }
    }
    row
}

/// The links of the revision an uncommitted change was made on are followed from where the change
/// is, to the depth limit from there, though a kept link pins that revision too: at the limit, where
/// the walk follows none, or so near it that the walk stops short of what the change reaches.
#[tokio::test]
async fn a_branch_follows_a_revision_changed_near_the_root_that_a_link_far_down_pins() {
    in_memory::run(async |root| {
        let [linked, nested, inner] = [97, 98, 99].map(|byte| RepositoryId::from([byte; 16]));
        let inner_pin = held_revision(&root, inner, Hash::default(), &[]).await;
        let nested_pin = held_revision(
            &root,
            nested,
            Hash::default(),
            &[("inner", inner, inner_pin)],
        )
        .await;
        let base = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("nested", nested, nested_pin)],
        )
        .await;
        let changed = changed_revision(&root, linked, base, &[]).await;
        let limit = lore_revision::state::MAX_LINK_DEPTH;
        for links in [limit - 3, limit - 2, limit - 1] {
            let (_, first, pin) = chain_to(&root, links, ("linked", linked, base), None).await;

            let starts = branch_starts(
                &root,
                &[],
                &[("chain", first, pin), ("linked", linked, changed)],
                &[],
            )
            .await
            .expect("every start is held");

            assert_eq!(
                [linked, nested, inner].map(|id| start_in(&starts, id)),
                [Some(base), Some(nested_pin), Some(inner_pin)],
                "a chain of {links} links"
            );
        }
    })
    .await;
}

/// An uncommitted change at the depth limit, whose links the walk doesn't follow, says nothing of the
/// links it removes: a link that a change nearer the root repins is replaced beside it.
#[tokio::test]
async fn a_branch_takes_no_link_as_removed_by_a_change_at_the_depth_limit() {
    in_memory::run(async |root| {
        let [linked, nested] = [98, 99].map(|byte| RepositoryId::from([byte; 16]));
        let old = held_revision(&root, nested, Hash::default(), &[]).await;
        let first = held_revision(&root, nested, Hash::default(), &[]).await;
        let new = held_revision(&root, nested, first, &[]).await;
        let base = held_revision(&root, linked, Hash::default(), &[("nested", nested, old)]).await;
        let near = changed_revision(&root, linked, base, &[("nested", nested, new)]).await;
        let far = changed_revision(
            &root,
            linked,
            base,
            &[("nested", nested, new), ("again", nested, new)],
        )
        .await;
        let (_, first, pin) = chain_to(
            &root,
            lore_revision::state::MAX_LINK_DEPTH - 1,
            ("linked", linked, far),
            Some(("linked", linked, base)),
        )
        .await;

        let starts = branch_starts(
            &root,
            &[],
            &[("chain", first, pin), ("linked", linked, near)],
            &[],
        )
        .await
        .expect("the replaced pin doesn't count");

        assert_eq!(start_in(&starts, nested), Some(new));
    })
    .await;
}

/// A link outside the mounted folders, met at the depth limit first, is followed from further out,
/// where the revision an uncommitted change was made on reaches it.
#[tokio::test]
async fn a_branch_follows_a_link_outside_the_mounts_from_further_out() {
    in_memory::run(async |root| {
        let [linked, holder, nested, inner] =
            [96, 97, 98, 99].map(|byte| RepositoryId::from([byte; 16]));
        let inner_pin = held_revision(&root, inner, Hash::default(), &[]).await;
        let nested_pin = held_revision(
            &root,
            nested,
            Hash::default(),
            &[("inner", inner, inner_pin)],
        )
        .await;
        let (holder_pin, folder) =
            revision_beside_a_folder(&root, holder, Some(("nested", nested, nested_pin))).await;
        // A revision of `repository` mounting the folder of `holder`.
        let mounting = async |repository: RepositoryId| {
            let context = root.to_link_context(repository).await;
            let state = State::new();
            mount_folder(&context, &state, ("holder", holder, holder_pin), folder).await;
            let revision = in_memory::commit(&context, &state, Hash::default(), branch_id()).await;
            record_pushed(&context, revision).await;
            revision
        };
        let last = RepositoryId::from([90; 16]);
        let row = ("last", last, mounting(last).await);
        let links = lore_revision::state::MAX_LINK_DEPTH - 3;
        let (_, first, pin) = chain_to(&root, links, row, None).await;
        let base = mounting(linked).await;
        let changed = changed_revision(&root, linked, base, &[]).await;

        let starts = branch_starts(
            &root,
            &[],
            &[("chain", first, pin), ("linked", linked, changed)],
            &[],
        )
        .await
        .expect("every start is held");

        assert_eq!(start_in(&starts, inner), Some(inner_pin));
    })
    .await;
}

/// Uncommitted changes to one revision at two depths have what the revision links followed to the
/// depth limit from each: past the limit from the inner one, a repository is reported at the outer
/// one's place alone.
#[tokio::test]
async fn a_branch_follows_a_revision_changed_at_two_depths_to_the_limit_from_each() {
    in_memory::run(async |root| {
        let [linked, nested, inner] = [97, 98, 99].map(|byte| RepositoryId::from([byte; 16]));
        let inner_pin = held_revision(&root, inner, Hash::default(), &[]).await;
        let nested_pin = held_revision(
            &root,
            nested,
            Hash::default(),
            &[("inner", inner, inner_pin)],
        )
        .await;
        let base = held_revision(
            &root,
            linked,
            Hash::default(),
            &[("nested", nested, nested_pin)],
        )
        .await;
        let changed = changed_revision(&root, linked, base, &[]).await;
        // The innermost of the chain links `linked` one link above the limit.
        let mut row = ("linked", linked, changed);
        let mut below = ("linked", linked, base);
        for byte in 1..lore_revision::state::MAX_LINK_DEPTH as u8 - 1 {
            let holder = RepositoryId::from([byte; 16]);
            let held = held_revision(&root, holder, Hash::default(), &[below]).await;
            let holding = changed_revision(&root, holder, held, &[row]).await;
            (row, below) = (("next", holder, holding), ("next", holder, held));
        }

        let starts = branch_starts(
            &root,
            &[],
            &[("chain", row.1, row.2), ("linked", linked, changed)],
            &[],
        )
        .await
        .expect("every start is held");

        let reported = starts.iter().find(|(id, _, _)| *id == inner);
        assert_eq!(
            reported.map(|(_, start, mounts)| (*start, mounts.as_str())),
            Some((inner_pin, "linked/nested/inner"))
        );
    })
    .await;
}

/// What the instance's revision links, at any depth, is taken as held by the remote where that
/// revision was pushed, without a look at the store's record or at the remote, which there is none
/// of here. Where the instance's branch is ahead of the remote, or has moved off the revision, and
/// for a link only added, the remote is asked.
#[tokio::test]
async fn a_branch_takes_what_a_pushed_revision_links_as_held() {
    in_memory::run(async |root| {
        let [linked, nested, added] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let nested_pin = revision_linking(&root, nested, &[]).await;
        let base = revision_linking(&root, linked, &[("nested", nested, nested_pin)]).await;
        let added_pin = revision_linking(&root, added, &[]).await;
        let changed = changed_revision(&root, linked, base, &[]).await;
        let edited = ("linked", linked, changed);
        for (on, staged, held) in [
            (RootBranch::Pushed, &[edited][..], true),
            (
                RootBranch::Pushed,
                &[edited, ("added", added, added_pin)][..],
                false,
            ),
            (RootBranch::Ahead, &[edited][..], false),
            (RootBranch::Moved, &[edited][..], false),
        ] {
            let committed = pinning_state(&root, &[("linked", linked, base)]).await;
            let staged = pinning_state(&root, staged).await;

            let starts = branch_starts_over(&root, &committed, &staged, on).await;

            if held {
                let starts = starts.expect("the pushed revision links the starts");
                assert_eq!(start_in(&starts, linked), Some(base));
                assert_eq!(start_in(&starts, nested), Some(nested_pin));
            } else {
                let asked = starts.as_ref().is_err_and(|err| err.is_no_remote());
                assert!(asked, "{on:?}: got {starts:?}");
            }
        }
    })
    .await;
}

/// A linked repository that refuses the caller gets no branch, and leaves the starts of the others
/// as they are, those that a removed link chooses included, whatever the order of their IDs.
#[tokio::test]
async fn a_branch_settles_removed_links_beside_a_repository_that_refuses_the_caller() {
    in_memory::run(async |root| {
        for ids in [[1, 2, 3], [3, 2, 1]] {
            let [refused, nested, holder] = ids.map(|byte| RepositoryId::from([byte; 16]));
            lore_revision::lore::execution_context().record_repository_access(refused, false);
            let older = held_revision(&root, nested, Hash::default(), &[]).await;
            let newer = held_revision(&root, nested, older, &[]).await;
            let base =
                held_revision(&root, holder, Hash::default(), &[("nested", nested, newer)]).await;
            let changed = changed_revision(&root, holder, base, &[]).await;

            let starts = branch_starts(
                &root,
                &[],
                &[
                    ("refused", refused, Hash::from_u64(7)),
                    ("nested", nested, older),
                    ("holder", holder, changed),
                ],
                &[],
            )
            .await
            .expect("the others have starts");

            assert_eq!(
                [refused, nested, holder].map(|id| start_in(&starts, id)),
                [None, Some(newer), Some(base)]
            );
            lore_revision::lore::execution_context().record_repository_access(refused, true);
        }
    })
    .await;
}

/// A repository linked by one that comes to refuse the caller, and by a link that an uncommitted
/// change removed, starts by the removed link, at the place the refusing one linked it at or another.
#[tokio::test]
async fn a_branch_starts_by_a_removed_link_what_a_repository_that_refuses_the_caller_links_too() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for mount in ["vendor", "holder"] {
                let stores = crate::paged_remote::client_stores().await;
                let remote = crate::paged_remote::PagedRemote::new(branch_id(), Hash::default());
                let root = crate::paged_remote::uploading_client_on(
                    &stores,
                    Arc::new(remote.lacking_others()),
                    vec![Arc::new(HoldingStorage {
                        refusal: Some(lore_base::error::NotAuthorized.into()),
                        ..HoldingStorage::default()
                    })],
                );
                root.set_disable_upload(true);
                let [refused, nested, holder] =
                    [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
                let pin = held_revision(&root, nested, Hash::default(), &[]).await;
                let links = [("nested", nested, pin)];
                let known = held_revision(&root, refused, Hash::default(), &links).await;
                let base = held_revision(&root, holder, Hash::default(), &links).await;
                let unknown = ("refused", refused, Hash::from_u64(7));
                let changed = changed_revision(&root, holder, base, &[unknown]).await;

                let starts = branch_starts(
                    &root,
                    &[("vendor", refused, known)],
                    &[(mount, holder, changed)],
                    &[],
                )
                .await
                .expect("the others have starts");

                assert_eq!(
                    starts,
                    [
                        (holder, base, mount.to_string()),
                        (nested, pin, format!("{mount}/nested")),
                    ]
                );
                lore_revision::lore::execution_context().record_repository_access(refused, true);
            }
        })
        .await;
}

/// A branch create is refused over a change made on an older pin than the branch starts at, where the
/// create writes a revision at the start: a link there names a branch, or pins a repository at a start
/// that has one. The commit of the change couldn't join that revision's line. A change made on the
/// start, a link that only the older pin names a branch for, and one that pins another revision than
/// the repository's start don't refuse it.
#[tokio::test]
async fn a_branch_is_refused_over_a_change_off_a_start_whose_links_the_create_repins() {
    in_memory::run(async |root| {
        let [shared, nested, inner] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let (tracked, named) = (BranchId::default(), branch_id());
        for (older_on, newer_on, nested_on, edits_older, ahead, refused) in [
            (named, named, tracked, true, false, true),
            (tracked, named, tracked, true, false, true),
            (tracked, tracked, named, true, false, true),
            (tracked, tracked, named, true, true, false),
            (named, tracked, tracked, true, false, false),
            (tracked, tracked, tracked, true, false, false),
            (named, named, named, false, false, false),
        ] {
            let inner_pin = held_revision(&root, inner, Hash::default(), &[]).await;
            let below = [("inner", inner, inner_pin)];
            let pin = held_revision_on(&root, nested, Hash::default(), &below, nested_on).await;
            let links = [("nested", nested, pin)];
            let older = held_revision_on(&root, shared, Hash::default(), &links, older_on).await;
            let newer = held_revision_on(&root, shared, older, &links, newer_on).await;
            let (base, base_on, other) = if edits_older {
                (older, older_on, newer)
            } else {
                (newer, newer_on, older)
            };
            let changed = changed_revision_on(&root, shared, base, &links, base_on).await;
            let mut staged = vec![("edited", shared, changed), ("other", shared, other)];
            if ahead {
                let start = held_revision_on(&root, nested, pin, &below, nested_on).await;
                staged.push(("nested", nested, start));
            }

            let starts = branch_starts(&root, &[], &staged, &[]).await;

            let case = (older_on, newer_on, nested_on, edits_older, ahead);
            if refused {
                assert!(
                    starts.as_ref().is_err_and(|err| err.is_invalid_arguments()),
                    "{case:?}: {starts:?}"
                );
            } else {
                let starts = starts.unwrap_or_else(|err| panic!("{case:?}: {err}"));
                assert_eq!(start_in(&starts, shared), Some(newer), "{case:?}");
            }
        }
    })
    .await;
}

/// Links that form a cycle, all of them removed by uncommitted changes, give each repository one
/// branch, at the newest of the pins the other branches link it at.
#[tokio::test]
async fn a_branch_over_removed_links_in_a_cycle_starts_each_repository_once() {
    in_memory::run(async |root| {
        let [outer, first, second] = [1, 2, 3].map(|byte| RepositoryId::from([byte; 16]));
        let oldest = held_revision(&root, first, Hash::default(), &[]).await;
        let second_pin =
            held_revision(&root, second, Hash::default(), &[("first", first, oldest)]).await;
        let first_pin =
            held_revision(&root, first, oldest, &[("second", second, second_pin)]).await;
        let base = held_revision(
            &root,
            outer,
            Hash::default(),
            &[("first", first, first_pin)],
        )
        .await;
        let changed = changed_revision(&root, outer, base, &[]).await;

        let starts = branch_starts(&root, &[], &[("outer", outer, changed)], &[])
            .await
            .expect("a cycle is cut");

        assert_eq!(
            starts,
            [
                (outer, base, "outer".to_string()),
                (
                    first,
                    first_pin,
                    "outer/first, outer/first/second/first".to_string()
                ),
                (second, second_pin, "outer/first/second".to_string()),
            ]
        );
    })
    .await;
}

/// A branch create asks the remote whether it holds a pin the local store doesn't record as held,
/// and records the answer, so the next create over the pin asks nothing.
#[tokio::test]
async fn a_pin_the_remote_says_it_holds_is_asked_about_once() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = crate::paged_remote::client_stores().await;
            let pin = crate::branch::write_line(&stores.writer, Hash::default(), 1, 1).await[0];
            let storage = Arc::new(HoldingStorage {
                held: vec![pin],
                ..HoldingStorage::default()
            });
            let remote = crate::paged_remote::PagedRemote::new(BranchId::default(), pin);
            let link = crate::paged_remote::client_on_storage(
                &stores,
                Arc::new(remote),
                vec![storage.clone()],
            );
            let linked = started_at(&link, (pin, 1), Hash::default(), branch_id()).await;

            for _ in 0..2 {
                branch::test_util::require_held_start(&in_memory::token(), &linked)
                    .await
                    .expect("the remote holds the pin");
            }

            assert_eq!(storage.asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        })
        .await;
}

/// A branch create asks the remote for nothing where the local store records that the remote holds
/// the start, and doesn't hold the metadata of it, which names the branch it was committed on.
#[tokio::test]
async fn a_start_recorded_as_held_without_its_metadata_takes_no_request() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let stores = crate::paged_remote::client_stores().await;
            let pin = crate::branch::write_line(&stores.writer, Hash::default(), 1, 1).await[0];
            let storage = Arc::new(HoldingStorage::default());
            let remote = crate::paged_remote::PagedRemote::new(BranchId::default(), pin);
            let link = crate::paged_remote::client_on_storage(
                &stores,
                Arc::new(remote),
                vec![storage.clone()],
            );
            branch::push::mark_present_durable(&link, vec![Address::zero_context_hash(pin)]).await;
            let linked = started_at(&link, (pin, 1), Hash::from_u64(5), branch_id()).await;

            branch::test_util::require_held_start(&in_memory::token(), &linked)
                .await
                .expect("the store records the start as held");

            assert_eq!(storage.asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        })
        .await;
}

/// A branch that starts below the latest of the branch its start was committed on, which is ahead of
/// the remote, takes one list of the remote's branch, at the number of the start, and no walk of the
/// branch back to it. That branch is the one the start records, whichever the link follows, and the
/// one the link follows where the start records none.
#[tokio::test]
async fn a_start_the_remotes_branch_has_moved_on_from_takes_one_list() {
    use crate::paged_remote::Anchor;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for recorded in [true, false] {
                let stores = crate::paged_remote::client_stores().await;
                let committed_on = branch_id();
                let (metadata, followed) = if recorded {
                    let named = crate::paged_remote::branch_metadata(&stores, committed_on).await;
                    (named, branch_id())
                } else {
                    (Hash::default(), committed_on)
                };
                let start = crate::paged_remote::remote_revision_in(
                    &stores.writer,
                    1,
                    Hash::default(),
                    metadata,
                )
                .await;
                let remote = Arc::new(
                    crate::paged_remote::PagedRemote::new(committed_on, Hash::from_u64(9))
                        .holding([&start])
                        .page(
                            Anchor::Number(1),
                            vec![(1, start.signature)],
                            Hash::default(),
                        ),
                );
                let storage = Arc::new(HoldingStorage {
                    held: vec![start.signature],
                    ..HoldingStorage::default()
                });
                let link =
                    crate::paged_remote::client_on_storage(&stores, remote.clone(), vec![storage]);
                store_ahead(&stores.writer, committed_on, Hash::from_u64(10)).await;
                let linked = started_at(&link, (start.signature, 1), metadata, followed).await;

                branch::test_util::require_held_start(&in_memory::token(), &linked)
                    .await
                    .expect("the remote's branch has the start");

                assert_eq!(
                    remote.listed_anchors(),
                    [Anchor::Number(1)],
                    "the start records its branch: {recorded}"
                );
            }
        })
        .await;
}

/// A branch is refused where the remote lacks its start, or the revision below it where the branch
/// of the start is ahead of the remote. The remote's branch is listed only for a start the remote
/// holds below that branch's latest, and another revision it holds with the start's number doesn't
/// stand in for the start.
#[tokio::test]
async fn a_start_is_refused_where_the_remote_lacks_it_or_a_revision_below_it() {
    use crate::paged_remote::Anchor;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for (holds_start, at_latest, listed) in [
                (false, false, vec![]),
                (true, true, vec![]),
                (true, false, vec![Anchor::Number(3)]),
            ] {
                let stores = crate::paged_remote::client_stores().await;
                let committed_on = branch_id();
                crate::branch::store_repository_metadata(&stores.writer, committed_on).await;
                let line = crate::branch::write_line(&stores.writer, Hash::default(), 1, 3).await;
                let [base, unpushed, start] = line[..] else {
                    panic!("a line of three revisions");
                };
                let metadata = crate::paged_remote::branch_metadata(&stores, committed_on).await;
                let mut remote_line = Vec::new();
                let mut parent = base;
                for number in [2, 3] {
                    let revision = crate::paged_remote::remote_revision_in(
                        &stores.writer,
                        number,
                        parent,
                        metadata,
                    )
                    .await;
                    parent = revision.signature;
                    remote_line.push(revision);
                }
                let remote = Arc::new(
                    crate::paged_remote::PagedRemote::new(committed_on, parent)
                        .metadata(metadata)
                        .lacking_others()
                        .holding(&remote_line)
                        .page(Anchor::Number(3), vec![(3, parent)], Hash::default()),
                );
                let storage = Arc::new(HoldingStorage {
                    held: [vec![base], vec![start; usize::from(holds_start)]].concat(),
                    ..HoldingStorage::default()
                });
                let link =
                    crate::paged_remote::client_on_storage(&stores, remote.clone(), vec![storage]);
                let latest = if at_latest { start } else { Hash::from_u64(10) };
                store_ahead(&stores.writer, committed_on, latest).await;
                let linked = started_at(&link, (start, 3), Hash::default(), committed_on).await;

                let refused =
                    branch::test_util::require_held_start(&in_memory::token(), &linked).await;

                assert!(
                    refused
                        .as_ref()
                        .is_err_and(|err| err.is_invalid_arguments()),
                    "holds the start: {holds_start}, lacks {unpushed}: {refused:?}"
                );
                assert_eq!(remote.listed_anchors(), listed);
            }
        })
        .await;
}

/// Stores `latest` as the latest revision of `branch`, which is ahead of the remote.
async fn store_ahead(repository: &Arc<RepositoryContext>, branch: BranchId, latest: Hash) {
    branch::store_latest(
        repository.clone(),
        branch,
        Hash::default(),
        latest,
        branch::BranchLatestStatus::Divergent,
    )
    .await
    .expect("storing the branch's latest");
}

/// The branch a cascade starts at `pin`, numbered `number` with its metadata at `metadata`, in
/// `link`, which one link that follows `followed` reaches.
async fn started_at(
    link: &Arc<RepositoryContext>,
    (pin, number): (Hash, u64),
    metadata: Hash,
    followed: BranchId,
) -> branch::CascadeRepository {
    branch::test_util::cascade_start(ReachedRepository {
        repository: link.id,
        context: link.clone(),
        reaches: vec![LinkReach {
            branch: followed,
            ..first_reach(link.id, pin, "linked")
        }],
        pins: vec![WalkedPin {
            pin,
            number,
            metadata,
            base: pin,
            reconciles: false,
            linked: Vec::new(),
            followed: true,
            pushed: false,
        }],
    })
    .await
    .expect("one link reaches the repository")
}

/// A revision a mount pins is the linked repository's even where the remote doesn't hold it.
#[tokio::test]
async fn a_revision_a_mount_pins_is_the_linked_repositorys() {
    let (answer, asked) = revision_of_a_line(
        1,
        |line| line[0],
        |line| vec![line[0]],
        |_| HoldingStorage::default(),
    )
    .await;

    assert!(answer.expect("the remote answers"));
    assert_eq!(asked, 1);
}

/// A revision the linked repository's remote holds is one of its own.
#[tokio::test]
async fn a_revision_the_remote_holds_is_the_linked_repositorys() {
    let (answer, asked) = revision_of_a_line(
        2,
        |line| line[1],
        |_| Vec::new(),
        |line| HoldingStorage {
            held: line.to_vec(),
            ..HoldingStorage::default()
        },
    )
    .await;

    assert!(answer.expect("the remote answers"));
    assert_eq!(asked, 1);
}

/// A local revision whose history reaches a pinned revision, or one the remote holds, is the
/// linked repository's.
#[tokio::test]
async fn a_local_revision_built_on_the_linked_repository_is_its_own() {
    let (on_a_pin, _) = revision_of_a_line(
        3,
        |line| line[2],
        |line| vec![line[0]],
        |_| HoldingStorage::default(),
    )
    .await;
    let (on_the_remote, _) = revision_of_a_line(
        3,
        |line| line[2],
        |_| Vec::new(),
        |line| HoldingStorage {
            held: vec![line[0]],
            ..HoldingStorage::default()
        },
    )
    .await;

    assert!(on_a_pin.expect("the history reaches the pin"));
    assert!(on_the_remote.expect("the remote answers"));
}

/// A revision in the local store that neither the remote holds nor whose history reaches a
/// revision of the linked repository is another repository's.
#[tokio::test]
async fn a_local_revision_of_another_repository_is_not_the_linked_repositorys() {
    let (answer, asked) = revision_of_a_line(
        3,
        |line| line[2],
        |_| vec![Hash::from([7; 32])],
        |_| HoldingStorage::default(),
    )
    .await;

    assert!(!answer.expect("the remote answers"));
    assert_eq!(
        asked, 3,
        "the revision, then its two ancestors in one query"
    );
}

/// The history is followed back no further than its bound, so a revision of the linked
/// repository past it is not reached.
#[tokio::test]
async fn the_history_is_followed_no_further_than_its_bound() {
    let length = lore_revision::branch::MAX_DIVERGENT_HISTORY_LENGTH as u64 + 2;
    let (answer, asked) = revision_of_a_line(
        length,
        |line| line[line.len() - 1],
        |line| vec![line[0]],
        |line| HoldingStorage {
            held: vec![line[0]],
            ..HoldingStorage::default()
        },
    )
    .await;

    assert!(!answer.expect("the remote answers"));
    assert_eq!(
        asked,
        1 + lore_revision::branch::MAX_DIVERGENT_HISTORY_LENGTH
    );
}

/// The remote's refusal of the caller is returned as it is, even for a revision a mount pins.
#[tokio::test]
async fn the_remotes_refusal_is_returned() {
    let (answer, _) = revision_of_a_line(
        1,
        |line| line[0],
        |line| vec![line[0]],
        |_| HoldingStorage {
            refusal: Some(lore_transport::ProtocolError::from(
                lore_base::error::NotAuthorized,
            )),
            ..HoldingStorage::default()
        },
    )
    .await;

    assert!(answer.expect_err("the remote refuses").is_not_authorized());
}

/// A parent staged on a committed revision linking each of `links` at its root at its name,
/// pinning its first revision in that revision and its second in the staged state, the link nodes
/// marked staged, with the nodes.
async fn staged_links_at(
    repository: &Arc<RepositoryContext>,
    links: &[(&str, &Arc<RepositoryContext>, Hash, Hash)],
) -> (Arc<State>, Vec<NodeID>) {
    let base = State::new();
    let mut nodes = Vec::new();
    for &(name, linked, pin, _) in links {
        let node = add(
            &base,
            repository.clone(),
            ROOT_NODE,
            link_node(name, linked.id, pin),
            name,
        )
        .await;
        base.link_add(
            repository.clone(),
            linked.id,
            BranchId::default(),
            pin,
            node,
            LinkFlags::NoFlags,
        )
        .await
        .expect("registering the link");
        nodes.push(node);
    }
    let committed = in_memory::commit(repository, &base, Hash::default(), branch_id()).await;
    let state = in_memory::revision_state(repository, committed).await;
    state.reparent_onto(committed);
    for (&(_, linked, _, staged), &node) in links.iter().zip(&nodes) {
        state
            .link_update(
                repository.clone(),
                linked.id,
                BranchId::default(),
                staged,
                node,
            )
            .await
            .expect("pinning the staged revision");
        state
            .node_set_link_target(repository, node, LinkPin::Revision(staged))
            .await
            .expect("pinning the link node");
        state
            .node_mark(repository, node, Mark::staged(NodeFlags::Staged, true))
            .await
            .expect("marking the link staged");
    }
    (state, nodes)
}

/// [`staged_links_at`] of `linked` alone, at `a`.
async fn staged_link_at(
    repository: &Arc<RepositoryContext>,
    linked: &Arc<RepositoryContext>,
    pin: Hash,
    staged: Hash,
) -> (Arc<State>, NodeID) {
    let (state, nodes) = staged_links_at(repository, &[("a", linked, pin, staged)]).await;
    (state, nodes[0])
}

/// What [`staged_content_below`] finds below the root of `state`, from `depth` links down.
async fn staged_content(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    depth: usize,
) -> Option<StagedContent> {
    staged_content_below(
        &LinkTracker::new(),
        (repository, state),
        (ROOT_NODE, &RelativePath::new()),
        depth,
    )
    .await
    .expect("finding the staged content")
}

/// A new repository linked from `repository`, with a committed revision holding `foo`.
async fn linked_with_foo(repository: &Arc<RepositoryContext>) -> (Arc<RepositoryContext>, Hash) {
    let linked = repository
        .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
        .await;
    let pin = revision_with_directories(&linked, &["foo"]).await;
    (linked, pin)
}

/// A revision of `linked` staged on `pin` with a merge in progress.
async fn merging_on(linked: &Arc<RepositoryContext>, pin: Hash) -> Hash {
    let merging = in_memory::revision_state(linked, pin).await;
    merging.reparent_onto(pin);
    merging.set_merge();
    merging
        .serialize(linked.clone(), &in_memory::token())
        .await
        .expect("serializing the merge in progress")
}

/// A revision of `linked` staged on its committed revision, linking `inner` at `a` at `staged`.
async fn staged_linking(
    linked: &Arc<RepositoryContext>,
    inner: &Arc<RepositoryContext>,
    pin: Hash,
    staged: Hash,
) -> (Hash, Hash) {
    let (state, _) = staged_link_at(linked, inner, pin, staged).await;
    let built_on = state.committed_revision();
    let staged = state
        .serialize(linked.clone(), &in_memory::token())
        .await
        .expect("serializing the staged revision");
    (built_on, staged)
}

fn path(path: &str) -> RelativePath {
    RelativePath::from_str(path).expect("a path")
}

/// Links staged for their pin alone hold no staged content, and the first by mount path that the
/// view keeps is named at the top: none is named one link down, nor where the view drops each.
#[tokio::test]
async fn the_first_link_staged_for_its_pin_alone_that_the_view_keeps_is_named_at_the_top() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (first, first_pin) = linked_with_foo(&repository).await;
            let (second, second_pin) = linked_with_foo(&repository).await;
            let first_moved = revision_with_directories(&first, &["foo", "bar"]).await;
            let second_moved = revision_with_directories(&second, &["foo", "bar"]).await;

            let (repinned, _) = staged_links_at(
                &repository,
                &[
                    ("a", &first, first_pin, first_moved),
                    ("b", &second, second_pin, second_moved),
                ],
            )
            .await;

            assert_eq!(
                staged_content(&repository, &repinned, 0).await,
                Some(StagedContent::Link(path("a")))
            );
            assert_eq!(staged_content(&repository, &repinned, 1).await, None);
            let viewing = |excluded: &[&str]| {
                Arc::new(repository.to_filter_context(Arc::new(test_filter(&[], excluded))))
            };
            assert_eq!(
                staged_content(&viewing(&["a"]), &repinned, 0).await,
                Some(StagedContent::Link(path("b")))
            );
            assert_eq!(
                staged_content(&viewing(&["a", "b"]), &repinned, 0).await,
                None
            );
        })
        .await;
}

/// Of an earlier link staged for its pin alone and a later link holding staged content, the content
/// is named.
#[tokio::test]
async fn staged_content_inside_a_later_link_is_named_before_a_link_staged_for_its_pin_alone() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (first, first_pin) = linked_with_foo(&repository).await;
            let (second, second_pin) = linked_with_foo(&repository).await;
            let moved = revision_with_directories(&first, &["foo", "bar"]).await;
            let second_staged = staged_on(&second, second_pin, "qux").await;

            let (state, _) = staged_links_at(
                &repository,
                &[
                    ("a", &first, first_pin, moved),
                    ("b", &second, second_pin, second_staged),
                ],
            )
            .await;

            assert_eq!(
                staged_content(&repository, &state, 0).await,
                Some(StagedContent::Node(path("b/qux")))
            );
        })
        .await;
}

/// A node added and staged inside a link is named by its path through the mount, up to the depth
/// limit, past which no link is read.
#[tokio::test]
async fn a_node_staged_inside_a_link_is_named_through_the_mount() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (linked, pin) = linked_with_foo(&repository).await;
            let staged = staged_on(&linked, pin, "baz").await;

            let (edited, _) = staged_link_at(&repository, &linked, pin, staged).await;

            let last = lore_revision::state::MAX_LINK_DEPTH - 1;
            let baz = Some(StagedContent::Node(path("a/baz")));
            assert_eq!(staged_content(&repository, &edited, 0).await, baz);
            assert_eq!(staged_content(&repository, &edited, last).await, baz);
            assert_eq!(staged_content(&repository, &edited, last + 1).await, None);
        })
        .await;
}

/// A node staged inside a link inside a link is named by its path through both mounts.
#[tokio::test]
async fn a_node_staged_two_links_down_is_named_through_both_mounts() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (outer, _) = linked_with_foo(&repository).await;
            let (inner, inner_pin) = linked_with_foo(&repository).await;
            let inner_staged = staged_on(&inner, inner_pin, "baz").await;
            let (built_on, outer_staged) =
                staged_linking(&outer, &inner, inner_pin, inner_staged).await;

            let (state, _) = staged_link_at(&repository, &outer, built_on, outer_staged).await;

            assert_eq!(
                staged_content(&repository, &state, 0).await,
                Some(StagedContent::Node(path("a/a/baz")))
            );
        })
        .await;
}

/// Of two links holding staged content, the one whose mount comes first by path is named.
#[tokio::test]
async fn of_two_links_holding_staged_content_the_first_by_mount_path_is_named() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (first, first_pin) = linked_with_foo(&repository).await;
            let (second, second_pin) = linked_with_foo(&repository).await;
            let first_staged = staged_on(&first, first_pin, "baz").await;
            let second_staged = staged_on(&second, second_pin, "qux").await;

            let (state, _) = staged_links_at(
                &repository,
                &[
                    ("b", &second, second_pin, second_staged),
                    ("a", &first, first_pin, first_staged),
                ],
            )
            .await;

            assert_eq!(
                staged_content(&repository, &state, 0).await,
                Some(StagedContent::Node(path("a/baz")))
            );
        })
        .await;
}

/// Below two links holding staged content, the walk checks for a cancel before it resolves the mount
/// of each link and the path of the node staged inside each; stopped at either check, it fails as
/// cancelled.
#[tokio::test]
async fn the_staged_content_below_two_links_is_found_with_a_check_before_each_path_it_resolves() {
    use lore_base::cancellation::test_util;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (first, first_pin) = linked_with_foo(&repository).await;
            let (second, second_pin) = linked_with_foo(&repository).await;
            let first_staged = staged_on(&first, first_pin, "baz").await;
            let second_staged = staged_on(&second, second_pin, "qux").await;
            let (state, _) = staged_links_at(
                &repository,
                &[
                    ("a", &first, first_pin, first_staged),
                    ("b", &second, second_pin, second_staged),
                ],
            )
            .await;
            let found_in_call = async |call| {
                let (tracker, root) = (LinkTracker::new(), RelativePath::new());
                LORE_CONTEXT
                    .scope(
                        cancellable_test_execution(call),
                        staged_content_below(
                            &tracker,
                            (&repository, &state),
                            (ROOT_NODE, &root),
                            0,
                        ),
                    )
                    .await
            };

            let call = lore_revision::runtime::Cancellation::new();
            let counting = test_util::start_sweep(&call, 0);
            let found = found_in_call(call).await;
            test_util::end_sweep(&counting);
            assert_eq!(
                found.expect("finding the staged content"),
                Some(StagedContent::Node(path("a/baz")))
            );
            let in_the_walk: Vec<_> = counting
                .sites()
                .into_iter()
                .filter(|site| Path::new(site.file()).ends_with(Path::new("src").join("link.rs")))
                .collect();
            let mut sites = in_the_walk.clone();
            sites.sort_unstable_by_key(|site| site.line());
            sites.dedup();
            let [node, mount] = sites[..] else {
                panic!("the walk checks before a node's path and a mount: {in_the_walk:?}");
            };
            let checked_at = |site| in_the_walk.iter().filter(|&&at| at == site).count();
            assert_eq!(checked_at(mount), 2, "once for the mount of each link");
            assert_eq!(checked_at(node), 2, "once for the node staged in each link");

            for site in [mount, node] {
                let call = lore_revision::runtime::Cancellation::new();
                let stopping = test_util::start_sweep_at(&call, site);
                let stopped = found_in_call(call).await;
                test_util::end_sweep(&stopping);
                assert!(
                    stopped.as_ref().is_err_and(|err| err.is_cancelled()),
                    "{stopped:?}"
                );
                assert_eq!(stopping.stopped_at(), Some(site));
            }
        })
        .await;
}

/// Listing the staged links of a staged tree that holds two links checks for a cancel before each
/// row of the staged and of the committed registry it reads; stopped at the first of those checks,
/// it fails as cancelled and checks nothing more.
#[tokio::test]
async fn the_staged_links_are_listed_with_a_check_before_each_row() {
    use lore_base::cancellation::test_util;

    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (first, first_pin) = linked_with_foo(&repository).await;
            let (second, second_pin) = linked_with_foo(&repository).await;
            let first_staged = staged_on(&first, first_pin, "baz").await;
            let second_staged = staged_on(&second, second_pin, "qux").await;
            let (state, _) = staged_links_at(
                &repository,
                &[
                    ("a", &first, first_pin, first_staged),
                    ("b", &second, second_pin, second_staged),
                ],
            )
            .await;
            let current = in_memory::revision_state(&repository, state.committed_revision()).await;
            let listed_in_call = async |call| {
                LORE_CONTEXT
                    .scope(
                        cancellable_test_execution(call),
                        list_staged_node_paths(&current, &state, repository.clone()),
                    )
                    .await
            };

            let call = lore_revision::runtime::Cancellation::new();
            let counting = test_util::start_sweep(&call, 0);
            let listed = listed_in_call(call).await;
            test_util::end_sweep(&counting);
            let mut listed: Vec<_> = listed
                .expect("listing the staged links")
                .into_iter()
                .map(|(path, _)| path.to_string())
                .collect();
            listed.sort();
            assert_eq!(listed, ["a", "b"]);
            let sites = counting.sites();
            assert!(
                sites.len() == 4
                    && sites.iter().all(|&site| site == sites[0])
                    && Path::new(sites[0].file()).ends_with(Path::new("src").join("link.rs")),
                "once for each row of the two registries: {sites:?}"
            );

            let call = lore_revision::runtime::Cancellation::new();
            let stopping = test_util::start_sweep(&call, 1);
            let stopped = listed_in_call(call).await;
            test_util::end_sweep(&stopping);
            assert!(
                stopped.as_ref().is_err_and(|err| err.is_cancelled()),
                "{stopped:?}"
            );
            assert_eq!(
                stopping.sites(),
                sites[..1],
                "the listing checks nothing once stopped"
            );
        })
        .await;
}

/// A merge in progress inside a link, or inside a link within it, names the mount it is in.
#[tokio::test]
async fn a_merge_in_progress_inside_a_link_names_its_mount() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let (outer, _) = linked_with_foo(&repository).await;
            let (inner, inner_pin) = linked_with_foo(&repository).await;
            let inner_merging = merging_on(&inner, inner_pin).await;

            let (merged, _) = staged_link_at(&repository, &inner, inner_pin, inner_merging).await;
            let (built_on, outer_staged) =
                staged_linking(&outer, &inner, inner_pin, inner_merging).await;
            let (nested, _) = staged_link_at(&repository, &outer, built_on, outer_staged).await;

            assert_eq!(
                staged_content(&repository, &merged, 0).await,
                Some(StagedContent::Merge(path("a")))
            );
            assert_eq!(
                staged_content(&repository, &nested, 0).await,
                Some(StagedContent::Merge(path("a/a")))
            );
        })
        .await;
}

/// Unstaging what a link's staged revision held, settled by the drain, puts the link back at the
/// committed pin and unstages it; a link whose pin change is staged keeps that pin, and stays
/// staged.
#[tokio::test]
async fn a_drained_link_left_holding_nothing_takes_the_revision_it_is_built_on() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = in_memory::repository(immutable, mutable);
            let linked = repository
                .to_link_context(RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
            let pin = revision_with_directories(&linked, &["foo"]).await;
            let moved = revision_with_directories(&linked, &["foo", "bar"]).await;

            for (built_on, unstaged) in [(pin, true), (moved, false)] {
                let staged = staged_on(&linked, built_on, "baz").await;
                let (state, node) = staged_link_at(&repository, &linked, pin, staged).await;
                let tracker = LinkTracker::new();
                let shared = tracker
                    .track((&repository, &state), node, linked.id, staged)
                    .await
                    .expect("tracking the link");
                let baz = shared
                    .find_subnode(linked.clone(), ROOT_NODE, hash_string("baz"))
                    .await
                    .expect("finding the staged directory");
                for clear in [Clear::Staged, Clear::Dirty] {
                    shared
                        .node_clear(&linked, baz, clear)
                        .await
                        .expect("unstaging the directory");
                }
                tracker.on_node_changed(&linked);

                let current =
                    in_memory::revision_state(&repository, state.committed_revision()).await;
                drain_link_tracker_unstaging(
                    repository.clone(),
                    &in_memory::token(),
                    state.clone(),
                    &tracker,
                    &current,
                )
                .await
                .expect("settling the link");

                let row = state
                    .link_find(repository.clone(), linked.id, node)
                    .await
                    .expect("reading the row");
                let link = state
                    .node(repository.clone(), node)
                    .await
                    .expect("reading the link");
                assert_eq!(row.signature(), built_on);
                assert_eq!(link.address.hash, built_on);
                assert_eq!(link.is_staged(), !unstaged);
            }
        })
        .await;
}

/// The name of the link whose node [`instance_with_a_discarded_link`] discards, long enough that a
/// repack of the names after it leaves its name past the end of the table.
const DISCARDED: &str = "a-link-whose-node-is-discarded";

/// A committed instance whose staged state links a repository at `a`, `b` and [`DISCARDED`], whose
/// link node is discarded and its row kept, and the repository it links. Where `unreadable` asks,
/// the block's names are repacked after a name appended to it, which leaves no readable path for
/// the discarded node.
async fn instance_with_a_discarded_link(
    unreadable: bool,
) -> (Arc<RepositoryContext>, TempDir, RepositoryId) {
    let (instance, tempdir) = committed_repository("", &[]).await;
    let linked = RepositoryId::from(uuid::Uuid::now_v7());
    let pin = linked_revision(&instance, linked).await;
    stage_mounts(
        &instance,
        &[
            ("a", linked, pin),
            ("b", linked, pin),
            (DISCARDED, linked, pin),
        ],
    )
    .await;
    let staged = staged_state(&instance).await;
    if unreadable {
        add(
            &staged,
            instance.clone(),
            ROOT_NODE,
            in_memory::file("f"),
            "f",
        )
        .await;
    }
    let discarded = staged
        .find_node_link(instance.clone(), DISCARDED)
        .await
        .expect("finding the link node")
        .node;
    lore_revision::state::node_discard_fused(staged.clone(), instance.clone(), discarded)
        .await
        .expect("discarding the link node");
    if unreadable {
        staged
            .block(instance.clone(), 0)
            .await
            .expect("reading the node block")
            .node_name_repack();
        assert!(staged.node_path(instance.clone(), discarded).await.is_err());
    }
    store_staged(&instance, &staged).await;
    (instance, tempdir, linked)
}

/// The staged state of `instance`.
async fn staged_state(instance: &Arc<RepositoryContext>) -> Arc<State> {
    let revision = lore_revision::instance::load_staged_revision(instance)
        .await
        .expect("loading the staged anchor")
        .expect("a staged state");
    State::deserialize(instance.clone(), revision)
        .await
        .expect("reading the staged state")
}

/// Stores `state` as the staged state of `instance`.
async fn store_staged(instance: &Arc<RepositoryContext>, state: &Arc<State>) {
    let token = instance
        .try_write_token()
        .expect("The repository was opened for writing");
    let staged = state
        .serialize(instance.clone(), token)
        .await
        .expect("storing the staged state");
    lore_revision::instance::store_staged_anchor(instance, staged)
        .await
        .expect("staging the state");
}

/// Commits the staged state of `instance`.
async fn commit_staged(
    instance: &Arc<RepositoryContext>,
) -> Result<Hash, lore_revision::commit::CommitError> {
    lore_revision::commit::commit_boxed(
        instance.clone(),
        instance
            .try_write_token()
            .expect("The repository was opened for writing"),
        lore_revision::commit::CommitOptions::new("Commit".to_string()),
    )
    .await
}

/// A commit through a link whose staged pin is a committed revision of the linked repository, as a
/// link update leaves it, fails with the failure of its read of the link's branch latest, here
/// `Cancelled`, and leaves the current anchor as it was.
#[tokio::test]
async fn a_failed_read_of_the_branch_latest_of_a_repinned_link_fails_the_commit() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (instance, tempdir) = committed_repository("", &[]).await;
            let linked = RepositoryId::from(uuid::Uuid::now_v7());
            let first = linked_revision(&instance, linked).await;
            let second =
                linked_revision_storing(&instance, linked, &[("m.txt", Linked::File(b"m"))]).await;
            stage_mounts(&instance, &[("a", linked, first)]).await;
            commit_staged(&instance).await.expect("committing the link");
            let (committed, instance_branch) =
                lore_revision::instance::load_current_anchor_boxed(&instance)
                    .await
                    .expect("loading the current anchor");
            let staged = State::deserialize(instance.clone(), committed)
                .await
                .expect("reading the committed state");
            let node = staged
                .find_node_link(instance.clone(), "a")
                .await
                .expect("finding the link")
                .node;
            repin_link_node(
                &staged,
                instance.clone(),
                linked,
                BranchId::default(),
                second,
                node,
                NodeFlags::StagedModify,
            )
            .await
            .expect("moving the link's pin");
            staged.reparent_onto(committed);
            store_staged(&instance, &staged).await;
            let (key, _) =
                branch::mutable_key(instance.salt(), branch::LATEST, linked, instance_branch);
            let cancelling = HookedStore::wrap(
                instance
                    .try_mutable_store_arc()
                    .expect("a writable repository"),
                move |call, loaded, _| match call {
                    StoreCall::Load if loaded == key => Err(StoreError::from(Cancelled)),
                    _ => Ok(()),
                },
                None,
            );
            let over = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(instance.immutable_store(), cancelling)
                        .with_path(tempdir.path())
                        .with_id(instance.id)
                        .with_instance_id(instance.instance_id),
                )
                .with_write_token(
                    instance
                        .try_write_token()
                        .expect("The repository was opened for writing")
                        .share(),
                ),
            );

            let recommitted = commit_staged(&over).await;

            assert!(
                recommitted.as_ref().is_err_and(|err| err.is_cancelled()),
                "{recommitted:?}"
            );
            let (current, _) = lore_revision::instance::load_current_anchor_boxed(&instance)
                .await
                .expect("loading the current anchor");
            assert_eq!(current, committed);
        })
        .await;
}

/// The local node of each row of the link registry of `revision`.
async fn registered_nodes(instance: &Arc<RepositoryContext>, revision: Hash) -> Vec<NodeID> {
    State::deserialize(instance.clone(), revision)
        .await
        .expect("reading the revision")
        .link_list(instance.clone())
        .await
        .expect("listing the links")
        .into_iter()
        .map(|row| row.local_node)
        .collect()
}

/// `lore link info` of the path of a committed row whose link node is discarded finds no link
/// there, and `lore link remove` of it takes the row out of the registry, so the commit of that
/// removal lands a registry without it.
#[tokio::test]
async fn the_row_of_a_discarded_link_node_is_no_link_and_its_removal_commits_the_registry_without_it()
 {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (instance, _tempdir, _) = instance_with_a_discarded_link(false).await;
            let committed = commit_staged(&instance)
                .await
                .expect("committing the stale row");
            let rows = registered_nodes(&instance, committed).await;
            assert_eq!(rows.len(), 3);

            let described =
                lore_revision::link::info::info_boxed(instance.clone(), relative_path(DISCARDED))
                    .await;
            assert!(
                described
                    .as_ref()
                    .is_err_and(|err| err.is_link_path_not_found()),
                "{described:?}"
            );

            lore_revision::link::remove::remove_boxed(
                instance.clone(),
                instance
                    .try_write_token()
                    .expect("The repository was opened for writing"),
                relative_path(DISCARDED),
            )
            .await
            .expect("removing the stale row");
            let removed = commit_staged(&instance)
                .await
                .expect("committing the removal");

            assert_eq!(registered_nodes(&instance, removed).await, rows[..2]);
        })
        .await;
}

/// `lore link list` of a registry holding a row whose link node is discarded warns once of that
/// row and lists every other link, where the row's path can be read and where it can't.
#[tokio::test]
async fn listing_links_warns_of_the_row_of_a_discarded_link_node_and_lists_the_others() {
    for unreadable in [false, true] {
        let (listed, events) = recorded(
            LoreGlobalArgs::default(),
            Box::pin(async move {
                let (instance, _tempdir, _) = instance_with_a_discarded_link(unreadable).await;
                lore_revision::link::list::list(instance).await.is_ok()
            }),
        )
        .await;

        assert_eq!(
            (
                listed,
                listed_paths(&events),
                warning_messages(&events).len()
            ),
            (true, vec!["a".to_string(), "b".to_string()], 1),
            "unreadable: {unreadable}"
        );
    }
}

/// A row whose link node is discarded in the registry of a linked repository is found through the
/// link holding it, and removing it moves that link's pin.
#[tokio::test]
async fn removing_a_nested_row_of_a_discarded_link_node_moves_the_outer_pin() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (instance, _tempdir) = committed_repository("", &[]).await;
            let outer = RepositoryId::from(uuid::Uuid::now_v7());
            let nested = RepositoryId::from(uuid::Uuid::now_v7());
            let linked = instance.to_link_context(outer).await;
            let holding = linked_revision_storing(
                &instance,
                outer,
                &[
                    ("o.txt", Linked::File(b"o")),
                    ("d", Linked::Link(nested, Hash::from_u64(1))),
                ],
            )
            .await;
            let state = in_memory::revision_state(&linked, holding).await;
            let discarded = state
                .find_node_link(linked.clone(), "d")
                .await
                .expect("finding the nested link node")
                .node;
            lore_revision::state::node_discard_fused(state.clone(), linked.clone(), discarded)
                .await
                .expect("discarding the nested link node");
            let pin = in_memory::commit(&linked, &state, holding, branch_id()).await;
            stage_mounts(&instance, &[("outer", outer, pin)]).await;
            let path = relative_path("outer/d");
            let staged = staged_state(&instance).await;
            let chain = resolve_link_chain(
                NodeMapping::root(instance.clone(), staged.clone()),
                staged,
                path.clone(),
                BranchId::default(),
                &[],
            )
            .await
            .expect("resolving the path");
            assert_eq!(
                (
                    chain.innermost.repository.id,
                    chain
                        .stale_row()
                        .await
                        .expect("reading the registry")
                        .map(|row| row.local_node)
                ),
                (outer, Some(discarded))
            );

            lore_revision::link::remove::remove_boxed(
                instance.clone(),
                instance
                    .try_write_token()
                    .expect("The repository was opened for writing"),
                path,
            )
            .await
            .expect("removing the nested stale row");

            let outer_row = staged_state(&instance)
                .await
                .link_list(instance.clone())
                .await
                .expect("listing the links")
                .into_iter()
                .find(|row| row.repository == outer)
                .expect("the outer link stays registered");
            assert_ne!(outer_row.signature, pin);
            assert_eq!(
                registered_nodes(&linked, outer_row.signature).await,
                Vec::<NodeID>::new()
            );
        })
        .await;
}

/// Stores at `hash` a list of one hole declaring `links` links of zeros.
async fn store_link_list_of_holes(repository: &RepositoryContext, hash: Hash, links: usize) {
    store_list_of_one_hole(
        &repository.immutable_store(),
        repository.id,
        Address::zero_context_hash(hash),
        (links * size_of::<LinkReference>()) as u64,
    )
    .await;
}

/// A link list of `MAX_LINK_COUNT` links loads, adding one more link to it is `Oversized`, and
/// moving a link it holds is not.
#[tokio::test]
async fn a_link_list_at_the_link_limit_loads_and_refuses_another_link() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let list = Hash::from([1; 32]);
            store_link_list_of_holes(&repository, list, MAX_LINK_COUNT).await;
            let state = State::new();
            state.set_link_list_hash(list);

            let links = state
                .link_list(repository.clone())
                .await
                .expect("a list at the limit loads");
            assert_eq!(links.len(), MAX_LINK_COUNT);
            let err = state
                .link_add(
                    repository.clone(),
                    RepositoryId::from([3; 16]),
                    BranchId::default(),
                    Hash::default(),
                    7,
                    LinkFlags::NoFlags,
                )
                .await
                .expect_err("a link past the limit is refused");
            assert!(err.is_oversized(), "{err}");
            state
                .link_add(
                    repository.clone(),
                    RepositoryId::from([0; 16]),
                    BranchId::default(),
                    Hash::from([5; 32]),
                    0,
                    LinkFlags::NoFlags,
                )
                .await
                .expect("moving a link the full registry holds");
        })
        .await;
}

/// A link list holding more than `MAX_LINK_COUNT` links is `Oversized`, listed or searched.
#[tokio::test]
async fn a_link_list_over_the_link_limit_is_oversized() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("making test stores");
            let repository = Arc::new(RepositoryContext::new_null_context(
                immutable_store,
                mutable_store,
                allow_all_repositories(),
            ));
            let list = Hash::from([2; 32]);
            store_link_list_of_holes(&repository, list, MAX_LINK_COUNT + 1).await;
            let state = State::new();
            state.set_link_list_hash(list);

            let listed = state.link_list(repository.clone()).await;
            assert!(matches!(listed, Err(ref err) if err.is_oversized()));
            let found = state
                .link_find(repository.clone(), RepositoryId::from([3; 16]), 7)
                .await;
            assert!(matches!(found, Err(ref err) if err.is_oversized()));
        })
        .await;
}
