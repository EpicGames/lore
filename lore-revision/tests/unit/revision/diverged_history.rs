// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The file history of a revision whose tree was built on another revision than its first parent: a
//! merge a sync of divergent history commits, whose tree was built on the local latest, and staged
//! changes a commit moved onto another revision. A file such a revision leaves as its first parent
//! holds it has the history the first parent has, whatever the revision the tree was built on, or
//! a change staged on it, did to the file.

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::interface::LoreFileAction;
use lore_revision::metadata::MetadataInherit;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::NodeFileMode;
use lore_revision::revision::cherry_pick::CherryPickOptions;
use lore_revision::revision::cherry_pick::cherry_pick_boxed;
use lore_revision::revision::revert::RevertOptions;
use lore_revision::revision::revert::revert_boxed;

use super::caught_up::commit_diverged_sync;
use super::caught_up::start_diverged_sync;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::merge_branch;
use super::instance::node_at;
use super::instance::node_history;
use super::instance::node_id_at;
use super::instance::parent_history;
use super::instance::paths_and_nodes;
use super::instance::revert;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage;
use super::instance::stage_and_commit;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::sync_to;
use super::instance::with_flags;
use super::instance::write;
use super::last_modified::produced_at;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 6] = [
    "Dir/a.txt",
    "Dir/b.txt",
    "Dir/Sub/c.txt",
    "Dir/d.txt",
    "Other/e.txt",
    "Top.txt",
];

const MAIN: &str = branch::DEFAULT_DEFAULT_NAME;

/// An entry of a file's history: the revision, what it did to the file, and the file's path there.
type Entry = (Hash, LoreFileAction, String);

/// The history `lore file history` lists of `path` from `revision`.
async fn history(instance: &Instance, revision: Hash, path: &str) -> Vec<Entry> {
    crate::helper::file_history(&instance.repository, &instance.path.join(path), revision)
        .await
        .into_iter()
        .map(|entry| (entry.revision, entry.action, entry.path.to_string()))
        .collect()
}

/// Asserts that the revision that produced the content of the file at `path` in `revision` holds
/// that content, at the node the lookup names.
async fn assert_produced(instance: &Instance, revision: Hash, path: &str) {
    let produced = produced_at(instance, revision, path).await;
    let held = revision_state(instance, produced.revision)
        .await
        .node(instance.repository.clone(), produced.node)
        .await
        .expect("The producing revision holds the node");
    assert_eq!(
        held.address,
        node_at(instance, revision, path).await.address,
        "{path}"
    );
}

/// Commits `edits` on a new branch `feature` made at the current revision of the main branch, which
/// the instance returns to.
async fn commit_on_feature(instance: &Instance, edits: &[Edit]) -> Hash {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, edits, "Feature").await;
    switch_to(instance, MAIN).await;
    feature
}

/// Merges `feature` into the current branch, answering the merge.
async fn merge_feature(instance: &Instance) -> Hash {
    assert!(merge_branch(instance, "feature").await, "the merge commits");
    current(instance).await
}

/// Two users of the main branch each merge `feature`, which edited a file, and the first commits
/// another change on top. The second syncs, which merges the two lines. The history of the file at
/// that merge lists the first user's merge, which brought the edit to the branch, and an edit after
/// the sync leaves it listed. The revision that produced the content is the edit.
#[tokio::test(flavor = "multi_thread")]
async fn the_history_of_a_file_two_users_merged_and_synced_lists_its_edit() {
    const A: &str = "Dir/a.txt";
    run("history_merged_twice", &TREE, |instance| async move {
        let first = current(&instance).await;
        let feature = commit_on_feature(&instance, &[Edit::Write(A, "edited")]).await;
        create_branch(&instance, "first-user").await;
        let taken = merge_feature(&instance).await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let local = merge_feature(&instance).await;

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        let listed = [
            (taken, LoreFileAction::Keep, A.to_string()),
            (first, LoreFileAction::Add, A.to_string()),
        ];
        assert_eq!(history(&instance, merged, A).await, listed);
        assert_eq!(produced_at(&instance, merged, A).await.revision, feature);
        assert_produced(&instance, merged, A).await;

        let edited = commit_edits(&instance, &[Edit::Write(A, "after")], "After").await;
        let mut expected = vec![(edited, LoreFileAction::Keep, A.to_string())];
        expected.extend(listed);
        assert_eq!(history(&instance, edited, A).await, expected);
    })
    .await;
}

