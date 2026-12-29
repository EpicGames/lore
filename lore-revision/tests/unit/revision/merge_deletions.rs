// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // The tests delete files from the working tree directly.

//! `lore branch merge` of a file one branch deletes and the other changes: what the merge stages,
//! what a resolution and committing make of it, and what an abort leaves; and the changes a
//! revision's delta records, from its first parent.

use std::collections::BTreeMap;
use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::BoxFuture;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::repository::status::StatusOptions;
use lore_revision::repository::status::status_boxed;

use super::instance::CHERRY_PICK_RESOLUTIONS;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::MERGE_RESOLUTIONS;
use super::instance::RESOLUTION_NAMES;
use super::instance::REVERT_RESOLUTIONS;
use super::instance::Resolution;
use super::instance::UNRESOLVES;
use super::instance::branch_merge_resolve;
use super::instance::cherry_pick;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::first_parent_history;
use super::instance::mark_resolved;
use super::instance::merge_resolve_theirs;
use super::instance::node_at;
use super::instance::node_in;
use super::instance::paths_and_nodes;
use super::instance::resolve_mine;
use super::instance::resolve_theirs;
use super::instance::revert;
use super::instance::revision_state;
use super::instance::run;
use super::instance::settle_all;
use super::instance::stage;
use super::instance::staged_revision;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::sync_to;
use super::instance::with_flags;
use super::instance::working_tree;
use super::instance::write;
use crate::helper::in_place;
use crate::helper::recorded;
use crate::helper::test_filter;
use crate::helper::test_staged_by_intent;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 2] = ["Dir/x.txt", "Top.txt"];

/// The working tree of the fixtures once `Dir/x.txt` is gone.
fn without_x() -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([("Top.txt".to_string(), b"Top.txt".to_vec())])
}

/// Commits an edit of `Dir/x.txt` on a feature branch and `here` on main, both made on the first
/// revision, and merges the feature branch into main without committing.
async fn merge_over(instance: &Instance, here: Edit) {
    create_branch(instance, "feature").await;
    commit_edits(instance, &[Edit::Write("Dir/x.txt", "feature")], "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[here], "Main").await;
    start_merge(instance, "feature", true)
        .await
        .expect("Failed to merge");
}

/// The resolutions of the conflict of a file this branch deletes that keep the deletion: taking
/// our side, and marking it resolved with no file there.
const KEEPING_THE_DELETION: [(Resolution, &str); 2] = [
    (resolve_mine, "resolved taking our side"),
    (mark_resolved, "marked resolved"),
];

/// [`merge_over`] the deletion of `Dir/x.txt` on main.
async fn merge_deleted_here(instance: &Instance) {
    merge_over(instance, Edit::Delete("Dir/x.txt")).await;
}

/// The node the staged revision holds at `path`.
async fn staged_node(instance: &Instance, path: &str) -> Node {
    node_at(instance, staged_revision(instance).await, path).await
}

/// The adds, deletes and moves the delta of the current revision records, as the action and the
/// path ([`delta_entries`]).
async fn delta(instance: &Instance) -> Vec<(u16, String)> {
    delta_entries(instance, current(instance).await)
        .await
        .into_iter()
        .filter(|(action, ..)| *action != FileAction::Keep as u16)
        .map(|(action, path, ..)| (action, path))
        .collect()
}

/// The paths of the deletions the [`delta`] of the current revision records.
async fn deletions(instance: &Instance) -> Vec<String> {
    delta(instance)
        .await
        .into_iter()
        .filter(|(action, _)| *action == FileAction::Delete as u16)
        .map(|(_, path)| path)
        .collect()
}

/// Merges `latest`, the branch latest a remote answers, into `local`, the current revision and the
/// branch's local latest, without committing, as a sync of diverged history does.
pub(in crate::revision) async fn merge_diverged(instance: &Instance, local: Hash, latest: Hash) {
    let main = |previous, latest| {
        branch::store_latest(
            instance.repository.clone(),
            instance.main,
            previous,
            latest,
            BranchLatestStatus::Divergent,
        )
    };
    main(local, latest)
        .await
        .expect("Failed to move the branch");
    start_merge(instance, branch::DEFAULT_DEFAULT_NAME, true)
        .await
        .expect("Failed to merge");
    main(latest, local)
        .await
        .expect("Failed to move the branch back");
}

/// A file this branch deletes and the incoming branch changes is staged deleted in conflict, an
/// add taken back, with the incoming copy written beside the path; the commit refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_here_and_changed_there_is_staged_deleted_in_conflict() {
    run(
        "a_file_deleted_here_and_changed_there_is_staged_deleted_in_conflict",
        &TREE,
        |instance| async move {
            merge_deleted_here(&instance).await;

            let node = staged_node(&instance, "Dir/x.txt").await;
            assert!(node.is_staged_delete(), "flags {:#x}", node.flags);
            assert!(node.is_staged_add(), "flags {:#x}", node.flags);
            assert!(node.is_staged_merge_unresolved(), "flags {:#x}", node.flags);
            let mut expected = without_x();
            expected.insert("Dir/x.txt~theirs".to_string(), b"feature".to_vec());
            assert_eq!(working_tree(&instance.path), expected);

            let refused = commit(&instance, "Merge")
                .await
                .expect_err("The commit refuses an unresolved conflict");
            assert!(refused.is_conflict(), "{refused}");
        },
    )
    .await;
}

/// Resolving the conflict of a file this branch deletes, taking our side or marking it resolved
/// with no file there, commits the deletion and removes the incoming copy. The merge revision
/// records no change at the path, which neither parent it descends from first holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_deletion_commits_without_the_copies() {
    for (resolve, resolution) in KEEPING_THE_DELETION {
        run(
            "a_resolved_deletion_commits_without_the_copies",
            &TREE,
            move |instance| async move {
                merge_deleted_here(&instance).await;
                resolve(&instance, "Dir/x.txt").await;

                commit(&instance, "Merge")
                    .await
                    .expect("The resolved merge commits");
                assert_eq!(working_tree(&instance.path), without_x(), "{resolution}");
                assert_eq!(delta(&instance).await, [], "{resolution}");
            },
        )
        .await;
    }
}

/// A merge resolving a file this branch deletes, alone or with its directory, to our side or as
/// the deletion it is, records in its delta the deletion of a file the incoming branch deletes,
/// which the self parent holds, and no deletion of a node the merge staged that the self parent
/// does not hold, at the path or at another, such as the untouched `Dir/b.txt`. It leaves no
/// directory the self parent lacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_records_only_the_deletions_its_self_parent_holds() {
    const TREE: [&str; 3] = ["Dir/b.txt", "Dir/x.txt", "Top.txt"];
    for ((resolve, resolution), deleted) in KEEPING_THE_DELETION
        .into_iter()
        .flat_map(|settled| [(settled, "Dir/x.txt"), (settled, "Dir")])
    {
        run(
            "a_merge_records_only_the_deletions_its_self_parent_holds",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                commit_edits(
                    &instance,
                    &[Edit::Write("Dir/x.txt", "feature"), Edit::Delete("Top.txt")],
                    "Feature",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Delete(deleted)], "Main").await;
                start_merge(&instance, "feature", true)
                    .await
                    .expect("Failed to merge");
                resolve(&instance, "Dir/x.txt").await;

                commit(&instance, "Merge")
                    .await
                    .expect("The resolved merge commits");
                let context = format!("{deleted} deleted, {resolution}");
                assert_eq!(
                    delta(&instance).await,
                    [(FileAction::Delete as u16, "Top.txt".to_string())],
                    "{context}"
                );
                let kept = if deleted == "Dir" {
                    BTreeMap::new()
                } else {
                    BTreeMap::from([("Dir/b.txt".to_string(), b"Dir/b.txt".to_vec())])
                };
                assert_eq!(working_tree(&instance.path), kept, "{context}");
                assert_eq!(
                    instance.path.join("Dir").exists(),
                    deleted != "Dir",
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A commit of the deletion of a committed directory records the deletion of every node in it,
/// each held by the self parent, the directories below it included.
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_subtree_deletion_records_every_node() {
    const TREE: [&str; 3] = ["Dir/Sub/y.txt", "Dir/x.txt", "Top.txt"];
    run(
        "a_committed_subtree_deletion_records_every_node",
        &TREE,
        |instance| async move {
            commit_edits(&instance, &[Edit::Delete("Dir")], "Delete").await;
            let mut recorded = delta(&instance).await;
            recorded.sort_unstable();
            let deleted = FileAction::Delete as u16;
            assert_eq!(
                recorded,
                ["Dir", "Dir/Sub", "Dir/Sub/y.txt", "Dir/x.txt"]
                    .map(|path| (deleted, path.to_string()))
            );
        },
    )
    .await;
}

/// Plain staging, outside any merge, of a file by its path below a new directory in another
/// commits the file and the two new directories above it, which the delta records as added.
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_file_in_new_directories_commits_each_directory_as_added() {
    run(
        "a_staged_file_in_new_directories_commits_each_directory_as_added",
        &TREE,
        |instance| async move {
            write(&instance, "New/Deep/n.txt", "new");
            stage(&instance, &instance.path.join("New/Deep/n.txt")).await;
            commit(&instance, "Add").await.expect("The commit succeeds");
            let mut recorded = delta(&instance).await;
            recorded.sort_unstable();
            let added = FileAction::Add as u16;
            assert_eq!(
                recorded,
                ["New", "New/Deep", "New/Deep/n.txt"].map(|path| (added, path.to_string()))
            );
        },
    )
    .await;
}

/// A file this branch deletes, which the working tree holds again when its conflict is marked
/// resolved, is staged from the working tree as the add it is, and committed with its content.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_deletion_the_working_tree_holds_commits_the_file() {
    run(
        "a_resolved_deletion_the_working_tree_holds_commits_the_file",
        &TREE,
        |instance| async move {
            merge_deleted_here(&instance).await;
            write(&instance, "Dir/x.txt", "recreated");
            mark_resolved(&instance, "Dir/x.txt").await;

            let node = staged_node(&instance, "Dir/x.txt").await;
            assert!(!node.is_staged_delete(), "flags {:#x}", node.flags);
            assert!(node.is_staged_add(), "flags {:#x}", node.flags);
            assert!(node.is_staged_merge_resolved(), "flags {:#x}", node.flags);

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            let mut expected = without_x();
            expected.insert("Dir/x.txt".to_string(), b"recreated".to_vec());
            assert_eq!(working_tree(&instance.path), expected);
            assert_eq!(
                delta(&instance).await,
                [(FileAction::Add as u16, "Dir/x.txt".to_string())]
            );
            let merged = revision_state(&instance, current(&instance).await).await;
            let node = merged
                .find_node_link(instance.repository.clone(), "Dir/x.txt")
                .await
                .expect("The merge revision holds the file")
                .node;
            let node = merged
                .node(instance.repository.clone(), node)
                .await
                .expect("Failed to read the node");
            assert_eq!(node.size, b"recreated".len() as u64);
        },
    )
    .await;
}

/// A file this branch deletes, resolved taking our side and then resolved again, as the file the
/// working tree holds once more or taking their side, stays an add taken back and then added: the
/// staged node carries the add alone, never a modify of a node the self parent lacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_resolved_to_our_side_and_then_again_stays_an_add() {
    for theirs in [false, true] {
        run(
            "a_deletion_resolved_to_our_side_and_then_again_stays_an_add",
            &TREE,
            move |instance| async move {
                merge_deleted_here(&instance).await;
                resolve_mine(&instance, "Dir/x.txt").await;
                let node = staged_node(&instance, "Dir/x.txt").await;
                assert!(
                    node.is_staged_delete() && node.is_staged_add(),
                    "flags {:#x}",
                    node.flags
                );

                if theirs {
                    resolve_theirs(&instance, "Dir/x.txt").await;
                } else {
                    write(&instance, "Dir/x.txt", "recreated");
                    mark_resolved(&instance, "Dir/x.txt").await;
                }

                let node = staged_node(&instance, "Dir/x.txt").await;
                let context = format!("theirs {theirs}: flags {:#x}", node.flags);
                assert!(node.is_staged_add(), "{context}");
                assert!(!node.is_staged_delete(), "{context}");
                assert!(!node.is_staged_modify(), "{context}");
            },
        )
        .await;
    }
}

/// A directory this branch deletes, whose file the incoming branch changes, resolved taking our
/// side and then resolved again, taking their side or as the file the working tree holds once
/// more, is staged as the add it was, never a modify of a directory the self parent lacks: the
/// merge revision's delta records the directory and its file as added.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_deleted_here_resolved_to_our_side_and_then_again_is_committed_as_added() {
    for theirs in [false, true] {
        run(
            "a_directory_deleted_here_resolved_to_our_side_and_then_again_is_committed_as_added",
            &TREE,
            move |instance| async move {
                merge_over(&instance, Edit::Delete("Dir")).await;
                resolve_mine(&instance, "Dir/x.txt").await;
                let directory = staged_node(&instance, "Dir").await;
                assert!(
                    directory.is_staged_delete() && directory.is_staged_add(),
                    "theirs {theirs}: flags {:#x}",
                    directory.flags
                );

                if theirs {
                    resolve_theirs(&instance, "Dir/x.txt").await;
                } else {
                    write(&instance, "Dir/x.txt", "recreated");
                    mark_resolved(&instance, "Dir/x.txt").await;
                }

                let directory = staged_node(&instance, "Dir").await;
                let context = format!("theirs {theirs}: flags {:#x}", directory.flags);
                assert!(directory.is_staged_add(), "{context}");
                assert!(!directory.is_staged_delete(), "{context}");
                assert!(!directory.is_staged_modify(), "{context}");

                commit(&instance, "Merge")
                    .await
                    .expect("The resolved merge commits");
                let mut recorded = delta(&instance).await;
                recorded.sort_unstable();
                let added = FileAction::Add as u16;
                assert_eq!(
                    recorded,
                    ["Dir", "Dir/x.txt"].map(|path| (added, path.to_string())),
                    "theirs {theirs}"
                );
            },
        )
        .await;
    }
}

/// The files of the fixtures of a directory this branch deletes and an incoming change renames
/// only in case: `Dir/Sub`, holding two files and a directory holding a third.
const RENAMED_TREE: [&str; 4] = [
    "Dir/Sub/Deep/e.txt",
    "Dir/Sub/c.txt",
    "Dir/Sub/d.txt",
    "Top.txt",
];

/// The renames only in case of `Dir/Sub` and of the directory in it, with an edit of each file
/// below them.
const RENAMING: [Edit; 5] = [
    Edit::Move("Dir/Sub", "Dir/sub"),
    Edit::Move("Dir/sub/Deep", "Dir/sub/deep"),
    Edit::Write("Dir/sub/c.txt", "renamed"),
    Edit::Write("Dir/sub/d.txt", "renamed"),
    Edit::Write("Dir/sub/deep/e.txt", "renamed"),
];

