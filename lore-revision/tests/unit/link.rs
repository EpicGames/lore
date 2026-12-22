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

/// The node at `path` in `state`.
async fn node_at(repository: &Arc<RepositoryContext>, state: &State, path: &str) -> NodeID {
    state
        .find_node_link(repository.clone(), path)
        .await
        .expect("resolving the path")
        .node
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

/// A revision of `holder` linking each of `links`, as (mount, repository, pin), at its root.
async fn revision_linking(
    root: &Arc<RepositoryContext>,
    holder: RepositoryId,
    links: &[(&str, RepositoryId, Hash)],
) -> Hash {
    let context = root.to_link_context(holder).await;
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
                BranchId::default(),
                pin,
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
    }
    in_memory::commit(&context, &state, Hash::default(), branch_id()).await
}

fn first_reach(repository: RepositoryId, pin: Hash, mount_path: &str) -> LinkReach {
    LinkReach {
        repository,
        pin,
        branch: branch_id(),
        source: LinkSource {
            revision: pin,
            node: ROOT_NODE,
        },
        place: LinkPlace::Mounted(mount_path.parse().expect("a path")),
        depth: 1,
        leads: true,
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
                LinkPinRealize::StateOnly,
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
/// every other as not found, or refusing every query with `refusal`. It counts the addresses it is
/// asked about.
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
        Err(lore_transport::ProtocolError::internal(
            "the holding remote serves no gets",
        ))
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
