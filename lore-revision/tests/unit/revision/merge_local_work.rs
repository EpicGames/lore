// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `lore branch merge` and `lore revision cherry-pick` against local work in the working tree.

use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::repository::load_filter;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::run;
use super::instance::switch_to;
use super::instance::try_cherry_pick;
use super::instance::try_merge_branch;
use super::instance::working_tree;
use super::instance::write;

/// The files every fixture starts from, committed before an ignore rule names any of them.
const TREE: [&str; 3] = ["Dir/debug.log", "Dir/keep.txt", "Top.txt"];

/// A merge deleting a directory is refused where a committed file in it holds a local edit,
/// whether an ignore rule names the file, names its directory or names neither: the rules govern
/// only what the tree does not track, and the edit is the only copy of what it holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_merged_directory_delete_is_refused_over_an_edited_tracked_file() {
    for (rules, edited) in [
        ("*.log\n", "Dir/keep.txt"),
        ("*.log\n", "Dir/debug.log"),
        ("Dir/\n", "Dir/keep.txt"),
    ] {
        run(
            "a_merged_directory_delete_is_refused_over_an_edited_tracked_file",
            &TREE,
            move |mut instance| async move {
                commit_edits(&instance, &[Edit::Write(".loreignore", rules)], "Ignore").await;
                let filter = load_filter(&instance.path).expect("Failed to load the filter");
                instance.repository = Arc::new(instance.repository.to_filter_context(filter));
                create_branch(&instance, "feature").await;
                commit_edits(&instance, &[Edit::Delete("Dir")], "Delete").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
                write(&instance, edited, "edited locally");

                let refused = try_merge_branch(&instance, "feature")
                    .await
                    .expect_err("A merge does not delete local work");

                assert!(
                    refused.is_local_modifications(),
                    "{edited} under {rules:?}: the refusal names the local modification: {refused}"
                );
                assert_eq!(
                    working_tree(&instance.path).get(edited),
                    Some(&b"edited locally".to_vec()),
                    "{edited} under {rules:?}: the edit stays in place"
                );
            },
        )
        .await;
    }
}

/// Commits on a branch `feature` a rewrite of `Top.txt`, a new `Dir/new.txt` and a delete of
/// `Dir/debug.log`, and switches back to the main branch, answering the revision.
async fn feature_revision(instance: &Instance) -> Hash {
    create_branch(instance, "feature").await;
    let picked = commit_edits(
        instance,
        &[
            Edit::Write("Top.txt", "picked"),
            Edit::Write("Dir/new.txt", "new"),
            Edit::Delete("Dir/debug.log"),
        ],
        "Feature",
    )
    .await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    picked
}

/// A cherry-pick of a revision rewriting or deleting a file that holds a local edit is refused
/// with `LocalModifications` before writing anything, as a merge is: the edit stays, and no other
/// change of the picked revision is applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_is_refused_over_an_edited_file_it_changes() {
    for (edited, other) in [("Top.txt", "Dir/debug.log"), ("Dir/debug.log", "Top.txt")] {
        run(
            "a_cherry_pick_is_refused_over_an_edited_file_it_changes",
            &TREE,
            move |instance| async move {
                let picked = feature_revision(&instance).await;
                write(&instance, edited, "edited locally");

                let refused = try_cherry_pick(&instance, picked, "Pick")
                    .await
                    .expect_err("A cherry-pick does not write over local work");

                assert!(refused.is_local_modifications(), "{edited}: {refused}");
                let tree = working_tree(&instance.path);
                assert_eq!(
                    tree.get(edited),
                    Some(&b"edited locally".to_vec()),
                    "{edited}: the edit stays in place"
                );
                assert_eq!(
                    tree.get(other),
                    Some(&other.as_bytes().to_vec()),
                    "{edited}: the pick changed {other}"
                );
                assert_eq!(
                    tree.get("Dir/new.txt"),
                    None,
                    "{edited}: the pick added Dir/new.txt"
                );
            },
        )
        .await;
    }
}

/// A cherry-pick keeps a local edit of a file the picked revision does not change.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_keeps_an_edit_of_a_file_it_does_not_change() {
    run(
        "a_cherry_pick_keeps_an_edit_of_a_file_it_does_not_change",
        &TREE,
        |instance| async move {
            let picked = feature_revision(&instance).await;
            write(&instance, "Dir/keep.txt", "edited locally");

            try_cherry_pick(&instance, picked, "Pick")
                .await
                .expect("The cherry-pick applies");

            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Top.txt"), Some(&b"picked".to_vec()));
            assert_eq!(tree.get("Dir/new.txt"), Some(&b"new".to_vec()));
            assert_eq!(tree.get("Dir/debug.log"), None);
            assert_eq!(
                tree.get("Dir/keep.txt"),
                Some(&b"edited locally".to_vec()),
                "the edit stays in place"
            );
        },
    )
    .await;
}