/// The conflicts a [`RenamingOperation`] leaves: each renamed directory and each file below it,
/// sorted.
const RENAMED_CONFLICTS: [&str; 5] = [
    "Dir/sub",
    "Dir/sub/c.txt",
    "Dir/sub/d.txt",
    "Dir/sub/deep",
    "Dir/sub/deep/e.txt",
];

/// The files below the directories [`RENAMING`] renames, as it spells them.
const RENAMED_FILES: [&str; 3] = ["Dir/sub/c.txt", "Dir/sub/d.txt", "Dir/sub/deep/e.txt"];

/// An operation that brings [`RENAMING`] onto the main branch, which deletes `Dir/Sub`, and leaves
/// the conflicts [`RENAMED_CONFLICTS`] names staged, and the resolutions of a conflict it leaves.
struct RenamingOperation {
    /// The operation, for the assertion messages.
    name: &'static str,
    /// Commits the operation's revisions and the deletion on the main branch, and runs the
    /// operation there.
    run: for<'a> fn(&'a Instance) -> BoxFuture<'a, ()>,
    /// Taking our side, marking the conflict resolved as the working tree holds it, and taking
    /// their side, as [`RESOLUTION_NAMES`] names them.
    resolutions: [Resolution; 3],
}

/// A merge, a cherry-pick and a revert bringing [`RENAMING`] onto the main branch.
const RENAMING_OPERATIONS: [RenamingOperation; 3] = [
    RenamingOperation {
        name: "merge",
        run: |instance| Box::pin(merge_renamed_over_deleted(instance)),
        resolutions: MERGE_RESOLUTIONS,
    },
    RenamingOperation {
        name: "cherry-pick",
        run: |instance| Box::pin(cherry_pick_renamed_over_deleted(instance)),
        resolutions: CHERRY_PICK_RESOLUTIONS,
    },
    RenamingOperation {
        name: "revert",
        run: |instance| Box::pin(revert_renamed_over_deleted(instance)),
        resolutions: REVERT_RESOLUTIONS,
    },
];

/// Commits [`RENAMING`] on a feature branch and the deletion of `Dir/Sub` on main, and merges the
/// feature branch into main without committing.
async fn merge_renamed_over_deleted(instance: &Instance) {
    create_branch(instance, "feature").await;
    commit_edits(instance, &RENAMING, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Delete("Dir/Sub")], "Main").await;
    start_merge(instance, "feature", true)
        .await
        .expect("Failed to merge");
}

/// Commits [`RENAMING`] on a feature branch and the deletion of `Dir/Sub` on main, and
/// cherry-picks the feature branch's revision onto main, which the conflicts leave uncommitted.
async fn cherry_pick_renamed_over_deleted(instance: &Instance) {
    create_branch(instance, "feature").await;
    let picked = commit_edits(instance, &RENAMING, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Delete("Dir/Sub")], "Main").await;
    cherry_pick(instance, picked, "Cherry-pick").await;
}