/// The history of every path both users' merges changed alike is the history the fetched revision
/// has of it, two revisions after the merge there: an edit, a rename, a change of the mode alone, an
/// add, a delete, and the directories above them, whether the merge base is on `feature`, which
/// leaves both sides as the base holds them, or on the main branch, which was ahead of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_every_change_both_users_merged() {
    for ahead in [0, 4] {
        run(
            "history_merged_twice_all",
            &TREE,
            move |instance| async move {
                commit_on_feature(
                    &instance,
                    &[
                        Edit::Write("Dir/a.txt", "edited"),
                        Edit::Move("Dir/b.txt", "Dir/z.txt"),
                        Edit::Unmergeable("Dir/Sub/c.txt", NodeFileMode::UNMERGEABLE),
                        Edit::Write("Dir/added.txt", "added"),
                        Edit::Delete("Dir/d.txt"),
                    ],
                )
                .await;
                for content in ["1", "2", "3", "4"].into_iter().take(ahead) {
                    commit_edits(&instance, &[Edit::Write("Other/e.txt", content)], "Main").await;
                }
                create_branch(&instance, "first-user").await;
                merge_feature(&instance).await;
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
                let fetched =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Other").await;
                switch_to(&instance, MAIN).await;
                let local = merge_feature(&instance).await;

                let merged = commit_diverged_sync(&instance, local, fetched).await;
                for path in [
                    "Dir/a.txt",
                    "Dir/z.txt",
                    "Dir/b.txt",
                    "Dir/Sub/c.txt",
                    "Dir/added.txt",
                    "Dir/d.txt",
                    "Dir",
                    "Dir/Sub",
                ] {
                    assert_eq!(
                        history(&instance, merged, path).await,
                        history(&instance, fetched, path).await,
                        "{path}, main {ahead} ahead"
                    );
                }
                for path in ["Dir/a.txt", "Dir/z.txt", "Dir/Sub/c.txt", "Dir/added.txt"] {
                    assert_produced(&instance, merged, path).await;
                }
            },
        )
        .await;
    }
}

/// A file and a directory both users' merges added have other node IDs in the two lines, where
/// either user added other files before, and past the last block of the fetched revision's tree where
/// the local user added many. They're found by their file ID and by path, and have the history the
/// fetched revision has of them, also where a second merge brought both users an edit of the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_an_added_file_with_another_node_id() {
    const ADDED: &str = "New/added.txt";
    for (fetched_adds, local_adds, edited) in [
        (2, 0, false),
        (0, 2, false),
        (0, 2, true),
        (0, BLOCK_NODE_COUNT, true),
    ] {
        run("history_added_twice", &TREE, move |instance| async move {
            let case = format!("{fetched_adds} added before, {local_adds} locally, {edited}");
            let add = async |count: usize| {
                if count > 0 {
                    for index in 0..count {
                        write(&instance, &format!("Many/{index}.txt"), "before");
                    }
                    stage_and_commit(&instance, &instance.path, "Before").await;
                }
            };
            commit_on_feature(&instance, &[Edit::Write(ADDED, "added")]).await;
            create_branch(&instance, "first-user").await;
            add(fetched_adds).await;
            merge_feature(&instance).await;
            switch_to(&instance, MAIN).await;
            add(local_adds).await;
            let mut local = merge_feature(&instance).await;
            if edited {
                switch_to(&instance, "feature").await;
                commit_edits(&instance, &[Edit::Write(ADDED, "edited")], "Edit").await;
                switch_to(&instance, "first-user").await;
                merge_feature(&instance).await;
                switch_to(&instance, MAIN).await;
                local = merge_feature(&instance).await;
            }
            switch_to(&instance, "first-user").await;
            let fetched =
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
            switch_to(&instance, MAIN).await;

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            for path in [ADDED, "New"] {
                assert_ne!(
                    node_id_at(&instance, merged, path)
                        .await
                        .expect("The merge holds it"),
                    node_id_at(&instance, fetched, path)
                        .await
                        .expect("The fetched revision holds it"),
                    "{path}: {case}"
                );
                assert_eq!(
                    history(&instance, merged, path).await,
                    history(&instance, fetched, path).await,
                    "{path}: {case}"
                );
            }
            assert_produced(&instance, merged, ADDED).await;
        })
        .await;
    }
}

/// A file both users' merges added under other node IDs takes the second line the fetched revision
/// records of it, where a second merge there brought an edit the branch undid, which leaves the file
/// as the local line holds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_second_line_of_an_added_file_with_another_node_id() {
    const ADDED: &str = "New/added.txt";
    run("history_added_undone", &TREE, |instance| async move {
        commit_on_feature(&instance, &[Edit::Write(ADDED, ADDED)]).await;
        create_branch(&instance, "first-user").await;
        merge_feature(&instance).await;
        switch_to(&instance, MAIN).await;
        commit_edits(&instance, &[Edit::Write("Before.txt", "before")], "Before").await;
        merge_feature(&instance).await;
        let local = commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;
        switch_to(&instance, "feature").await;
        commit_undone(&instance, ADDED).await;
        let undone = current(&instance).await;
        switch_to(&instance, "first-user").await;
        merge_feature(&instance).await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        assert_ne!(
            node_id_at(&instance, local, ADDED).await.expect("held"),
            node_id_at(&instance, fetched, ADDED).await.expect("held")
        );

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        let second = parent_history(&instance, merged, ADDED, 1).await;
        assert_eq!(second.0, undone);
        assert_eq!(second, parent_history(&instance, fetched, ADDED, 1).await);
    })
    .await;
}