/// Commits on main [`RENAMING`], a revision renaming the two directories back with the files'
/// first content, and the deletion of `Dir/Sub`, and reverts the revision renaming them back,
/// which the conflicts leave uncommitted.
async fn revert_renamed_over_deleted(instance: &Instance) {
    commit_edits(instance, &RENAMING, "Rename").await;
    let reverted = commit_edits(
        instance,
        &[
            Edit::Move("Dir/sub/deep", "Dir/sub/Deep"),
            Edit::Move("Dir/sub", "Dir/Sub"),
            Edit::Write("Dir/Sub/Deep/e.txt", "Dir/Sub/Deep/e.txt"),
            Edit::Write("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
            Edit::Write("Dir/Sub/d.txt", "Dir/Sub/d.txt"),
        ],
        "Rename back",
    )
    .await;
    commit_edits(instance, &[Edit::Delete("Dir/Sub")], "Delete").await;
    revert(instance, reverted).await;
}

/// The paths at which the staged revision holds a merge conflict, a deletion's included: those not
/// yet resolved, and those resolved, each sorted.
async fn conflicts(instance: &Instance) -> (Vec<String>, Vec<String>) {
    let (mut unresolved, mut resolved) = (Vec::new(), Vec::new());
    for (path, node) in paths_and_nodes(instance, staged_revision(instance).await, |_| true).await {
        if node.is_staged_merge_unresolved() {
            unresolved.push(path);
        } else if node.is_staged_merge_resolved() {
            resolved.push(path);
        }
    }
    unresolved.sort();
    resolved.sort();
    (unresolved, resolved)
}

/// Runs `operation`, then each of `steps`, a resolve with the resolution of `operation` at its
/// index, of the path it names, after which the conflicts it lists are still open, and commits.
/// Checks the conflicts open after each step, and what the commit records: each renamed file a
/// step resolved other than taking our side, added with the content the incoming change gave it,
/// with the renamed directories holding them, and nothing else changed.
async fn resolve_renamed(
    instance: &Instance,
    operation: &RenamingOperation,
    steps: &[(usize, &'static str, &'static [&'static str])],
) {
    let context = format!("{} {steps:?}", operation.name);
    (operation.run)(instance).await;
    assert_eq!(
        conflicts(instance).await,
        (RENAMED_CONFLICTS.map(String::from).to_vec(), Vec::new()),
        "{context}: the operation"
    );
    let mut kept = [true; RENAMED_FILES.len()];
    for &(resolution, named, left) in steps {
        (operation.resolutions[resolution])(instance, named).await;
        let resolved = RENAMED_CONFLICTS
            .into_iter()
            .filter(|path| !left.contains(path))
            .map(String::from)
            .collect();
        assert_eq!(
            conflicts(instance).await,
            (left.iter().map(|path| path.to_string()).collect(), resolved),
            "{context}: after {} {named:?}",
            RESOLUTION_NAMES[resolution]
        );
        for (file, kept) in RENAMED_FILES.iter().zip(&mut kept) {
            if named.is_empty() || *file == named || file.starts_with(&format!("{named}/")) {
                *kept = resolution != 0;
            }
        }
    }
    let committed = commit(instance, "Resolved")
        .await
        .unwrap_or_else(|err| panic!("{context}: {err}"));

    let held: Vec<&str> = RENAMED_FILES
        .iter()
        .zip(kept)
        .filter_map(|(file, kept)| kept.then_some(*file))
        .collect();
    let mut tree = BTreeMap::from([("Top.txt".to_string(), b"Top.txt".to_vec())]);
    tree.extend(
        held.iter()
            .map(|file| (file.to_string(), b"renamed".to_vec())),
    );
    assert_eq!(working_tree(&instance.path), tree, "{context}");
    let mut added: Vec<&str> = held.clone();
    if !held.is_empty() {
        added.push("Dir/sub");
    }
    if held.contains(&"Dir/sub/deep/e.txt") {
        added.push("Dir/sub/deep");
    }
    added.sort_unstable();
    let mut recorded: Vec<(u16, String, bool)> = delta_entries(instance, committed)
        .await
        .into_iter()
        .filter(|(action, ..)| *action != FileAction::Keep as u16)
        .map(|(action, path, flags, _)| (action, path, flags & change::Flags::Modify.bits() != 0))
        .collect();
    recorded.sort_unstable();
    assert_eq!(
        recorded,
        added
            .iter()
            .map(|path| (FileAction::Add as u16, path.to_string(), false))
            .collect::<Vec<_>>(),
        "{context}"
    );
}

/// A directory this branch deletes and an incoming change renames only in case, editing the files
/// below it, carries a conflict of its own, as does the directory in it that the change renames as
/// well. A resolve marks each of the two resolved once nothing below it is in conflict, and not
/// before, whether it names the files one by one, in either order, a directory, the directory
/// above them, which holds no conflict, or the whole tree: the inner directory with its file, and
/// the outer one with the last conflict below it, the inner directory's included. This holds for a
/// merge, a cherry-pick and a revert, taking our side, marking the conflicts resolved, taking their
/// side, and with the sides mixed so that the last resolve takes our side of a file in a directory
/// that keeps another, which no deletion of an emptied directory resolves. The operation then
/// commits each file not resolved taking our side, added, with the directories holding it.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflicted_directory_is_resolved_once_nothing_below_it_is_in_conflict() {
    type Step = (&'static str, &'static [&'static str]);
    const OUTER_LEFT: &[&str] = &["Dir/sub", "Dir/sub/c.txt", "Dir/sub/d.txt"];
    const INNER_LEFT: &[&str] = &["Dir/sub", "Dir/sub/deep", "Dir/sub/deep/e.txt"];
    const ONE_FILE_LEFT_OUTSIDE: &[&str] = &[
        "Dir/sub",
        "Dir/sub/d.txt",
        "Dir/sub/deep",
        "Dir/sub/deep/e.txt",
    ];
    const SEQUENCES: [&[Step]; 7] = [
        &[
            ("Dir/sub/deep/e.txt", OUTER_LEFT),
            ("Dir/sub/c.txt", &["Dir/sub", "Dir/sub/d.txt"]),
            ("Dir/sub/d.txt", &[]),
        ],
        &[
            ("Dir/sub/c.txt", ONE_FILE_LEFT_OUTSIDE),
            ("Dir/sub/d.txt", INNER_LEFT),
            ("Dir/sub/deep/e.txt", &[]),
        ],
        &[("Dir/sub/deep", OUTER_LEFT), ("Dir/sub", &[])],
        &[
            ("Dir/sub/c.txt", ONE_FILE_LEFT_OUTSIDE),
            ("Dir/sub/d.txt", INNER_LEFT),
            ("Dir/sub/deep", &[]),
        ],
        &[("Dir/sub", &[])],
        &[("Dir", &[])],
        &[("", &[])],
    ];
    const MIXED: [(usize, &str, &[&str]); 3] = [
        (0, "Dir/sub/deep/e.txt", OUTER_LEFT),
        (2, "Dir/sub/d.txt", &["Dir/sub", "Dir/sub/c.txt"]),
        (0, "Dir/sub/c.txt", &[]),
    ];
    for operation in &RENAMING_OPERATIONS {
        for resolution in 0..RESOLUTION_NAMES.len() {
            for sequence in SEQUENCES {
                let steps = sequence
                    .iter()
                    .map(|&(named, left)| (resolution, named, left))
                    .collect::<Vec<_>>();
                run(
                    "a_conflicted_directory_is_resolved_once_nothing_below_it_is_in_conflict",
                    &RENAMED_TREE,
                    move |instance| async move {
                        resolve_renamed(&instance, operation, &steps).await;
                    },
                )
                .await;
            }
        }
        run(
            "a_conflicted_directory_is_resolved_once_nothing_below_it_is_in_conflict",
            &RENAMED_TREE,
            move |instance| async move {
                resolve_renamed(&instance, operation, &MIXED).await;
            },
        )
        .await;
    }
}

/// Marking the file below both renamed directories unresolved again, once resolves of the three
/// files have marked both directories resolved, reopens the two directories, which carry a conflict
/// of their own, and sends the operation's unresolve event for the file and for each directory, the
/// inner one first; the other files stay resolved. Resolving the file again marks both resolved,
/// and the operation commits. This holds for a merge, a cherry-pick and a revert, each resolved
/// taking our side, marking the conflicts resolved and taking their side.
#[tokio::test(flavor = "multi_thread")]
async fn unresolving_a_file_reopens_the_conflicted_directories_above_it() {
    const REOPENED: [&str; 3] = ["Dir/sub", "Dir/sub/deep", "Dir/sub/deep/e.txt"];
    const STILL_RESOLVED: [&str; 2] = ["Dir/sub/c.txt", "Dir/sub/d.txt"];
    for (operation, unresolve) in RENAMING_OPERATIONS.iter().zip(UNRESOLVES) {
        for (resolve, resolution) in operation.resolutions.into_iter().zip(RESOLUTION_NAMES) {
            run(
                "unresolving_a_file_reopens_the_conflicted_directories_above_it",
                &RENAMED_TREE,
                move |instance| async move {
                    let context = format!("{} {resolution}", operation.name);
                    let resolved_all = (Vec::new(), RENAMED_CONFLICTS.map(String::from).to_vec());
                    (operation.run)(&instance).await;
                    for file in RENAMED_FILES {
                        resolve(&instance, file).await;
                    }
                    assert_eq!(conflicts(&instance).await, resolved_all, "{context}");
                    let events = resolve_events(unresolve(&instance, "Dir/sub/deep/e.txt")).await;
                    assert_eq!(
                        events,
                        ["Dir/sub/deep/e.txt", "Dir/sub/deep", "Dir/sub"].map(|path| (
                            operation.name,
                            false,
                            path.to_string()
                        )),
                        "{context}"
                    );
                    assert_eq!(
                        conflicts(&instance).await,
                        (
                            REOPENED.map(String::from).to_vec(),
                            STILL_RESOLVED.map(String::from).to_vec()
                        ),
                        "{context}, after the unresolve"
                    );
                    resolve(&instance, "Dir/sub/deep/e.txt").await;
                    assert_eq!(
                        conflicts(&instance).await,
                        resolved_all,
                        "{context}, resolved again"
                    );
                    commit(&instance, "Resolved")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: {err}"));
                },
            )
            .await;
        }
    }
}

/// Runs `command` offline, as [`with_flags`] does, and answers the resolve and unresolve events it
/// sends, in the order they were sent: for each, the operation it belongs to (`"merge"`,
/// `"cherry-pick"` or `"revert"`), whether it marks the path resolved rather than unresolved, and
/// the path.
pub(super) async fn resolve_events(
    command: impl Future<Output = ()>,
) -> Vec<(&'static str, bool, String)> {
    let ((), events) = in_place(recorded(LoreGlobalArgs::default().set_offline(), command)).await;
    events
        .iter()
        .filter_map(|event| {
            let (operation, resolved, path) = match event {
                LoreEvent::BranchMergeResolveFile(sent) => ("merge", true, &sent.path),
                LoreEvent::CherryPickResolveFile(sent) => ("cherry-pick", true, &sent.path),
                LoreEvent::RevertResolveFile(sent) => ("revert", true, &sent.path),
                LoreEvent::BranchMergeUnresolveFile(sent) => ("merge", false, &sent.path),
                LoreEvent::CherryPickUnresolveFile(sent) => ("cherry-pick", false, &sent.path),
                LoreEvent::RevertUnresolveFile(sent) => ("revert", false, &sent.path),
                _ => return None,
            };
            Some((operation, resolved, path.to_string()))
        })
        .collect()
}

/// A row of [`a_resolve_reports_each_conflicted_directory_it_marks_resolved`]: the resolution for
/// the assertion messages, the resolutions of three files in order, the files, and the paths the
/// last resolve reports, in order.
type ReportingResolve = (
    &'static str,
    [Resolution; 3],
    [&'static str; 3],
    &'static [&'static str],
);

/// A resolve that marks a conflicted directory resolved sends the operation's resolve event for it,
/// once, as a plain resolve does for each file it marks. Resolving the conflicted files below the
/// two directories a rename only in case leaves in conflict, marking them resolved or taking their
/// side, reports the inner directory, then the outer one, with the last file, which the plain
/// resolve reports first and a resolve taking a side does not report. Taking our side of the last
/// file, which deletes a directory it empties, is resolved in a directory that keeps its other
/// files: of `Dir/sub/c.txt`, once `Dir/sub/deep/e.txt` and `Dir/sub/d.txt` are resolved taking
/// their side, which reports the outer directory alone. This holds for a merge, a cherry-pick and a
/// revert.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_reports_each_conflicted_directory_it_marks_resolved() {
    for operation in &RENAMING_OPERATIONS {
        let [mine, marked, theirs] = operation.resolutions;
        let rows: [ReportingResolve; 3] = [
            (
                RESOLUTION_NAMES[0],
                [theirs, theirs, mine],
                ["Dir/sub/deep/e.txt", "Dir/sub/d.txt", "Dir/sub/c.txt"],
                &["Dir/sub"],
            ),
            (
                RESOLUTION_NAMES[1],
                [marked; 3],
                RENAMED_FILES,
                &["Dir/sub/deep/e.txt", "Dir/sub/deep", "Dir/sub"],
            ),
            (
                RESOLUTION_NAMES[2],
                [theirs; 3],
                RENAMED_FILES,
                &["Dir/sub/deep", "Dir/sub"],
            ),
        ];
        for (resolution, resolutions, files, paths) in rows {
            run(
                "a_resolve_reports_each_conflicted_directory_it_marks_resolved",
                &RENAMED_TREE,
                move |instance| async move {
                    let context = format!("{} {resolution}", operation.name);
                    (operation.run)(&instance).await;
                    let [first, second, last] = resolutions;
                    first(&instance, files[0]).await;
                    second(&instance, files[1]).await;
                    let events = resolve_events(last(&instance, files[2])).await;
                    let reported: Vec<&str> =
                        events.iter().map(|(.., path)| path.as_str()).collect();
                    assert_eq!(reported, paths, "{context}: {events:?}");
                    assert!(
                        events
                            .iter()
                            .all(|&(sent, resolved, _)| sent == operation.name && resolved),
                        "{context}: {events:?}"
                    );
                    assert_eq!(
                        conflicts(&instance).await.0,
                        Vec::<String>::new(),
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// [`RENAMING`] without the rename of the directory in `Dir/Sub`, which the merge then leaves with
/// no conflict of its own between `Dir/sub/Deep/e.txt` and the conflicted `Dir/sub`.
const RENAMING_ABOVE: [Edit; 4] = [
    Edit::Move("Dir/Sub", "Dir/sub"),
    Edit::Write("Dir/sub/c.txt", "renamed"),
    Edit::Write("Dir/sub/d.txt", "renamed"),
    Edit::Write("Dir/sub/Deep/e.txt", "renamed"),
];

/// A conflicted directory is marked resolved with the last conflict below it where that is a file
/// in a directory below it that carries no conflict of its own, and not before: taking our side,
/// marking the conflicts resolved, taking their side, and taking their side of the other files and
/// our side of the last, so that the directory keeps files and no deletion of an emptied directory
/// marks it. The merge then commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflicted_directory_is_resolved_through_a_directory_without_a_conflict() {
    const FILES: [&str; 3] = ["Dir/sub/c.txt", "Dir/sub/d.txt", "Dir/sub/Deep/e.txt"];
    let [mine, _, theirs] = MERGE_RESOLUTIONS;
    let uniform = MERGE_RESOLUTIONS
        .into_iter()
        .zip(RESOLUTION_NAMES)
        .map(|(resolve, name)| ([resolve; 3], name));
    let mixed = (
        [theirs, theirs, mine],
        "resolved taking our side of the last file only",
    );
    for (resolutions, context) in uniform.chain([mixed]) {
        run(
            "a_conflicted_directory_is_resolved_through_a_directory_without_a_conflict",
            &RENAMED_TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                commit_edits(&instance, &RENAMING_ABOVE, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Delete("Dir/Sub")], "Main").await;
                start_merge(&instance, "feature", true)
                    .await
                    .expect("Failed to merge");
                for (index, (file, resolve)) in FILES.into_iter().zip(resolutions).enumerate() {
                    let mut open: Vec<String> = FILES[index..]
                        .iter()
                        .chain(&["Dir/sub"])
                        .map(|path| path.to_string())
                        .collect();
                    open.sort();
                    assert_eq!(
                        conflicts(&instance).await.0,
                        open,
                        "{context}, before {file}"
                    );
                    resolve(&instance, file).await;
                }
                let (unresolved, resolved) = conflicts(&instance).await;
                assert!(
                    unresolved.is_empty() && resolved.iter().any(|path| path == "Dir/sub"),
                    "{context}: open {unresolved:?}, resolved {resolved:?}"
                );
                commit(&instance, "Resolved")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: {err}"));
            },
        )
        .await;
    }
}

/// One resolve naming the last conflicted files of both of [`RENAMING`]'s two conflicted
/// directories, in either order, marks both resolved, the inner one first: the walk up from the
/// second file joins the chain of directories the first walk passed, and where the inner file comes
/// second, the outer directory the first walk found takes a depth above the inner one. This holds
/// for a merge marking the conflicts resolved and taking their side, and the merge then commits.
#[tokio::test(flavor = "multi_thread")]
async fn one_resolve_of_files_in_two_conflicted_directories_marks_both_resolved() {
    type ResolveAll = for<'a> fn(&'a Instance, &'a [&'a str]) -> BoxFuture<'a, ()>;
    const RESOLVES: [(&str, ResolveAll); 2] = [
        ("marked resolved", |instance, paths| {
            Box::pin(settle_all(instance, paths, branch_merge_resolve))
        }),
        ("resolved taking their side", |instance, paths| {
            Box::pin(settle_all(instance, paths, merge_resolve_theirs))
        }),
    ];
    const ORDERS: [[&str; 2]; 2] = [
        ["Dir/sub/deep/e.txt", "Dir/sub/c.txt"],
        ["Dir/sub/c.txt", "Dir/sub/deep/e.txt"],
    ];
    for (resolution, resolve) in RESOLVES {
        for order in ORDERS {
            run(
                "one_resolve_of_files_in_two_conflicted_directories_marks_both_resolved",
                &RENAMED_TREE,
                move |instance| async move {
                    let context = format!("{resolution}, {order:?}");
                    merge_renamed_over_deleted(&instance).await;
                    mark_resolved(&instance, "Dir/sub/d.txt").await;
                    resolve(&instance, &order).await;
                    let (unresolved, resolved) = conflicts(&instance).await;
                    assert!(
                        unresolved.is_empty()
                            && ["Dir/sub", "Dir/sub/deep"]
                                .iter()
                                .all(|directory| resolved.iter().any(|path| path == directory)),
                        "{context}: open {unresolved:?}, resolved {resolved:?}"
                    );
                    commit(&instance, "Resolved")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: {err}"));
                },
            )
            .await;
        }
    }
}

/// A directory one branch deletes and the other renames only in case, changing no file in it,
/// carries the merge's conflict alone. Naming it in a resolve of a merge or a cherry-pick, taking
/// our side, marking it resolved or taking their side, marks it resolved, whichever branch deletes
/// it, also where the side taken is the one the working tree already holds there, so the resolve
/// stages nothing below it; the operation then commits. So does a revert that brings the rename
/// back onto the branch that deleted the directory since.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_in_conflict_alone_is_resolved_by_naming_it() {
    const DELETE: [Edit; 1] = [Edit::Delete("Dir/Sub")];
    const RENAME: [Edit; 1] = [Edit::Move("Dir/Sub", "Dir/sub")];
    const BACK: [Edit; 1] = [Edit::Move("Dir/sub", "Dir/Sub")];
    const SIDES: [(&[Edit], &[Edit], &[Edit]); 2] =
        [(&DELETE, &RENAME, &[]), (&RENAME, &DELETE, &BACK)];
    const OPERATIONS: [(&str, [Resolution; 3]); 3] = [
        ("merge", MERGE_RESOLUTIONS),
        ("cherry-pick", CHERRY_PICK_RESOLUTIONS),
        ("revert", REVERT_RESOLUTIONS),
    ];
    for (incoming, here, back) in SIDES {
        for (operation, resolutions) in OPERATIONS {
            if operation == "revert" && back.is_empty() {
                continue;
            }
            for (resolve, resolution) in resolutions.into_iter().zip(RESOLUTION_NAMES) {
                run(
                    "a_directory_in_conflict_alone_is_resolved_by_naming_it",
                    &["Dir/Sub/c.txt", "Top.txt"],
                    move |instance| async move {
                        let context = format!("{operation} of {incoming:?} onto {here:?}");
                        if operation == "revert" {
                            commit_edits(&instance, incoming, "Incoming").await;
                            let reverted = commit_edits(&instance, back, "Back").await;
                            commit_edits(&instance, here, "Here").await;
                            revert(&instance, reverted).await;
                        } else {
                            create_branch(&instance, "feature").await;
                            let picked = commit_edits(&instance, incoming, "Incoming").await;
                            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                            commit_edits(&instance, here, "Here").await;
                            if operation == "merge" {
                                start_merge(&instance, "feature", true)
                                    .await
                                    .expect("Failed to merge");
                            } else {
                                cherry_pick(&instance, picked, "Cherry-pick").await;
                            }
                        }
                        assert_eq!(
                            conflicts(&instance).await,
                            (vec!["Dir/sub".to_string()], Vec::new()),
                            "{context}"
                        );
                        resolve(&instance, "Dir/sub").await;
                        let (unresolved, resolved) = conflicts(&instance).await;
                        assert!(
                            unresolved.is_empty() && resolved.iter().any(|path| path == "Dir/sub"),
                            "{context}, {resolution}: open {unresolved:?}, resolved {resolved:?}"
                        );
                        commit(&instance, "Resolved")
                            .await
                            .unwrap_or_else(|err| panic!("{context}, {resolution}: {err}"));
                    },
                )
                .await;
            }
        }
    }
}

/// A rename only in case of `Dir/Sub` that also adds `Dir/sub/n.txt`, brought by a merge, a
/// cherry-pick or a revert onto a branch that deletes `Dir/Sub`, leaves a conflict at `Dir/sub`
/// alone, with `n.txt` merged without one. A resolve of `n.txt`, taking our side, marking it resolved or taking
/// their side, leaves `Dir/sub` in conflict, as a resolve looks above only the files that carried a
/// conflict. Naming `Dir/sub` then resolves it, and the operation commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_a_file_without_a_conflict_leaves_the_conflicted_directory_above_it_open() {
    const ADDING: [Edit; 2] = [
        Edit::Move("Dir/Sub", "Dir/sub"),
        Edit::Write("Dir/sub/n.txt", "added"),
    ];
    const BACK: [Edit; 2] = [
        Edit::Delete("Dir/sub/n.txt"),
        Edit::Move("Dir/sub", "Dir/Sub"),
    ];
    const OPERATIONS: [(&str, [Resolution; 3]); 3] = [
        ("merge", MERGE_RESOLUTIONS),
        ("cherry-pick", CHERRY_PICK_RESOLUTIONS),
        ("revert", REVERT_RESOLUTIONS),
    ];
    for (operation, resolutions) in OPERATIONS {
        for (resolve, resolution) in resolutions.into_iter().zip(RESOLUTION_NAMES) {
            run(
                "a_resolve_of_a_file_without_a_conflict_leaves_the_conflicted_directory_above_it_open",
                &["Dir/Sub/c.txt", "Top.txt"],
                move |instance| async move {
                    let context = format!("{operation}, Dir/sub/n.txt {resolution}");
                    if operation == "revert" {
                        commit_edits(&instance, &ADDING, "Rename").await;
                        let reverted = commit_edits(&instance, &BACK, "Rename back").await;
                        commit_edits(&instance, &[Edit::Delete("Dir/Sub")], "Delete").await;
                        revert(&instance, reverted).await;
                    } else {
                        create_branch(&instance, "feature").await;
                        let picked = commit_edits(&instance, &ADDING, "Feature").await;
                        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                        commit_edits(&instance, &[Edit::Delete("Dir/Sub")], "Main").await;
                        if operation == "merge" {
                            start_merge(&instance, "feature", true)
                                .await
                                .expect("Failed to merge");
                        } else {
                            cherry_pick(&instance, picked, "Cherry-pick").await;
                        }
                    }
                    let open = (vec!["Dir/sub".to_string()], Vec::new());
                    assert_eq!(conflicts(&instance).await, open, "{context}: the operation");
                    resolve(&instance, "Dir/sub/n.txt").await;
                    assert_eq!(conflicts(&instance).await, open, "{context}");
                    resolve(&instance, "Dir/sub").await;
                    assert_eq!(
                        conflicts(&instance).await.0,
                        Vec::<String>::new(),
                        "{context}, then Dir/sub"
                    );
                    commit(&instance, "Resolved")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: {err}"));
                },
            )
            .await;
        }
    }
}

/// A directory each side renames only in case, `Dir/Sub` to `Dir/sub` here and to `Dir/SUB` in the
/// merged branch, editing the file below it, carries a conflict of its own, as does the file. A
/// resolve of the file, taking our side or theirs, forced or not, passes the directory while it is
/// still in conflict and leaves it as the merge staged it, neither modified nor dirty, then marks it
/// resolved, and the commit records it unmodified. Taking their side respells the directory
/// `Dir/SUB`, which is staged and recorded as a move and nothing more. A plain stage of the file
/// restages the directory above it, modified and dirty.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_a_file_leaves_the_conflicted_directory_above_it_unmodified() {
    const HERE: [Edit; 2] = [
        Edit::Move("Dir/Sub", "Dir/sub"),
        Edit::Write("Dir/sub/c.txt", "mine"),
    ];
    const THERE: [Edit; 2] = [
        Edit::Move("Dir/Sub", "Dir/SUB"),
        Edit::Write("Dir/SUB/c.txt", "theirs"),
    ];
    let rows: [(&str, Option<Resolution>, bool, &str); 4] = [
        (
            "resolved taking our side",
            Some(resolve_mine),
            false,
            "Dir/sub",
        ),
        (
            "resolved taking their side",
            Some(resolve_theirs),
            false,
            "Dir/SUB",
        ),
        (
            "resolved taking our side, forced",
            Some(resolve_mine),
            true,
            "Dir/sub",
        ),
        ("staged", None, false, "Dir/sub"),
    ];
    for (name, resolution, forced, spelled) in rows {
        run(
            "a_resolve_of_a_file_leaves_the_conflicted_directory_above_it_unmodified",
            &["Dir/Sub/c.txt", "Top.txt"],
            move |instance| async move {
                create_branch(&instance, "feature").await;
                commit_edits(&instance, &THERE, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &HERE, "Main").await;
                start_merge(&instance, "feature", true)
                    .await
                    .expect("Failed to merge");
                let open: Vec<String> = ["Dir/sub", "Dir/sub/c.txt"].map(String::from).to_vec();
                assert_eq!(conflicts(&instance).await.0, open, "{name}: the merge");
                let Some(resolution) = resolution else {
                    stage(&instance, &instance.path.join("Dir/sub/c.txt")).await;
                    let directory = staged_node(&instance, "Dir/sub").await;
                    assert!(
                        directory.is_staged_merge_unresolved()
                            && directory.is_staged_modify()
                            && directory.is_dirty(),
                        "{name}: {:#x}",
                        directory.flags
                    );
                    return;
                };
                with_flags(
                    |flags| flags.force = u8::from(forced),
                    resolution(&instance, "Dir/sub/c.txt"),
                )
                .await;
                assert_eq!(conflicts(&instance).await.0, Vec::<String>::new(), "{name}");
                let respelled = spelled != "Dir/sub";
                let directory = staged_node(&instance, spelled).await;
                assert!(
                    directory.is_staged_merge_resolved()
                        && directory.is_staged_move() == respelled
                        && !directory.is_staged_modify()
                        && !directory.is_dirty(),
                    "{name}: {:#x}",
                    directory.flags
                );
                let committed = commit(&instance, "Resolved")
                    .await
                    .unwrap_or_else(|err| panic!("{name}: {err}"));
                let recorded: Vec<(String, bool, bool)> = delta_entries(&instance, committed)
                    .await
                    .into_iter()
                    .filter(|(_, path, ..)| path == spelled)
                    .map(|(action, path, flags, _)| {
                        (
                            path,
                            action == FileAction::Move as u16,
                            flags & change::Flags::Modify.bits() != 0,
                        )
                    })
                    .collect();
                assert_eq!(
                    recorded,
                    [(spelled.to_string(), respelled, false)],
                    "{name}"
                );
            },
        )
        .await;
    }
}

/// Aborting a merge that staged a file this branch deletes leaves neither the file nor the copy
/// the merge wrote beside it.
#[tokio::test(flavor = "multi_thread")]
async fn aborting_a_staged_deletion_leaves_no_copy() {
    run(
        "aborting_a_staged_deletion_leaves_no_copy",
        &TREE,
        |instance| async move {
            merge_deleted_here(&instance).await;
            branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");
            assert_eq!(working_tree(&instance.path), without_x());
        },
    )
    .await;
}

/// A conflict at a path the view excludes, where the incoming branch deletes the file this branch
/// changes, takes the incoming deletion: the merge stages it deleted with the incoming side taken,
/// in no conflict, and the merge revision holds no file there.
#[tokio::test(flavor = "multi_thread")]
async fn an_incoming_deletion_out_of_view_is_taken() {
    run(
        "an_incoming_deletion_out_of_view_is_taken",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Delete("Dir/x.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Dir/x.txt", "main")], "Main").await;
            instance.repository = Arc::new(
                instance
                    .repository
                    .to_filter_context(Arc::new(test_filter(&[], &["/Dir"]))),
            );
            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");

            let node = staged_node(&instance, "Dir/x.txt").await;
            assert!(node.is_staged_delete(), "flags {:#x}", node.flags);
            assert!(node.is_staged_merge_theirs(), "flags {:#x}", node.flags);
            assert!(!node.is_staged_merge_conflict(), "flags {:#x}", node.flags);

            commit(&instance, "Merge")
                .await
                .expect("The merge revision commits");
            let merged = revision_state(&instance, current(&instance).await).await;
            assert!(
                !merged
                    .find_node_link(instance.repository.clone(), "Dir/x.txt")
                    .await
                    .is_ok_and(|found| found.is_valid()),
                "the merge revision holds the deleted file"
            );
        },
    )
    .await;
}