/// Directories of one name in two others, which have each other's node IDs in the two lines: the
/// first user added one before merging the other. Each has the history the fetched revision has of
/// it, and none that of its namesake.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_directory_whose_namesake_holds_its_node_id() {
    const NAMED: &str = "Alpha/Textures";
    run("history_namesake", &TREE, |instance| async move {
        commit_on_feature(&instance, &[Edit::Write("Alpha/Textures/f.txt", "f")]).await;
        create_branch(&instance, "first-user").await;
        commit_edits(
            &instance,
            &[Edit::Write("Beta/Textures/g.txt", "g")],
            "Beta",
        )
        .await;
        merge_feature(&instance).await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let local = merge_feature(&instance).await;
        assert_eq!(
            node_id_at(&instance, local, NAMED).await.expect("held"),
            node_id_at(&instance, fetched, "Beta/Textures")
                .await
                .expect("held"),
            "the namesake holds the directory's node ID"
        );

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        for path in [
            "Alpha",
            NAMED,
            "Alpha/Textures/f.txt",
            "Beta",
            "Beta/Textures",
            "Beta/Textures/g.txt",
        ] {
            assert_eq!(
                history(&instance, merged, path).await,
                history(&instance, fetched, path).await,
                "{path}"
            );
        }
    })
    .await;
}

/// Two directories one line exchanged by renaming them, each with an empty directory of one name in a
/// node block neither line changed otherwise. A sync leaves each empty directory as the fetched
/// revision holds it at that path, under the node ID of the other where the lines differ, and it has
/// the history the fetched revision has of it. The line exchanged them in its latest revision, which
/// its tree's history doesn't hold, or before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_directory_below_two_a_line_exchanged() {
    const EXCHANGE: [Edit; 3] = [
        Edit::Move("Alpha", "Kept"),
        Edit::Move("Beta", "Alpha"),
        Edit::Move("Kept", "Beta"),
    ];
    for (on_local, in_latest) in [(true, true), (true, false), (false, true), (false, false)] {
        run("history_exchanged", &TREE, move |instance| async move {
            let case = format!("on the local line {on_local}, in its latest revision {in_latest}");
            let both = [
                Edit::Write("Alpha/x.txt", "x"),
                Edit::Write("Beta/y.txt", "y"),
            ];
            commit_edits(&instance, &both, "Add").await;
            for index in 0..BLOCK_NODE_COUNT {
                write(&instance, &format!("Many/{index}.txt"), "many");
            }
            stage_and_commit(&instance, &instance.path, "Many").await;
            for empty in ["Alpha/Sub", "Beta/Sub"] {
                std::fs::create_dir(instance.path.join(empty))
                    .expect("Failed to create the directory");
                stage_and_commit(&instance, &instance.path, "Empty").await;
            }
            commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Edit").await;

            create_branch(&instance, "first-user").await;
            let mut fetched = if on_local {
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await
            } else {
                commit_edits(&instance, &EXCHANGE, "Exchange").await
            };
            if !on_local && !in_latest {
                fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "O").await;
            }
            switch_to(&instance, MAIN).await;
            let mut local = if on_local {
                commit_edits(&instance, &EXCHANGE, "Exchange").await
            } else {
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "local")], "Local").await
            };
            if on_local && !in_latest {
                local = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "local")], "L").await;
            }

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            for path in ["Alpha/Sub", "Beta/Sub"] {
                let ids = [merged, fetched].map(|revision| node_id_at(&instance, revision, path));
                let [node, in_fetched] = futures::future::join_all(ids)
                    .await
                    .try_into()
                    .expect("two node IDs");
                let node = node.expect("The merge holds it");
                assert_eq!(node as usize / BLOCK_NODE_COUNT, 1, "{path}: {case}");
                assert_ne!(
                    node,
                    in_fetched.expect("The fetched revision holds it"),
                    "{path}: {case}"
                );
                assert_eq!(
                    history(&instance, merged, path).await,
                    history(&instance, fetched, path).await,
                    "{path}: {case}"
                );
            }
        })
        .await;
    }
}

/// A directory the fetched line deleted and a revert brought back has another node ID there, as its
/// file has, where the slots they left can record what the local tree records. Both have the history
/// the fetched revision has of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_directory_a_revert_brought_back() {
    run("history_brought_back", &TREE, |instance| async move {
        create_branch(&instance, "first-user").await;
        let deleted = commit_edits(&instance, &[Edit::Delete("Other")], "Delete").await;
        let others = [Edit::Delete("Dir/b.txt"), Edit::Delete("Dir/d.txt")];
        commit_edits(&instance, &others, "Delete").await;
        revert(&instance, deleted).await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let local = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "local")], "Edit").await;

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        for path in ["Other", "Other/e.txt"] {
            assert_ne!(
                node_id_at(&instance, merged, path)
                    .await
                    .expect("The merge holds it"),
                node_id_at(&instance, fetched, path)
                    .await
                    .expect("The fetched revision holds it"),
                "{path}"
            );
            assert_eq!(
                history(&instance, merged, path).await,
                history(&instance, fetched, path).await,
                "{path}"
            );
        }
    })
    .await;
}

/// A directory the local line deleted, and a change staged beside the merge adds back under the node
/// ID it had, has the history the fetched revision has of it, though the two trees stored the same
/// history for the whole block. The tree's last block is full, so that the add takes the slot the
/// delete left.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_directory_added_back_beside_the_merge() {
    const EMPTY: &str = "Empty";
    run("history_added_back", &TREE, |instance| async move {
        let empty = instance.path.join(EMPTY);
        std::fs::create_dir(&empty).expect("Failed to create the directory");
        stage_and_commit(&instance, &instance.path, "Empty").await;
        let added = current(&instance).await;
        let held = paths_and_nodes(&instance, added, |_| true).await.len() + 1;
        for index in 0..BLOCK_NODE_COUNT - held - 1 {
            write(&instance, &format!("Many/{index}.txt"), "many");
        }
        stage_and_commit(&instance, &instance.path, "Many").await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Edit").await;
        create_branch(&instance, "first-user").await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let local = commit_edits(&instance, &[Edit::Delete(EMPTY)], "Delete").await;

        start_diverged_sync(&instance, local, fetched).await;
        std::fs::create_dir(&empty).expect("Failed to create the directory");
        stage(&instance, &empty).await;
        let merged = commit(&instance, "Merge").await.expect("The merge commits");
        assert_eq!(
            node_id_at(&instance, merged, EMPTY)
                .await
                .expect("The merge holds it"),
            node_id_at(&instance, fetched, EMPTY)
                .await
                .expect("The fetched revision holds it")
        );
        let expected = history(&instance, fetched, EMPTY).await;
        assert_eq!(expected.len(), 1);
        assert_eq!(history(&instance, merged, EMPTY).await, expected);
    })
    .await;
}

/// A sync merges a line that added a file and deleted it again: the slot it used there is one the
/// merged tree never used.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_merges_a_line_that_added_a_file_and_deleted_it() {
    run("history_added_deleted", &TREE, |instance| async move {
        create_branch(&instance, "first-user").await;
        commit_edits(&instance, &[Edit::Write("Dir/added.txt", "added")], "Add").await;
        commit_edits(&instance, &[Edit::Delete("Dir/added.txt")], "Delete").await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let local = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "local")], "Edit").await;

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        for path in ["Top.txt", "Dir/b.txt"] {
            assert_eq!(
                history(&instance, merged, path).await,
                history(&instance, fetched, path).await,
                "{path}"
            );
        }
    })
    .await;
}

/// A line that merged a branch which edited a file and undid the edit records the branch's latest
/// revision as the file's last change on its second line, and leaves the first as it was. The merge
/// of a sync records that second line, whichever of the two lines merged the branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_second_line_either_side_recorded() {
    const A: &str = "Dir/a.txt";
    for on_fetched in [true, false] {
        run("history_second_line", &TREE, move |instance| async move {
            create_branch(&instance, "feature").await;
            commit_undone(&instance, A).await;
            let feature = current(&instance).await;
            switch_to(&instance, MAIN).await;
            create_branch(&instance, "first-user").await;
            if on_fetched {
                merge_feature(&instance).await;
            }
            let fetched =
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
            switch_to(&instance, MAIN).await;
            if !on_fetched {
                merge_feature(&instance).await;
            }
            let local = commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            assert_eq!(
                parent_history(&instance, merged, A, 1).await.0,
                feature,
                "merged on the fetched line {on_fetched}"
            );
            assert_eq!(
                history(&instance, merged, A).await,
                history(&instance, fetched, A).await,
                "merged on the fetched line {on_fetched}"
            );
        })
        .await;
    }
}