/// The files of the fixtures of a file in a directory below a directory.
const NESTED_TREE: [&str; 2] = ["A/B/x.txt", "Top.txt"];

/// Commits an edit of `file` on a feature branch and the deletion of `deleted`, the top directory
/// above it, on main, excludes `deleted` from the view and merges the feature branch into main
/// without committing. Answers the feature branch's revision.
async fn merge_out_of_view_into_deleted(
    instance: &mut Instance,
    file: &'static str,
    deleted: &'static str,
) -> Hash {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, &[Edit::Write(file, "feature")], "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Delete(deleted)], "Main").await;
    let excluded = format!("/{deleted}");
    instance.repository = Arc::new(
        instance
            .repository
            .to_filter_context(Arc::new(test_filter(&[], &[excluded.as_str()]))),
    );
    start_merge(instance, "feature", true)
        .await
        .expect("Failed to merge");
    feature
}

/// A conflict at a path the view excludes, where the current branch deletes a directory above the
/// file and the incoming branch changes the file, takes the incoming side: the merge stages the
/// file with the incoming side taken and the directories above it, the merge revision holds the
/// incoming file, and the working tree holds nothing the view excludes.
#[tokio::test(flavor = "multi_thread")]
async fn an_incoming_edit_out_of_view_in_a_directory_deleted_here_is_taken() {
    for (tree, file, deleted) in [
        (&TREE, "Dir/x.txt", "Dir"),
        (&NESTED_TREE, "A/B/x.txt", "A"),
    ] {
        run(
            "an_incoming_edit_out_of_view_in_a_directory_deleted_here_is_taken",
            tree,
            move |mut instance| async move {
                let feature = merge_out_of_view_into_deleted(&mut instance, file, deleted).await;

                let node = staged_node(&instance, file).await;
                assert!(!node.is_staged_delete(), "{file}: flags {:#x}", node.flags);
                assert!(
                    node.is_staged_merge_theirs(),
                    "{file}: flags {:#x}",
                    node.flags
                );
                assert!(
                    !node.is_staged_merge_conflict(),
                    "{file}: flags {:#x}",
                    node.flags
                );

                commit(&instance, "Merge")
                    .await
                    .expect("The merge revision commits");
                let merged = node_at(&instance, current(&instance).await, file).await;
                let incoming = node_at(&instance, feature, file).await;
                assert_eq!(merged.address, incoming.address, "{file}");
                assert_eq!(working_tree(&instance.path), without_x(), "{file}");
            },
        )
        .await;
    }
}

/// Aborting the merge of an incoming change at a path the view excludes, in a directory the current
/// branch deleted, leaves the working tree as the current revision holds it and nothing staged.
#[tokio::test(flavor = "multi_thread")]
async fn aborting_an_incoming_edit_out_of_view_in_a_directory_deleted_here_stages_nothing() {
    run(
        "aborting_an_incoming_edit_out_of_view_in_a_directory_deleted_here_stages_nothing",
        &TREE,
        |mut instance| async move {
            merge_out_of_view_into_deleted(&mut instance, "Dir/x.txt", "Dir").await;
            branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");

            assert_eq!(working_tree(&instance.path), without_x());
            assert!(
                lore_revision::instance::load_staged_revision(&instance.repository)
                    .await
                    .expect("Failed to load the staged revision")
                    .is_none(),
                "the abort leaves a staged revision"
            );
        },
    )
    .await;
}

/// A resolution keeping the deletion of a file in a directory the current revision lacks, taking
/// our side or marking it resolved with no file there, leaves the directory where the working tree
/// holds more in it, such as an untracked file or one an ignore rule names, and removes only the
/// incoming copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_deletion_keeps_the_files_the_tree_does_not_track() {
    for (local, (resolve, resolution)) in ["Dir/notes.txt", "Dir/build.log"]
        .into_iter()
        .flat_map(|local| KEEPING_THE_DELETION.map(|settled| (local, settled)))
    {
        run(
            "a_resolved_deletion_keeps_the_files_the_tree_does_not_track",
            &TREE,
            move |mut instance| async move {
                instance.repository = Arc::new(
                    instance
                        .repository
                        .to_filter_context(Arc::new(test_filter(&["*.log"], &[]))),
                );
                merge_over(&instance, Edit::Delete("Dir")).await;
                write(&instance, local, "local");
                resolve(&instance, "Dir/x.txt").await;

                commit(&instance, "Merge")
                    .await
                    .expect("The resolved merge commits");
                let mut expected = without_x();
                expected.insert(local.to_string(), b"local".to_vec());
                assert_eq!(
                    working_tree(&instance.path),
                    expected,
                    "{local}, {resolution}"
                );
            },
        )
        .await;
    }
}

/// A file this branch deletes with its directory, recreated where an ignore rule names it, stays
/// in the working tree when its conflict is marked resolved.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_deletion_keeps_an_ignored_recreated_file() {
    run(
        "a_resolved_deletion_keeps_an_ignored_recreated_file",
        &TREE,
        |mut instance| async move {
            merge_over(&instance, Edit::Delete("Dir")).await;
            instance.repository = Arc::new(
                instance
                    .repository
                    .to_filter_context(Arc::new(test_filter(&["x.txt"], &[]))),
            );
            write(&instance, "Dir/x.txt", "recreated");
            mark_resolved(&instance, "Dir/x.txt").await;

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            let mut expected = without_x();
            expected.insert("Dir/x.txt".to_string(), b"recreated".to_vec());
            assert_eq!(working_tree(&instance.path), expected);
        },
    )
    .await;
}

/// A symbolic link at the path of a file this branch deletes with its directory, which the stage
/// does not version, stays in the working tree, and its directory with it, when the conflict is
/// marked resolved.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_deletion_keeps_a_symbolic_link_at_its_path() {
    run(
        "a_resolved_deletion_keeps_a_symbolic_link_at_its_path",
        &TREE,
        |instance| async move {
            merge_over(&instance, Edit::Delete("Dir")).await;
            let link = instance.path.join("Dir/x.txt");
            std::os::unix::fs::symlink("missing.txt", &link).expect("Failed to link");
            mark_resolved(&instance, "Dir/x.txt").await;

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            assert!(
                std::fs::symlink_metadata(&link).is_ok_and(|held| held.file_type().is_symlink()),
                "the link stays"
            );
        },
    )
    .await;
}

/// A conflict at a file both branches change, which the working tree lacks when it is marked
/// resolved, is staged as a resolved deletion, and the commit records the deletion and leaves no
/// copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolved_conflict_whose_file_is_gone_commits_the_deletion() {
    run(
        "a_resolved_conflict_whose_file_is_gone_commits_the_deletion",
        &TREE,
        |instance| async move {
            merge_over(&instance, Edit::Write("Dir/x.txt", "main")).await;
            std::fs::remove_file(instance.path.join("Dir/x.txt")).expect("Failed to delete");
            mark_resolved(&instance, "Dir/x.txt").await;

            let node = staged_node(&instance, "Dir/x.txt").await;
            assert!(node.is_staged_delete(), "flags {:#x}", node.flags);
            assert!(node.is_staged_merge_resolved(), "flags {:#x}", node.flags);

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            assert_eq!(working_tree(&instance.path), without_x());
            assert_eq!(
                delta(&instance).await,
                [(FileAction::Delete as u16, "Dir/x.txt".to_string())]
            );
        },
    )
    .await;
}

/// A commit refuses an unresolved conflict below a directory staged for deletion.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_directory_holding_an_unresolved_conflict_is_refused() {
    run(
        "a_deleted_directory_holding_an_unresolved_conflict_is_refused",
        &TREE,
        |instance| async move {
            merge_over(&instance, Edit::Write("Dir/x.txt", "main")).await;
            std::fs::remove_dir_all(instance.path.join("Dir")).expect("Failed to delete");
            stage(&instance, &instance.path.join("Dir")).await;

            let refused = commit(&instance, "Merge")
                .await
                .expect_err("The commit refuses an unresolved conflict");
            assert!(refused.is_conflict(), "{refused}");
        },
    )
    .await;
}

/// A merge reconciling diverged history, the local revision merged with the branch latest, which
/// is its first parent, records the deletion of a file staged on it that both hold, and no
/// deletion of a file the latest deleted, whose slot the latest's tree reuses for a file it adds.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_diverged_history_records_the_deletions_its_first_parent_holds() {
    const TREE: [&str; 3] = ["K.txt", "Top.txt", "gone.txt"];
    run(
        "a_merge_of_diverged_history_records_the_deletions_its_first_parent_holds",
        &TREE,
        |instance| async move {
            create_branch(&instance, "upstream").await;
            commit_edits(&instance, &[Edit::Delete("gone.txt")], "Delete").await;
            let latest = commit_edits(
                &instance,
                &[
                    Edit::Write("added.txt", "added"),
                    Edit::Write("Top.txt", "upstream"),
                ],
                "Upstream",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local").await;
            merge_diverged(&instance, local, latest).await;
            std::fs::remove_file(instance.path.join("K.txt")).expect("Failed to delete");
            stage(&instance, &instance.path.join("K.txt")).await;
            resolve_mine(&instance, "Top.txt").await;

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            let merged = revision_state(&instance, current(&instance).await).await;
            assert_eq!(merged.parent_self(), latest);
            assert_eq!(deletions(&instance).await, ["K.txt"]);
        },
    )
    .await;
}

/// Changes staged on an earlier revision, committed by force, record the revision's change from the
/// revision they're committed on: the deletion of a file staged for deletion, and of the file that
/// revision added, which the staged tree lacks, and no deletion of a file that revision lacks, whose
/// slot its tree reuses for that add. A file the staged tree keeps in that slot is recorded as
/// added, and keeps its history, which the add does not take.
#[tokio::test(flavor = "multi_thread")]
async fn stale_staged_changes_committed_by_force_record_their_change_from_the_parent() {
    const TREE: [&str; 3] = ["K.txt", "Top.txt", "gone.txt"];
    for keep_gone in [false, true] {
        run(
            "stale_staged_changes_committed_by_force_record_their_change_from_the_parent",
            &TREE,
            move |instance| async move {
                let first = current(&instance).await;
                commit_edits(&instance, &[Edit::Delete("gone.txt")], "Delete").await;
                let latest =
                    commit_edits(&instance, &[Edit::Write("added.txt", "added")], "Add").await;
                sync_to(&instance, first).await.expect("Failed to sync");
                let deleted: &[&str] = if keep_gone {
                    &["K.txt"]
                } else {
                    &["K.txt", "gone.txt"]
                };
                for path in deleted {
                    std::fs::remove_file(instance.path.join(path)).expect("Failed to delete");
                }
                stage(&instance, &instance.path).await;
                lore_revision::instance::store_current_anchor(&instance.repository, latest)
                    .await
                    .expect("Failed to move the current revision");

                let committed = with_flags(
                    |flags| flags.force = 1,
                    commit(&instance, "Delete on a stale stage"),
                )
                .await
                .expect("The forced commit succeeds");
                let state = revision_state(&instance, committed).await;
                assert_eq!(state.parent_self(), latest, "keep gone {keep_gone}");
                let mut expected = vec![
                    (FileAction::Delete as u16, "K.txt".to_string(), false),
                    (FileAction::Delete as u16, "added.txt".to_string(), false),
                ];
                if keep_gone {
                    expected.push((FileAction::Add as u16, "gone.txt".to_string(), false));
                }
                assert_eq!(
                    file_changes(&instance, committed).await,
                    expected,
                    "keep gone {keep_gone}"
                );
                if keep_gone {
                    assert_eq!(
                        first_parent_history(&instance, committed, "gone.txt").await,
                        first_parent_history(&instance, first, "gone.txt").await
                    );
                }
            },
        )
        .await;
    }
}