/// A file only the fetched line has, whose last change on a second line it recorded, as a merge of a
/// branch that edited the file and undid the edit leaves one, has both lines in the merge of a sync:
/// the local line has nothing to record in the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_both_lines_of_the_history_of_a_file_it_adds() {
    const ADDED: &str = "Dir/added.txt";
    for local_adds in [false, true] {
        run("history_added_lines", &TREE, move |instance| async move {
            create_branch(&instance, "first-user").await;
            commit_edits(&instance, &[Edit::Write(ADDED, ADDED)], "Add").await;
            create_branch(&instance, "feature").await;
            commit_undone(&instance, ADDED).await;
            switch_to(&instance, "first-user").await;
            merge_feature(&instance).await;
            let fetched =
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
            switch_to(&instance, MAIN).await;
            let edit = if local_adds {
                Edit::Write("Dir/local.txt", "local")
            } else {
                Edit::Write("Dir/a.txt", "local")
            };
            let local = commit_edits(&instance, &[edit], "Local").await;

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            assert_eq!(
                node_id_at(&instance, merged, ADDED).await.expect("held")
                    != node_id_at(&instance, fetched, ADDED).await.expect("held"),
                local_adds
            );
            for line in [0, 1] {
                let expected = parent_history(&instance, fetched, ADDED, line).await;
                assert!(!expected.0.is_zero(), "line {line}");
                assert_eq!(
                    parent_history(&instance, merged, ADDED, line).await,
                    expected,
                    "line {line}, the local user adds a file {local_adds}"
                );
            }
        })
        .await;
    }
}

/// Edits the file at `path` on the current branch and undoes the edit, in two revisions.
async fn commit_undone(instance: &Instance, path: &'static str) {
    commit_edits(instance, &[Edit::Write(path, "undone")], "Edit").await;
    commit_edits(instance, &[Edit::Write(path, path)], "Undo").await;
}

/// A file a sync leaves as the fetched revision holds it has the history that revision has, where
/// the fetched line, the local line or both edited it and undid the edit, on the local line in its
/// latest revision or before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_file_whose_edits_were_undone() {
    const A: &str = "Dir/a.txt";
    for (on_fetched, on_local, before_latest) in [
        (true, false, true),
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, true, true),
    ] {
        run("history_undone", &TREE, move |instance| async move {
            create_branch(&instance, "first-user").await;
            if on_fetched {
                commit_undone(&instance, A).await;
            }
            let fetched =
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
            switch_to(&instance, MAIN).await;
            if on_local {
                commit_undone(&instance, A).await;
            }
            if before_latest {
                commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;
            }
            let local = current(&instance).await;

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            assert_eq!(
                history(&instance, merged, A).await,
                history(&instance, fetched, A).await,
                "undone on the fetched line {on_fetched}, on the local line {on_local}, before its \
                 latest revision {before_latest}"
            );
            assert_produced(&instance, merged, A).await;
        })
        .await;
    }
}

/// A file a change staged beside the merge took back to what the fetched revision holds has the
/// history that revision has, though the local latest left it alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_fetched_history_of_a_file_staged_back_beside_the_merge() {
    const A: &str = "Dir/a.txt";
    run("history_staged_back", &TREE, |instance| async move {
        commit_on_feature(&instance, &[Edit::Write(A, "edited")]).await;
        create_branch(&instance, "first-user").await;
        merge_feature(&instance).await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        merge_feature(&instance).await;
        commit_edits(&instance, &[Edit::Write(A, "local")], "Edit").await;
        let local = commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;

        start_diverged_sync(&instance, local, fetched).await;
        let merged = commit_edits(&instance, &[Edit::Write(A, "edited")], "Merge").await;
        assert_eq!(
            revision_state(&instance, merged).await.parents(),
            [fetched, local]
        );
        assert_eq!(
            history(&instance, merged, A).await,
            history(&instance, fetched, A).await
        );
        assert_produced(&instance, merged, A).await;
    })
    .await;
}

/// A file both users merged and the first user then deleted, or put a directory in place of, leaves
/// the merged tree. The slot it leaves takes no history for the local latest's change of the file,
/// such as that of the directory at the file's path.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_gives_no_history_to_the_slot_of_a_file_the_fetched_line_removed() {
    const A: &str = "Dir/a.txt";
    for replaced in [false, true] {
        run("history_removed_after", &TREE, move |instance| async move {
            commit_on_feature(&instance, &[Edit::Write(A, "edited")]).await;
            create_branch(&instance, "first-user").await;
            merge_feature(&instance).await;
            commit_edits(&instance, &[Edit::Delete(A)], "Delete").await;
            let edit = if replaced {
                Edit::Write("Dir/a.txt/inner.txt", "inner")
            } else {
                Edit::Write("Top.txt", "other")
            };
            let fetched = commit_edits(&instance, &[edit], "Other").await;
            switch_to(&instance, MAIN).await;
            let local = merge_feature(&instance).await;

            let merged = commit_diverged_sync(&instance, local, fetched).await;
            assert_eq!(
                history(&instance, merged, A).await,
                history(&instance, fetched, A).await,
                "replaced {replaced}"
            );
            let slot = node_id_at(&instance, local, A)
                .await
                .expect("The local latest holds the file");
            let slot_history = async |revision| {
                let state = revision_state(&instance, revision).await;
                let freed = state
                    .node(instance.repository.clone(), slot)
                    .await
                    .expect("Failed to read the slot")
                    .is_discarded();
                (freed, node_history(&instance, &state, slot, 0).await)
            };
            assert_eq!(
                slot_history(merged).await,
                (true, slot_history(local).await.1),
                "replaced {replaced}"
            );
        })
        .await;
    }
}

/// A file only the local line changed is a change of the merge, which its history lists first, over
/// the local line's edit before the local latest.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_keeps_the_local_history_of_a_file_only_the_local_line_changed() {
    const A: &str = "Dir/a.txt";
    run("history_local_edits", &TREE, |instance| async move {
        let first = current(&instance).await;
        create_branch(&instance, "first-user").await;
        let fetched = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        switch_to(&instance, MAIN).await;
        let edited = commit_edits(&instance, &[Edit::Write(A, "one")], "One").await;
        let local = commit_edits(&instance, &[Edit::Write(A, "two")], "Two").await;

        let merged = commit_diverged_sync(&instance, local, fetched).await;
        assert_eq!(
            history(&instance, merged, A).await,
            [
                (merged, LoreFileAction::Keep, A.to_string()),
                (edited, LoreFileAction::Keep, A.to_string()),
                (first, LoreFileAction::Add, A.to_string()),
            ]
        );
        assert_eq!(produced_at(&instance, merged, A).await.revision, local);
    })
    .await;
}

/// Stages a cherry-pick of `revision` onto the current one, without committing it.
async fn stage_cherry_pick(instance: &Instance, revision: Hash) {
    cherry_pick_boxed(
        instance.repository.clone(),
        &instance.write_token,
        revision,
        CherryPickOptions {
            message: "Cherry-pick".to_string(),
            no_commit: true,
            inherit_metadata: MetadataInherit::default(),
        },
    )
    .await
    .expect("Failed to cherry-pick");
}

/// Stages a revert of `reverted` on the current revision, without committing it.
async fn stage_revert(instance: &Instance, reverted: Hash) {
    revert_boxed(
        instance.repository.clone(),
        &instance.write_token,
        reverted,
        RevertOptions {
            message: "Revert".to_string(),
            no_commit: true,
        },
    )
    .await
    .expect("Failed to revert");
}

/// Stages the working tree and commits what is staged by force onto `latest`, a later revision of
/// the current branch than the one it is staged on, answering the revision.
async fn commit_staged_onto(instance: &Instance, latest: Hash) -> Hash {
    stage(instance, &instance.path).await;
    lore_revision::instance::store_current_anchor(&instance.repository, latest)
        .await
        .expect("Failed to move the current revision");
    let committed = with_flags(|flags| flags.force = 1, commit(instance, "Stale"))
        .await
        .expect("The forced commit succeeds");
    assert_eq!(
        revision_state(instance, committed).await.parents(),
        [latest, Hash::default()]
    );
    committed
}

/// Changes staged on one revision and committed by force onto a later one record the later
/// revision's history of each file: of one staged as that revision holds it, of one staged with
/// another content, of one the tree takes back to what the earlier revision held, of one only the
/// earlier revision changed, and of one edited between the two and undone. The commit is listed
/// first where it changed the file.
#[tokio::test(flavor = "multi_thread")]
async fn staged_changes_moved_onto_another_revision_take_its_history() {
    run("history_moved_stage", &TREE, |instance| async move {
        let staged_on =
            commit_edits(&instance, &[Edit::Write("Dir/d.txt", "earlier")], "Earlier").await;
        commit_edits(
            &instance,
            &[
                Edit::Write("Dir/a.txt", "alike"),
                Edit::Write("Dir/b.txt", "later"),
                Edit::Write("Dir/Sub/c.txt", "later"),
            ],
            "Later",
        )
        .await;
        commit_undone(&instance, "Other/e.txt").await;
        let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        sync_to(&instance, staged_on).await.expect("Failed to sync");
        write(&instance, "Dir/a.txt", "alike");
        write(&instance, "Dir/b.txt", "staged");
        let committed = commit_staged_onto(&instance, latest).await;
        for (path, changed) in [
            ("Dir/a.txt", false),
            ("Dir/b.txt", true),
            ("Dir/Sub/c.txt", true),
            ("Dir/d.txt", false),
            ("Other/e.txt", false),
        ] {
            let mut expected = Vec::new();
            if changed {
                expected.push((committed, LoreFileAction::Keep, path.to_string()));
            }
            expected.extend(history(&instance, latest, path).await);
            assert_eq!(
                history(&instance, committed, path).await,
                expected,
                "{path}"
            );
            assert_produced(&instance, committed, path).await;
        }
    })
    .await;
}