/// A plain resolve of a file this branch deletes, in a directory the current revision holds,
/// leaves the copy the merge wrote beside it until the commit, which removes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_keeps_the_copies_until_the_commit() {
    run(
        "a_plain_resolve_keeps_the_copies_until_the_commit",
        &TREE,
        |instance| async move {
            merge_deleted_here(&instance).await;
            mark_resolved(&instance, "Dir/x.txt").await;
            let mut expected = without_x();
            expected.insert("Dir/x.txt~theirs".to_string(), b"feature".to_vec());
            assert_eq!(working_tree(&instance.path), expected);

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            assert_eq!(working_tree(&instance.path), without_x());
        },
    )
    .await;
}

/// A dry run of a resolve keeping the deletion of a file in a directory the current revision
/// lacks, taking our side or marking it resolved with no file there, removes nothing, and stages
/// nothing the directory holds: neither the copy the merge wrote nor an untracked file.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_of_a_resolved_deletion_stages_nothing_the_directory_holds() {
    for (resolve, resolution) in KEEPING_THE_DELETION {
        run(
            "a_dry_run_of_a_resolved_deletion_stages_nothing_the_directory_holds",
            &TREE,
            move |instance| async move {
                merge_over(&instance, Edit::Delete("Dir")).await;
                write(&instance, "Dir/notes.txt", "local");
                let before = working_tree(&instance.path);
                with_flags(|flags| flags.dry_run = 1, resolve(&instance, "Dir/x.txt")).await;

                assert_eq!(working_tree(&instance.path), before, "{resolution}");
                let state = revision_state(&instance, staged_revision(&instance).await).await;
                for path in ["Dir/x.txt~theirs", "Dir/notes.txt"] {
                    assert!(
                        !state
                            .find_node_link(instance.repository.clone(), path)
                            .await
                            .is_ok_and(|found| found.is_valid()),
                        "{resolution}: the dry run staged {path}"
                    );
                }
            },
        )
        .await;
    }
}

/// A merge reconciling diverged history records the deletion of a file this side deleted and the
/// branch latest changed, resolved as the deletion it is, under the ID the latest holds the file
/// at, found at its path: this side's tree holds the file at another ID, its slot reused for an
/// add.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_diverged_history_records_a_deletion_found_at_its_path() {
    const TREE: [&str; 2] = ["F.txt", "Top.txt"];
    run(
        "a_merge_of_diverged_history_records_a_deletion_found_at_its_path",
        &TREE,
        |instance| async move {
            create_branch(&instance, "upstream").await;
            let latest =
                commit_edits(&instance, &[Edit::Write("F.txt", "upstream")], "Upstream").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Delete("F.txt")], "Delete").await;
            let local = commit_edits(&instance, &[Edit::Write("G.txt", "local")], "Add").await;
            merge_diverged(&instance, local, latest).await;
            mark_resolved(&instance, "F.txt").await;

            commit(&instance, "Merge")
                .await
                .expect("The resolved merge commits");
            let merged = revision_state(&instance, current(&instance).await).await;
            assert_eq!(merged.parent_self(), latest);
            assert_eq!(deletions(&instance).await, ["F.txt"]);
        },
    )
    .await;
}

/// The file changes the delta of `revision` records ([`delta_entries`]), each as the action, the
/// path and whether its content changed, sorted by path. Every entry of a revision with a second
/// parent is checked to be marked merged.
async fn file_changes(instance: &Instance, revision: Hash) -> Vec<(u16, String, bool)> {
    let merge = !revision_state(instance, revision)
        .await
        .parent_other()
        .is_zero();
    let mut changes: Vec<(u16, String, bool)> = delta_entries(instance, revision)
        .await
        .into_iter()
        .filter(|&(.., is_file)| is_file)
        .map(|(action, path, flags, _)| {
            assert_eq!(
                flags & change::Flags::Merge.bits() != 0,
                merge,
                "{action} {path} {flags:#x}"
            );
            (action, path, flags & change::Flags::Modify.bits() != 0)
        })
        .collect();
    changes.sort_by(|a, b| a.1.cmp(&b.1));
    changes
}

/// The files [`merge_divergent_changes`] starts from.
const DIVERGENT: [&str; 4] = ["K.txt", "Top.txt", "gone.txt", "moved.txt"];

/// Commits, on an upstream branch, the deletion of `gone.txt` and then the add of `added.txt`, its
/// tree reusing the deleted file's slot, and on main the add of `local.txt`, an edit of `K.txt` and
/// the move of `moved.txt`. Merges the upstream latest, which a remote would answer as the branch
/// latest, into the local revision, as a sync of divergent history does, and commits the merge
/// revision. Answers the upstream latest and the merge revision.
async fn merge_divergent_changes(instance: &Instance) -> (Hash, Hash) {
    create_branch(instance, "upstream").await;
    commit_edits(instance, &[Edit::Delete("gone.txt")], "Delete").await;
    let latest = commit_edits(instance, &[Edit::Write("added.txt", "added")], "Add").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let local = commit_edits(
        instance,
        &[
            Edit::Write("local.txt", "local"),
            Edit::Write("K.txt", "local"),
            Edit::Move("moved.txt", "moved-locally.txt"),
        ],
        "Local",
    )
    .await;
    merge_diverged(instance, local, latest).await;
    let merged = commit(instance, "Merge")
        .await
        .expect("The merge revision commits");
    (latest, merged)
}

/// A merge revision reconciling divergent history records its change from its first parent, the
/// branch latest: this side's changes, each marked merged, under the IDs the merge revision holds
/// them at and, for the move, its source in the latest's tree. It records none of the latest's own
/// changes, which the latest holds already.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_divergent_history_records_its_change_from_its_first_parent() {
    run(
        "a_merge_of_divergent_history_records_its_change_from_its_first_parent",
        &DIVERGENT,
        |instance| async move {
            let (latest, merged) = merge_divergent_changes(&instance).await;
            assert_eq!(
                revision_state(&instance, merged).await.parent_self(),
                latest
            );
            assert_eq!(
                file_changes(&instance, merged).await,
                [
                    (FileAction::Keep as u16, "K.txt".to_string(), true),
                    (FileAction::Add as u16, "local.txt".to_string(), false),
                    (
                        FileAction::Move as u16,
                        "moved-locally.txt".to_string(),
                        false
                    ),
                ]
            );
        },
    )
    .await;
}

/// A revision committed on a merge revision reconciling divergent history records the merge
/// revision as the last change, on its first-parent line, of the files it changed from its first
/// parent, this side's, and the branch latest as that of the file the latest added.
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_committed_on_a_merge_of_divergent_history_records_the_merge_as_the_change_of_this_sides_files()
 {
    run(
        "a_revision_committed_on_a_merge_of_divergent_history_records_the_merge_as_the_change_of_this_sides_files",
        &DIVERGENT,
        |instance| async move {
            let (latest, merged) = merge_divergent_changes(&instance).await;
            let next = commit_edits(&instance, &[Edit::Write("Top.txt", "next")], "Next").await;

            assert_eq!(
                first_parent_history(&instance, next, "local.txt").await.0,
                merged
            );
            assert_eq!(first_parent_history(&instance, next, "K.txt").await.0, merged);
            assert_eq!(
                first_parent_history(&instance, next, "added.txt").await.0,
                latest
            );
        },
    )
    .await;
}

/// A merge revision reconciling divergent history records, directories included, the entries a
/// revision with the same local changes committed on the branch latest records, each marked
/// merged: this side's edit of a file in one directory, an add in another, an edit two directories
/// down, a deletion, and a move into a directory it adds, and none of the latest's change in
/// another directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_divergent_history_records_the_entries_a_linear_revision_records() {
    const NESTED: [&str; 6] = [
        "A/a.txt",
        "B/b.txt",
        "C/c.txt",
        "D/E/e.txt",
        "F/f.txt",
        "F/g.txt",
    ];
    run(
        "a_merge_of_divergent_history_records_the_entries_a_linear_revision_records",
        &NESTED,
        |instance| async move {
            let local_edits = [
                Edit::Write("A/a.txt", "local"),
                Edit::Write("B/new.txt", "local"),
                Edit::Write("D/E/e.txt", "local"),
                Edit::Delete("F/f.txt"),
                Edit::Write("G/h.txt", "local"),
                Edit::Move("C/c.txt", "G/c.txt"),
            ];
            create_branch(&instance, "upstream").await;
            let latest =
                commit_edits(&instance, &[Edit::Write("F/g.txt", "upstream")], "Upstream").await;
            create_branch(&instance, "linear").await;
            let linear = commit_edits(&instance, &local_edits, "Linear").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_edits(&instance, &local_edits, "Local").await;
            merge_diverged(&instance, local, latest).await;
            let merged = commit(&instance, "Merge")
                .await
                .expect("The merge revision commits");

            let entries = async |revision: Hash| {
                let mut entries: Vec<(u16, String, u16, bool)> = delta_entries(&instance, revision)
                    .await
                    .into_iter()
                    .map(|(action, path, flags, is_file)| {
                        (action, path, flags & !change::Flags::Merge.bits(), is_file)
                    })
                    .collect();
                entries.sort();
                entries
            };
            assert_eq!(entries(merged).await, entries(linear).await);
            assert!(
                delta_entries(&instance, merged)
                    .await
                    .iter()
                    .all(|&(_, _, flags, _)| flags & change::Flags::Merge.bits() != 0)
            );
        },
    )
    .await;
}

/// An add a merge staged, modified, marked dirty by a scanning status and then removed from the
/// working tree, stays in the staged State through `lore file dirty` of its path, marked as the
/// scan left it. The merge commit holds no node at its path.
#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_merge_staged_add_removed_stays_in_the_staged_state() {
    run(
        "a_scanned_merge_staged_add_removed_stays_in_the_staged_state",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let theirs = commit_edits(&instance, &[Edit::Write("New.txt", "new")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");
            let merged = staged_node(&instance, "New.txt").await;
            write(&instance, "New.txt", "changed");
            status_boxed(
                instance.repository.clone(),
                None,
                StatusOptions {
                    staged: true,
                    scan: true,
                    check_dirty: false,
                    reset: false,
                    sync_point: false,
                    revision_only: false,
                    count: false,
                },
            )
            .await
            .expect("Failed to scan");
            let scanned = staged_node(&instance, "New.txt").await;
            assert_eq!(
                scanned.flags,
                merged.flags | NodeFlags::Dirty.bits(),
                "flags {:#x}",
                scanned.flags
            );
            std::fs::remove_file(instance.path.join("New.txt")).expect("Failed to remove New.txt");

            marked_dirty(&instance, "New.txt").await;
            let node = staged_node(&instance, "New.txt").await;
            assert_eq!(node.flags, scanned.flags, "flags {:#x}", node.flags);

            commit(&instance, "Merge").await.expect("Failed to commit");
            let committed = revision_state(&instance, current(&instance).await).await;
            assert_eq!(committed.parent_other(), theirs);
            assert!(
                !committed
                    .find_node_link(instance.repository.clone(), "New.txt")
                    .await
                    .is_ok_and(|found| found.is_valid()),
                "the merge commit holds New.txt"
            );
        },
    )
    .await;
}

/// Marks the working tree's `path` dirty, as `lore file dirty` does.
async fn marked_dirty(instance: &Instance, path: &str) {
    lore_revision::file::dirty::dirty(
        instance.repository.clone(),
        LoreArray::from_vec(vec![LoreString::from(&instance.path.join(path))]),
    )
    .await
    .expect("Failed to mark the path dirty");
}

/// A directory a view names that holds a change a pending merge staged, removed from the working
/// tree, stays while the merge is pending, whichever [`Route`] stages it: under
/// `**`, `!/a/b/`, `/a/b/*`, `!/Top.txt`, with the feature branch's change to the hidden
/// `a/b/y.txt` staged, removing `a` stages no deletion, and the merge revision holds `a/b/x.txt`
/// and the feature branch's `a/b/y.txt`. A scan then marks `a` deleted, and staging the marks and a
/// commit remove it with everything below it.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_directory_holding_a_merged_change_is_deleted_after_the_merge() {
    const TREE: [&str; 3] = ["a/b/x.txt", "a/b/y.txt", "Top.txt"];
    const VIEW: [&str; 4] = ["**", "!/a/b/", "/a/b/*", "!/Top.txt"];
    for route in [Route::Marked, Route::Scanned, Route::Walked] {
        run(
            "a_removed_directory_holding_a_merged_change_is_deleted_after_the_merge",
            &TREE,
            move |mut instance| async move {
                let what = format!("{route:?}");
                create_branch(&instance, "feature").await;
                let feature =
                    commit_edits(&instance, &[Edit::Write("a/b/y.txt", "feature")], "Feature")
                        .await;
                let merged = node_at(&instance, feature, "a/b/y.txt").await.address;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
                for path in ["a/b/x.txt", "a/b/y.txt"] {
                    std::fs::remove_file(instance.path.join(path)).expect("Failed to delete");
                }
                instance.repository = Arc::new(
                    instance
                        .repository
                        .to_filter_context(Arc::new(test_filter(&[], &VIEW))),
                );
                start_merge(&instance, "feature", true)
                    .await
                    .expect("Failed to merge");

                std::fs::remove_dir_all(instance.path.join("a")).expect("Failed to delete");
                let node = if matches!(route, Route::Walked) {
                    let staged = test_staged_by_intent(&instance.repository).await;
                    node_in(&instance, &staged, "a").await
                } else {
                    staged_root(&instance, matches!(route, Route::Scanned)).await;
                    staged_node(&instance, "a").await
                };
                assert!(!node.is_staged_delete(), "{what}: flags {:#x}", node.flags);

                commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|error| panic!("{what}: committing: {error}"));
                let merge = current(&instance).await;
                assert_eq!(
                    node_at(&instance, merge, "a/b/y.txt").await.address,
                    merged,
                    "{what}"
                );
                node_at(&instance, merge, "a/b/x.txt").await;

                status_boxed(
                    instance.repository.clone(),
                    None,
                    StatusOptions {
                        staged: true,
                        scan: true,
                        check_dirty: false,
                        reset: false,
                        sync_point: false,
                        revision_only: false,
                        count: false,
                    },
                )
                .await
                .expect("Failed to scan");
                let node = staged_node(&instance, "a").await;
                assert!(node.is_dirty_delete(), "{what}: flags {:#x}", node.flags);
                staged_root(&instance, false).await;
                commit(&instance, "Removed")
                    .await
                    .expect("The removal commits");
                let removed = revision_state(&instance, current(&instance).await).await;
                for (path, held) in [("a", false), ("Top.txt", true)] {
                    assert_eq!(
                        removed
                            .find_node_link(instance.repository.clone(), path)
                            .await
                            .is_ok_and(|found| found.is_valid()),
                        held,
                        "{what}: {path}"
                    );
                }
            },
        )
        .await;
    }
}