/// Staged changes committed by force onto a later revision take its history of a file whole: both
/// lines of a merge of divergent history, and no second line where a later edit left none, though
/// the revision they were staged on recorded one.
#[tokio::test(flavor = "multi_thread")]
async fn staged_changes_moved_onto_another_revision_take_both_lines_of_its_history() {
    const A: &str = "Dir/a.txt";
    for onto_merge in [true, false] {
        run("history_moved_lines", &TREE, move |instance| async move {
            create_branch(&instance, "feature").await;
            commit_undone(&instance, A).await;
            switch_to(&instance, MAIN).await;
            merge_feature(&instance).await;
            let staged_on =
                commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;
            assert!(!parent_history(&instance, staged_on, A, 1).await.0.is_zero());
            let latest = if onto_merge {
                switch_to(&instance, "feature").await;
                commit_edits(&instance, &[Edit::Write(A, "edited")], "Edit").await;
                commit_edits(&instance, &[Edit::Write(A, "later")], "Edit").await;
                commit_edits(&instance, &[Edit::Write(A, "edited")], "Edit").await;
                switch_to(&instance, MAIN).await;
                create_branch(&instance, "first-user").await;
                merge_feature(&instance).await;
                let fetched =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
                switch_to(&instance, MAIN).await;
                let local = merge_feature(&instance).await;
                commit_diverged_sync(&instance, local, fetched).await
            } else {
                commit_edits(&instance, &[Edit::Write(A, "edited")], "Edit").await;
                commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await
            };
            sync_to(&instance, staged_on).await.expect("Failed to sync");
            write(&instance, A, "edited");

            let committed = commit_staged_onto(&instance, latest).await;
            assert_eq!(
                parent_history(&instance, latest, A, 1).await.0.is_zero(),
                !onto_merge
            );
            for line in [0, 1] {
                assert_eq!(
                    parent_history(&instance, committed, A, line).await,
                    parent_history(&instance, latest, A, line).await,
                    "line {line}, onto a merge {onto_merge}"
                );
            }
        })
        .await;
    }
}

/// A cherry-pick and a merge staged on a revision that recorded a second line for a file, and
/// committed by force onto a later one that records none, make a revision with one parent, whose
/// history of the file they changed is the later revision's, with no second line.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_or_cherry_pick_moved_onto_another_revision_takes_its_history_whole() {
    const A: &str = "Dir/a.txt";
    for cherry_picked in [true, false] {
        run("history_moved_merge", &TREE, move |instance| async move {
            create_branch(&instance, "feature").await;
            commit_undone(&instance, A).await;
            switch_to(&instance, MAIN).await;
            merge_feature(&instance).await;
            let staged_on =
                commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;
            assert!(!parent_history(&instance, staged_on, A, 1).await.0.is_zero());
            switch_to(&instance, "feature").await;
            let picked = commit_edits(&instance, &[Edit::Write(A, "picked")], "Edit").await;
            switch_to(&instance, MAIN).await;
            commit_edits(&instance, &[Edit::Write(A, "later")], "Edit").await;
            let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
            sync_to(&instance, staged_on).await.expect("Failed to sync");
            if cherry_picked {
                stage_cherry_pick(&instance, picked).await;
            } else {
                start_merge(&instance, "feature", true)
                    .await
                    .expect("Failed to merge");
            }

            let committed = commit_staged_onto(&instance, latest).await;
            for line in [0, 1] {
                assert_eq!(
                    parent_history(&instance, committed, A, line).await,
                    parent_history(&instance, latest, A, line).await,
                    "line {line}, cherry-picked {cherry_picked}"
                );
            }
        })
        .await;
    }
}

/// A file the tree of changes staged on an earlier revision holds, where the later revision they're
/// committed onto replaced it with another file, keeps its own history, and not that of the other
/// file.
#[tokio::test(flavor = "multi_thread")]
async fn staged_changes_moved_onto_another_revision_keep_the_history_of_a_file_it_replaced() {
    const A: &str = "Dir/a.txt";
    run("history_moved_replaced", &TREE, |instance| async move {
        let edited = commit_edits(&instance, &[Edit::Write(A, "kept")], "Edit").await;
        let staged_on = commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Other").await;
        commit_edits(&instance, &[Edit::Delete(A)], "Delete").await;
        commit_edits(&instance, &[Edit::Write(A, "another file")], "Add").await;
        let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        sync_to(&instance, staged_on).await.expect("Failed to sync");
        write(&instance, "Dir/b.txt", "staged");

        let committed = commit_staged_onto(&instance, latest).await;
        let mut expected = vec![(committed, LoreFileAction::Keep, A.to_string())];
        expected.extend(history(&instance, staged_on, A).await);
        assert_eq!(history(&instance, committed, A).await, expected);
        assert_eq!(produced_at(&instance, committed, A).await.revision, edited);
    })
    .await;
}