/// How a test stages: the marks `lore dirty .` sets, by a scan, or by the scan walk that stages,
/// held in memory.
#[derive(Clone, Copy, Debug)]
enum Route {
    Marked,
    Scanned,
    Walked,
}

/// Stages the whole working tree: by a scan where `scan`, and otherwise the marks `lore dirty .`
/// sets.
async fn staged_root(instance: &Instance, scan: bool) {
    if scan {
        stage(instance, &instance.path).await;
        return;
    }
    lore_revision::file::dirty::dirty(
        instance.repository.clone(),
        LoreArray::from_vec(vec![LoreString::from(instance.path.as_path())]),
    )
    .await
    .expect("Failed to mark the working tree");
    lore_revision::file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(instance.path.as_path())]),
        lore_revision::stage::StageOptions::default(),
    )
    .await
    .expect("Failed to stage");
}

/// The history a revision records for a file it adds in the slot a deleted file left, as the
/// file's history record holds it and as `lore file history` and `lore file audit` read it: none of
/// the deleted file's history survives. A file a revision staged on its first parent adds has no
/// first-parent history, as in a slot no file held, and a merge records the merged branch's history
/// of a file it brings in; a merge of diverged history, staged on its second parent, records the
/// first parent's history of a file it brings in from there. `lore file audit` credits every line
/// of a file to a revision that adds it without a merge, and reads that revision's delta only
/// where the file's history record names a predecessor.
mod added_file_history {
    use std::sync::Arc;

    use lore_base::error::Cancelled;
    use lore_base::types::Hash;
    use lore_revision::branch;
    use lore_revision::change::FileAction;
    use lore_revision::commit::commit_in_memory_revision;
    use lore_revision::file::audit::AuditError;
    use lore_revision::file::audit::AuditOptions;
    use lore_revision::file::audit::LoreFileAuditOutcome;
    use lore_revision::file::audit::Whitespace;
    use lore_revision::file::history::HistoryOptions;
    use lore_revision::interface::LoreEvent;
    use lore_revision::interface::LoreFileAction;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::metadata::Metadata;
    use lore_revision::node::NodeFileMetadata;
    use lore_revision::node::NodeFileMetadataBlock;
    use lore_revision::node::NodeID;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::node::node_to_file_metadata;
    use lore_revision::repository::RemoteState;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::state::State;
    use lore_transport::ProtocolError;

    use super::merge_diverged;
    use super::with_flags;
    use crate::helper::drop_fragment;
    use crate::helper::in_memory;
    use crate::helper::recorded;
    use crate::refusal::refusal;
    use crate::refusal::reopened_over;
    use crate::revision::instance::Edit;
    use crate::revision::instance::Instance;
    use crate::revision::instance::cherry_pick;
    use crate::revision::instance::commit;
    use crate::revision::instance::commit_edits;
    use crate::revision::instance::create_branch;
    use crate::revision::instance::current;
    use crate::revision::instance::exclude;
    use crate::revision::instance::merge_branch;
    use crate::revision::instance::named;
    use crate::revision::instance::node_id_at;
    use crate::revision::instance::revision_state;
    use crate::revision::instance::run;
    use crate::revision::instance::stage;
    use crate::revision::instance::start_merge;
    use crate::revision::instance::switch_to;
    use crate::revision::instance::sync_to;
    use crate::revision::instance::write;

    /// An entry of a file's history: its revision, action and path, and the path it was moved
    /// from.
    type HistoryEntry = (Hash, LoreFileAction, String, String);

    /// The history of the file at `path` from `revision`, as `lore file history` reports it.
    async fn file_history(instance: &Instance, revision: Hash, path: &str) -> Vec<HistoryEntry> {
        let (listed, events) = recorded(
            LoreGlobalArgs::default().set_offline(),
            Box::pin(lore_revision::file::history::history(
                instance.repository.clone(),
                instance.path.join(path).to_string_lossy().into_owned(),
                HistoryOptions {
                    revision: Some(revision.to_string()),
                    branch: None,
                    length: 0,
                    depth: 0,
                },
            )),
        )
        .await;
        listed.expect("Failed to read the file history");
        events
            .iter()
            .filter_map(|event| match event {
                LoreEvent::FileHistory(entry) => Some((
                    entry.revision,
                    entry.action,
                    entry.path.to_string(),
                    entry.from_path.to_string(),
                )),
                _ => None,
            })
            .collect()
    }

    /// A range of lines `lore file audit` reports: the revision it attributes them to, its outcome,
    /// and its first and last line.
    type AuditedRange = (Hash, LoreFileAuditOutcome, u32, u32);

    /// What `lore file audit` of the file at `path` in `revision` answers through `repository`,
    /// with `globals`, and the ranges it reports, in the order it reports them.
    async fn audit_through(
        repository: Arc<RepositoryContext>,
        globals: LoreGlobalArgs,
        instance: &Instance,
        revision: Hash,
        path: &str,
    ) -> (Result<(), AuditError>, Vec<AuditedRange>) {
        let (audit, events) = recorded(
            globals,
            Box::pin(lore_revision::file::audit::audit(
                repository,
                instance.path.join(path).to_string_lossy().into_owned(),
                AuditOptions {
                    revision: Some(revision.to_string()),
                    max_revisions: None,
                    whitespace: Whitespace {
                        ignore_space_at_eol: true,
                        ignore_space_change: false,
                    },
                },
            )),
        )
        .await;
        let ranges = events
            .iter()
            .filter_map(|event| match event {
                LoreEvent::FileAudit(range) => Some((
                    range.revision,
                    range.outcome,
                    range.line_first,
                    range.line_last,
                )),
                _ => None,
            })
            .collect();
        (audit, ranges)
    }

    /// The revision `lore file audit` of the file at `path` in `revision` attributes each range of
    /// its lines to, with the range's outcome.
    async fn audited(
        instance: &Instance,
        revision: Hash,
        path: &str,
    ) -> Vec<(Hash, LoreFileAuditOutcome)> {
        let (audit, ranges) = audit_through(
            instance.repository.clone(),
            LoreGlobalArgs::default().set_offline(),
            instance,
            revision,
            path,
        )
        .await;
        audit.expect("Failed to audit the file");
        ranges
            .into_iter()
            .map(|(revision, outcome, ..)| (revision, outcome))
            .collect()
    }

    /// The history record `revision` holds for the node `node`.
    async fn record_of(instance: &Instance, revision: Hash, node: NodeID) -> NodeFileMetadata {
        let metadata_node = node_to_file_metadata(node);
        *revision_state(instance, revision)
            .await
            .block_file_metadata(
                instance.repository.clone(),
                NodeFileMetadataBlock::index(metadata_node),
            )
            .await
            .expect("Failed to read the file metadata")
            .read()
            .node(NodeFileMetadata::index(metadata_node))
    }

    /// Edits with `edit` the history record `state` holds for the node `node`, and registers its
    /// block for the State's next save.
    async fn edit_record(
        instance: &Instance,
        state: &State,
        node: NodeID,
        edit: impl FnOnce(&mut NodeFileMetadata),
    ) {
        let metadata_node = node_to_file_metadata(node);
        let block_index = NodeFileMetadataBlock::index(metadata_node);
        let block = state
            .block_file_metadata(instance.repository.clone(), block_index)
            .await
            .expect("Failed to read the file metadata");
        let dirtied = {
            let mut writer = block.write();
            edit(writer.node(NodeFileMetadata::index(metadata_node)));
            writer.mark_dirty()
        };
        if dirtied {
            state.block_file_metadata_modified(block, block_index);
        }
    }

    /// The node `revision` holds at `path`.
    async fn node_of(instance: &Instance, revision: Hash, path: &str) -> NodeID {
        node_id_at(instance, revision, path)
            .await
            .expect("Failed to find the file")
    }

    /// Whether `record` names no change on the first-parent line.
    fn no_first_parent_history(record: &NodeFileMetadata) -> bool {
        record.revision[0].is_zero()
            && record.node[0] == 0
            && record.action[0] == FileAction::Keep as u16
            && record.flags[0] == 0
    }

    /// Whether `record` names `revision`, `node` and `action` as the change on the merged branch's
    /// line.
    fn merged_history(
        record: &NodeFileMetadata,
        revision: Hash,
        node: NodeID,
        action: FileAction,
    ) -> bool {
        record.revision[1] == revision
            && record.node[1] == node
            && record.action[1] == action as u16
    }

    /// Whether the slot of the node `node` holds a history record in `revision`, which does not
    /// hold the node: the record a deleted file left there.
    async fn slot_left_a_record(instance: &Instance, revision: Hash, node: NodeID) -> bool {
        let record = record_of(instance, revision, node).await;
        !record.revision[0].is_zero() || !record.revision[1].is_zero()
    }

    /// Commits a revision deleting directory `a/d` on the main branch and one renaming it to
    /// `a/d_t0` on a branch, merges the branch into the main branch, resolves the conflict as
    /// theirs and commits the merge. Answers the first revision, the renaming one and the merge.
    async fn merge_renamed_into_deleted(instance: &Instance) -> (Hash, Hash, Hash) {
        let first = current(instance).await;
        create_branch(instance, "feature").await;
        let renamed = commit_edits(instance, &[Edit::Move("a/d", "a/d_t0")], "Rename").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(instance, &[Edit::Delete("a/d")], "Delete").await;
        start_merge(instance, "feature", false)
            .await
            .expect("Failed to merge");
        branch::merge::merge_resolve_theirs(
            instance.repository.clone(),
            &instance.write_token,
            named(instance, "a/d_t0"),
        )
        .await
        .expect("Failed to resolve as theirs");
        let merge = commit(instance, "Merge").await.expect("Failed to commit");
        (first, renamed, merge)
    }

    /// The files of directory `a/d` the fixtures of [`merge_renamed_into_deleted`] start from,
    /// after `Top.txt`.
    const DIRECTORY: [&str; 17] = [
        "Top.txt",
        "a/d/f00.txt",
        "a/d/f01.txt",
        "a/d/f02.txt",
        "a/d/f03.txt",
        "a/d/f04.txt",
        "a/d/f05.txt",
        "a/d/f06.txt",
        "a/d/f07.txt",
        "a/d/f08.txt",
        "a/d/f09.txt",
        "a/d/f10.txt",
        "a/d/f11.txt",
        "a/d/f12.txt",
        "a/d/f13.txt",
        "a/d/f14.txt",
        "a/d/f15.txt",
    ];

    /// A merge of a branch that renamed a directory into one that deleted it, resolved as theirs,
    /// brings back each file of the directory, one, two and sixteen of them, with no history on
    /// the first-parent line and the rename as its change on the merged branch's line, whichever
    /// slot its node takes: a slot a deleted file left, its own deleted copy's among them, or one
    /// no file held. `lore file history` of each from the merge lists the rename, then the add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_merge_brings_back_each_file_of_a_renamed_directory_with_the_merged_branchs_history()
    {
        for count in [1, 2, 16] {
            run(
                "a_merge_brings_back_each_file_of_a_renamed_directory",
                &DIRECTORY[..=count],
                move |instance| async move {
                    let (first, renamed, merge) = merge_renamed_into_deleted(&instance).await;
                    let deleted = revision_state(&instance, merge).await.parent_self();
                    let mut wrong = Vec::new();
                    let mut in_left_slots = 0;
                    for path in &DIRECTORY[1..=count] {
                        let moved = path.replace("a/d/", "a/d_t0/");
                        let node = node_of(&instance, merge, &moved).await;
                        in_left_slots +=
                            usize::from(slot_left_a_record(&instance, deleted, node).await);
                        let record = record_of(&instance, merge, node).await;
                        let renamed_node = node_of(&instance, renamed, &moved).await;
                        let history = file_history(&instance, merge, &moved).await;
                        let expected = vec![
                            (
                                renamed,
                                LoreFileAction::Move,
                                moved.clone(),
                                path.to_string(),
                            ),
                            (first, LoreFileAction::Add, path.to_string(), String::new()),
                        ];
                        if !no_first_parent_history(&record)
                            || !merged_history(&record, renamed, renamed_node, FileAction::Move)
                            || history != expected
                        {
                            wrong.push(format!("{moved}: node {node} {record:?} {history:?}"));
                        }
                    }
                    assert!(wrong.is_empty(), "{count} files: {wrong:#?}");
                    if count == 16 {
                        assert!(
                            in_left_slots > 0,
                            "some file takes a slot a deleted file left a record in"
                        );
                    }
                },
            )
            .await;
        }
    }