/// A revert staged on a revision that deleted a file, which gives the file back the node ID it had,
/// and committed by force onto a revision that still holds the file, takes that revision's history
/// of it, though the two trees record the same history in every other node of the file's block. The
/// tree's last block is full, so that the add takes the slot the delete left.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_that_adds_a_file_back_under_its_node_id_takes_the_history_of_the_parent() {
    const A: &str = "Dir/a.txt";
    const LAST: &str = "last.txt";
    run("history_moved_revert", &TREE, |instance| async move {
        let edited = commit_edits(&instance, &[Edit::Write(A, "edited")], "Edit").await;
        let held = paths_and_nodes(&instance, edited, |_| true).await.len() + 1;
        for index in 0..2 * BLOCK_NODE_COUNT - held - 2 {
            write(&instance, &format!("Many/{index}.txt"), "many");
        }
        stage_and_commit(&instance, &instance.path, "Many").await;
        commit_edits(&instance, &[Edit::Write(LAST, "last")], "Last").await;
        let latest = commit_edits(&instance, &[Edit::Write(LAST, "edited")], "Edit").await;
        let deleted = commit_edits(&instance, &[Edit::Delete(A)], "Delete").await;
        assert_eq!(
            node_id_at(&instance, latest, LAST).await.expect("held") as usize,
            2 * BLOCK_NODE_COUNT - 1,
            "the last block is full"
        );
        stage_revert(&instance, deleted).await;

        let committed = commit_staged_onto(&instance, latest).await;
        assert_eq!(
            node_id_at(&instance, committed, A)
                .await
                .expect("The commit holds it"),
            node_id_at(&instance, latest, A)
                .await
                .expect("The parent holds it")
        );
        assert_eq!(
            history(&instance, committed, A).await,
            history(&instance, latest, A).await
        );
    })
    .await;
}

/// Staged changes committed by force onto a later revision that holds a file the earlier one added
/// under another node ID, as a revert brought it back, and at another path where it then moved it,
/// take the later revision's history of it, and the commit passes over the slot of a file the later
/// revision added. The commit is listed first where it moves the file back.
#[tokio::test(flavor = "multi_thread")]
async fn staged_changes_moved_onto_a_revision_that_renumbered_a_file_take_its_history() {
    const ADDED: &str = "Dir/added.txt";
    const MOVED: &str = "Dir/moved.txt";
    for moved in [false, true] {
        run(
            "history_moved_renumbered",
            &TREE,
            move |instance| async move {
                let staged_on =
                    commit_edits(&instance, &[Edit::Write(ADDED, "added")], "Add").await;
                let deleted = commit_edits(&instance, &[Edit::Delete(ADDED)], "Delete").await;
                commit_edits(&instance, &[Edit::Write("Dir/later.txt", "later")], "Add").await;
                revert(&instance, deleted).await;
                let held_at = if moved {
                    commit_edits(&instance, &[Edit::Move(ADDED, MOVED)], "Move").await;
                    MOVED
                } else {
                    ADDED
                };
                let latest =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
                assert_ne!(
                    node_id_at(&instance, staged_on, ADDED)
                        .await
                        .expect("The earlier revision holds it"),
                    node_id_at(&instance, latest, held_at)
                        .await
                        .expect("The later revision holds it"),
                );
                sync_to(&instance, staged_on).await.expect("Failed to sync");
                write(&instance, "Dir/a.txt", "staged");

                let committed = commit_staged_onto(&instance, latest).await;
                let mut expected = Vec::new();
                if moved {
                    expected.push((committed, LoreFileAction::Move, ADDED.to_string()));
                }
                expected.extend(history(&instance, latest, held_at).await);
                assert_eq!(
                    history(&instance, committed, ADDED).await,
                    expected,
                    "moved {moved}"
                );
            },
        )
        .await;
    }
}

/// A directory the tree of changes staged on an earlier revision holds, where the later revision
/// they're committed onto put a file in its place, keeps its own history, and not that of the file.
#[tokio::test(flavor = "multi_thread")]
async fn staged_changes_moved_onto_another_revision_keep_the_history_of_a_directory_it_replaced() {
    run("history_moved_directory", &TREE, |instance| async move {
        let staged_on = commit_edits(&instance, &[Edit::Write("Other/e.txt", "e")], "Edit").await;
        commit_edits(&instance, &[Edit::Delete("Other")], "Delete").await;
        commit_edits(&instance, &[Edit::Write("Other", "a file")], "Add").await;
        let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        sync_to(&instance, staged_on).await.expect("Failed to sync");
        write(&instance, "Dir/a.txt", "staged");

        let committed = commit_staged_onto(&instance, latest).await;
        let node = node_id_at(&instance, staged_on, "Other")
            .await
            .expect("The earlier revision holds the directory");
        assert_eq!(
            node_id_at(&instance, committed, "Other")
                .await
                .expect("The commit holds the directory"),
            node
        );
        assert_eq!(
            parent_history(&instance, committed, "Other", 0).await,
            parent_history(&instance, staged_on, "Other", 0).await
        );
    })
    .await;
}