    /// A merge of a branch that renamed a file into one that deleted it, resolved as theirs,
    /// brings the file back in the slot of its deleted copy, which still holds that copy's
    /// history. The file has no history on the first-parent line: `lore file history` of it from
    /// the merge lists the rename, then the add, and `lore file audit` of it in the merge, which
    /// follows the first-parent line alone, attributes its line to the merge.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_merge_brings_back_into_its_deleted_copys_slot_has_the_merged_branchs_history()
    {
        run(
            "a_file_a_merge_brings_back_into_its_deleted_copys_slot",
            &["Top.txt", "x.txt"],
            |instance| async move {
                let first = current(&instance).await;
                create_branch(&instance, "feature").await;
                let renamed =
                    commit_edits(&instance, &[Edit::Move("x.txt", "y.txt")], "Rename").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Delete("x.txt")], "Delete").await;
                start_merge(&instance, "feature", false)
                    .await
                    .expect("Failed to merge");
                branch::merge::merge_resolve_theirs(
                    instance.repository.clone(),
                    &instance.write_token,
                    named(&instance, "y.txt"),
                )
                .await
                .expect("Failed to resolve as theirs");
                let merge = commit(&instance, "Merge").await.expect("Failed to commit");

                let node = node_of(&instance, merge, "y.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "x.txt").await,
                    "the file takes its deleted copy's slot"
                );
                assert_eq!(
                    file_history(&instance, merge, "y.txt").await,
                    [
                        (
                            renamed,
                            LoreFileAction::Move,
                            "y.txt".to_string(),
                            "x.txt".to_string()
                        ),
                        (
                            first,
                            LoreFileAction::Add,
                            "x.txt".to_string(),
                            String::new()
                        ),
                    ]
                );
                assert_eq!(
                    audited(&instance, merge, "y.txt").await,
                    [(merge, LoreFileAuditOutcome::Attributed)],
                    "the audit ends at the merge, as for a file in a slot no file held"
                );
                let record = record_of(&instance, merge, node).await;
                assert!(no_first_parent_history(&record), "{record:?}");
                assert!(
                    merged_history(&record, renamed, node, FileAction::Move),
                    "{record:?}"
                );
            },
        )
        .await;
    }

    /// A merge brings in a file the merged branch added, holding what a file the current branch
    /// deleted held, in that file's slot. The file has no history on the first-parent line, and
    /// `lore file audit` of it in the merge attributes its line to the merge, as for a file in a
    /// slot no file held, not to the revision that added the deleted file. `lore file history`
    /// lists the merged branch's add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_merge_adds_in_a_deleted_files_slot_is_audited_from_the_merge() {
        run(
            "a_file_a_merge_adds_in_a_deleted_files_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                create_branch(&instance, "feature").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("new.txt", "b.txt")], "Add").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "the merge did not commit"
                );
                let merge = current(&instance).await;

                let node = node_of(&instance, merge, "new.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "b.txt").await,
                    "the file takes the deleted file's slot"
                );
                assert_eq!(
                    audited(&instance, merge, "new.txt").await,
                    [(merge, LoreFileAuditOutcome::Attributed)]
                );
                let record = record_of(&instance, merge, node).await;
                assert!(no_first_parent_history(&record), "{record:?}");
                let added_node = node_of(&instance, added, "new.txt").await;
                assert!(
                    merged_history(&record, added, added_node, FileAction::Add),
                    "{record:?}"
                );
                assert_eq!(
                    file_history(&instance, merge, "new.txt").await,
                    [(
                        added,
                        LoreFileAction::Add,
                        "new.txt".to_string(),
                        String::new()
                    )]
                );
            },
        )
        .await;
    }

    /// A merge brings in a file the merged branch added in a slot no file held: it has no history
    /// on the first-parent line, the merged branch's add on the other, `lore file audit` of it in
    /// the merge attributes its line to the merge, and `lore file history` lists the add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_merge_adds_in_a_fresh_slot_has_the_merged_branchs_history() {
        run(
            "a_file_a_merge_adds_in_a_fresh_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                create_branch(&instance, "feature").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("new.txt", "b.txt")], "Add").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let edited =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "edited")], "Edit").await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "the merge did not commit"
                );
                let merge = current(&instance).await;

                let node = node_of(&instance, merge, "new.txt").await;
                assert!(
                    !slot_left_a_record(&instance, edited, node).await,
                    "the file takes a slot no file held"
                );
                assert_eq!(
                    audited(&instance, merge, "new.txt").await,
                    [(merge, LoreFileAuditOutcome::Attributed)]
                );
                let record = record_of(&instance, merge, node).await;
                assert!(no_first_parent_history(&record), "{record:?}");
                let added_node = node_of(&instance, added, "new.txt").await;
                assert!(
                    merged_history(&record, added, added_node, FileAction::Add),
                    "{record:?}"
                );
                assert_eq!(
                    file_history(&instance, merge, "new.txt").await,
                    [(
                        added,
                        LoreFileAction::Add,
                        "new.txt".to_string(),
                        String::new()
                    )]
                );
            },
        )
        .await;
    }

    /// A merge grafts a directory the view leaves out, which the merged branch changed: it added
    /// two files there and renamed a third. The current branch deleted a directory of its own,
    /// whose slots the added files take. Each added file has no history on the first-parent line
    /// and the merged branch's add on the other, and `lore file history` lists that add; the
    /// renamed file keeps its own first-parent history and records the rename on the other line.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_a_merge_adds_below_a_grafted_directory_have_the_merged_branchs_history() {
        run(
            "files_a_merge_adds_below_a_grafted_directory",
            &[
                "Top.txt",
                "g/one.txt",
                "g/two.txt",
                "b/one.txt",
                "b/two.txt",
                "b/three.txt",
            ],
            |mut instance| async move {
                let first = current(&instance).await;
                create_branch(&instance, "feature").await;
                let changed = commit_edits(
                    &instance,
                    &[
                        Edit::Write("g/new1.txt", "new1"),
                        Edit::Write("g/new2.txt", "new2"),
                        Edit::Move("g/one.txt", "g/uno.txt"),
                    ],
                    "Change g",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let deleted = commit_edits(&instance, &[Edit::Delete("b")], "Delete b").await;
                exclude(&mut instance, "g");
                assert!(
                    merge_branch(&instance, "feature").await,
                    "the merge did not commit"
                );
                let merge = current(&instance).await;
                assert!(
                    !instance.path.join("g").exists(),
                    "the merge leaves the excluded directory off disk"
                );

                for path in ["g/new1.txt", "g/new2.txt"] {
                    let node = node_of(&instance, merge, path).await;
                    assert!(
                        slot_left_a_record(&instance, deleted, node).await,
                        "{path} takes a slot a deleted file left a record in"
                    );
                    let record = record_of(&instance, merge, node).await;
                    let added_node = node_of(&instance, changed, path).await;
                    assert!(no_first_parent_history(&record), "{path}: {record:?}");
                    assert!(
                        merged_history(&record, changed, added_node, FileAction::Add),
                        "{path}: {record:?}"
                    );
                    assert_eq!(
                        file_history(&instance, merge, path).await,
                        [(
                            changed,
                            LoreFileAction::Add,
                            path.to_string(),
                            String::new()
                        )]
                    );
                }
                let renamed = node_of(&instance, merge, "g/uno.txt").await;
                assert_eq!(renamed, node_of(&instance, first, "g/one.txt").await);
                let record = record_of(&instance, merge, renamed).await;
                assert_eq!(
                    (record.revision[0], record.node[0], record.action[0]),
                    (first, renamed, FileAction::Add as u16),
                    "the renamed file keeps its first-parent history"
                );
                assert!(
                    merged_history(&record, changed, renamed, FileAction::Move),
                    "{record:?}"
                );
            },
        )
        .await;
    }

    /// A revision that adds a file in the slot of a file the revision before deleted, holding what
    /// that file held, records no history for it: `lore file audit` of it attributes its line to
    /// the revision that added it, not to the one that added the deleted file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_added_in_a_deleted_files_slot_is_audited_from_its_add() {
        run(
            "a_file_added_in_a_deleted_files_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("new.txt", "b.txt")], "Add").await;

                let node = node_of(&instance, added, "new.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "b.txt").await,
                    "the file takes the deleted file's slot"
                );
                assert_eq!(
                    audited(&instance, added, "new.txt").await,
                    [(added, LoreFileAuditOutcome::Attributed)]
                );
                assert_eq!(
                    file_history(&instance, added, "new.txt").await,
                    [(
                        added,
                        LoreFileAction::Add,
                        "new.txt".to_string(),
                        String::new()
                    )]
                );
                let record = record_of(&instance, added, node).await;
                assert!(no_history(&record), "{record:?}");
            },
        )
        .await;
    }

    /// Whether `record` names no change on either line.
    fn no_history(record: &NodeFileMetadata) -> bool {
        no_first_parent_history(record)
            && record.revision[1].is_zero()
            && record.node[1] == 0
            && record.action[1] == FileAction::Keep as u16
            && record.flags[1] == 0
    }

    /// A cherry-pick of a revision that added a file, holding what a file the current branch
    /// deleted held, adds it in that file's slot. The file has no history on either line:
    /// `lore file audit` of it in the cherry-pick attributes its line to the cherry-pick, not to
    /// the revision that added the deleted file, and `lore file history` lists the cherry-pick's
    /// add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_cherry_pick_adds_in_a_deleted_files_slot_is_audited_from_the_cherry_pick() {
        run(
            "a_file_a_cherry_pick_adds_in_a_deleted_files_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                create_branch(&instance, "feature").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("new.txt", "b.txt")], "Add").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                let picked = cherry_pick(&instance, added, "Pick").await;

                let node = node_of(&instance, picked, "new.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "b.txt").await,
                    "the file takes the deleted file's slot"
                );
                assert_eq!(
                    audited(&instance, picked, "new.txt").await,
                    [(picked, LoreFileAuditOutcome::Attributed)]
                );
                assert_eq!(
                    file_history(&instance, picked, "new.txt").await,
                    [(
                        picked,
                        LoreFileAction::Add,
                        "new.txt".to_string(),
                        String::new()
                    )]
                );
                let record = record_of(&instance, picked, node).await;
                assert!(no_history(&record), "{record:?}");
            },
        )
        .await;
    }

    /// A revert of the revision that deleted a file adds the file back in the slot its deleted
    /// copy left, which holds that copy's history. The file has no history on either line, as
    /// for any file a revision adds: `lore file audit` of it in the revert attributes its line to
    /// the revert, and `lore file history` lists the revert's add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_revert_adds_back_in_its_deleted_copys_slot_is_audited_from_the_revert() {
        run(
            "a_file_a_revert_adds_back_in_its_deleted_copys_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                let deleted = commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                let reverted = lore_revision::revision::revert::revert_boxed(
                    instance.repository.clone(),
                    &instance.write_token,
                    deleted,
                    lore_revision::revision::revert::RevertOptions {
                        message: "Revert".to_string(),
                        no_commit: false,
                    },
                )
                .await
                .expect("Failed to revert");
                assert_eq!(reverted, current(&instance).await, "the revert commits");

                let node = node_of(&instance, reverted, "b.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "b.txt").await,
                    "the file takes its deleted copy's slot"
                );
                assert_eq!(
                    audited(&instance, reverted, "b.txt").await,
                    [(reverted, LoreFileAuditOutcome::Attributed)]
                );
                assert_eq!(
                    file_history(&instance, reverted, "b.txt").await,
                    [(
                        reverted,
                        LoreFileAction::Add,
                        "b.txt".to_string(),
                        String::new()
                    )]
                );
                let record = record_of(&instance, reverted, node).await;
                assert!(no_history(&record), "{record:?}");
            },
        )
        .await;
    }

    /// A tree built in memory and committed adds a file, holding what a file its previous revision
    /// deleted held, in that file's slot, whose record holds the deleted file's history, here with
    /// an entry on the second-parent line too. The file has no history on either line in the
    /// revision committed, which keeps the custom metadata set on it before the commit: `lore file
    /// audit` of it attributes its line to that revision, and `lore file history` lists its add.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_a_tree_commit_adds_in_a_deleted_files_slot_is_audited_from_its_commit() {
        run(
            "a_file_a_tree_commit_adds_in_a_deleted_files_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let repository = instance.repository.clone();
                let first = current(&instance).await;
                let state = revision_state(&instance, first).await;
                let deleted_node = node_of(&instance, first, "b.txt").await;
                state
                    .node_delete(repository.clone(), deleted_node)
                    .await
                    .expect("Failed to stage the deletion");
                let deleted = commit_in_memory_revision(
                    repository.clone(),
                    &instance.write_token,
                    state.clone(),
                    in_memory::metadata_on(instance.main),
                    first,
                    Hash::default(),
                    instance.main,
                )
                .await
                .expect("Failed to commit the deletion");

                let node = in_memory::add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    in_memory::storing(&repository, in_memory::file("new.txt"), b"b.txt").await,
                    "new.txt",
                )
                .await;
                assert_eq!(node, deleted_node, "the file takes the deleted file's slot");
                let mut custom = Metadata::new();
                custom
                    .set_string("origin", "tree")
                    .expect("Failed to set the metadata");
                let custom = custom
                    .serialize(repository.clone())
                    .await
                    .expect("Failed to store the metadata");
                edit_record(&instance, &state, node, |record| {
                    assert_eq!(
                        (record.revision[0], record.node[0], record.action[0]),
                        (first, deleted_node, FileAction::Add as u16),
                        "the slot holds the deleted file's history"
                    );
                    record.revision[1] = Hash::from_u64(8);
                    record.node[1] = deleted_node;
                    record.action[1] = FileAction::Move as u16;
                    record.flags[1] = lore_revision::change::Flags::Merge.bits();
                    record.metadata = custom;
                })
                .await;
                let added = commit_in_memory_revision(
                    repository.clone(),
                    &instance.write_token,
                    state,
                    in_memory::metadata_on(instance.main),
                    deleted,
                    Hash::default(),
                    instance.main,
                )
                .await
                .expect("Failed to commit the add");

                assert_eq!(node_of(&instance, added, "new.txt").await, node);
                assert_eq!(
                    audited(&instance, added, "new.txt").await,
                    [(added, LoreFileAuditOutcome::Attributed)]
                );
                assert_eq!(
                    file_history(&instance, added, "new.txt").await,
                    [(
                        added,
                        LoreFileAction::Add,
                        "new.txt".to_string(),
                        String::new()
                    )]
                );
                let record = record_of(&instance, added, node).await;
                assert!(no_history(&record), "{record:?}");
                assert_eq!(
                    record.metadata, custom,
                    "the commit keeps the custom metadata"
                );
            },
        )
        .await;
    }

    /// `lore file audit` of a file at a revision whose delta records it as added without a merge
    /// credits every line to that revision without following the file's history record. In a
    /// revision whose commit kept the history the added node's slot held, that record names a file
    /// deleted before the add. The record here is written into the state of a committed add, stored
    /// as a revision of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_a_plain_add_credits_it_with_every_line_past_a_stale_record() {
        run(
            "the_audit_of_a_plain_add_credits_it_with_every_line",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                let deleted_node = node_of(&instance, first, "b.txt").await;
                commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("new.txt", "b.txt")], "Add").await;
                let node = node_of(&instance, added, "new.txt").await;
                let state = revision_state(&instance, added).await;
                edit_record(&instance, &state, node, |record| {
                    assert!(
                        no_history(record),
                        "the commit records no history: {record:?}"
                    );
                    record.revision[0] = first;
                    record.node[0] = deleted_node;
                    record.action[0] = FileAction::Add as u16;
                })
                .await;
                let stale = state
                    .serialize_committed(instance.repository.clone(), &instance.write_token)
                    .await
                    .expect("Failed to store the revision");
                assert_ne!(stale, added);
                assert_eq!(
                    record_of(&instance, stale, node).await.revision[0],
                    first,
                    "the stored record names the deleted file's add"
                );

                assert_eq!(
                    audited(&instance, stale, "new.txt").await,
                    [(stale, LoreFileAuditOutcome::Attributed)]
                );
            },
        )
        .await;
    }

    /// A merge reconciling diverged history, staged on the local revision, which deleted two files,
    /// brings in a file the branch latest added, and a file added while the merge is open joins
    /// it; both take the slots the deleted files left. The merged file has the latest's add as its
    /// first-parent history and nothing on the other line. The file added during the merge has no
    /// history on either line: `lore file audit` of it in the merge, which records it as merged,
    /// attributes its line to the merge, not to the revision that added a deleted file.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_a_merge_of_diverged_history_adds_in_deleted_files_slots_have_no_stale_history() {
        run(
            "files_a_merge_of_diverged_history_adds_in_deleted_files_slots",
            &["Top.txt", "b.txt", "c.txt"],
            |instance| async move {
                let first = current(&instance).await;
                let freed = [
                    node_of(&instance, first, "b.txt").await,
                    node_of(&instance, first, "c.txt").await,
                ];
                create_branch(&instance, "upstream").await;
                let latest =
                    commit_edits(&instance, &[Edit::Write("up.txt", "up")], "Upstream").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local = commit_edits(
                    &instance,
                    &[Edit::Delete("b.txt"), Edit::Delete("c.txt")],
                    "Delete",
                )
                .await;
                merge_diverged(&instance, local, latest).await;
                write(&instance, "new.txt", "b.txt");
                stage(&instance, &instance.path.join("new.txt")).await;
                let merge = commit(&instance, "Merge").await.expect("The merge commits");
                assert_eq!(revision_state(&instance, merge).await.parent_self(), latest);

                let merged = node_of(&instance, merge, "up.txt").await;
                let added = node_of(&instance, merge, "new.txt").await;
                assert!(
                    freed.contains(&merged) && freed.contains(&added),
                    "both files take a deleted file's slot: {merged} {added} in {freed:?}"
                );
                let record = record_of(&instance, merge, merged).await;
                assert_eq!(
                    (record.revision[0], record.node[0], record.action[0]),
                    (
                        latest,
                        node_of(&instance, latest, "up.txt").await,
                        FileAction::Add as u16
                    ),
                    "{record:?}"
                );
                assert!(
                    record.revision[1].is_zero() && record.node[1] == 0,
                    "{record:?}"
                );
                let record = record_of(&instance, merge, added).await;
                assert!(no_history(&record), "{record:?}");
                assert_eq!(
                    audited(&instance, merge, "new.txt").await,
                    [(merge, LoreFileAuditOutcome::Attributed)]
                );
            },
        )
        .await;
    }

    /// Changes staged on an earlier revision and committed by force onto a later one add a file in
    /// the slot a file the earlier revision deleted left. The file has no history on either
    /// line in the revision committed, and `lore file audit` of it attributes its line to that
    /// revision.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_staged_on_an_earlier_revision_in_a_freed_slot_has_no_history_when_forced() {
        run(
            "a_file_staged_on_an_earlier_revision_in_a_freed_slot",
            &["Top.txt", "b.txt"],
            |instance| async move {
                let first = current(&instance).await;
                let deleted = commit_edits(&instance, &[Edit::Delete("b.txt")], "Delete").await;
                let latest =
                    commit_edits(&instance, &[Edit::Write("other.txt", "other")], "Other").await;
                sync_to(&instance, deleted).await.expect("Failed to sync");
                write(&instance, "new.txt", "b.txt");
                stage(&instance, &instance.path.join("new.txt")).await;
                lore_revision::instance::store_current_anchor(&instance.repository, latest)
                    .await
                    .expect("Failed to move the current revision");
                let committed = with_flags(
                    |flags| flags.force = 1,
                    commit(&instance, "Add on a stale stage"),
                )
                .await
                .expect("The forced commit succeeds");
                assert_eq!(
                    revision_state(&instance, committed).await.parent_self(),
                    latest
                );

                let node = node_of(&instance, committed, "new.txt").await;
                assert_eq!(
                    node,
                    node_of(&instance, first, "b.txt").await,
                    "the file takes the deleted file's slot"
                );
                let record = record_of(&instance, committed, node).await;
                assert!(no_history(&record), "{record:?}");
                assert_eq!(
                    audited(&instance, committed, "new.txt").await,
                    [(committed, LoreFileAuditOutcome::Attributed)]
                );
            },
        )
        .await;
    }

    /// Changes staged on a revision that holds a file, committed by force onto a later revision that
    /// lacks it, add the file back with the history record it has in the revision they were staged
    /// on, which names the revision that added it, and record it as added without a merge.
    /// `lore file audit` of the file in the revision committed credits every line to that revision,
    /// as `lore file history` lists its add as the file's first change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_committed_back_by_force_from_an_earlier_revision_is_audited_from_the_commit() {
        run(
            "a_file_committed_back_by_force_from_an_earlier_revision",
            &["Top.txt", "gone.txt"],
            |instance| async move {
                let first = current(&instance).await;
                let staged_on =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "edited")], "Edit").await;
                commit_edits(&instance, &[Edit::Delete("gone.txt")], "Delete").await;
                let latest =
                    commit_edits(&instance, &[Edit::Write("other.txt", "other")], "Other").await;
                sync_to(&instance, staged_on).await.expect("Failed to sync");
                write(&instance, "Top.txt", "staged");
                stage(&instance, &instance.path.join("Top.txt")).await;
                lore_revision::instance::store_current_anchor(&instance.repository, latest)
                    .await
                    .expect("Failed to move the current revision");
                let committed = with_flags(
                    |flags| flags.force = 1,
                    commit(&instance, "Edit on an earlier revision"),
                )
                .await
                .expect("The forced commit succeeds");
                assert_eq!(
                    revision_state(&instance, committed).await.parent_self(),
                    latest
                );

                let node = node_of(&instance, committed, "gone.txt").await;
                let change = revision_state(&instance, committed)
                    .await
                    .node_change(instance.repository.clone(), node)
                    .await
                    .expect("Failed to read the delta")
                    .expect("The commit records the file");
                assert_eq!(
                    (
                        change.action,
                        change.flags & lore_revision::change::Flags::Merge.bits()
                    ),
                    (FileAction::Add as u16, 0),
                    "the commit records the file as added without a merge"
                );
                let record = record_of(&instance, committed, node).await;
                assert_eq!(
                    (record.revision[0], record.action[0]),
                    (first, FileAction::Add as u16),
                    "{record:?}"
                );
                assert_eq!(
                    audited(&instance, committed, "gone.txt").await,
                    [(committed, LoreFileAuditOutcome::Attributed)]
                );
                assert_eq!(
                    file_history(&instance, committed, "gone.txt").await,
                    [(
                        committed,
                        LoreFileAction::Add,
                        "gone.txt".to_string(),
                        String::new()
                    )]
                );
            },
        )
        .await;
    }

    /// Drops the delta of `revision` from the instance's store.
    async fn drop_delta(instance: &Instance, revision: Hash) {
        let delta = revision_state(instance, revision)
            .await
            .tree(instance.repository.clone())
            .await
            .expect("Failed to read the tree")
            .hash_delta;
        drop_fragment(&instance.repository, delta).await;
    }

    /// What `lore file audit` of the file at `path` in `revision` answers, read through a remote
    /// that fails every read with `error`, so the audit reads nothing the instance's store lacks,
    /// and the ranges it reports, sorted by their first line.
    async fn audit_past_a_failing_remote(
        instance: &Instance,
        error: ProtocolError,
        revision: Hash,
        path: &str,
    ) -> (Result<(), AuditError>, Vec<AuditedRange>) {
        let failing = reopened_over(
            &instance.repository,
            &instance.path,
            RemoteState::from_result(Err(error)),
        );
        let (audit, mut ranges) =
            audit_through(failing, LoreGlobalArgs::default(), instance, revision, path).await;
        ranges.sort_by_key(|&(.., first, _)| first);
        (audit, ranges)
    }

    /// `lore file audit` of a file at the revision that adds it reads nothing past the file's
    /// history record where the record names no predecessor: with the revision's delta held
    /// neither locally nor by the remote, which answers every read with a cancel, the audit
    /// credits every line to that revision.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_an_add_whose_record_names_no_predecessor_reads_no_delta() {
        run(
            "the_audit_of_an_add_whose_record_names_no_predecessor",
            &["Top.txt"],
            |instance| async move {
                let added = commit_edits(&instance, &[Edit::Write("new.txt", "new")], "Add").await;
                drop_delta(&instance, added).await;

                let (audit, ranges) = audit_past_a_failing_remote(
                    &instance,
                    ProtocolError::from(Cancelled),
                    added,
                    "new.txt",
                )
                .await;
                audit.expect("The audit reads no delta");
                assert_eq!(ranges, [(added, LoreFileAuditOutcome::Attributed, 1, 1)]);
            },
        )
        .await;
    }

    /// `lore file audit` of a file whose history record at the audited revision can't be read
    /// reports its lines as the walk reports a version it can't read, whatever the revision's delta
    /// records: with the revision's file metadata held neither locally nor by a remote, read
    /// offline, every line of a file the revision adds is out of reach.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_an_add_whose_record_cannot_be_read_reports_its_lines_out_of_reach() {
        run(
            "the_audit_of_an_add_whose_record_cannot_be_read",
            &["Top.txt"],
            |instance| async move {
                let added = commit_edits(&instance, &[Edit::Write("new.txt", "new")], "Add").await;
                let file_metadata = revision_state(&instance, added)
                    .await
                    .tree(instance.repository.clone())
                    .await
                    .expect("Failed to read the tree")
                    .hash_file_metadata;
                assert!(
                    !file_metadata.is_zero(),
                    "the revision stores file metadata"
                );
                drop_fragment(&instance.repository, file_metadata).await;

                let (audit, ranges) = audit_through(
                    instance.repository.clone(),
                    LoreGlobalArgs::default().set_offline(),
                    &instance,
                    added,
                    "new.txt",
                )
                .await;
                audit.expect("The audit reports the lines it can't attribute");
                assert_eq!(
                    ranges,
                    [(
                        Hash::default(),
                        LoreFileAuditOutcome::ContentUnavailable,
                        1,
                        1
                    )]
                );
            },
        )
        .await;
    }

    /// Commits a file of two lines and then an edit of its second line, and drops the edit's delta
    /// from the instance's store. Answers the add and the edit.
    async fn edit_with_its_delta_dropped(instance: &Instance) -> (Hash, Hash) {
        let added = commit_edits(instance, &[Edit::Write("lines.txt", "one\ntwo\n")], "Add").await;
        let edited =
            commit_edits(instance, &[Edit::Write("lines.txt", "one\nTWO\n")], "Edit").await;
        drop_delta(instance, edited).await;
        (added, edited)
    }

    /// `lore file audit` of a file at a revision that edits it, whose history record names the
    /// revision that added it, follows the record where the revision's delta can't be read: with
    /// the delta held neither locally nor by the remote, which refuses it, the audit credits the
    /// edited line to the edit and the other to the add.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_an_edit_follows_its_record_past_an_unreadable_delta() {
        run(
            "the_audit_of_an_edit_follows_its_record_past_an_unreadable_delta",
            &["Top.txt"],
            |instance| async move {
                let (added, edited) = edit_with_its_delta_dropped(&instance).await;

                let (audit, ranges) =
                    audit_past_a_failing_remote(&instance, refusal(), edited, "lines.txt").await;
                audit.expect("The audit follows the record");
                assert_eq!(
                    ranges,
                    [
                        (added, LoreFileAuditOutcome::Attributed, 1, 1),
                        (edited, LoreFileAuditOutcome::Attributed, 2, 2),
                    ]
                );
            },
        )
        .await;
    }

    /// `lore file audit` of a file at a revision that edits it, whose delta the remote answers
    /// with a cancel, is cancelled: it reports every line as unresolved and returns the cancel.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_an_edit_whose_delta_read_is_cancelled_is_cancelled() {
        run(
            "the_audit_of_an_edit_whose_delta_read_is_cancelled",
            &["Top.txt"],
            |instance| async move {
                let (_, edited) = edit_with_its_delta_dropped(&instance).await;

                let (audit, ranges) = audit_past_a_failing_remote(
                    &instance,
                    ProtocolError::from(Cancelled),
                    edited,
                    "lines.txt",
                )
                .await;
                assert!(
                    matches!(audit, Err(AuditError::Cancelled(_))),
                    "the audit returns the cancel: {audit:?}"
                );
                assert_eq!(
                    ranges,
                    [(Hash::default(), LoreFileAuditOutcome::Unresolved, 1, 2)]
                );
            },
        )
        .await;
    }

    /// `lore file audit` of a file at a revision that leaves it unchanged reads that revision's
    /// delta, which records no change of the file, and follows the file's history record: it
    /// credits the edited line to the edit and the other to the add.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_at_a_revision_that_leaves_the_file_unchanged_follows_its_record() {
        run(
            "the_audit_at_a_revision_that_leaves_the_file_unchanged",
            &["Top.txt"],
            |instance| async move {
                let added =
                    commit_edits(&instance, &[Edit::Write("lines.txt", "one\ntwo\n")], "Add").await;
                let edited =
                    commit_edits(&instance, &[Edit::Write("lines.txt", "one\nTWO\n")], "Edit")
                        .await;
                let later =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "later")], "Later").await;

                assert_eq!(
                    audited(&instance, later, "lines.txt").await,
                    [
                        (edited, LoreFileAuditOutcome::Attributed),
                        (added, LoreFileAuditOutcome::Attributed),
                    ]
                );
            },
        )
        .await;
    }

    /// A merge of diverged history, staged on the local revision, records as merged the add of a
    /// file the local line added before its last revision, whose history record names that add.
    /// `lore file audit` of the file in the merge follows the record, as an add marked as merged
    /// is not credited without it, and credits the local add.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_audit_of_an_add_a_merge_of_diverged_history_records_follows_its_record() {
        run(
            "the_audit_of_an_add_a_merge_of_diverged_history_records",
            &["Top.txt"],
            |instance| async move {
                create_branch(&instance, "upstream").await;
                let latest =
                    commit_edits(&instance, &[Edit::Write("up.txt", "up")], "Upstream").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local_add =
                    commit_edits(&instance, &[Edit::Write("local.txt", "local")], "Local add")
                        .await;
                let local =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local edit").await;
                merge_diverged(&instance, local, latest).await;
                let merge = commit(&instance, "Merge").await.expect("The merge commits");
                assert_eq!(revision_state(&instance, merge).await.parent_self(), latest);

                let node = node_of(&instance, merge, "local.txt").await;
                let change = revision_state(&instance, merge)
                    .await
                    .node_change(instance.repository.clone(), node)
                    .await
                    .expect("Failed to read the delta")
                    .expect("The merge records the file");
                assert_eq!(change.action, FileAction::Add as u16);
                assert_ne!(
                    change.flags & lore_revision::change::Flags::Merge.bits(),
                    0,
                    "the merge records the add as merged"
                );
                let record = record_of(&instance, merge, node).await;
                assert_eq!(
                    (record.revision[0], record.action[0]),
                    (local_add, FileAction::Add as u16),
                    "{record:?}"
                );

                assert_eq!(
                    audited(&instance, merge, "local.txt").await,
                    [(local_add, LoreFileAuditOutcome::Attributed)]
                );
            },
        )
        .await;
    }
}
