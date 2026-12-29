// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `lore branch merge` of a move on one branch against changes to the moved node on the other,
//! as the working tree and the merge revision hold it, and the resolves of its conflicts, to
//! either side or as the working tree holds them, of a merge, a cherry-pick and a revert;
//! `lore revision cherry-pick` and `lore revision revert` of a move below a directory renamed
//! only in case, and of a directory's move or rename only in case whose edit of a file in it
//! conflicts, and of a directory both branches add or move alike, as the revision committed
//! records it; `lore branch merge into` and `lore revision restore` of a move that edits the moved
//! file; `lore revision restore` of a deleted directory; and the directory above a file the current
//! branch deleted and the merged branch edited, resolved as theirs.

use std::collections::BTreeMap;
use std::sync::Arc;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::BoxFuture;
use lore_revision::branch;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommitOptions;
use lore_revision::event::LoreEvent;
use lore_revision::filter::FilterMode;
use lore_revision::fs::filesystem_provider::test_util::PathCall;
use lore_revision::interface::LoreFileAction;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::metadata::MetadataInherit;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::revision::cherry_pick::CherryPickOptions;
use lore_revision::revision::cherry_pick::cherry_pick_boxed;
use lore_revision::revision::revert::RevertOptions;
use lore_revision::revision::revert::revert_boxed;
use lore_revision::revision::sync;
use lore_revision::runtime::Cancellation;
use lore_revision::state::State;
use lore_revision::state::diff_collect;

use super::instance::CHERRY_PICK_RESOLUTIONS;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::MERGE_RESOLUTIONS;
use super::instance::RENAMES_BELOW;
use super::instance::RESOLUTION_NAMES;
use super::instance::REVERT_RESOLUTIONS;
use super::instance::Resolution;
use super::instance::branch_merge_unresolve;
use super::instance::cherry_pick;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::committed_content;
use super::instance::create_branch;
use super::instance::current;
use super::instance::exclude;
use super::instance::merge_branch;
use super::instance::named_all;
use super::instance::names_along;
use super::instance::node_at;
use super::instance::node_id_at;
use super::instance::node_in;
use super::instance::paths_and_nodes;
use super::instance::remove;
use super::instance::remove_directory;
use super::instance::renamed;
use super::instance::renamed_all;
use super::instance::revert;
use super::instance::revision_state;
use super::instance::run;
use super::instance::set_view;
use super::instance::settle_all;
use super::instance::stage;
use super::instance::stage_move;
use super::instance::staged_revision;
use super::instance::switch_to;
use super::instance::working_tree;
use super::instance::write;
use super::merge_deletions::delta_entries;
use super::merge_deletions::merge_diverged;
use super::merge_deletions::resolve_events;
use crate::fs::filesystem_provider::TestFilesystemProvider;
use crate::fs::filesystem_provider::recorded_calls;
use crate::helper::cancellable_test_execution_with;
use crate::helper::context_over;
use crate::helper::recorded;
use crate::helper::test_filter;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 4] = ["Dir/a.txt", "Dir/b.txt", "Dir/Sub/c.txt", "Top.txt"];

/// A move the tests make on one branch: the node it moves and where to, and a file at or below the
/// node with the path the move gives it.
#[derive(Debug)]
struct Moved {
    from: &'static str,
    to: &'static str,
    file: &'static str,
    file_moved: &'static str,
}

/// A file and a directory, each moved to another name and to a name differing only in case.
const MOVES: [Moved; 4] = [
    Moved {
        from: "Dir/a.txt",
        to: "Dir/z.txt",
        file: "Dir/a.txt",
        file_moved: "Dir/z.txt",
    },
    Moved {
        from: "Dir/a.txt",
        to: "Dir/A.txt",
        file: "Dir/a.txt",
        file_moved: "Dir/A.txt",
    },
    Moved {
        from: "Dir/Sub",
        to: "Dir/Zub",
        file: "Dir/Sub/c.txt",
        file_moved: "Dir/Zub/c.txt",
    },
    Moved {
        from: "Dir/Sub",
        to: "Dir/sub",
        file: "Dir/Sub/c.txt",
        file_moved: "Dir/sub/c.txt",
    },
];

/// The edits of the branch making `moved`, and an edit of the moved file to `content` where one
/// is given.
fn moving(moved: &Moved, content: Option<&'static str>) -> Vec<Edit> {
    let mut edits = vec![Edit::Move(moved.from, moved.to)];
    edits.extend(content.map(|content| Edit::Write(moved.file_moved, content)));
    edits
}

/// The paths the staged revision marks as in conflict, a deletion's included, and of the files it
/// holds, both outside the directories it stages deleted.
async fn staged(instance: &Instance) -> (Vec<String>, Vec<String>) {
    held(instance, staged_revision(instance).await).await
}

/// The paths `revision` marks as in conflict, a deletion's included, and of the files it holds,
/// both outside the directories it stages deleted.
async fn held(instance: &Instance, revision: Hash) -> (Vec<String>, Vec<String>) {
    held_among(&nodes(instance, revision).await)
}

/// The paths of `nodes`, each a node with its path, that are marked as in conflict, a deletion's
/// included, and the paths of the files among them.
pub(super) fn held_among(nodes: &[(String, Node)]) -> (Vec<String>, Vec<String>) {
    let (mut conflicts, mut files) = (Vec::new(), Vec::new());
    for (path, node) in nodes {
        if node.is_staged_merge_conflict() {
            conflicts.push(path.clone());
        }
        if !node.is_staged_delete() && !node.is_directory() {
            files.push(path.clone());
        }
    }
    conflicts.sort();
    files.sort();
    (conflicts, files)
}

/// Each node `revision` holds, with its path, none below a directory it stages for deletion.
pub(super) async fn nodes(instance: &Instance, revision: Hash) -> Vec<(String, Node)> {
    paths_and_nodes(instance, revision, |node| !node.is_staged_delete()).await
}

/// Commits `feature` on a branch of that name and `main` on the main branch, both made on the
/// first revision, leaving the main branch current. Answers both revisions.
async fn commit_branches(instance: &Instance, feature: &[Edit], main: &[Edit]) -> (Hash, Hash) {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, feature, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    (feature, commit_edits(instance, main, "Main").await)
}

/// Commits `feature` and `main` as [`commit_branches`] does, and merges the feature branch into
/// main. Answers whether the merge committed, and the working tree it left.
async fn merge(
    instance: &Instance,
    feature: &[Edit],
    main: &[Edit],
) -> (bool, BTreeMap<String, Vec<u8>>) {
    commit_branches(instance, feature, main).await;
    let committed = merge_branch(instance, "feature").await;
    (committed, working_tree(&instance.path))
}

/// The working tree [`TREE`] with `moved` made and the moved file holding `content`.
fn merged_tree(moved: &Moved, content: &str) -> BTreeMap<String, Vec<u8>> {
    let mut tree: BTreeMap<String, Vec<u8>> = TREE
        .iter()
        .map(|path| (path.to_string(), path.as_bytes().to_vec()))
        .collect();
    tree = renamed(&tree, moved.from, moved.to);
    tree.insert(moved.file_moved.to_string(), content.as_bytes().to_vec());
    tree
}

/// A branch moving a file or a directory merges with one editing the moved file, whichever of
/// the two is merged into the other: the working tree and the merge revision hold the file where
/// the move put it, with the content the edit gave it, and nothing at the path it left.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_against_a_move_merges_both() {
    for moved in &MOVES {
        for move_on_feature in [true, false] {
            run(
                "an_edit_against_a_move_merges_both",
                &TREE,
                move |instance| async move {
                    let edit = vec![Edit::Write(moved.file, "edited")];
                    let (feature, main) = if move_on_feature {
                        (moving(moved, None), edit)
                    } else {
                        (edit, moving(moved, None))
                    };
                    let (committed, tree) = merge(&instance, &feature, &main).await;
                    let context = format!("{feature:?} into {main:?}");
                    assert!(committed, "{context}: the merge did not commit");
                    assert_eq!(tree, merged_tree(moved, "edited"), "{context}");
                    let names =
                        names_along(&instance, current(&instance).await, moved.file_moved).await;
                    assert_eq!(names.join("/"), moved.file_moved, "{context}");
                },
            )
            .await;
        }
    }
}

/// A branch renaming a directory only in case and editing a file merges with one moving that file,
/// within the directory, out of it or into it, whichever of the two is merged into the other: the
/// working tree and the merge revision hold the file where the move put it, below the directory's
/// new spelling where it stays below the directory, with the content the edit gave it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_against_a_move_across_a_case_only_rename_merges_all() {
    const RENAME_C: [Edit; 2] = [
        Edit::Move("Dir/Sub", "Dir/sub"),
        Edit::Write("Dir/sub/c.txt", "edited"),
    ];
    const RENAME_TOP: [Edit; 2] = [
        Edit::Move("Dir/Sub", "Dir/sub"),
        Edit::Write("Top.txt", "edited"),
    ];
    const MOVE_C: [Edit; 1] = [Edit::Move("Dir/Sub/c.txt", "Dir/Sub/d.txt")];
    const MOVE_C_OUT: [Edit; 1] = [Edit::Move("Dir/Sub/c.txt", "Dir/d.txt")];
    const MOVE_TOP: [Edit; 1] = [Edit::Move("Top.txt", "Dir/Sub/Top.txt")];
    type Case = (
        &'static [Edit],
        &'static [Edit],
        &'static [(&'static str, &'static str)],
    );
    const CASES: [Case; 3] = [
        (
            &RENAME_C,
            &MOVE_C,
            &[
                ("Dir/a.txt", "Dir/a.txt"),
                ("Dir/b.txt", "Dir/b.txt"),
                ("Dir/sub/d.txt", "edited"),
                ("Top.txt", "Top.txt"),
            ],
        ),
        (
            &RENAME_C,
            &MOVE_C_OUT,
            &[
                ("Dir/a.txt", "Dir/a.txt"),
                ("Dir/b.txt", "Dir/b.txt"),
                ("Dir/d.txt", "edited"),
                ("Top.txt", "Top.txt"),
            ],
        ),
        (
            &RENAME_TOP,
            &MOVE_TOP,
            &[
                ("Dir/a.txt", "Dir/a.txt"),
                ("Dir/b.txt", "Dir/b.txt"),
                ("Dir/sub/Top.txt", "edited"),
                ("Dir/sub/c.txt", "Dir/Sub/c.txt"),
            ],
        ),
    ];
    for (renaming, moving, merged) in &CASES {
        for (feature, main) in [(*renaming, *moving), (*moving, *renaming)] {
            run(
                "an_edit_against_a_move_across_a_case_only_rename_merges_all",
                &TREE,
                move |instance| async move {
                    let (committed, tree) = merge(&instance, feature, main).await;
                    let context = format!("{feature:?} into {main:?}");
                    assert!(committed, "{context}: the merge did not commit");
                    let expected: BTreeMap<String, Vec<u8>> = merged
                        .iter()
                        .map(|(path, content)| (path.to_string(), content.as_bytes().to_vec()))
                        .collect();
                    assert_eq!(tree, expected, "{context}");
                    let (edited, _) = merged
                        .iter()
                        .find(|(_, content)| *content == "edited")
                        .expect("an edited file");
                    let names = names_along(&instance, current(&instance).await, edited).await;
                    assert_eq!(names.join("/"), *edited, "{context}");
                },
            )
            .await;
        }
    }
}

/// The case-only rename of `Dir` the tests below make on one branch.
const RENAME_DIR: Edit = Edit::Move("Dir", "dir");

/// The case-only rename of `Dir/Sub` the tests below make on one branch.
const RENAME_SUB: Edit = Edit::Move("Dir/Sub", "Dir/sub");

/// `tree`, each file holding its own path, with the renames `renames` made one after another, and
/// the file at `edited`, spelled as the renames leave it, moved to `merged_at` and holding
/// `edited`.
fn renamed_and_edited(
    tree: &[&str],
    renames: &[(&str, &str)],
    edited: &str,
    merged_at: &str,
) -> BTreeMap<String, Vec<u8>> {
    let files: BTreeMap<String, Vec<u8>> = tree
        .iter()
        .map(|path| (path.to_string(), path.as_bytes().to_vec()))
        .collect();
    let mut files = renamed(&renamed_all(&files, renames), edited, merged_at);
    files.insert(merged_at.to_string(), b"edited".to_vec());
    files
}

/// Merges `feature` into `main` as [`merge`] does, and checks that the merge commits, that the
/// working tree holds `expected` with no path spelling a directory with a name of `stale`, and that
/// the merge revision spells `merged_at` as the working tree does.
async fn assert_merges_spelled(
    instance: &Instance,
    (feature, main): (&[Edit], &[Edit]),
    expected: &BTreeMap<String, Vec<u8>>,
    merged_at: &str,
    stale: &[&str],
) {
    let (committed, tree) = merge(instance, feature, main).await;
    let context = format!("{feature:?} into {main:?}");
    assert!(committed, "{context}: the merge did not commit");
    assert!(
        !tree
            .keys()
            .any(|path| path.split('/').any(|name| stale.contains(&name))),
        "{context}: {tree:?}"
    );
    assert_eq!(&tree, expected, "{context}");
    let names = names_along(instance, current(instance).await, merged_at).await;
    assert_eq!(names.join("/"), merged_at, "{context}");
}

/// A branch editing a file merges with one moving the file into `Dir/Sub` or within it, where one
/// branch renames `Dir` only in case and the other `Dir/Sub`, whichever branch renames which and
/// whichever is merged into the other: the working tree and the merge revision hold the file below
/// both new spellings, with the content the edit gave it, and no path spells either old one.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_against_a_move_across_nested_case_only_renames_merges_all() {
    type Case = ([Edit; 2], [Edit; 2], &'static str, &'static str);
    const CASES: [Case; 4] = [
        (
            [RENAME_SUB, Edit::Write("Top.txt", "edited")],
            [RENAME_DIR, Edit::Move("Top.txt", "dir/Sub/Top.txt")],
            "Top.txt",
            "dir/sub/Top.txt",
        ),
        (
            [RENAME_SUB, Edit::Write("Dir/sub/c.txt", "edited")],
            [RENAME_DIR, Edit::Move("dir/Sub/c.txt", "dir/Sub/d.txt")],
            "dir/sub/c.txt",
            "dir/sub/d.txt",
        ),
        (
            [RENAME_DIR, Edit::Write("Top.txt", "edited")],
            [RENAME_SUB, Edit::Move("Top.txt", "Dir/sub/Top.txt")],
            "Top.txt",
            "dir/sub/Top.txt",
        ),
        (
            [RENAME_DIR, Edit::Write("dir/Sub/c.txt", "edited")],
            [RENAME_SUB, Edit::Move("Dir/sub/c.txt", "Dir/sub/d.txt")],
            "dir/sub/c.txt",
            "dir/sub/d.txt",
        ),
    ];
    for (editing, moving, edited, merged_at) in &CASES {
        for branches in [(&editing[..], &moving[..]), (&moving[..], &editing[..])] {
            run(
                "an_edit_against_a_move_across_nested_case_only_renames_merges_all",
                &TREE,
                move |instance| async move {
                    let renames = [("Dir", "dir"), ("dir/Sub", "dir/sub")];
                    let expected = renamed_and_edited(&TREE, &renames, edited, merged_at);
                    let stale = ["Dir", "Sub"];
                    assert_merges_spelled(&instance, branches, &expected, merged_at, &stale).await;
                },
            )
            .await;
        }
    }
}

/// A branch renaming `Dir` only in case and editing `Dir/Sub/c.txt` merges with one renaming
/// `Dir/Sub` only in case, whichever is merged into the other: the working tree and the merge
/// revision hold the file below both new spellings, with the content the edit gave it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_below_case_only_renames_on_both_branches_merges_both() {
    const EDITING: [Edit; 2] = [RENAME_DIR, Edit::Write("dir/Sub/c.txt", "edited")];
    const RENAMING: [Edit; 1] = [RENAME_SUB];
    for branches in [(&EDITING[..], &RENAMING[..]), (&RENAMING[..], &EDITING[..])] {
        run(
            "an_edit_below_case_only_renames_on_both_branches_merges_both",
            &TREE,
            move |instance| async move {
                let renames = [("Dir", "dir"), ("dir/Sub", "dir/sub")];
                let at = "dir/sub/c.txt";
                let expected = renamed_and_edited(&TREE, &renames, at, at);
                assert_merges_spelled(&instance, branches, &expected, at, &["Dir", "Sub"]).await;
            },
        )
        .await;
    }
}

/// [`TREE`] with a directory `Deep` in `Dir/Sub`.
const DEEP_TREE: [&str; 5] = [
    "Dir/a.txt",
    "Dir/b.txt",
    "Dir/Sub/c.txt",
    "Dir/Sub/Deep/e.txt",
    "Top.txt",
];

/// Three directories, one inside the next, renamed only in case on alternating branches: one
/// branch renames `Dir` and `Dir/Sub/Deep`, the other `Dir/Sub`. Either merges into the other,
/// where one of the two edits a file in `Deep` and the other leaves it or moves it within `Deep`:
/// the working tree and the merge revision hold the file below the three new spellings, with the
/// content the edit gave it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_below_case_only_renames_alternating_over_three_levels_merges_all() {
    const RENAME_DEEP: Edit = Edit::Move("dir/Sub/Deep", "dir/Sub/deep");
    type Case = (&'static [Edit], &'static [Edit], &'static str);
    const CASES: [Case; 3] = [
        (
            &[RENAME_SUB],
            &[
                RENAME_DIR,
                RENAME_DEEP,
                Edit::Write("dir/Sub/deep/e.txt", "edited"),
            ],
            "dir/sub/deep/e.txt",
        ),
        (
            &[RENAME_SUB, Edit::Write("Dir/sub/Deep/e.txt", "edited")],
            &[RENAME_DIR, RENAME_DEEP],
            "dir/sub/deep/e.txt",
        ),
        (
            &[RENAME_SUB, Edit::Write("Dir/sub/Deep/e.txt", "edited")],
            &[
                RENAME_DIR,
                RENAME_DEEP,
                Edit::Move("dir/Sub/deep/e.txt", "dir/Sub/deep/f.txt"),
            ],
            "dir/sub/deep/f.txt",
        ),
    ];
    for (renaming_sub, renaming_dir, merged_at) in &CASES {
        for branches in [
            (*renaming_sub, *renaming_dir),
            (*renaming_dir, *renaming_sub),
        ] {
            run(
                "an_edit_below_case_only_renames_alternating_over_three_levels_merges_all",
                &DEEP_TREE,
                move |instance| async move {
                    let renames = [
                        ("Dir", "dir"),
                        ("dir/Sub", "dir/sub"),
                        ("dir/sub/Deep", "dir/sub/deep"),
                    ];
                    let expected =
                        renamed_and_edited(&DEEP_TREE, &renames, "dir/sub/deep/e.txt", merged_at);
                    let stale = ["Dir", "Sub", "Deep"];
                    assert_merges_spelled(&instance, branches, &expected, merged_at, &stale).await;
                },
            )
            .await;
        }
    }
}

/// A branch making each of [`RENAMES_BELOW`] reaches the switch back to main, which leaves the
/// working tree as main holds it, and the merge into main after an edit there, which leaves it as
/// the two branches hold it: neither leaves a path below a directory's other spelling.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_below_a_case_only_rename_reaches_the_switch_back_and_the_merge() {
    for (edits, renames) in &RENAMES_BELOW {
        run(
            "a_move_below_a_case_only_rename_reaches_the_switch_back_and_the_merge",
            &TREE,
            move |instance| async move {
                let before = working_tree(&instance.path);
                create_branch(&instance, "feature").await;
                commit_edits(&instance, edits, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                assert_eq!(working_tree(&instance.path), before, "{edits:?}: switched");
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "main")], "Main").await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{edits:?}: the merge did not commit"
                );
                let mut expected = before.clone();
                expected.insert("Dir/b.txt".to_string(), b"main".to_vec());
                assert_eq!(
                    working_tree(&instance.path),
                    renamed_all(&expected, renames),
                    "{edits:?}: merged"
                );
            },
        )
        .await;
    }
}

/// A revision making each of [`RENAMES_BELOW`], cherry-picked onto main and reverted there, carries
/// the working tree to what the revision holds and back: neither leaves a path below a directory's
/// other spelling.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_below_a_case_only_rename_reaches_a_cherry_pick_and_a_revert() {
    for (edits, renames) in &RENAMES_BELOW {
        run(
            "a_move_below_a_case_only_rename_reaches_a_cherry_pick_and_a_revert",
            &TREE,
            move |instance| async move {
                let before = working_tree(&instance.path);
                create_branch(&instance, "feature").await;
                let picked = commit_edits(&instance, edits, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                cherry_pick(&instance, picked, "Cherry-pick").await;
                assert_eq!(
                    working_tree(&instance.path),
                    renamed_all(&before, renames),
                    "{edits:?}: cherry-picked"
                );
                revert(&instance, current(&instance).await).await;
                assert_eq!(working_tree(&instance.path), before, "{edits:?}: reverted");
            },
        )
        .await;
    }
}

/// A branch renaming `Dir/Sub` only in case, alone, with an edit below it, or a branch renaming
/// `Dir/a.txt` only in case, merges into one renaming `Dir` and the same directory or file to the
/// same names: the two renames of one node are one, and the working tree and the merge revision
/// hold the files below both new spellings.
#[tokio::test(flavor = "multi_thread")]
async fn the_same_case_only_rename_below_another_rename_merges() {
    type Case = (
        &'static [Edit],
        &'static [Edit],
        &'static [(&'static str, &'static str)],
        &'static str,
        Option<&'static str>,
        &'static [&'static str],
    );
    const RENAMES: [(&str, &str); 2] = [("Dir", "dir"), ("dir/Sub", "dir/sub")];
    const CASES: [Case; 3] = [
        (
            &[RENAME_SUB],
            &[RENAME_DIR, Edit::Move("dir/Sub", "dir/sub")],
            &RENAMES,
            "dir/sub/c.txt",
            None,
            &["Dir", "Sub"],
        ),
        (
            &[RENAME_SUB, Edit::Write("Dir/sub/c.txt", "edited")],
            &[RENAME_DIR, Edit::Move("dir/Sub", "dir/sub")],
            &RENAMES,
            "dir/sub/c.txt",
            Some("edited"),
            &["Dir", "Sub"],
        ),
        (
            &[Edit::Move("Dir/a.txt", "Dir/A.txt")],
            &[RENAME_DIR, Edit::Move("dir/a.txt", "dir/A.txt")],
            &[("Dir", "dir"), ("dir/a.txt", "dir/A.txt")],
            "dir/A.txt",
            None,
            &["Dir", "a.txt"],
        ),
    ];
    for (feature, main, renames, checked, content, stale) in &CASES {
        run(
            "the_same_case_only_rename_below_another_rename_merges",
            &TREE,
            move |instance| async move {
                let tree: BTreeMap<String, Vec<u8>> = TREE
                    .iter()
                    .map(|path| (path.to_string(), path.as_bytes().to_vec()))
                    .collect();
                let mut expected = renamed_all(&tree, renames);
                if let Some(content) = content {
                    expected.insert(checked.to_string(), content.as_bytes().to_vec());
                }
                assert_merges_spelled(&instance, (feature, main), &expected, checked, stale).await;
            },
        )
        .await;
    }
}

/// What a merge that conflicts leaves: the path it marks as in conflict, the files of the working
/// tree with what each holds, and the files of the staged revision.
pub(super) struct Conflicted {
    pub(super) conflict: &'static str,
    pub(super) tree: &'static [(&'static str, &'static str)],
    pub(super) staged: &'static [&'static str],
}

/// Merges `feature` into `main` as [`merge`] does, and checks that the merge leaves `expected`.
async fn merge_conflicts(
    instance: &Instance,
    feature: &[Edit],
    main: &[Edit],
    expected: &Conflicted,
) {
    let (committed, _) = merge(instance, feature, main).await;
    let context = format!("{feature:?} into {main:?}");
    assert!(!committed, "{context}: the merge committed");
    assert_conflicted(instance, expected, &context).await;
}

/// Checks that the merge the instance holds staged leaves `expected`, `context` naming the case.
pub(super) async fn assert_conflicted(instance: &Instance, expected: &Conflicted, context: &str) {
    let tree = working_tree(&instance.path);
    let expected_tree: BTreeMap<String, Vec<u8>> = expected
        .tree
        .iter()
        .map(|(path, content)| (path.to_string(), content.as_bytes().to_vec()))
        .collect();
    assert_eq!(tree, expected_tree, "{context}");
    assert_eq!(
        staged(instance).await,
        (
            vec![expected.conflict.to_string()],
            expected
                .staged
                .iter()
                .map(|path| path.to_string())
                .collect()
        ),
        "{context}"
    );
}

/// Edits of one file on both branches conflict for each of `cases`: a move one branch also makes,
/// whether the feature branch makes it rather than main, and what the merge leaves. Each case runs
/// in an instance of its own, named for `name`.
async fn edits_on_both_branches_conflict(
    name: &str,
    cases: &'static [(&'static Moved, bool, Conflicted)],
) {
    for (moved, move_on_feature, expected) in cases {
        run(name, &TREE, move |instance| async move {
            let (feature, main) = if *move_on_feature {
                (
                    moving(moved, Some("feature")),
                    vec![Edit::Write(moved.file, "main")],
                )
            } else {
                (
                    vec![Edit::Write(moved.file, "feature")],
                    moving(moved, Some("main")),
                )
            };
            merge_conflicts(&instance, &feature, &main, expected).await;
        })
        .await;
    }
}

/// Edits of one file on both branches conflict, whether or not one of them also moved it, the move
/// on either branch, as [`MOVES`] lists them, except where the merge keeps two spellings of a name.
#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_branches_conflict_whether_or_not_one_moved() {
    const CASES: [(&Moved, bool, Conflicted); 5] = [
        (
            &MOVES[0],
            true,
            Conflicted {
                conflict: "Dir/z.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/a.txt", "main"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/z.txt", "feature"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &[
                    "Dir/Sub/c.txt",
                    "Dir/a.txt",
                    "Dir/b.txt",
                    "Dir/z.txt",
                    "Top.txt",
                ],
            },
        ),
        (
            &MOVES[0],
            false,
            Conflicted {
                conflict: "Dir/a.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/a.txt", "feature"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/z.txt", "main"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &[
                    "Dir/Sub/c.txt",
                    "Dir/a.txt",
                    "Dir/b.txt",
                    "Dir/z.txt",
                    "Top.txt",
                ],
            },
        ),
        (
            &MOVES[2],
            true,
            Conflicted {
                conflict: "Dir/Zub/c.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "main"),
                    ("Dir/Zub/c.txt", "feature"),
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/Zub/c.txt", "Dir/a.txt", "Dir/b.txt", "Top.txt"],
            },
        ),
        (
            &MOVES[2],
            false,
            Conflicted {
                conflict: "Dir/Sub/c.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "feature"),
                    ("Dir/Zub/c.txt", "main"),
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &[
                    "Dir/Sub/c.txt",
                    "Dir/Zub/c.txt",
                    "Dir/a.txt",
                    "Dir/b.txt",
                    "Top.txt",
                ],
            },
        ),
        (
            &MOVES[3],
            true,
            Conflicted {
                conflict: "Dir/sub/c.txt",
                tree: &[
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/sub/c.txt", "feature"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/a.txt", "Dir/b.txt", "Dir/sub/c.txt", "Top.txt"],
            },
        ),
    ];
    edits_on_both_branches_conflict(
        "edits_on_both_branches_conflict_whether_or_not_one_moved",
        &CASES,
    )
    .await;
}

/// Edits of one file on both branches conflict where one of them also moved it to a name differing
/// only in case, and the merge keeps both spellings, which only a case-sensitive file system holds.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_branches_conflict_keeping_both_spellings() {
    const CASES: [(&Moved, bool, Conflicted); 3] = [
        (
            &MOVES[1],
            true,
            Conflicted {
                conflict: "Dir/a.txt",
                tree: &[
                    ("Dir/A.txt", "feature"),
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/a.txt", "main"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/Sub/c.txt", "Dir/a.txt", "Dir/b.txt", "Top.txt"],
            },
        ),
        (
            &MOVES[1],
            false,
            Conflicted {
                conflict: "Dir/A.txt",
                tree: &[
                    ("Dir/A.txt", "main"),
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/a.txt", "feature"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/A.txt", "Dir/Sub/c.txt", "Dir/b.txt", "Top.txt"],
            },
        ),
        (
            &MOVES[3],
            false,
            Conflicted {
                conflict: "Dir/sub/c.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "feature"),
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/sub/c.txt", "main"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/a.txt", "Dir/b.txt", "Dir/sub/c.txt", "Top.txt"],
            },
        ),
    ];
    edits_on_both_branches_conflict(
        "edits_on_both_branches_conflict_keeping_both_spellings",
        &CASES,
    )
    .await;
}

/// A directory the tests below move on one branch, below a directory the current revision holds,
/// with two files in it, each holding its own path.
struct MovedDirectory {
    /// The files the test starts from: `x.txt` and `y.txt` in `from`, and `Top.txt`.
    tree: &'static [&'static str],
    /// The directory moved.
    from: &'static str,
    /// Where the move puts it.
    to: &'static str,
    /// Its `y.txt` at `from` and at `to`, the file the moving branch edits.
    edited: (&'static str, &'static str),
    /// Its `x.txt` at `from`, which the moving branch leaves as it is.
    kept: &'static str,
    /// The directory above it.
    above: &'static str,
    /// The action the revision committed on the current branch records for the directory at `to`.
    recorded: FileAction,
}

/// A directory moved to a new name, which a merge, a cherry-pick and a revert bring in as added,
/// and one renamed only in case, which they bring in as moved.
const MOVED_DIRECTORIES: [MovedDirectory; 2] = [
    MovedDirectory {
        tree: &["a/d/x.txt", "a/d/y.txt", "Top.txt"],
        from: "a/d",
        to: "a/d_s0",
        edited: ("a/d/y.txt", "a/d_s0/y.txt"),
        kept: "a/d/x.txt",
        above: "a",
        recorded: FileAction::Add,
    },
    MovedDirectory {
        tree: &["Dir/Sub/x.txt", "Dir/Sub/y.txt", "Top.txt"],
        from: "Dir/Sub",
        to: "Dir/sub",
        edited: ("Dir/Sub/y.txt", "Dir/sub/y.txt"),
        kept: "Dir/Sub/x.txt",
        above: "Dir",
        recorded: FileAction::Move,
    },
];

/// The edits of a branch making `moved`'s move and editing the `y.txt` it carries.
fn moving_directory(moved: &MovedDirectory) -> [Edit; 2] {
    [
        Edit::Move(moved.from, moved.to),
        Edit::Write(moved.edited.1, "moved"),
    ]
}

/// An operation that brings a change to a directory `D` describes onto the current branch, and the
/// resolutions of the conflict it leaves at the file the test edits on both sides.
struct DirectoryOperation<D: 'static> {
    /// The operation, for the assertion messages.
    name: &'static str,
    /// Commits the operation's revisions and the current branch's, with the edit given, and runs
    /// the operation there, answering whether it committed.
    run: for<'a> fn(&'a Instance, &'static D, Edit) -> BoxFuture<'a, bool>,
    /// The resolutions of the conflict the operation leaves: taking our side, marking it resolved
    /// as the working tree holds it, and taking their side.
    resolutions: [Resolution; 3],
}

/// A merge, a cherry-pick and a revert bringing a directory's move onto the main branch.
const MOVING_OPERATIONS: [DirectoryOperation<MovedDirectory>; 3] = [
    DirectoryOperation {
        name: "merge",
        run: merge_moving,
        resolutions: MERGE_RESOLUTIONS,
    },
    DirectoryOperation {
        name: "cherry-pick",
        run: cherry_pick_moving,
        resolutions: CHERRY_PICK_RESOLUTIONS,
    },
    DirectoryOperation {
        name: "revert",
        run: revert_moving,
        resolutions: REVERT_RESOLUTIONS,
    },
];

/// Commits [`moving_directory`] on a feature branch and `main` on the main branch, and merges the
/// feature branch into main. Answers whether the merge committed.
fn merge_moving<'a>(
    instance: &'a Instance,
    moved: &'static MovedDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move { merge(instance, &moving_directory(moved), &[main]).await.0 })
}

/// Commits [`moving_directory`] on a feature branch and `main` on the main branch, and
/// cherry-picks the feature branch's revision onto main ([`cherry_pick_onto`]).
fn cherry_pick_moving<'a>(
    instance: &'a Instance,
    moved: &'static MovedDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move { cherry_pick_onto(instance, &moving_directory(moved), &[main]).await })
}

/// Commits `feature` and `main` as [`commit_branches`] does, and cherry-picks the feature branch's
/// revision onto main. Answers whether the cherry-pick committed.
async fn cherry_pick_onto(instance: &Instance, feature: &[Edit], main: &[Edit]) -> bool {
    let (picked, before) = commit_branches(instance, feature, main).await;
    cherry_pick(instance, picked, "Cherry-pick").await;
    current(instance).await != before
}

/// Commits on the main branch `moved`'s move, a revision moving the directory back and editing
/// the `y.txt` it carries, and `main`, and reverts the revision moving it back
/// ([`revert_after`]).
fn revert_moving<'a>(
    instance: &'a Instance,
    moved: &'static MovedDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move {
        let reverted = [
            Edit::Move(moved.to, moved.from),
            Edit::Write(moved.edited.0, "moved"),
        ];
        revert_after(
            instance,
            &[Edit::Move(moved.from, moved.to)],
            &reverted,
            &[main],
        )
        .await
    })
}

/// Commits `first`, `reverted` and `main` on the main branch, one revision each, and reverts the
/// revision of `reverted`. Answers whether the revert committed.
async fn revert_after(
    instance: &Instance,
    first: &[Edit],
    reverted: &[Edit],
    main: &[Edit],
) -> bool {
    commit_edits(instance, first, "First").await;
    let reverted = commit_edits(instance, reverted, "Reverted").await;
    let before = commit_edits(instance, main, "Main").await;
    revert(instance, reverted).await;
    current(instance).await != before
}

/// The action and the change flags the delta of the current revision records for the directory at
/// `path` ([`delta_entries`]), where it records one.
async fn recorded_directory(instance: &Instance, path: &str) -> Option<(u16, u16)> {
    delta_entries(instance, current(instance).await)
        .await
        .into_iter()
        .find(|(_, recorded, _, file)| !file && recorded == path)
        .map(|(action, _, flags, _)| (action, flags))
}

/// How a test settles the conflict an operation leaves: the resolution, the content an edit by
/// hand gives the conflicted file before it where one is made, and its name for the assertion
/// messages.
type Settled = (Resolution, Option<&'static str>, &'static str);

/// The outcomes the tests below give an operation, by the `resolutions` of the conflicts it leaves
/// ([`DirectoryOperation::resolutions`]): no conflict, and a conflict resolved taking our side,
/// marked resolved after an edit by hand, and resolved taking their side.
fn settlements([mine, marked, theirs]: [Resolution; 3]) -> [Option<Settled>; 4] {
    [
        None,
        Some((mine, None, "resolved taking our side")),
        Some((marked, Some("by hand"), "marked resolved after a hand edit")),
        Some((theirs, None, "resolved taking their side")),
    ]
}

/// Settles the conflict at `path` as `settled` says and commits the operation in progress,
/// asserting that the revision committed holds the content an edit by hand gave the file.
async fn commit_settled(instance: &Instance, settled: Settled, path: &str, context: &str) {
    let (resolve, hand_edit, _) = settled;
    if let Some(content) = hand_edit {
        write(instance, path, content);
    }
    resolve(instance, path).await;
    let revision = commit(instance, "Resolved")
        .await
        .expect("The resolved operation commits");
    if let Some(content) = hand_edit {
        assert_eq!(
            committed_content(instance, revision, path).await,
            content.as_bytes(),
            "{context}"
        );
    }
}

/// A directory a merge, a cherry-pick or a revert moves, changing a file it holds, is recorded in
/// the revision committed with the action the operation gives it, as added where it moves to a new
/// name and as moved where it is renamed only in case: where an edit of the other file on the
/// current branch leaves no conflict, and where an edit of the same file leaves a conflict below
/// the directory, resolved taking our side, marked resolved after an edit by hand, whose content
/// the revision committed holds, or resolved taking their side. The directory above it, which the
/// current revision holds, is recorded as kept in every case. Each is recorded as merged.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_moved_by_a_merge_a_cherry_pick_or_a_revert_is_recorded_as_added_or_moved() {
    for moved in &MOVED_DIRECTORIES {
        for operation in &MOVING_OPERATIONS {
            for settled in settlements(operation.resolutions) {
                let main = Edit::Write(
                    if settled.is_some() {
                        moved.edited.0
                    } else {
                        moved.kept
                    },
                    "main",
                );
                run(
                    "a_directory_moved_by_a_merge_a_cherry_pick_or_a_revert_is_recorded_as_added_or_moved",
                    moved.tree,
                    move |instance| async move {
                        let resolution =
                            settled.map_or("without a conflict", |(.., resolution)| resolution);
                        let context = format!(
                            "{} of {} to {} after {main:?}, {resolution}",
                            operation.name, moved.from, moved.to
                        );
                        let committed = (operation.run)(&instance, moved, main).await;
                        assert_eq!(committed, settled.is_none(), "{context}");
                        if let Some(settled) = settled {
                            commit_settled(&instance, settled, moved.edited.1, &context).await;
                        }
                        let merged = change::Flags::Merge.bits();
                        assert_eq!(
                            recorded_directory(&instance, moved.to).await,
                            Some((moved.recorded as u16, merged)),
                            "{context}"
                        );
                        assert_eq!(
                            recorded_directory(&instance, moved.above).await,
                            Some((FileAction::Keep as u16, merged)),
                            "{context}"
                        );
                    },
                )
                .await;
            }
        }
    }
}

/// A directory both branches place alike, below a directory the first revision holds: one both
/// add, one both move to one new name, and one both rename only in case.
struct AlikeDirectory {
    /// The files the test starts from, each holding its own path.
    tree: &'static [&'static str],
    /// The edits that place the directory, which both branches make: none where both add it, as
    /// writing a file in it adds it.
    placing: &'static [Edit],
    /// The edits of a revision that takes the placement back, which a revert reverts: a delete of
    /// the directory both add, and a move back that also edits the file at `written`.
    taken_back: &'static [Edit],
    /// The directory both branches place.
    directory: &'static str,
    /// The directory above it.
    above: &'static str,
    /// The file in it both branches write.
    written: &'static str,
    /// The file in it the current branch writes in place of `written` where the operation is to
    /// leave no conflict.
    other: &'static str,
}

/// A directory both branches add, one both move to a new name, and one both rename only in case.
const ALIKE_DIRECTORIES: [AlikeDirectory; 3] = [
    AlikeDirectory {
        tree: &["Dir/a.txt", "Top.txt"],
        placing: &[],
        taken_back: &[Edit::Delete("Dir/New")],
        directory: "Dir/New",
        above: "Dir",
        written: "Dir/New/x.txt",
        other: "Dir/New/y.txt",
    },
    AlikeDirectory {
        tree: &["a/d/x.txt", "a/d/y.txt", "Top.txt"],
        placing: &[Edit::Move("a/d", "a/d_m0")],
        taken_back: &[
            Edit::Move("a/d_m0", "a/d"),
            Edit::Write("a/d/x.txt", "taken back"),
        ],
        directory: "a/d_m0",
        above: "a",
        written: "a/d_m0/x.txt",
        other: "a/d_m0/y.txt",
    },
    AlikeDirectory {
        tree: &["Dir/Sub/x.txt", "Dir/Sub/y.txt", "Top.txt"],
        placing: &[Edit::Move("Dir/Sub", "Dir/sub")],
        taken_back: &[
            Edit::Move("Dir/sub", "Dir/Sub"),
            Edit::Write("Dir/Sub/x.txt", "taken back"),
        ],
        directory: "Dir/sub",
        above: "Dir",
        written: "Dir/sub/x.txt",
        other: "Dir/sub/y.txt",
    },
];

/// The edits of a branch placing `alike` and making `write` in it.
fn placed(alike: &AlikeDirectory, write: Edit) -> Vec<Edit> {
    let mut edits = alike.placing.to_vec();
    edits.push(write);
    edits
}

/// The edits of the branch the operation brings in: [`placed`], writing its own content to
/// `written`.
fn placed_by_theirs(alike: &AlikeDirectory) -> Vec<Edit> {
    placed(alike, Edit::Write(alike.written, "theirs"))
}

/// A merge into the main branch and one into the feature branch, a cherry-pick and a revert
/// bringing in an [`AlikeDirectory`] the current branch places too, with the edit given.
const ALIKE_OPERATIONS: [DirectoryOperation<AlikeDirectory>; 4] = [
    DirectoryOperation {
        name: "merge into main",
        run: merge_alike_into_main,
        resolutions: MERGE_RESOLUTIONS,
    },
    DirectoryOperation {
        name: "merge into feature",
        run: merge_alike_into_feature,
        resolutions: MERGE_RESOLUTIONS,
    },
    DirectoryOperation {
        name: "cherry-pick",
        run: cherry_pick_alike,
        resolutions: CHERRY_PICK_RESOLUTIONS,
    },
    DirectoryOperation {
        name: "revert",
        run: revert_alike,
        resolutions: REVERT_RESOLUTIONS,
    },
];

/// Commits [`placed_by_theirs`] on a feature branch and [`placed`] with `main` on the main branch,
/// and merges the feature branch into main. Answers whether the merge committed.
fn merge_alike_into_main<'a>(
    instance: &'a Instance,
    alike: &'static AlikeDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move {
        commit_branches(instance, &placed_by_theirs(alike), &placed(alike, main)).await;
        merge_branch(instance, "feature").await
    })
}

/// Commits [`placed`] with `feature` on a feature branch and [`placed_by_theirs`] on the main
/// branch, and merges main into the feature branch. Answers whether the merge committed.
fn merge_alike_into_feature<'a>(
    instance: &'a Instance,
    alike: &'static AlikeDirectory,
    feature: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move {
        commit_branches(instance, &placed(alike, feature), &placed_by_theirs(alike)).await;
        switch_to(instance, "feature").await;
        merge_branch(instance, branch::DEFAULT_DEFAULT_NAME).await
    })
}

/// Commits [`placed_by_theirs`] on a feature branch and [`placed`] with `main` on the main branch,
/// and cherry-picks the feature branch's revision onto main ([`cherry_pick_onto`]).
fn cherry_pick_alike<'a>(
    instance: &'a Instance,
    alike: &'static AlikeDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move {
        cherry_pick_onto(instance, &placed_by_theirs(alike), &placed(alike, main)).await
    })
}

/// Commits on the main branch [`placed_by_theirs`], a revision taking the placement back
/// ([`AlikeDirectory::taken_back`]), and [`placed`] with `main`, and reverts the revision taking
/// the placement back ([`revert_after`]).
fn revert_alike<'a>(
    instance: &'a Instance,
    alike: &'static AlikeDirectory,
    main: Edit,
) -> BoxFuture<'a, bool> {
    Box::pin(async move {
        revert_after(
            instance,
            &placed_by_theirs(alike),
            alike.taken_back,
            &placed(alike, main),
        )
        .await
    })
}

/// A directory both branches add, move alike to one new name, or rename alike only in case, is
/// recorded in the revision a merge into either branch, a cherry-pick or a revert commits as kept,
/// as the current revision holds it at that path, with the merge flag alone: where the current
/// branch writes another file in it and the operation leaves no conflict, and where both write one
/// file and the conflict left there is resolved taking our side, marked resolved after an edit by
/// hand, whose content the revision committed holds, or resolved taking their side. The directory
/// above it is recorded as kept, with no flag but the merge flag, in every case.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_both_branches_add_or_move_alike_is_recorded_as_kept() {
    for alike in &ALIKE_DIRECTORIES {
        for operation in &ALIKE_OPERATIONS {
            for settled in settlements(operation.resolutions) {
                let current_edit = Edit::Write(
                    if settled.is_some() {
                        alike.written
                    } else {
                        alike.other
                    },
                    "ours",
                );
                run(
                    "a_directory_both_branches_add_or_move_alike_is_recorded_as_kept",
                    alike.tree,
                    move |instance| async move {
                        let resolution =
                            settled.map_or("without a conflict", |(.., resolution)| resolution);
                        let context = format!(
                            "{} of {} placed alike, after {current_edit:?}, {resolution}",
                            operation.name, alike.directory
                        );
                        let committed = (operation.run)(&instance, alike, current_edit).await;
                        assert_eq!(committed, settled.is_none(), "{context}");
                        if let Some(settled) = settled {
                            commit_settled(&instance, settled, alike.written, &context).await;
                        }
                        let (keep, merged) = (FileAction::Keep as u16, change::Flags::Merge.bits());
                        assert_eq!(
                            recorded_directory(&instance, alike.directory).await,
                            Some((keep, merged)),
                            "{context}: {}",
                            alike.directory
                        );
                        assert_eq!(
                            recorded_directory(&instance, alike.above)
                                .await
                                .map(|(action, flags)| (action, flags & !merged)),
                            Some((keep, 0)),
                            "{context}: {}",
                            alike.above
                        );
                    },
                )
                .await;
            }
        }
    }
}

/// The side of a merge a resolve takes.
#[derive(Clone, Copy, Debug)]
pub(super) enum Side {
    /// The branch merged into.
    Mine,
    /// The branch merged.
    Theirs,
}

/// Resolves the conflicts at `paths` of the merge in progress, every merged path where none is
/// given, taking `side`, answering what the resolve answers.
pub(super) async fn try_resolve_to(
    instance: &Instance,
    paths: &[&str],
    side: Side,
) -> Result<(), lore_revision::stage::StageError> {
    let named = named_all(instance, paths);
    let (repository, token) = (instance.repository.clone(), &instance.write_token);
    match side {
        Side::Mine => branch::merge::merge_resolve_mine(repository, token, named).await,
        Side::Theirs => branch::merge::merge_resolve_theirs(repository, token, named).await,
    }
}

/// [`try_resolve_to`], which must resolve.
async fn resolve_to(instance: &Instance, paths: &[&str], side: Side) {
    try_resolve_to(instance, paths, side)
        .await
        .expect("Failed to resolve");
}

/// The file IDs the nodes of `revision` that are not deleted give more than one file, each with
/// the paths of those files.
async fn shared_file_ids(instance: &Instance, revision: Hash) -> Vec<(Context, Vec<String>)> {
    let mut paths_of: BTreeMap<Context, Vec<String>> = BTreeMap::new();
    for (path, node) in nodes(instance, revision).await {
        if node.is_file() && !node.is_staged_delete() {
            paths_of.entry(node.address.context).or_default().push(path);
        }
    }
    paths_of
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .collect()
}

/// A conflict over one file at two paths: the edits of each branch, the file's path in the first
/// revision, and the path and content each side holds it at.
struct AtTwoPaths {
    feature: &'static [Edit],
    main: &'static [Edit],
    file: &'static str,
    mine: (&'static str, &'static str),
    theirs: (&'static str, &'static str),
}

/// Merges `case.feature` into `case.main` as [`merge`] does, resolves every conflict taking
/// `side`, commits, and answers how the result differs from the file held once: no file ID on two
/// nodes in the staged revision after the resolve; the working tree holding the file at the path
/// `side` holds it, with the content it holds there, the other files of [`TREE`] as they were,
/// and no other spelling of the directories of those files; and the merge revision holding the same paths,
/// the file with its file ID on the current branch's node.
async fn resolves_once(instance: &Instance, case: &AtTwoPaths, side: Side) -> Vec<String> {
    let context = format!("{:?} into {:?}, resolved {side:?}", case.feature, case.main);
    let mut failures = Vec::new();
    let file_id = node_at(instance, current(instance).await, case.file)
        .await
        .address
        .context;
    let (committed, _) = merge(instance, case.feature, case.main).await;
    assert!(!committed, "{context}: the merge committed");
    let node = node_id_at(instance, current(instance).await, case.mine.0)
        .await
        .expect("the current branch's file");
    let (conflicts, _) = staged(instance).await;
    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();
    resolve_to(instance, &conflicts, side).await;
    let resolved = staged_revision(instance).await;
    let shared = shared_file_ids(instance, resolved).await;
    if !shared.is_empty() {
        failures.push(format!(
            "{context}: the resolve left one file ID on two files: {shared:?}"
        ));
    }
    let merged = match commit(instance, "Merge").await {
        Ok(merged) => merged,
        Err(err) => {
            failures.push(format!("{context}: the merge did not commit: {err:?}"));
            return failures;
        }
    };

    let (path, content) = match side {
        Side::Mine => case.mine,
        Side::Theirs => case.theirs,
    };
    let mut expected: BTreeMap<String, String> = TREE
        .iter()
        .filter(|held| **held != case.file)
        .map(|held| (held.to_string(), held.to_string()))
        .collect();
    expected.insert(path.to_string(), content.to_string());
    let working: BTreeMap<String, String> = working_tree(&instance.path)
        .into_iter()
        .map(|(held, bytes)| (held, String::from_utf8_lossy(&bytes).into_owned()))
        .collect();
    if working != expected {
        failures.push(format!("{context}: the working tree holds {working:?}"));
    }
    let spelled_otherwise = directories_spelled_otherwise(&instance.path, expected.keys());
    if !spelled_otherwise.is_empty() {
        failures.push(format!(
            "{context}: the working tree holds the directories {spelled_otherwise:?}, other \
             spellings of the files' directories"
        ));
    }
    let (_, files) = held(instance, merged).await;
    if files != expected.keys().cloned().collect::<Vec<_>>() {
        failures.push(format!("{context}: the merge revision holds {files:?}"));
    } else if node_at(instance, merged, path).await.address.context != file_id {
        failures.push(format!(
            "{context}: the file kept at {path} has another file ID"
        ));
    } else if node_id_at(instance, merged, path).await.ok() != Some(node) {
        failures.push(format!(
            "{context}: the file kept at {path} isn't the current branch's node {node}"
        ));
    }
    failures
}

/// The directories of the working tree at `root` that spell a directory above one of `files` in
/// another letter case, each with `/` between its parts, the Lore directory left out.
fn directories_spelled_otherwise<'a>(
    root: &std::path::Path,
    files: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    let mut expected = std::collections::BTreeSet::new();
    for file in files {
        let mut directory = file.as_str();
        while let Some((above, _)) = directory.rsplit_once('/') {
            expected.insert(above.to_string());
            directory = above;
        }
    }
    let mut spelled_otherwise = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("Failed to list a directory") {
            let path = entry.expect("Failed to read an entry").path();
            if !path.is_dir() || path == root.join(".lore") {
                continue;
            }
            let held = path
                .strip_prefix(root)
                .expect("below the root")
                .to_string_lossy()
                .replace('\\', "/");
            if !expected.contains(&held)
                && expected
                    .iter()
                    .any(|other| other.eq_ignore_ascii_case(&held))
            {
                spelled_otherwise.push(held);
            }
            pending.push(path);
        }
    }
    spelled_otherwise
}

/// A conflict over one file at two paths, from edits of it on both branches where one also moved
/// it or its directory, or from moves of it to two names, resolved to either side, leaves the file
/// once, as that side holds it: at its path there, with its content there and its file ID, in the
/// working tree and the merge revision, and nothing at the path the other side holds it. No
/// resolve leaves two files with one file ID in the staged revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_at_two_paths_resolved_to_either_side_stays_once_as_that_side_holds_it() {
    const CASES: [AtTwoPaths; 5] = [
        AtTwoPaths {
            feature: &[
                Edit::Move("Dir/a.txt", "Dir/z.txt"),
                Edit::Write("Dir/z.txt", "feature"),
            ],
            main: &[Edit::Write("Dir/a.txt", "main")],
            file: "Dir/a.txt",
            mine: ("Dir/a.txt", "main"),
            theirs: ("Dir/z.txt", "feature"),
        },
        AtTwoPaths {
            feature: &[Edit::Write("Dir/a.txt", "feature")],
            main: &[
                Edit::Move("Dir/a.txt", "Dir/z.txt"),
                Edit::Write("Dir/z.txt", "main"),
            ],
            file: "Dir/a.txt",
            mine: ("Dir/z.txt", "main"),
            theirs: ("Dir/a.txt", "feature"),
        },
        AtTwoPaths {
            feature: &[
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Dir/Zub/c.txt", "feature"),
            ],
            main: &[Edit::Write("Dir/Sub/c.txt", "main")],
            file: "Dir/Sub/c.txt",
            mine: ("Dir/Sub/c.txt", "main"),
            theirs: ("Dir/Zub/c.txt", "feature"),
        },
        AtTwoPaths {
            feature: &[Edit::Write("Dir/Sub/c.txt", "feature")],
            main: &[
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Dir/Zub/c.txt", "main"),
            ],
            file: "Dir/Sub/c.txt",
            mine: ("Dir/Zub/c.txt", "main"),
            theirs: ("Dir/Sub/c.txt", "feature"),
        },
        AtTwoPaths {
            feature: &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
            main: &[Edit::Move("Dir/a.txt", "Dir/y.txt")],
            file: "Dir/a.txt",
            mine: ("Dir/y.txt", "Dir/a.txt"),
            theirs: ("Dir/z.txt", "Dir/a.txt"),
        },
    ];
    resolve_each_side(
        "a_file_at_two_paths_resolved_to_either_side_stays_once_as_that_side_holds_it",
        &CASES,
    )
    .await;
}

/// Runs [`resolves_once`] for each of `cases`, resolved to either side, each in an instance of its
/// own named for `name`, and fails with every difference found.
async fn resolve_each_side(name: &str, cases: &'static [AtTwoPaths]) {
    let failures = Arc::new(parking_lot::Mutex::new(Vec::new()));
    for case in cases {
        for side in [Side::Mine, Side::Theirs] {
            let found = failures.clone();
            run(name, &TREE, move |instance| async move {
                let failed = resolves_once(&instance, case, side).await;
                found.lock().extend(failed);
            })
            .await;
        }
    }
    let failures = failures.lock();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A conflict over a file the current branch moved with its directory and edited, which the merged
/// branch edited in place, resolved as theirs, moves the current branch's file out of the moved
/// directory and stages that directory's deletion as a deletion alone, as the current revision
/// holds it: the merge revision records the directory deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_theirs_stages_the_directory_the_current_branchs_file_leaves_deleted() {
    run(
        "a_resolve_as_theirs_stages_the_directory_the_current_branchs_file_leaves_deleted",
        &TREE,
        |instance| async move {
            let feature = [Edit::Write("Dir/Sub/c.txt", "feature")];
            let main = [
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Dir/Zub/c.txt", "main"),
            ];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let (conflicts, _) = staged(&instance).await;
            let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

            resolve_to(&instance, &conflicts, Side::Theirs).await;
            let resolved = staged_revision(&instance).await;
            let left = node_at(&instance, resolved, "Dir/Zub").await;
            assert!(
                left.is_staged_delete() && !left.is_staged_add(),
                "the directory left is staged as {:?}",
                left.flags
            );
            let merged = commit(&instance, "Merge").await.expect("the merge commits");

            let entries = delta_entries(&instance, merged).await;
            assert!(
                entries.iter().any(|(action, at, _, file)| !*file
                    && *action == change::FileAction::Delete as u16
                    && at == "Dir/Zub"),
                "the delta records no deletion of the directory left: {entries:?}"
            );
            assert!(
                node_id_at(&instance, merged, "Dir/Zub")
                    .await
                    .is_err_and(|err| err.is_node_not_found()),
                "the merge revision holds the directory left"
            );
        },
    )
    .await;
}

/// Conflicts over a file one branch renamed to a name differing only in case, or whose directory
/// it so renamed, edited on both branches, which a case-sensitive file system holds at both
/// spellings. A resolve takes the side's spelling of the file's own name, and the directory keeps
/// the spelling the merge gave it.
#[cfg(target_os = "linux")]
const AT_TWO_SPELLINGS: [AtTwoPaths; 3] = [
    AtTwoPaths {
        feature: &[
            Edit::Move("Dir/a.txt", "Dir/A.txt"),
            Edit::Write("Dir/A.txt", "feature"),
        ],
        main: &[Edit::Write("Dir/a.txt", "main")],
        file: "Dir/a.txt",
        mine: ("Dir/a.txt", "main"),
        theirs: ("Dir/A.txt", "feature"),
    },
    AtTwoPaths {
        feature: &[Edit::Write("Dir/a.txt", "feature")],
        main: &[
            Edit::Move("Dir/a.txt", "Dir/A.txt"),
            Edit::Write("Dir/A.txt", "main"),
        ],
        file: "Dir/a.txt",
        mine: ("Dir/A.txt", "main"),
        theirs: ("Dir/a.txt", "feature"),
    },
    AtTwoPaths {
        feature: &[Edit::Write("Dir/Sub/c.txt", "feature")],
        main: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/sub/c.txt", "main"),
        ],
        file: "Dir/Sub/c.txt",
        mine: ("Dir/sub/c.txt", "main"),
        theirs: ("Dir/sub/c.txt", "feature"),
    },
];

/// A conflict over a file at two spellings ([`AT_TWO_SPELLINGS`]), resolved to either side,
/// leaves the file once, with that side's content and its file ID: the file's name spelled as that
/// side spells it, below the directory the merge spelled, and no other spelling in the working
/// tree.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_at_two_spellings_resolved_to_either_side_stays_once_as_that_side_spells_it() {
    resolve_each_side(
        "a_file_at_two_spellings_resolved_to_either_side_stays_once_as_that_side_spells_it",
        &AT_TWO_SPELLINGS,
    )
    .await;
}

/// The spelling of each of [`AT_TWO_SPELLINGS`] that a resolve as mine and a resolve as theirs
/// removes from the working tree.
#[cfg(target_os = "linux")]
const SPELLINGS_REMOVED: [[&str; 2]; 3] = [
    ["Dir/A.txt", "Dir/a.txt"],
    ["Dir/a.txt", "Dir/A.txt"],
    ["Dir/Sub/c.txt", "Dir/Sub/c.txt"],
];

/// A conflict over a file at two spellings ([`AT_TWO_SPELLINGS`]), resolved to either side,
/// refuses where the working tree's file at a spelling the resolve removes ([`SPELLINGS_REMOVED`])
/// holds local work, and writes and stages nothing: the spellings and the staged revision stay as
/// they were. That spelling holds the current branch's file on a resolve as theirs, at the
/// conflicted path itself in two of the cases, and the merged branch's file on a resolve as mine
/// and where a resolve as theirs keeps the directory the current branch renamed. So it is where
/// the working tree no longer holds the file at the spelling the resolve keeps.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_removing_a_spelling_with_local_work_is_refused() {
    for (case, removed) in AT_TWO_SPELLINGS.iter().zip(SPELLINGS_REMOVED) {
        for (side, sides_gone) in [
            (Side::Mine, false),
            (Side::Theirs, false),
            (Side::Mine, true),
            (Side::Theirs, true),
        ] {
            run(
                "a_resolve_removing_a_spelling_with_local_work_is_refused",
                &TREE,
                move |instance| async move {
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    let context = format!(
                        "{:?} into {:?}, resolved {side:?}, the side's spelling gone: {sides_gone}",
                        case.feature, case.main
                    );
                    assert!(!committed, "{context}: the merge committed");
                    let (conflicts, _) = staged(&instance).await;
                    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();
                    let (kept, removed) = match side {
                        Side::Mine => (case.mine.0, removed[0]),
                        Side::Theirs => (case.theirs.0, removed[1]),
                    };
                    if sides_gone {
                        remove(&instance, kept);
                    }
                    write(&instance, removed, "local");
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let resolved = try_resolve_to(&instance, &conflicts, side).await;

                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                },
            )
            .await;
        }
    }
}

/// A conflict over a file at two spellings ([`AT_TWO_SPELLINGS`]), resolved to either side,
/// refuses where the working tree holds a directory at the spelling the resolve keeps, or a file in
/// place of that spelling's directory where the spelling it removes is in another directory, which
/// the resolve can't write the file at, and writes and stages nothing: the spelling it removes
/// stays.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_keeping_a_spelling_the_working_tree_blocks_is_refused() {
    for (case, removed) in AT_TWO_SPELLINGS.iter().zip(SPELLINGS_REMOVED) {
        for (side, at_the_directory) in [
            (Side::Mine, false),
            (Side::Theirs, false),
            (Side::Mine, true),
            (Side::Theirs, true),
        ] {
            let (kept, removed) = match side {
                Side::Mine => (case.mine.0, removed[0]),
                Side::Theirs => (case.theirs.0, removed[1]),
            };
            let (directory, _) = kept.rsplit_once('/').expect("a directory");
            if at_the_directory && removed.starts_with(&format!("{directory}/")) {
                continue;
            }
            run(
                "a_resolve_keeping_a_spelling_the_working_tree_blocks_is_refused",
                &TREE,
                move |instance| async move {
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    let context = format!(
                        "{:?} into {:?}, resolved {side:?}, blocked at the directory: \
                         {at_the_directory}",
                        case.feature, case.main
                    );
                    assert!(!committed, "{context}: the merge committed");
                    let (conflicts, _) = staged(&instance).await;
                    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();
                    if at_the_directory {
                        remove_directory(&instance, directory);
                        write(&instance, directory, "local");
                    } else {
                        remove(&instance, kept);
                        write(&instance, &format!("{kept}/inner.txt"), "local");
                    }
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let resolved = try_resolve_to(&instance, &conflicts, side).await;

                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                },
            )
            .await;
        }
    }
}

/// A conflict over a file whose directory the merged branch renamed only in case, edited on both
/// branches, where the working tree holds the file at the merged branch's spelling alone, as every
/// file system holds it, resolved to either side, leaves the file once, with that side's content,
/// in the directory as the merge renamed it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_at_one_spelling_resolved_to_either_side_stays_once_as_that_side_spells_it() {
    const CASES: [AtTwoPaths; 1] = [AtTwoPaths {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/sub/c.txt", "feature"),
        ],
        main: &[Edit::Write("Dir/Sub/c.txt", "main")],
        file: "Dir/Sub/c.txt",
        mine: ("Dir/sub/c.txt", "main"),
        theirs: ("Dir/sub/c.txt", "feature"),
    }];
    resolve_each_side(
        "a_file_at_one_spelling_resolved_to_either_side_stays_once_as_that_side_spells_it",
        &CASES,
    )
    .await;
}

/// A conflict over a file whose directory both branches renamed to names differing only in case,
/// edited on both branches, resolved as theirs, named in either spelling, refuses where the working
/// tree's directories at the two spellings hold another file at one name with other content, which
/// merging the directories would meet, also one named as the file is in another case, or a file at
/// one spelling and a directory at the other, and where it holds a file in place of the directory
/// at the side's spelling, which the resolve would write the file below once it removed the file's
/// other spelling, or in place of the directory at the staged spelling, which the resolve would
/// merge into the side's, and writes and stages nothing: also where the branches renamed the
/// directory above it too, which leaves both directories in conflict and the clash in the inner
/// one, which the resolve merges after the outer one, and where they renamed only the directory
/// above it, which holds the clash one name further down. After the view comes to leave the
/// directory out, the same resolve stages the file and leaves both files alone.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_respelling_a_directory_in_conflict_over_a_clash_writes_nothing() {
    type Moves = &'static [(&'static str, &'static str)];
    const SUB: (Moves, Moves, &str) = (
        &[("Dir/Sub", "Dir/sub")],
        &[("Dir/Sub", "Dir/SUB")],
        "c.txt",
    );
    const NESTED: (Moves, Moves, &str) = (
        &[("Dir", "dir"), ("dir/Sub", "dir/sub")],
        &[("Dir", "DIR"), ("DIR/Sub", "DIR/SUB")],
        "c.txt",
    );
    const ABOVE: (Moves, Moves, &str) = (&[("Dir", "dir")], &[("Dir", "DIR")], "Sub/c.txt");
    for ((feature_moves, main_moves, below), named, left_out, (mine_notes, theirs_notes)) in [
        (
            SUB,
            "Dir/SUB/c.txt",
            false,
            (Some("notes.txt"), Some("notes.txt")),
        ),
        (
            SUB,
            "Dir/sub/c.txt",
            false,
            (Some("notes.txt"), Some("notes.txt")),
        ),
        (SUB, "Dir/SUB/c.txt", false, (Some("C.txt"), Some("C.txt"))),
        (
            SUB,
            "Dir/SUB/c.txt",
            false,
            (Some("notes.txt"), Some("notes.txt/inner.txt")),
        ),
        (SUB, "Dir/SUB/c.txt", false, (Some("notes.txt"), None)),
        (SUB, "Dir/sub/c.txt", false, (Some("notes.txt"), None)),
        (SUB, "Dir/SUB/c.txt", false, (None, Some("notes.txt"))),
        (
            SUB,
            "Dir/SUB/c.txt",
            true,
            (Some("notes.txt"), Some("notes.txt")),
        ),
        (
            NESTED,
            "DIR/SUB/c.txt",
            false,
            (Some("notes.txt"), Some("notes.txt")),
        ),
        (
            NESTED,
            "dir/sub/c.txt",
            false,
            (Some("notes.txt"), Some("notes.txt")),
        ),
        (NESTED, "DIR/SUB/c.txt", false, (Some("notes.txt"), None)),
        (
            ABOVE,
            "DIR/Sub/c.txt",
            false,
            (Some("Sub/notes.txt"), Some("Sub/notes.txt")),
        ),
        (ABOVE, "DIR/Sub/c.txt", false, (Some("Sub/notes.txt"), None)),
    ] {
        run(
            "a_resolve_respelling_a_directory_in_conflict_over_a_clash_writes_nothing",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!(
                    "named {named}, left out: {left_out}, {mine_notes:?}, {theirs_notes:?}"
                );
                let moved_to = |moves: &[(&str, &'static str)]| moves[moves.len() - 1].1;
                let (theirs_at, mine_at) = (moved_to(feature_moves), moved_to(main_moves));
                let (theirs_file, mine_file): (&'static str, &'static str) = (
                    format!("{theirs_at}/{below}").leak(),
                    format!("{mine_at}/{below}").leak(),
                );
                let edits = |moves: &[(&'static str, &'static str)], file, content| {
                    moves
                        .iter()
                        .map(|&(from, to)| Edit::Move(from, to))
                        .chain([Edit::Write(file, content)])
                        .collect::<Vec<_>>()
                };
                let feature = edits(feature_moves, theirs_file, "feature");
                let main = edits(main_moves, mine_file, "main");
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                if left_out {
                    exclude(&mut instance, "Dir");
                }
                if let Some(mine_notes) = mine_notes {
                    write(&instance, &format!("{mine_at}/{mine_notes}"), "main notes");
                } else {
                    remove_directory(&instance, mine_at);
                    write(&instance, mine_at, "main notes");
                }
                if let Some(theirs_notes) = theirs_notes {
                    write(
                        &instance,
                        &format!("{theirs_at}/{theirs_notes}"),
                        "feature notes",
                    );
                } else {
                    if instance.path.join(theirs_at).exists() {
                        remove_directory(&instance, theirs_at);
                    }
                    write(&instance, theirs_at, "feature notes");
                }
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_to(&instance, &[named], Side::Theirs).await;

                assert_eq!(working_tree(&instance.path), tree, "{context}");
                if left_out {
                    resolved.expect("Failed to resolve");
                    let staged_after = staged_revision(&instance).await;
                    let (_, files) = held(&instance, staged_after).await;
                    let spellings: Vec<&String> = files
                        .iter()
                        .filter(|held| held.eq_ignore_ascii_case(theirs_file))
                        .collect();
                    assert_eq!(spellings, [theirs_file], "{context}: {files:?}");
                    assert_eq!(
                        shared_file_ids(&instance, staged_after).await,
                        Vec::new(),
                        "{context}"
                    );
                } else {
                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                }
            },
        )
        .await;
    }
}

/// [`TREE`] with a second file in `Dir/Sub`.
const TREE_WITH_TWO_IN_SUB: [&str; 5] = [
    "Dir/a.txt",
    "Dir/b.txt",
    "Dir/Sub/c.txt",
    "Dir/Sub/d.txt",
    "Top.txt",
];

/// Conflicts over two files whose directory both branches renamed to names differing only in
/// case, each edited on both branches, which the working tree holds at both spellings of the
/// directory, resolved to either side in one call, take that side's spelling of the directory and
/// of both files, and leave neither file at the other spelling.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn two_files_below_a_directory_in_conflict_resolved_in_one_call_take_the_sides_spelling() {
    for side in [Side::Mine, Side::Theirs] {
        run(
            "two_files_below_a_directory_in_conflict_resolved_in_one_call_take_the_sides_spelling",
            &TREE_WITH_TWO_IN_SUB,
            move |instance| async move {
                let context = format!("{side:?}");
                let feature = [
                    Edit::Move("Dir/Sub", "Dir/sub"),
                    Edit::Write("Dir/sub/c.txt", "feature c"),
                    Edit::Write("Dir/sub/d.txt", "feature d"),
                ];
                let main = [
                    Edit::Move("Dir/Sub", "Dir/SUB"),
                    Edit::Write("Dir/SUB/c.txt", "main c"),
                    Edit::Write("Dir/SUB/d.txt", "main d"),
                ];
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                let (conflicts, _) = staged(&instance).await;
                let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

                resolve_to(&instance, &conflicts, side).await;

                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                let (directory, content) = match side {
                    Side::Mine => ("Dir/SUB", "main"),
                    Side::Theirs => ("Dir/sub", "feature"),
                };
                let expected: BTreeMap<String, Vec<u8>> = ["c", "d"]
                    .into_iter()
                    .map(|name| {
                        (
                            format!("{directory}/{name}.txt"),
                            format!("{content} {name}").into_bytes(),
                        )
                    })
                    .collect();
                let below = |tree: BTreeMap<String, Vec<u8>>| -> BTreeMap<String, Vec<u8>> {
                    tree.into_iter()
                        .filter(|(path, _)| path.to_lowercase().starts_with("dir/sub/"))
                        .collect()
                };
                assert_eq!(below(working_tree(&instance.path)), expected, "{context}");
                let (_, files) = held(&instance, merged).await;
                let files: Vec<&String> = files
                    .iter()
                    .filter(|path| path.to_lowercase().starts_with("dir/sub/"))
                    .collect();
                assert_eq!(files, expected.keys().collect::<Vec<_>>(), "{context}");
            },
        )
        .await;
    }
}

/// A conflict over a file whose directory the current branch renamed only in case, edited on both
/// branches, which a case-sensitive file system holds at both spellings, resolved as theirs, keeps
/// the directory as the merge staged it, at the current branch's spelling: the file is staged there
/// with the merged branch's content, the other file below it stays as the staged revision held it,
/// and the working tree loses the copy the merge wrote at the merged branch's spelling, but keeps
/// an untracked file there with its directory.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_below_a_directory_renamed_only_in_case_keeps_the_directory_as_merged() {
    run(
        "a_resolve_below_a_directory_renamed_only_in_case_keeps_the_directory_as_merged",
        &TREE_WITH_TWO_IN_SUB,
        |instance| async move {
            let feature = [Edit::Write("Dir/Sub/c.txt", "feature")];
            let main = [
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "main"),
            ];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/Sub/out.log", "untracked");
            let tracked =
                node_at(&instance, staged_revision(&instance).await, "Dir/sub/d.txt").await;

            resolve_to(&instance, &["Dir/sub/c.txt"], Side::Theirs).await;

            let held = nodes(&instance, staged_revision(&instance).await).await;
            let at = |path: &str| {
                held.iter()
                    .find(|(held_path, _)| held_path == path)
                    .map(|(_, node)| *node)
            };
            assert!(
                at("Dir/sub/d.txt").is_some_and(|node| !node.is_staged_delete()
                    && node.address == tracked.address
                    && node.flags == tracked.flags),
                "{held:?}"
            );
            assert!(at("Dir/sub/c.txt").is_some(), "{held:?}");
            assert!(
                held.iter().all(|(path, _)| !path.starts_with("Dir/Sub")),
                "{held:?}"
            );
            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Dir/sub/c.txt"), Some(&b"feature".to_vec()));
            assert_eq!(tree.get("Dir/Sub/c.txt"), None);
            assert_eq!(tree.get("Dir/Sub/out.log"), Some(&b"untracked".to_vec()));
        },
    )
    .await;
}

/// A conflict over a file whose directory one branch renamed only in case, edited on both
/// branches, resolved to either side, commits the directory as the merge staged it, renamed as the
/// branch renamed it, with both files below it.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_below_a_directory_renamed_only_in_case_commits_the_merges_move() {
    for renamed_on_feature in [true, false] {
        for side in [Side::Mine, Side::Theirs] {
            run(
                "a_resolve_below_a_directory_renamed_only_in_case_commits_the_merges_move",
                &TREE_WITH_TWO_IN_SUB,
                move |instance| async move {
                    let context = format!("renamed on feature: {renamed_on_feature}, {side:?}");
                    let renaming = [
                        Edit::Move("Dir/Sub", "Dir/sub"),
                        Edit::Write("Dir/sub/c.txt", "renamed"),
                    ];
                    let editing = [Edit::Write("Dir/Sub/c.txt", "edited")];
                    let (feature, main): (&[Edit], &[Edit]) = if renamed_on_feature {
                        (&renaming, &editing)
                    } else {
                        (&editing, &renaming)
                    };
                    let (committed, _) = merge(&instance, feature, main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let (conflicts, _) = staged(&instance).await;
                    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

                    resolve_to(&instance, &conflicts, side).await;

                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    assert_eq!(
                        names_along(&instance, merged, "Dir/sub/c.txt").await,
                        ["Dir", "sub", "c.txt"],
                        "{context}"
                    );
                    assert_eq!(
                        names_along(&instance, merged, "Dir/sub/d.txt").await,
                        ["Dir", "sub", "d.txt"],
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file whose directory both branches renamed to names differing only in case,
/// edited on both branches, which leaves the directory in conflict, resolved to either side, takes
/// that side's spelling of the directory too: also where they renamed the directory above it, which
/// the resolve merges with the file one name further down.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_below_a_directory_in_conflict_takes_the_sides_spelling_of_it() {
    type Rename = (&'static str, &'static str);
    const RENAMES: [(Rename, Rename, &str); 2] = [
        (("Dir/Sub", "Dir/sub"), ("Dir/Sub", "Dir/SUB"), "c.txt"),
        (("Dir", "dir"), ("Dir", "DIR"), "Sub/c.txt"),
    ];
    for ((theirs_from, theirs_at), (mine_from, mine_at), below) in RENAMES {
        for side in [Side::Mine, Side::Theirs] {
            run(
                "a_resolve_below_a_directory_in_conflict_takes_the_sides_spelling_of_it",
                &TREE,
                move |instance| async move {
                    let context = format!("{side:?}, {mine_at}");
                    let (theirs_file, mine_file): (&'static str, &'static str) = (
                        format!("{theirs_at}/{below}").leak(),
                        format!("{mine_at}/{below}").leak(),
                    );
                    let feature = [
                        Edit::Move(theirs_from, theirs_at),
                        Edit::Write(theirs_file, "feature"),
                    ];
                    let main = [
                        Edit::Move(mine_from, mine_at),
                        Edit::Write(mine_file, "main"),
                    ];
                    let (committed, _) = merge(&instance, &feature, &main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let (conflicts, _) = staged(&instance).await;
                    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

                    resolve_to(&instance, &conflicts, side).await;

                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    let (path, content) = match side {
                        Side::Mine => (mine_file, "main"),
                        Side::Theirs => (theirs_file, "feature"),
                    };
                    let folded = path.to_lowercase();
                    let (_, files) = held(&instance, merged).await;
                    let spelled: Vec<&String> = files
                        .iter()
                        .filter(|held| held.to_lowercase() == folded)
                        .collect();
                    assert_eq!(spelled, [path], "{context}: {files:?}");
                    let tree = working_tree(&instance.path);
                    let on_disk: Vec<&String> = tree
                        .keys()
                        .filter(|held| held.to_lowercase() == folded)
                        .collect();
                    assert_eq!(on_disk, [path], "{context}");
                    assert_eq!(
                        tree.get(path),
                        Some(&content.as_bytes().to_vec()),
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// The edits of the feature branch and of main in the merge
/// [`edits_at_both_ends_of_a_move_conflict_at_both`] makes: one branch edits a file and the file at
/// the path the other moves it onto.
const EDITS_AT_BOTH_ENDS: ([Edit; 2], [Edit; 2]) = (
    [
        Edit::Write("Dir/a.txt", "edited"),
        Edit::Write("Dir/b.txt", "feature"),
    ],
    [
        Edit::Delete("Dir/b.txt"),
        Edit::Move("Dir/a.txt", "Dir/b.txt"),
    ],
);

/// Commits [`EDITS_AT_BOTH_ENDS`] on a branch named `feature`, made on the first revision, and on
/// the main branch, and switches to the main branch. Where `at_another_node_id` says, the moved
/// file is `Dir/new.txt`, which the feature branch adds first and the main branch takes through a
/// merge after adding another file, so the two branches hold it at different node IDs. Answers the
/// moved file's path and the revisions committed on the feature branch and on the main branch.
async fn commit_edits_at_both_ends(
    instance: &Instance,
    at_another_node_id: bool,
) -> (&'static str, Hash, Hash) {
    create_branch(instance, "feature").await;
    let moved = if at_another_node_id {
        commit_edits(instance, &[Edit::Write("Dir/new.txt", "new")], "Add").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(instance, &[Edit::Write("Dir/other.txt", "other")], "Other").await;
        assert!(
            merge_branch(instance, "feature").await,
            "the first merge commits"
        );
        switch_to(instance, "feature").await;
        "Dir/new.txt"
    } else {
        "Dir/a.txt"
    };
    let feature = [
        Edit::Write(moved, "edited"),
        Edit::Write("Dir/b.txt", "feature"),
    ];
    let main = [Edit::Delete("Dir/b.txt"), Edit::Move(moved, "Dir/b.txt")];
    let theirs = commit_edits(instance, &feature, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let mine = commit_edits(instance, &main, "Main").await;
    if at_another_node_id {
        assert_ne!(
            node_id_at(instance, mine, "Dir/b.txt")
                .await
                .expect("the moved file on main"),
            node_id_at(instance, theirs, moved)
                .await
                .expect("the file on the feature branch"),
            "the branches hold the file at one node ID"
        );
    }
    (moved, theirs, mine)
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, one branch editing a file
/// and the file at the path the other moves it onto, resolved as theirs. At the moved file's path
/// alone, the other conflict stays as the merge left it. At both paths, in one call or one call
/// each, in either order, each file stays once, at its path with the merged branch's content and
/// its own file ID. The moved file is on the current branch's node, and the merge revision's delta
/// records its move with the edit, and no directory, which both parents hold, as added or moved,
/// whichever path is resolved first; the other file is on a node of its own.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_as_theirs_keep_each_file_once() {
    const CALLS: [&[&[&str]]; 5] = [
        &[&["Dir/a.txt"]],
        &[&["Dir/a.txt", "Dir/b.txt"]],
        &[&["Dir/b.txt", "Dir/a.txt"]],
        &[&["Dir/a.txt"], &["Dir/b.txt"]],
        &[&["Dir/b.txt"], &["Dir/a.txt"]],
    ];
    for calls in CALLS {
        run(
            "edits_at_both_ends_of_a_move_resolved_as_theirs_keep_each_file_once",
            &TREE,
            move |instance| async move {
                let context = format!("{calls:?}");
                let first = current(&instance).await;
                let file_ids = [
                    node_at(&instance, first, "Dir/a.txt").await.address.context,
                    node_at(&instance, first, "Dir/b.txt").await.address.context,
                ];
                let moved = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("the moved file");
                let (feature, main) = EDITS_AT_BOTH_ENDS;
                let (committed, before) = merge(&instance, &feature, &main).await;
                assert!(!committed, "the merge committed");
                for paths in calls {
                    resolve_to(&instance, paths, Side::Theirs).await;
                }
                if calls.concat().len() == 1 {
                    let after = working_tree(&instance.path);
                    for path in ["Dir/b.txt", "Dir/b.txt~base", "Dir/b.txt~mine"] {
                        assert_eq!(after.get(path), before.get(path), "{path}");
                    }
                    let (conflicts, files) = staged(&instance).await;
                    assert!(
                        conflicts.contains(&"Dir/b.txt".to_string()),
                        "{conflicts:?}"
                    );
                    assert!(files.contains(&"Dir/b.txt".to_string()), "{files:?}");
                    return;
                }
                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                assert_eq!(
                    [
                        node_at(&instance, merged, "Dir/a.txt")
                            .await
                            .address
                            .context,
                        node_at(&instance, merged, "Dir/b.txt")
                            .await
                            .address
                            .context,
                    ],
                    file_ids,
                    "{context}"
                );
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/a.txt").await.ok(),
                    Some(moved),
                    "{context}: the moved file is on the current branch's node"
                );
                assert_ne!(
                    node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                    Some(moved),
                    "{context}: the other file is on the current branch's node of the moved file"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_the_move_alone(&entries, "Dir/a.txt", true),
                    "{context}: the delta records no move of the moved file with its edit: \
                     {entries:?}"
                );
                assert!(
                    records_an_add(&entries, "Dir/b.txt"),
                    "{context}: the delta records no add of the other file: {entries:?}"
                );
                assert!(
                    !records_a_directory_placed(&entries),
                    "{context}: the delta records a directory, which both parents hold, as added \
                     or moved: {entries:?}"
                );
                let tree = working_tree(&instance.path);
                assert_eq!(
                    tree.get("Dir/a.txt"),
                    Some(&b"edited".to_vec()),
                    "{context}"
                );
                assert_eq!(
                    tree.get("Dir/b.txt"),
                    Some(&b"feature".to_vec()),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// Whether `entries`, a delta's ([`delta_entries`]), record the file at `path` as added.
fn records_an_add(entries: &[(u16, String, u16, bool)], path: &str) -> bool {
    entries.iter().any(|(action, held, _, file)| {
        *file && held == path && *action == change::FileAction::Add as u16
    })
}

/// Whether `entries`, a delta's ([`delta_entries`]), record any directory as added or moved.
fn records_a_directory_placed(entries: &[(u16, String, u16, bool)]) -> bool {
    entries.iter().any(|(action, _, _, file)| {
        !*file
            && (*action == change::FileAction::Add as u16
                || *action == change::FileAction::Move as u16)
    })
}

/// Whether `entries`, a delta's ([`delta_entries`]), record the directory at `path` as added.
fn records_a_directory_add(entries: &[(u16, String, u16, bool)], path: &str) -> bool {
    entries.iter().any(|(action, held, _, file)| {
        !*file && held == path && *action == change::FileAction::Add as u16
    })
}

/// The edits of the feature branch and of main in the merge
/// [`a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_both`] makes: one
/// branch edits a file, the other deletes it and moves another file onto its path.
const EDIT_AT_THE_REPLACED_PATH: ([Edit; 1], [Edit; 2]) = (
    [Edit::Write("Dir/b.txt", "feature")],
    [
        Edit::Delete("Dir/b.txt"),
        Edit::Move("Dir/a.txt", "Dir/b.txt"),
    ],
);

/// The merge of a branch editing a file into one that deleted it and moved another file onto its
/// path conflicts at that path alone and stages nothing at the path the moved file left. Resolved
/// there as theirs, the merge holds the merged branch's tree, each file under its own file ID: the
/// moved file back at the path it left on the current branch's node, and the edited file at its
/// path on a node of its own, and the merge revision's delta records the move back and the add.
/// So it is where the view leaves out the path the moved file left, where nothing is written there,
/// on a cherry-pick of the edit, and where the resolve names the directory as well as the path,
/// which it then resolves once.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_both() {
    const PATH: &[&str] = &["Dir/b.txt"];
    const DIRECTORY_AND_PATH: &[&str] = &["Dir", "Dir/b.txt"];
    for (left_out, picked, named) in [
        (false, None, PATH),
        (true, None, PATH),
        (false, Some(Picked::CherryPick), PATH),
        (true, Some(Picked::CherryPick), PATH),
        (false, None, DIRECTORY_AND_PATH),
        (true, None, DIRECTORY_AND_PATH),
    ] {
        run(
            "a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_both",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("Dir/a.txt left out: {left_out}, {picked:?}, {named:?}");
                let first = current(&instance).await;
                let file_ids = [
                    node_at(&instance, first, "Dir/a.txt").await.address.context,
                    node_at(&instance, first, "Dir/b.txt").await.address.context,
                ];
                let moved = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("the moved file");
                if left_out {
                    set_view(&mut instance, "/Dir/a.txt\n");
                }
                let (feature, main) = EDIT_AT_THE_REPLACED_PATH;
                create_branch(&instance, "feature").await;
                let theirs = commit_edits(&instance, &feature, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &main, "Main").await;
                if picked.is_some() {
                    cherry_pick(&instance, theirs, "Cherry-pick").await;
                } else {
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                }
                let (conflicts, _) = staged(&instance).await;
                assert_eq!(conflicts, ["Dir/b.txt"], "{context}");

                try_resolve_in(&instance, picked, Some(Side::Theirs), named)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let (_, files) = held(&instance, merged).await;
                assert_eq!(
                    files,
                    ["Dir/Sub/c.txt", "Dir/a.txt", "Dir/b.txt", "Top.txt"],
                    "{context}"
                );
                let mut held_ids = Vec::new();
                for path in ["Dir/a.txt", "Dir/b.txt"] {
                    let address = node_at(&instance, merged, path).await.address;
                    assert_eq!(
                        address,
                        node_at(&instance, theirs, path).await.address,
                        "{context}: {path} is not as the merged branch holds it"
                    );
                    held_ids.push(address.context);
                }
                assert_eq!(held_ids, file_ids, "{context}");
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/a.txt").await.ok(),
                    Some(moved),
                    "{context}: the moved file is on the current branch's node"
                );
                assert_ne!(
                    node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                    Some(moved),
                    "{context}: the edited file is on the current branch's node of the moved file"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_the_move_alone(&entries, "Dir/a.txt", false)
                        && records_an_add(&entries, "Dir/b.txt"),
                    "{context}: the delta records no move back and add: {entries:?}"
                );
                assert!(
                    !records_a_directory_add(&entries, "Dir"),
                    "{context}: the delta records Dir, which both parents hold, as added: \
                     {entries:?}"
                );
                let tree = working_tree(&instance.path);
                let moved_on_disk: Option<&[u8]> = (!left_out).then_some(b"Dir/a.txt");
                assert_eq!(
                    tree.get("Dir/a.txt").map(Vec::as_slice),
                    moved_on_disk,
                    "{context}"
                );
                assert_eq!(
                    tree.get("Dir/b.txt"),
                    Some(&b"feature".to_vec()),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A merge in which the merged branch deletes a file and moves another onto its path, with no
/// conflict there, held open by a conflict elsewhere, resolved as mine at every merged path, holds
/// the current branch's tree: each file at its path, with its content and file ID there, and no
/// file ID twice.
#[tokio::test(flavor = "multi_thread")]
async fn every_path_resolved_as_mine_after_the_merged_branch_moved_a_file_onto_another_keeps_both()
{
    run(
        "every_path_resolved_as_mine_after_the_merged_branch_moved_a_file_onto_another_keeps_both",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let feature = [
                Edit::Delete("Dir/b.txt"),
                Edit::Move("Dir/a.txt", "Dir/b.txt"),
                Edit::Write("Top.txt", "feature"),
            ];
            let main = [Edit::Write("Top.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let (conflicts, _) = staged(&instance).await;
            assert_eq!(conflicts, ["Top.txt"]);

            resolve_to(&instance, &[], Side::Mine).await;

            let merged = commit(&instance, "Merge").await.expect("the merge commits");
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            for path in ["Dir/a.txt", "Dir/b.txt", "Top.txt"] {
                assert_eq!(
                    node_at(&instance, merged, path).await.address.context,
                    node_at(&instance, first, path).await.address.context,
                    "{path}"
                );
            }
            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Dir/a.txt"), Some(&b"Dir/a.txt".to_vec()));
            assert_eq!(tree.get("Dir/b.txt"), Some(&b"Dir/b.txt".to_vec()));
        },
    )
    .await;
}

/// The merge, or the cherry-pick, of a branch editing a file into one that deleted it, moved
/// another file onto its path and added a new file at the path the moved file left conflicts at the
/// replaced path alone. Resolved there as theirs, the moved file can't go back to the path it left,
/// where the new file stands: it stays at the replaced path on the current branch's node, with its
/// file ID and the merged branch's content, as where both branches added a file at one path, and
/// the new file stays at its path, each file once.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_where_another_took_its_path_keeps_its_file_id()
 {
    for picked in [None, Some(Picked::CherryPick)] {
        run(
            "a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_where_another_took_its_path_keeps_its_file_id",
            &TREE,
            move |instance| async move {
                let context = format!("{picked:?}");
                let first = current(&instance).await;
                let moved = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("the moved file");
                let moved_id = node_at(&instance, first, "Dir/a.txt").await.address.context;
                let feature = [Edit::Write("Dir/b.txt", "feature")];
                let main = [
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                    Edit::Write("Dir/a.txt", "new"),
                ];
                create_branch(&instance, "feature").await;
                let theirs = commit_edits(&instance, &feature, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let mine = commit_edits(&instance, &main, "Main").await;
                if picked.is_some() {
                    cherry_pick(&instance, theirs, "Cherry-pick").await;
                } else {
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                }
                let (conflicts, _) = staged(&instance).await;
                assert_eq!(conflicts, ["Dir/b.txt"], "{context}");

                try_resolve_in(&instance, picked, Some(Side::Theirs), &["Dir/b.txt"])
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let kept = node_at(&instance, merged, "Dir/b.txt").await.address;
                assert_eq!(kept.context, moved_id, "{context}");
                assert_eq!(
                    kept.hash,
                    node_at(&instance, theirs, "Dir/b.txt").await.address.hash,
                    "{context}: the moved file doesn't hold the merged branch's content"
                );
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                    Some(moved),
                    "{context}"
                );
                assert_eq!(
                    node_at(&instance, merged, "Dir/a.txt").await.address,
                    node_at(&instance, mine, "Dir/a.txt").await.address,
                    "{context}"
                );
                let tree = working_tree(&instance.path);
                assert_eq!(tree.get("Dir/a.txt"), Some(&b"new".to_vec()), "{context}");
                assert_eq!(
                    tree.get("Dir/b.txt"),
                    Some(&b"feature".to_vec()),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A merge in which the merged branch deletes a file, moves another onto its path and adds a new
/// file at the path the moved file left, with no conflict there, held open by a conflict
/// elsewhere. The replaced path resolved as mine holds the current branch's file there with its own
/// file ID and content, as before the merge, and no file ID twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_the_merged_branch_moved_a_file_onto_resolved_as_mine_where_another_took_its_path_keeps_the_current_file()
 {
    run(
        "a_path_the_merged_branch_moved_a_file_onto_resolved_as_mine_where_another_took_its_path_keeps_the_current_file",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let feature = [
                Edit::Delete("Dir/b.txt"),
                Edit::Move("Dir/a.txt", "Dir/b.txt"),
                Edit::Write("Dir/a.txt", "new"),
                Edit::Write("Top.txt", "feature"),
            ];
            let main = [Edit::Write("Top.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let (conflicts, _) = staged(&instance).await;
            assert_eq!(conflicts, ["Top.txt"]);

            resolve_to(&instance, &["Dir/b.txt", "Top.txt"], Side::Mine).await;

            let merged = commit(&instance, "Merge").await.expect("the merge commits");
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            assert_eq!(
                node_at(&instance, merged, "Dir/b.txt").await.address,
                node_at(&instance, first, "Dir/b.txt").await.address
            );
            assert_eq!(
                working_tree(&instance.path).get("Dir/b.txt"),
                Some(&b"Dir/b.txt".to_vec())
            );
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, the path the moved file left
/// resolved as mine or as the working tree holds it, which holds nothing there, then both paths
/// resolved as theirs in one call, or every merged path: the call settles both ends to one side, so
/// it goes through, and each file stays once, as the merged branch holds it, the moved file on the
/// current branch's node.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_as_theirs_in_one_call_after_another_resolve_keep_each_file_once()
 {
    const CALLS: [(Option<Side>, &[&str]); 4] = [
        (Some(Side::Mine), &["Dir/a.txt", "Dir/b.txt"]),
        (Some(Side::Mine), &[]),
        (None, &["Dir/b.txt", "Dir/a.txt"]),
        (None, &[]),
    ];
    for (earlier, paths) in CALLS {
        run(
            "edits_at_both_ends_of_a_move_resolved_as_theirs_in_one_call_after_another_resolve_keep_each_file_once",
            &TREE,
            move |instance| async move {
                let context = format!("{earlier:?}, then {paths:?} as theirs");
                let first = current(&instance).await;
                let moved = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("the moved file");
                let (feature, main) = EDITS_AT_BOTH_ENDS;
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                try_resolve_in(&instance, None, earlier, &["Dir/a.txt"])
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the first resolve failed: {err:?}"));

                try_resolve_to(&instance, paths, Side::Theirs)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                for path in ["Dir/a.txt", "Dir/b.txt"] {
                    assert_eq!(
                        node_at(&instance, merged, path).await.address.context,
                        node_at(&instance, first, path).await.address.context,
                        "{context}: {path}"
                    );
                }
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/a.txt").await.ok(),
                    Some(moved),
                    "{context}: the moved file is on the current branch's node"
                );
                let tree = working_tree(&instance.path);
                assert_eq!(tree.get("Dir/a.txt"), Some(&b"edited".to_vec()), "{context}");
                assert_eq!(tree.get("Dir/b.txt"), Some(&b"feature".to_vec()), "{context}");
            },
        )
        .await;
    }
}

/// The merge [`a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_both`]
/// makes stages nothing at the path the moved file left. A file written there by hand is local
/// work: the resolve as theirs, which puts the moved file back there, refuses before it writes
/// anything, and the working tree and the staged revision stay as they were. Where the view leaves
/// that path out, the resolve neither checks nor touches the file there: it stages the moved file
/// back there in the staged tree alone, on the current branch's node, and the merge revision's
/// delta records the move back and the other file's add.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_local_work_where_it_left()
 {
    for left_out in [false, true] {
        run(
            "a_file_moved_onto_one_the_merged_branch_edited_resolved_as_theirs_keeps_local_work_where_it_left",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("left out: {left_out}");
                let (feature, main) = EDIT_AT_THE_REPLACED_PATH;
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                let mine = current(&instance).await;
                if left_out {
                    set_view(&mut instance, "/Dir/a.txt\n");
                }
                write(&instance, "Dir/a.txt", "written by hand");
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_to(&instance, &["Dir/b.txt"], Side::Theirs).await;

                if left_out {
                    resolved
                        .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));
                    assert_eq!(
                        working_tree(&instance.path).get("Dir/a.txt"),
                        Some(&b"written by hand".to_vec()),
                        "{context}"
                    );
                    let staged = staged_revision(&instance).await;
                    assert_eq!(
                        node_id_at(&instance, staged, "Dir/a.txt").await.ok(),
                        node_id_at(&instance, mine, "Dir/b.txt").await.ok(),
                        "{context}: the moved file is back on the current branch's node"
                    );
                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the commit failed: {err:?}"));
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        records_the_move_alone(&entries, "Dir/a.txt", false)
                            && records_an_add(&entries, "Dir/b.txt"),
                        "{context}: the delta records no move back and add: {entries:?}"
                    );
                } else {
                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                }
            },
        )
        .await;
    }
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, resolved as theirs at the
/// path the moved file replaced alone, stages that path as the merged branch holds it, resolved,
/// with its content in the working tree.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_as_theirs_at_the_replaced_path_alone_stage_it() {
    run(
        "edits_at_both_ends_of_a_move_resolved_as_theirs_at_the_replaced_path_alone_stage_it",
        &TREE,
        |instance| async move {
            let (feature, main) = EDITS_AT_BOTH_ENDS;
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");

            resolve_to(&instance, &["Dir/b.txt"], Side::Theirs).await;

            let node = node_at(&instance, staged_revision(&instance).await, "Dir/b.txt").await;
            assert!(
                node.is_staged_merge_theirs() && node.is_staged_merge_resolved(),
                "{node:?}"
            );
            assert_eq!(
                working_tree(&instance.path).get("Dir/b.txt"),
                Some(&b"feature".to_vec())
            );
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes stages the moved file's path
/// as a deleted conflict. A file written there by hand is local work: a resolve as theirs at the
/// replaced path alone, which writes the moved file there, refuses and writes and stages nothing.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_at_the_replaced_path_keep_a_file_written_by_hand() {
    run(
        "edits_at_both_ends_of_a_move_resolved_at_the_replaced_path_keep_a_file_written_by_hand",
        &TREE,
        |instance| async move {
            let (feature, main) = EDITS_AT_BOTH_ENDS;
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/a.txt", "written by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_to(&instance, &["Dir/b.txt"], Side::Theirs).await;

            assert!(
                resolved
                    .as_ref()
                    .is_err_and(|err| err.is_local_modifications()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, or the cherry-pick of the
/// merged branch's edits, its two ends resolved one after the other to different sides: as theirs,
/// which keeps the moved file at the path it left and the merged branch's file at the path the move
/// replaced, and as mine or as the working tree holds it, which keeps the moved file where the
/// current branch moved it. So it is whichever path comes first, and where the path the move
/// replaced is resolved as theirs and then again there as mine. So it is too where the branches
/// hold the moved file at different node IDs, for the path the file left as theirs and the other as
/// mine or as the working tree holds it. The later resolve would keep the file twice, drop it, or
/// undo the earlier resolve, so it is refused before it writes anything: the working tree and the
/// staged revision stay as the earlier resolve left them.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_to_different_sides_refuse_the_later_resolve() {
    type Resolve = (&'static str, Option<Side>);
    const ORDERS: [(bool, Resolve, Resolve); 12] = [
        (
            false,
            ("Dir/a.txt", Some(Side::Theirs)),
            ("Dir/b.txt", Some(Side::Mine)),
        ),
        (
            false,
            ("Dir/a.txt", Some(Side::Theirs)),
            ("Dir/b.txt", None),
        ),
        (
            false,
            ("Dir/b.txt", Some(Side::Mine)),
            ("Dir/a.txt", Some(Side::Theirs)),
        ),
        (
            false,
            ("Dir/b.txt", None),
            ("Dir/a.txt", Some(Side::Theirs)),
        ),
        (
            false,
            ("Dir/b.txt", Some(Side::Theirs)),
            ("Dir/a.txt", Some(Side::Mine)),
        ),
        (
            false,
            ("Dir/a.txt", Some(Side::Mine)),
            ("Dir/b.txt", Some(Side::Theirs)),
        ),
        (
            false,
            ("Dir/a.txt", None),
            ("Dir/b.txt", Some(Side::Theirs)),
        ),
        (
            false,
            ("Dir/b.txt", Some(Side::Theirs)),
            ("Dir/b.txt", Some(Side::Mine)),
        ),
        (
            true,
            ("Dir/new.txt", Some(Side::Theirs)),
            ("Dir/b.txt", Some(Side::Mine)),
        ),
        (
            true,
            ("Dir/new.txt", Some(Side::Theirs)),
            ("Dir/b.txt", None),
        ),
        (
            true,
            ("Dir/b.txt", Some(Side::Mine)),
            ("Dir/new.txt", Some(Side::Theirs)),
        ),
        (
            true,
            ("Dir/b.txt", None),
            ("Dir/new.txt", Some(Side::Theirs)),
        ),
    ];
    let mut failures = Vec::new();
    for picked in [None, Some(Picked::CherryPick)] {
        for (at_another_node_id, earlier, later) in ORDERS {
            failures.extend(
                run(
                    "edits_at_both_ends_of_a_move_resolved_to_different_sides_refuse_the_later_resolve",
                    &TREE,
                    move |instance| async move {
                        let context = format!(
                            "{earlier:?}, then {later:?}, at another node ID: \
                             {at_another_node_id}, {picked:?}"
                        );
                        let (_, theirs, _) =
                            commit_edits_at_both_ends(&instance, at_another_node_id).await;
                        if picked.is_some() {
                            cherry_pick(&instance, theirs, "Cherry-pick").await;
                        } else {
                            assert!(
                                !merge_branch(&instance, "feature").await,
                                "{context}: the merge committed"
                            );
                        }
                        if earlier.1.is_none() {
                            write(&instance, earlier.0, "edited by hand");
                        }
                        if let Err(err) =
                            try_resolve_in(&instance, picked, earlier.1, &[earlier.0]).await
                        {
                            return vec![format!("{context}: the earlier resolve failed: {err:?}")];
                        }
                        if later.1.is_none() {
                            write(&instance, later.0, "edited by hand");
                        }
                        let (tree, staged_before) = (
                            working_tree(&instance.path),
                            staged_revision(&instance).await,
                        );

                        let resolved = try_resolve_in(&instance, picked, later.1, &[later.0]).await;

                        let mut failures = Vec::new();
                        if !resolved
                            .as_ref()
                            .is_err_and(|(not_supported, _)| *not_supported)
                        {
                            failures.push(format!(
                                "{context}: the later resolve answered {resolved:?}"
                            ));
                        }
                        if working_tree(&instance.path) != tree {
                            failures.push(format!("{context}: the working tree changed"));
                        }
                        if staged_revision(&instance).await != staged_before {
                            failures.push(format!("{context}: the staged revision changed"));
                        }
                        failures
                    },
                )
                .await,
            );
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// How a test reopens a conflict a resolve settled ([`reopen`]).
#[derive(Clone, Copy, Debug)]
enum Reopen {
    /// Marks the conflict unresolved again.
    Unresolve,
    /// Restarts the conflict.
    Restart,
}

/// Reopens the conflict at `path` of the merge in progress as `how` says.
async fn reopen(instance: &Instance, how: Reopen, path: &str) {
    let named = named_all(instance, &[path]);
    let (repository, token) = (instance.repository.clone(), &instance.write_token);
    match how {
        Reopen::Unresolve => {
            branch::merge::merge_unresolve(
                repository,
                token,
                named,
                branch::merge::MergeType::BranchMerge,
            )
            .await
        }
        Reopen::Restart => branch::merge::merge_restart(repository, token, named).await,
    }
    .unwrap_or_else(|err| panic!("Failed to reopen {path} by {how:?}: {err:?}"));
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, the path the move replaced
/// resolved as theirs, which moves the current branch's node of the moved file to the path it left
/// and puts the merged branch's file at the path on a node of its own, and then either path
/// unresolved or restarted. Neither puts the merge's nodes back, so a resolve as mine of either
/// path would keep the moved file twice or write it under the other file's ID: it is refused
/// before it writes anything, until the merge is aborted, and the working tree and the staged
/// revision stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_mine_after_a_resolve_as_theirs_that_moved_nodes_and_a_reopen_is_refused() {
    let mut failures = Vec::new();
    for how in [Reopen::Unresolve, Reopen::Restart] {
        for reopened in ["Dir/b.txt", "Dir/a.txt"] {
            for later in ["Dir/a.txt", "Dir/b.txt"] {
                failures.extend(
                    run(
                        "a_resolve_as_mine_after_a_resolve_as_theirs_that_moved_nodes_and_a_reopen_is_refused",
                        &TREE,
                        move |instance| async move {
                            let context = format!("{how:?} {reopened}, then {later} as mine");
                            commit_edits_at_both_ends(&instance, false).await;
                            assert!(
                                !merge_branch(&instance, "feature").await,
                                "{context}: the merge committed"
                            );
                            resolve_to(&instance, &["Dir/b.txt"], Side::Theirs).await;
                            reopen(&instance, how, reopened).await;
                            let (tree, staged_before) = (
                                working_tree(&instance.path),
                                staged_revision(&instance).await,
                            );

                            let resolved = try_resolve_to(&instance, &[later], Side::Mine).await;

                            let mut failures = Vec::new();
                            if !resolved.as_ref().is_err_and(|err| err.is_not_supported()) {
                                failures.push(format!("{context}: the resolve answered {resolved:?}"));
                            }
                            if working_tree(&instance.path) != tree {
                                failures.push(format!("{context}: the working tree changed"));
                            }
                            if staged_revision(&instance).await != staged_before {
                                failures.push(format!("{context}: the staged revision changed"));
                            }
                            failures
                        },
                    )
                    .await,
                );
            }
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, the path the moved file left
/// resolved as theirs, which keeps the file there on the merge's node, then the path it was moved
/// onto resolved as the working tree holds it. The current branch holds its node of the file at
/// that path under the same parent and name as the staged tree, and the merged branch holds it at
/// the other path, so the keep-once check reads past its fast path for an unmoved file and refuses
/// the resolve, which would keep the file at both paths, before it writes anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_of_a_file_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path()
 {
    run(
        "a_plain_resolve_of_a_file_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path",
        &TREE,
        |instance| async move {
            commit_edits_at_both_ends(&instance, false).await;
            assert!(
                !merge_branch(&instance, "feature").await,
                "the merge committed"
            );
            resolve_to(&instance, &["Dir/a.txt"], Side::Theirs).await;
            write(&instance, "Dir/b.txt", "edited by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_plainly(&instance, &["Dir/b.txt"]).await;

            assert!(
                resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// [`a_plain_resolve_of_a_file_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path`]
/// with the move one of a directory: the current branch deletes `Dir/Zub` and moves `Dir/Sub` onto
/// it, the merged branch edits the file in both. The file keeps its node, its parent node and its
/// name in both branches, but the merged branch holds it below the directory's other path, so the
/// keep-once check reads past its fast path for an unmoved file and refuses the plain resolve that
/// would keep the file at both paths, before it writes anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_below_a_directory_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path()
 {
    const TREE_WITH_ZUB: [&str; 3] = ["Dir/Sub/c.txt", "Dir/Zub/c.txt", "Top.txt"];
    run(
        "a_plain_resolve_below_a_directory_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path",
        &TREE_WITH_ZUB,
        |instance| async move {
            let feature = [
                Edit::Write("Dir/Sub/c.txt", "edited"),
                Edit::Write("Dir/Zub/c.txt", "feature"),
            ];
            let main = [Edit::Delete("Dir/Zub"), Edit::Move("Dir/Sub", "Dir/Zub")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let (conflicts, _) = staged(&instance).await;
            assert_eq!(conflicts, ["Dir/Sub/c.txt", "Dir/Zub/c.txt"]);
            resolve_to(&instance, &["Dir/Sub/c.txt"], Side::Theirs).await;
            write(&instance, "Dir/Zub/c.txt", "edited by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_plainly(&instance, &["Dir/Zub/c.txt"]).await;

            assert!(
                resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// [`a_plain_resolve_of_a_file_the_branches_hold_at_different_paths_is_checked_past_the_unmoved_fast_path`]
/// in a merge of diverged history, as a sync makes it, whose first parent is the branch latest the
/// remote answers, with the edits, and whose second is the current revision, with the move. The
/// path the moved file left resolved to the first parent, then the path it was moved onto resolved
/// as the working tree holds it, is refused before it writes anything: the keep-once check reads
/// the side merged in, not the current revision twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_in_a_merge_of_diverged_history_is_checked_against_the_side_merged_in() {
    run(
        "a_plain_resolve_in_a_merge_of_diverged_history_is_checked_against_the_side_merged_in",
        &TREE,
        |instance| async move {
            let (feature, main) = EDITS_AT_BOTH_ENDS;
            create_branch(&instance, "upstream").await;
            let latest = commit_edits(&instance, &feature, "Upstream").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_edits(&instance, &main, "Local").await;
            merge_diverged(&instance, local, latest).await;
            let (conflicts, _) = staged(&instance).await;
            assert_eq!(conflicts, ["Dir/a.txt", "Dir/b.txt"]);
            resolve_to(&instance, &["Dir/a.txt"], Side::Mine).await;
            write(&instance, "Dir/b.txt", "edited by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_plainly(&instance, &["Dir/b.txt"]).await;

            assert!(
                resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, both paths written by hand
/// and resolved as the working tree holds them in one call. That keeps the moved file's conflict
/// at the path it left and the current branch's node of it at the path it was moved to, so the
/// staged revision would hold the file twice, and the resolve is refused before it writes
/// anything: the working tree and the staged revision stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_plainly_in_one_call_are_refused() {
    run(
        "edits_at_both_ends_of_a_move_resolved_plainly_in_one_call_are_refused",
        &TREE,
        |instance| async move {
            let (feature, main) = EDITS_AT_BOTH_ENDS;
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/a.txt", "edited by hand");
            write(&instance, "Dir/b.txt", "edited by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_plainly(&instance, &["Dir/a.txt", "Dir/b.txt"]).await;

            assert!(
                resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, the path the move replaced
/// resolved as mine, before or after the path the file left was resolved, and then the path the
/// file left resolved as theirs, again where it was resolved before: the resolve as theirs would
/// keep the file at the path the current branch moved it away from while the current branch's
/// node holds it at the other, so it is refused before it writes anything, and the working tree
/// and the staged revision stay as they were. So it is where the branches hold the moved file at
/// one node ID and where they hold it at different ones.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_again_as_theirs_after_the_other_end_as_mine_are_refused()
 {
    type Step = (bool, Side);
    const SEQUENCES: [&[Step]; 3] = [
        &[(false, Side::Mine), (true, Side::Mine)],
        &[
            (true, Side::Theirs),
            (true, Side::Mine),
            (false, Side::Mine),
        ],
        &[(true, Side::Mine), (false, Side::Mine)],
    ];
    let mut failures = Vec::new();
    for at_another_node_id in [false, true] {
        for earlier in SEQUENCES {
            failures.extend(
                run(
                    "edits_at_both_ends_of_a_move_resolved_again_as_theirs_after_the_other_end_as_mine_are_refused",
                    &TREE,
                    move |instance| async move {
                        let context =
                            format!("{earlier:?}, at another node ID: {at_another_node_id}");
                        let (moved, _, _) =
                            commit_edits_at_both_ends(&instance, at_another_node_id).await;
                        assert!(
                            !merge_branch(&instance, "feature").await,
                            "{context}: the merge committed"
                        );
                        for &(at_moved, side) in earlier {
                            let path = if at_moved { moved } else { "Dir/b.txt" };
                            if let Err(err) = try_resolve_to(&instance, &[path], side).await {
                                return vec![format!(
                                    "{context}: the resolve of {path} as {side:?} failed: {err:?}"
                                )];
                            }
                        }
                        let (tree, staged_before) = (
                            working_tree(&instance.path),
                            staged_revision(&instance).await,
                        );

                        let resolved = try_resolve_to(&instance, &[moved], Side::Theirs).await;

                        let mut failures = Vec::new();
                        if !resolved.as_ref().is_err_and(|err| err.is_not_supported()) {
                            failures.push(format!(
                                "{context}: the resolve as theirs answered {resolved:?}"
                            ));
                        }
                        if working_tree(&instance.path) != tree {
                            failures.push(format!("{context}: the working tree changed"));
                        }
                        if staged_revision(&instance).await != staged_before {
                            failures.push(format!("{context}: the staged revision changed"));
                        }
                        failures
                    },
                )
                .await,
            );
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes where the branches hold the
/// moved file at different node IDs, both paths resolved as theirs in one call, in either order of
/// the paths. No read of a node ID finds the moved file in the merged branch from the path it was
/// moved onto, so the resolve there keeps the current branch's file ID, while the resolve of the
/// path the file left keeps it there too: the call would keep one file ID at two paths, so it is
/// refused before it writes anything, and the working tree and the staged revision stay as the
/// merge left them.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_at_different_node_ids_resolved_as_theirs_in_one_call_are_refused()
 {
    const CALLS: [[&str; 2]; 2] = [["Dir/new.txt", "Dir/b.txt"], ["Dir/b.txt", "Dir/new.txt"]];
    for paths in CALLS {
        run(
            "edits_at_both_ends_of_a_move_at_different_node_ids_resolved_as_theirs_in_one_call_are_refused",
            &TREE,
            move |instance| async move {
                commit_edits_at_both_ends(&instance, true).await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{paths:?}: the merge committed"
                );
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_to(&instance, &paths, Side::Theirs).await;

                assert!(
                    resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                    "{paths:?}: {resolved:?}"
                );
                assert_eq!(working_tree(&instance.path), tree, "{paths:?}");
                assert_eq!(
                    staged_revision(&instance).await,
                    staged_before,
                    "{paths:?}"
                );
            },
        )
        .await;
    }
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, both paths resolved as mine
/// in one call: the moved file stays once, where the current branch moved it, and the merge
/// commits.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_as_mine_in_one_call_keep_each_file_once() {
    run(
        "edits_at_both_ends_of_a_move_resolved_as_mine_in_one_call_keep_each_file_once",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let file_id = node_at(&instance, first, "Dir/a.txt").await.address.context;
            let moved = node_id_at(&instance, first, "Dir/a.txt")
                .await
                .expect("the moved file");
            let (feature, main) = EDITS_AT_BOTH_ENDS;
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let mine = current(&instance).await;

            resolve_to(&instance, &["Dir/a.txt", "Dir/b.txt"], Side::Mine).await;
            let merged = commit(&instance, "Merge").await.expect("the merge commits");

            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Dir/a.txt"), None);
            assert_eq!(tree.get("Dir/b.txt"), Some(&b"Dir/a.txt".to_vec()));
            let (_, files) = held(&instance, merged).await;
            assert_eq!(files, ["Dir/Sub/c.txt", "Dir/b.txt", "Top.txt"]);
            assert_eq!(
                node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                Some(moved),
                "the moved file is on the current branch's node"
            );
            assert_eq!(
                node_at(&instance, merged, "Dir/b.txt").await.address,
                node_at(&instance, mine, "Dir/b.txt").await.address
            );
            assert_eq!(
                node_at(&instance, merged, "Dir/b.txt")
                    .await
                    .address
                    .context,
                file_id
            );
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, which leaves the moved file's
/// path absent from the working tree, resolved there as the working tree holds it, after the path
/// the file was moved onto is resolved as mine or as the working tree holds it, or with that path in
/// one call: the resolve stages the deletion at the path the file left and keeps the file once,
/// where the current branch moved it, and the merge commits.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_plainly_where_one_is_absent_keep_each_file_once() {
    type Resolve = Option<(&'static str, Option<Side>)>;
    const ORDERS: [(Resolve, &[&str]); 3] = [
        (Some(("Dir/b.txt", Some(Side::Mine))), &["Dir/a.txt"]),
        (Some(("Dir/b.txt", None)), &["Dir/a.txt"]),
        (None, &["Dir/a.txt", "Dir/b.txt"]),
    ];
    for (earlier, later) in ORDERS {
        run(
            "edits_at_both_ends_of_a_move_resolved_plainly_where_one_is_absent_keep_each_file_once",
            &TREE,
            move |instance| async move {
                let context = format!("{earlier:?}, then {later:?}");
                let first = current(&instance).await;
                let file_id = node_at(&instance, first, "Dir/a.txt").await.address.context;
                let moved = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("the moved file");
                let (feature, main) = EDITS_AT_BOTH_ENDS;
                let (committed, tree) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                assert_eq!(tree.get("Dir/a.txt"), None, "{context}");
                if let Some((path, side)) = earlier {
                    resolve_conflict(&instance, path, side).await;
                } else {
                    write(&instance, "Dir/b.txt", "Top.txt");
                }

                try_resolve_plainly(&instance, later)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let (_, files) = held(&instance, merged).await;
                assert!(
                    files.contains(&"Dir/b.txt".to_string())
                        && !files.contains(&"Dir/a.txt".to_string()),
                    "{context}: {files:?}"
                );
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                    Some(moved),
                    "{context}: the moved file is on the current branch's node"
                );
                assert_eq!(
                    node_at(&instance, merged, "Dir/b.txt")
                        .await
                        .address
                        .context,
                    file_id,
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A resolve of every merged path, or of the paths named, where resolving the last of them as theirs
/// removes the current branch's file and that file holds local work, refuses before it writes
/// anything. The working tree and the staged revision stay as the merge left them, the conflicts
/// resolved before it included.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_resolve_of_several_paths_writes_and_stages_nothing() {
    const NAMED: [&[&str]; 2] = [&["Top.txt", "Dir/b.txt", "Dir/z.txt"], &[]];
    for named in NAMED {
        run(
            "a_refused_resolve_of_several_paths_writes_and_stages_nothing",
            &TREE,
            move |instance| async move {
                let feature = [
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/z.txt", "feature"),
                    Edit::Write("Dir/b.txt", "feature"),
                    Edit::Write("Top.txt", "feature"),
                ];
                let main = [
                    Edit::Write("Dir/a.txt", "main"),
                    Edit::Write("Dir/b.txt", "main"),
                    Edit::Write("Top.txt", "main"),
                ];
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "the merge committed");
                let (conflicts, _) = staged(&instance).await;
                assert_eq!(conflicts, ["Dir/b.txt", "Dir/z.txt", "Top.txt"]);
                write(&instance, "Dir/a.txt", "local");
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_to(&instance, named, Side::Theirs).await;

                let context = format!("{named:?}");
                assert!(
                    resolved
                        .as_ref()
                        .is_err_and(|err| err.is_local_modifications()),
                    "{context}: {resolved:?}"
                );
                assert_eq!(working_tree(&instance.path), tree, "{context}");
                assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
            },
        )
        .await;
    }
}

/// The edits of a branch that replaces the directory `Dir/Sub` with a file and edits `Top.txt`.
const SUB_REPLACED_BY_FILE: [Edit; 3] = [
    Edit::Delete("Dir/Sub"),
    Edit::Write("Dir/Sub", "feature"),
    Edit::Write("Top.txt", "feature"),
];

/// The edits of a branch that edits a file in `Dir/Sub`, which [`SUB_REPLACED_BY_FILE`] replaces,
/// and `Top.txt`.
const SUB_FILE_EDITED: [Edit; 2] = [
    Edit::Write("Dir/Sub/c.txt", "main"),
    Edit::Write("Top.txt", "main"),
];

/// A resolve as theirs of a merge or a cherry-pick, of a conflicted file and then of a path where
/// the merged branch replaced a directory with a file, or a file with a directory, and the current
/// branch edited it, refuses where the working tree's directory or file at that path, which the
/// resolve replaces, holds local work, and writes and stages nothing: the file resolved first keeps
/// what the working tree holds, as does the replaced path, and the staged revision stays as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_resolve_replacing_a_directory_or_a_file_writes_and_stages_nothing() {
    const CASES: [(&[Edit], &[Edit], &str, &str); 2] = [
        (
            &SUB_REPLACED_BY_FILE,
            &SUB_FILE_EDITED,
            "Dir/Sub",
            "Dir/Sub/c.txt",
        ),
        (
            &[
                Edit::Delete("Dir/a.txt"),
                Edit::Write("Dir/a.txt/new.txt", "feature"),
                Edit::Write("Top.txt", "feature"),
            ],
            &[
                Edit::Write("Dir/a.txt", "main"),
                Edit::Write("Top.txt", "main"),
            ],
            "Dir/a.txt",
            "Dir/a.txt",
        ),
    ];
    for (feature, main, replaced, edited) in CASES {
        for picks in [false, true] {
            run(
                "a_refused_resolve_replacing_a_directory_or_a_file_writes_and_stages_nothing",
                &TREE,
                move |instance| async move {
                    let context = format!("{feature:?} into {main:?}, cherry-picked: {picks}");
                    create_branch(&instance, "feature").await;
                    let picked = commit_edits(&instance, feature, "Feature").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let before = commit_edits(&instance, main, "Main").await;
                    let committed = if picks {
                        cherry_pick(&instance, picked, "Cherry-pick").await;
                        current(&instance).await != before
                    } else {
                        merge_branch(&instance, "feature").await
                    };
                    assert!(!committed, "{context}: the operation committed");
                    write(&instance, edited, "local");
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let named = named_all(&instance, &["Top.txt", replaced]);
                    let (repository, token) = (instance.repository.clone(), &instance.write_token);
                    let resolved = if picks {
                        lore_revision::revision::cherry_pick::cherry_pick_resolve_theirs_boxed(
                            repository, token, named,
                        )
                        .await
                    } else {
                        branch::merge::merge_resolve_theirs(repository, token, named).await
                    };

                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                },
            )
            .await;
        }
    }
}

/// [`commit`]s what `instance` holds staged through a provider that reads its working tree and fails
/// each lookup of `path` after the first ([`TestFilesystemProvider::describing_once`]).
async fn commit_describing_once(
    instance: &Instance,
    path: &str,
    message: &str,
) -> Result<Hash, CommitError> {
    let provider = TestFilesystemProvider::reading(&instance.path).describing_once(path);
    lore_revision::commit::commit_boxed(
        context_over(&instance.repository, Arc::new(provider)),
        &instance.write_token,
        CommitOptions::new(message.to_string()),
    )
    .await
}

/// A conflict where the merged branch replaced a directory with a file and the current branch edited
/// a file in it, resolved as theirs, commits the merged branch's file there with its file ID,
/// where the view includes the path and where it leaves it out after the merge. Where the working
/// tree still holds the directory the view leaves out, with local work in it, the resolve neither
/// checks nor removes it, also where the view's rule names the directory alone, with or without a
/// rule including a file below it. Where such a rule leaves out a directory the working tree no
/// longer holds, the resolve writes the file, which the view includes. Where the working tree keeps
/// the directory, the commit reads the path at most once: it keeps the file also where a second
/// lookup of the path would fail.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_replacing_a_directory_keeps_its_file_id_with_or_without_the_view() {
    // The view set after the merge, if any, the directory the test removes from the working tree,
    // and whether the commit runs through a provider that fails each lookup of `Dir/Sub` after the
    // first; where the test removes no directory, `Dir/Sub` stays with local work in it.
    const ROWS: [(Option<&str>, Option<&str>, bool); 8] = [
        (None, None, false),
        (Some("/Dir\n"), Some("Dir"), false),
        (Some("/Dir\n"), None, false),
        (Some("/Dir/Sub/\n"), None, false),
        (Some("/Dir/Sub/\n"), None, true),
        (Some("/Dir/Sub/\n!/Dir/Sub/keep.txt\n"), None, false),
        (Some("/Dir/Sub/\n!/Dir/Sub/keep.txt\n"), None, true),
        (Some("/Dir/Sub/\n"), Some("Dir/Sub"), false),
    ];
    for (view, removed, describing_once) in ROWS {
        run(
            "a_file_replacing_a_directory_keeps_its_file_id_with_or_without_the_view",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!(
                    "view: {view:?}, removed: {removed:?}, describing once: {describing_once}"
                );
                create_branch(&instance, "feature").await;
                let theirs = commit_edits(&instance, &SUB_REPLACED_BY_FILE, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &SUB_FILE_EDITED, "Main").await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{context}: the merge committed"
                );
                if let Some(view) = view {
                    set_view(&mut instance, view);
                    match removed {
                        Some(directory) => remove_directory(&instance, directory),
                        None => write(&instance, "Dir/Sub/c.txt", "local"),
                    }
                }

                resolve_to(&instance, &["Top.txt", "Dir/Sub"], Side::Theirs).await;

                let tree = working_tree(&instance.path);
                if view.is_some() && removed.is_none() {
                    assert_eq!(
                        tree.get("Dir/Sub/c.txt"),
                        Some(&b"local".to_vec()),
                        "{context}"
                    );
                }
                if removed == Some("Dir/Sub") {
                    assert_eq!(tree.get("Dir/Sub"), Some(&b"feature".to_vec()), "{context}");
                }
                let merged = if describing_once {
                    commit_describing_once(&instance, "Dir/Sub", "Merge").await
                } else {
                    commit(&instance, "Merge").await
                }
                .expect("the merge commits");
                let kept = node_at(&instance, merged, "Dir/Sub").await;
                assert!(kept.is_file(), "{context}");
                assert_eq!(
                    kept.address,
                    node_at(&instance, theirs, "Dir/Sub").await.address,
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A resolve as theirs of a conflict where the merged branch replaced a directory with a file, under
/// a view whose rule names the directory alone while the working tree holds it with local work in
/// it, through a provider that cannot describe the path, is refused before it writes anything: it
/// removes, writes and stages nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_that_cannot_describe_a_replaced_directory_writes_nothing() {
    run(
        "a_resolve_that_cannot_describe_a_replaced_directory_writes_nothing",
        &TREE,
        |instance| async move {
            let mut instance = instance;
            let (committed, _) = merge(&instance, &SUB_REPLACED_BY_FILE, &SUB_FILE_EDITED).await;
            assert!(!committed, "the merge committed");
            set_view(&mut instance, "/Dir/Sub/\n");
            write(&instance, "Dir/Sub/c.txt", "local");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );
            let provider = TestFilesystemProvider::reading(&instance.path)
                .with_failing_file_infos(&["Dir/Sub"]);
            let removed = provider.removed.clone();

            let resolved = branch::merge::merge_resolve_theirs(
                context_over(&instance.repository, Arc::new(provider)),
                &instance.write_token,
                named_all(&instance, &["Top.txt", "Dir/Sub"]),
            )
            .await;

            assert!(
                resolved.as_ref().is_err_and(|err| err.is_internal()),
                "{resolved:?}"
            );
            assert!(removed.lock().is_empty(), "removed {:?}", removed.lock());
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// A resolve as mine of conflicted files and then of a path where the merged branch replaced a
/// directory with a file and the merge took the file cleanly refuses where the working tree's file
/// holds local work, and writes and stages nothing; without the edit it puts the current branch's
/// directory back.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_mine_putting_a_directory_back_checks_the_file_first() {
    for edited in [true, false] {
        run(
            "a_resolve_as_mine_putting_a_directory_back_checks_the_file_first",
            &TREE,
            move |instance| async move {
                let context = format!("edited: {edited}");
                let feature = [
                    Edit::Delete("Dir/Sub"),
                    Edit::Write("Dir/Sub", "feature"),
                    Edit::Write("Dir/Aa.txt", "feature"),
                    Edit::Write("Top.txt", "feature"),
                ];
                let main = [
                    Edit::Write("Dir/Aa.txt", "main"),
                    Edit::Write("Top.txt", "main"),
                ];
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                if edited {
                    write(&instance, "Dir/Sub", "local");
                }
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved =
                    try_resolve_to(&instance, &["Dir/Aa.txt", "Top.txt", "Dir/Sub"], Side::Mine)
                        .await;

                if edited {
                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                } else {
                    resolved.expect("Failed to resolve");
                    let tree = working_tree(&instance.path);
                    assert_eq!(
                        tree.get("Dir/Sub/c.txt"),
                        Some(&b"Dir/Sub/c.txt".to_vec()),
                        "{context}: {tree:?}"
                    );
                    assert_eq!(tree.get("Dir/Aa.txt"), Some(&b"main".to_vec()), "{context}");
                    assert_eq!(tree.get("Top.txt"), Some(&b"main".to_vec()), "{context}");
                }
            },
        )
        .await;
    }
}

/// A directory one branch replaced with a file, put back by a resolve to the other side with a
/// conflict elsewhere, on a merge and on a cherry-pick: as mine, where the merge took the merged
/// branch's file at the directory's path cleanly, and as theirs, where the merged branch edited a
/// file in the directory and added two more, one in a directory of its own. The resolve puts the
/// directory back with every file of that side, also where the view leaves out a file or the inner
/// directory and a sync to the view removed it from disk, which the resolve then stages in the
/// staged tree alone, writing nothing there. The commit holds each file with that side's content
/// and file ID, and no file ID twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_put_back_keeps_the_files_the_view_leaves_out() {
    const REPLACING: [Edit; 3] = [
        Edit::Delete("Dir/Sub"),
        Edit::Write("Dir/Sub", "file"),
        Edit::Write("Top.txt", "replacing"),
    ];
    const UNTOUCHED: [Edit; 1] = [Edit::Write("Top.txt", "other")];
    const EDITING: [Edit; 4] = [
        Edit::Write("Dir/Sub/c.txt", "edited"),
        Edit::Write("Dir/Sub/d.txt", "added"),
        Edit::Write("Dir/Sub/Deep/e.txt", "deep"),
        Edit::Write("Top.txt", "editing"),
    ];
    type PutBack = (
        Side,
        &'static [Edit],
        &'static [Edit],
        &'static [Option<&'static str>],
    );
    const CASES: [PutBack; 2] = [
        (
            Side::Mine,
            &REPLACING,
            &UNTOUCHED,
            &[None, Some("Dir/Sub/c.txt")],
        ),
        (
            Side::Theirs,
            &EDITING,
            &REPLACING,
            &[None, Some("Dir/Sub/c.txt"), Some("Dir/Sub/Deep")],
        ),
    ];
    for (side, feature, main, left_outs) in CASES {
        for picked in [None, Some(Picked::CherryPick)] {
            for &left_out in left_outs {
                run(
                    "a_directory_put_back_keeps_the_files_the_view_leaves_out",
                    &TREE,
                    move |instance| async move {
                        let mut instance = instance;
                        let context = format!("{side:?}, {picked:?}, left out: {left_out:?}");
                        create_branch(&instance, "feature").await;
                        let theirs = commit_edits(&instance, feature, "Feature").await;
                        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                        let mine = commit_edits(&instance, main, "Main").await;
                        let kept = match side {
                            Side::Mine => mine,
                            Side::Theirs => theirs,
                        };
                        let (_, kept_files) = held(&instance, kept).await;
                        let below: Vec<String> = kept_files
                            .into_iter()
                            .filter(|path| path.starts_with("Dir/Sub/"))
                            .collect();
                        if picked.is_some() {
                            cherry_pick(&instance, theirs, "Cherry-pick").await;
                        } else {
                            assert!(
                                !merge_branch(&instance, "feature").await,
                                "{context}: the merge committed"
                            );
                        }
                        if let Some(path) = left_out {
                            let directory = !path.ends_with(".txt");
                            set_view(
                                &mut instance,
                                &format!("/{path}{}\n", if directory { "/" } else { "" }),
                            );
                            if directory && instance.path.join(path).exists() {
                                remove_directory(&instance, path);
                            } else if instance.path.join(path).exists() {
                                remove(&instance, path);
                            }
                        }

                        try_resolve_in(&instance, picked, Some(side), &["Top.txt", "Dir/Sub"])
                            .await
                            .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));

                        let tree = working_tree(&instance.path);
                        for path in &below {
                            let shown =
                                !left_out.is_some_and(|left_out| path.starts_with(left_out));
                            assert_eq!(
                                tree.contains_key(path),
                                shown,
                                "{context}: {path} in {tree:?}"
                            );
                        }
                        let merged = commit(&instance, "Merge")
                            .await
                            .unwrap_or_else(|err| panic!("{context}: the commit failed: {err:?}"));
                        assert_eq!(
                            shared_file_ids(&instance, merged).await,
                            Vec::new(),
                            "{context}"
                        );
                        let (_, files) = held(&instance, merged).await;
                        for path in &below {
                            assert!(files.contains(path), "{context}: {path} in {files:?}");
                            assert_eq!(
                                node_at(&instance, merged, path).await.address,
                                node_at(&instance, kept, path).await.address,
                                "{context}: {path}"
                            );
                        }
                    },
                )
                .await;
            }
        }
    }
}

/// A resolve as theirs of a file one branch moved and the other edited refuses where the current
/// branch's file, which the resolve removes, holds local work, and removes nothing; so does a
/// resolve as mine where the merged branch moved the file's directory and the resolve writes the
/// current branch's file over local work at its path.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_removing_the_current_branchs_file_with_local_work_is_refused() {
    run(
        "a_resolve_removing_the_current_branchs_file_with_local_work_is_refused",
        &TREE,
        |instance| async move {
            let feature = moving(&MOVES[0], Some("feature"));
            let main = [Edit::Write("Dir/a.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/a.txt", "local");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_to(&instance, &["Dir/z.txt"], Side::Theirs).await;

            assert!(
                resolved
                    .as_ref()
                    .is_err_and(|err| err.is_local_modifications()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
    run(
        "a_resolve_removing_the_current_branchs_file_with_local_work_is_refused",
        &TREE,
        |instance| async move {
            let feature = moving(&MOVES[2], Some("feature"));
            let main = [Edit::Write("Dir/Sub/c.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/Sub/c.txt", "local");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Mine).await;

            assert!(
                resolved
                    .as_ref()
                    .is_err_and(|err| err.is_local_modifications()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// A resolve as theirs of a file whose directory the merged branch moved and both branches edited
/// refuses where the current branch's file, which the resolve removes, holds local work, and writes
/// and stages nothing: the conflicted path keeps what the working tree holds there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_removing_the_current_branchs_file_from_a_moved_directory_writes_and_stages_nothing()
 {
    run(
        "a_resolve_removing_the_current_branchs_file_from_a_moved_directory_writes_and_stages_nothing",
        &TREE,
        |instance| async move {
            let feature = moving(&MOVES[2], Some("feature"));
            let main = [Edit::Write("Dir/Sub/c.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            write(&instance, "Dir/Sub/c.txt", "local");
            write(&instance, "Dir/Zub/c.txt", "edited by hand");
            let (tree, staged_before) = (
                working_tree(&instance.path),
                staged_revision(&instance).await,
            );

            let resolved = try_resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Theirs).await;

            assert!(
                resolved
                    .as_ref()
                    .is_err_and(|err| err.is_local_modifications()),
                "{resolved:?}"
            );
            assert_eq!(working_tree(&instance.path), tree);
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// A resolve as theirs of every merged path, where the current branch moved a file the merged
/// branch edited and the merge took the edit at the moved path, leaves the file as the merged
/// branch holds it: at its path there, with its content there and its file ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_every_path_as_theirs_takes_a_file_the_merge_moved_back() {
    run(
        "a_resolve_of_every_path_as_theirs_takes_a_file_the_merge_moved_back",
        &TREE,
        |instance| async move {
            let file_id = node_at(&instance, current(&instance).await, "Dir/a.txt")
                .await
                .address
                .context;
            let feature = [
                Edit::Write("Dir/a.txt", "feature"),
                Edit::Write("Top.txt", "feature"),
            ];
            let main = [
                Edit::Move("Dir/a.txt", "Dir/z.txt"),
                Edit::Write("Top.txt", "main"),
            ];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");

            resolve_to(&instance, &[], Side::Theirs).await;
            let merged = commit(&instance, "Merge").await.expect("the merge commits");

            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Dir/a.txt"), Some(&b"feature".to_vec()));
            assert_eq!(tree.get("Dir/z.txt"), None);
            assert_eq!(tree.get("Top.txt"), Some(&b"feature".to_vec()));
            assert_eq!(
                node_at(&instance, merged, "Dir/a.txt")
                    .await
                    .address
                    .context,
                file_id
            );
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
        },
    )
    .await;
}

/// Merges a feature branch that moved `Dir/new.txt` to `Dir/moved.txt` and edited it into the main
/// branch, which edited it in place and holds it at another node ID, as it took the file from the
/// feature branch through a merge after adding another file. The merge conflicts at
/// `Dir/moved.txt` alone. Answers the main branch's node of the file.
async fn merge_a_move_held_at_another_node_id(instance: &Instance) -> NodeID {
    create_branch(instance, "feature").await;
    let added = commit_edits(instance, &[Edit::Write("Dir/new.txt", "new")], "Add").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Write("Dir/other.txt", "other")], "Other").await;
    assert!(
        merge_branch(instance, "feature").await,
        "the first merge commits"
    );
    let merged_first = current(instance).await;
    assert_ne!(
        node_id_at(instance, merged_first, "Dir/new.txt")
            .await
            .expect("new.txt"),
        node_id_at(instance, added, "Dir/new.txt")
            .await
            .expect("new.txt"),
        "the branches hold the file at different node IDs"
    );
    switch_to(instance, "feature").await;
    commit_edits(
        instance,
        &[
            Edit::Move("Dir/new.txt", "Dir/moved.txt"),
            Edit::Write("Dir/moved.txt", "feature"),
        ],
        "Move",
    )
    .await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Write("Dir/new.txt", "main")], "Edit").await;
    let node = node_id_at(instance, current(instance).await, "Dir/new.txt")
        .await
        .expect("the current branch's file");
    assert!(
        !merge_branch(instance, "feature").await,
        "the merge conflicts"
    );
    let (conflicts, _) = staged(instance).await;
    assert_eq!(conflicts, ["Dir/moved.txt"]);
    node
}

/// A conflict over a file one branch moved and edited and the other edited, where the two
/// branches hold the file at different node IDs ([`merge_a_move_held_at_another_node_id`]), finds
/// the current branch's file by its file ID and leaves the file once, in the staged revision and
/// the merge revision. Resolved as theirs, the file is at its path on the merged branch with its
/// content there. Resolved as the working tree holds it after an edit by hand at the conflicted
/// path, the file is there on the current branch's node, with the edited content.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_finds_the_current_branchs_file_at_another_node_id_by_its_file_id() {
    for by_hand in [false, true] {
        run(
            "a_resolve_finds_the_current_branchs_file_at_another_node_id_by_its_file_id",
            &TREE,
            move |instance| async move {
                let context = format!("resolved as edited by hand: {by_hand}");
                let node = merge_a_move_held_at_another_node_id(&instance).await;
                let conflicts = ["Dir/moved.txt"];

                if by_hand {
                    write(&instance, "Dir/moved.txt", "edited by hand");
                    try_resolve_plainly(&instance, &conflicts)
                        .await
                        .expect("Failed to resolve");
                } else {
                    resolve_to(&instance, &conflicts, Side::Theirs).await;
                }
                let resolved = staged_revision(&instance).await;
                assert_eq!(
                    shared_file_ids(&instance, resolved).await,
                    Vec::new(),
                    "{context}"
                );
                let merged = commit(&instance, "Merge").await.expect("the merge commits");

                let tree = working_tree(&instance.path);
                let content: &[u8] = if by_hand {
                    b"edited by hand"
                } else {
                    b"feature"
                };
                assert_eq!(
                    tree.get("Dir/moved.txt").map(Vec::as_slice),
                    Some(content),
                    "{context}"
                );
                assert_eq!(tree.get("Dir/new.txt"), None, "{context}");
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let (_, files) = held(&instance, merged).await;
                assert!(
                    !files.iter().any(|file| file == "Dir/new.txt"),
                    "{context}: the merge revision holds {files:?}"
                );
                if by_hand {
                    assert_eq!(
                        node_id_at(&instance, merged, "Dir/moved.txt").await.ok(),
                        Some(node),
                        "{context}: the file is on the current branch's node"
                    );
                }
            },
        )
        .await;
    }
}

/// Resolves the conflict of [`merge_a_move_held_at_another_node_id`] as the working tree holds it,
/// as a call `cancellation` cancels, answering what the resolve answers.
async fn resolve_held_at_another_node_id(
    instance: &Instance,
    cancellation: Cancellation,
) -> Result<(), lore_revision::branch::merge::MergeError> {
    LORE_CONTEXT
        .scope(
            cancellable_test_execution_with(LoreGlobalArgs::default().set_offline(), cancellation),
            try_resolve_plainly(instance, &["Dir/moved.txt"]),
        )
        .await
}

/// A resolve as the working tree holds it of a conflict over a file the branches hold at different
/// node IDs ([`merge_a_move_held_at_another_node_id`]) compares the current revision with the
/// merged side to find the current branch's file by its file ID. A cancel there stops the resolve,
/// which then has written and staged nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_stopped_in_its_search_by_file_id_writes_and_stages_nothing() {
    let name = "a_plain_resolve_stopped_in_its_search_by_file_id_writes_and_stages_nothing";
    let comparison = run(name, &TREE, |instance| async move {
        merge_a_move_held_at_another_node_id(&instance).await;
        write(&instance, "Dir/moved.txt", "edited by hand");
        let counted = Cancellation::new();
        let counting = test_util::start_sweep(&counted, 0);
        let resolved = resolve_held_at_another_node_id(&instance, counted).await;
        test_util::end_sweep(&counting);
        resolved.expect("Failed to resolve");
        counting
            .sites()
            .into_iter()
            .find(|site| {
                std::path::Path::new(site.file())
                    .ends_with(std::path::Path::new("state").join("diff.rs"))
            })
            .expect("the resolve compares the trees")
    })
    .await;
    run(name, &TREE, move |instance| async move {
        merge_a_move_held_at_another_node_id(&instance).await;
        write(&instance, "Dir/moved.txt", "edited by hand");
        let tree = working_tree(&instance.path);
        let staged_before = staged_revision(&instance).await;

        let cancellation = Cancellation::new();
        let stopping = test_util::start_sweep_at(&cancellation, comparison);
        let resolved = resolve_held_at_another_node_id(&instance, cancellation).await;
        test_util::end_sweep(&stopping);

        assert_eq!(stopping.stopped_at(), Some(comparison));
        assert!(
            resolved.as_ref().is_err_and(|err| err.is_cancelled()),
            "{resolved:?}"
        );
        assert_eq!(working_tree(&instance.path), tree);
        assert_eq!(staged_revision(&instance).await, staged_before);
    })
    .await;
}

/// [`TREE`] without `Dir/Sub/c.txt`, which a branch adds.
const TREE_WITHOUT_SUB: [&str; 3] = ["Dir/a.txt", "Dir/b.txt", "Top.txt"];

/// A conflict over a file the merged branch moved with its directory and edited, which the current
/// branch edited in place, resolved as mine, leaves the file once, as the current branch holds it:
/// at its path there with its content there, on its node, in the working tree and the merge
/// revision. So it does whether the branches hold the file at one node ID, or at different ones,
/// as where the current branch took the file from the merged branch through a merge after adding a
/// file of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_mine_keeps_the_file_of_a_directory_the_merged_branch_moved_at_any_node_id() {
    for own_file in [false, true] {
        run(
            "a_resolve_as_mine_keeps_the_file_of_a_directory_the_merged_branch_moved_at_any_node_id",
            &TREE_WITHOUT_SUB,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let added = commit_edits(
                    &instance,
                    &[Edit::Write("Dir/Sub/c.txt", "added")],
                    "Add",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                if own_file {
                    commit_edits(&instance, &[Edit::Write("Dir/other.txt", "other")], "Other")
                        .await;
                }
                assert!(
                    merge_branch(&instance, "feature").await,
                    "the first merge commits"
                );
                let merged_first = current(&instance).await;
                let node = node_id_at(&instance, merged_first, "Dir/Sub/c.txt")
                    .await
                    .expect("the current branch's file");
                assert_eq!(
                    node != node_id_at(&instance, added, "Dir/Sub/c.txt")
                        .await
                        .expect("the merged branch's file"),
                    own_file,
                    "the branches hold the file at different node IDs where main added a file"
                );
                let file_id = node_at(&instance, merged_first, "Dir/Sub/c.txt")
                    .await
                    .address
                    .context;
                switch_to(&instance, "feature").await;
                commit_edits(
                    &instance,
                    &[
                        Edit::Move("Dir/Sub", "Dir/Zub"),
                        Edit::Write("Dir/Zub/c.txt", "feature"),
                    ],
                    "Move",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Write("Dir/Sub/c.txt", "main")], "Edit").await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "the merge conflicts"
                );
                let (conflicts, _) = staged(&instance).await;
                let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

                resolve_to(&instance, &conflicts, Side::Mine).await;
                let merged = commit(&instance, "Merge").await.expect("the merge commits");

                let context = format!("main added a file of its own: {own_file}");
                let mut expected: BTreeMap<String, Vec<u8>> = TREE_WITHOUT_SUB
                    .iter()
                    .map(|path| (path.to_string(), path.as_bytes().to_vec()))
                    .collect();
                expected.insert("Dir/Sub/c.txt".to_string(), b"main".to_vec());
                if own_file {
                    expected.insert("Dir/other.txt".to_string(), b"other".to_vec());
                }
                assert_eq!(working_tree(&instance.path), expected, "{context}");
                let (_, files) = held(&instance, merged).await;
                assert_eq!(
                    files,
                    expected.keys().cloned().collect::<Vec<_>>(),
                    "{context}"
                );
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/Sub/c.txt").await.ok(),
                    Some(node),
                    "{context}: the file is on the current branch's node"
                );
                assert_eq!(
                    node_at(&instance, merged, "Dir/Sub/c.txt")
                        .await
                        .address
                        .context,
                    file_id,
                    "{context}"
                );
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A conflict resolved as theirs where the merged branch holds the file at another path than the
/// current branch, which moves the current branch's node of the file to the merged branch's path,
/// records the move on the file alone. The merge revision's delta records the file as moved to
/// that path, with an edit where the merged branch's content differs from the current branch's, no
/// directory as moved, and the directory the merge made for the file as added. So it does for a
/// file, or its directory, both branches moved to different names, and for a file, or its
/// directory, the current branch moved and edited and the merged branch edited.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_moving_the_current_branchs_node_records_no_directory_as_moved() {
    const CASES: [(&[Edit], &[Edit], &str, bool); 4] = [
        (
            &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
            &[Edit::Move("Dir/a.txt", "Dir/y.txt")],
            "Dir/z.txt",
            false,
        ),
        (
            &[Edit::Move("Dir/Sub", "Dir/Zub")],
            &[Edit::Move("Dir/Sub", "Dir/Yub")],
            "Dir/Zub/c.txt",
            false,
        ),
        (
            &[Edit::Write("Dir/a.txt", "feature")],
            &[
                Edit::Move("Dir/a.txt", "Dir/z.txt"),
                Edit::Write("Dir/z.txt", "main"),
            ],
            "Dir/a.txt",
            true,
        ),
        (
            &[Edit::Write("Dir/Sub/c.txt", "feature")],
            &[
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Dir/Zub/c.txt", "main"),
            ],
            "Dir/Sub/c.txt",
            true,
        ),
    ];
    let failures = Arc::new(parking_lot::Mutex::new(Vec::new()));
    for (feature, main, path, edited) in CASES {
        let found = failures.clone();
        run(
            "a_resolve_moving_the_current_branchs_node_records_no_directory_as_moved",
            &TREE,
            move |instance| async move {
                let failed = moves_the_file_alone(&instance, (feature, main), (path, edited)).await;
                found.lock().extend(failed);
            },
        )
        .await;
    }
    let failures = failures.lock();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Merges `feature` into `main` as [`merge`] does, resolves every conflict as theirs, commits, and
/// answers how the merge revision's delta differs from one recording the move of the file kept at
/// `path` alone: the file recorded as moved there, with an edit where `edited` says, no directory
/// as moved, and the directory of `path`, where the first parent lacks it, as added.
async fn moves_the_file_alone(
    instance: &Instance,
    (feature, main): (&[Edit], &[Edit]),
    (path, edited): (&str, bool),
) -> Vec<String> {
    let context = format!("{feature:?} into {main:?}");
    let (committed, _) = merge(instance, feature, main).await;
    assert!(!committed, "{context}: the merge committed");
    let (conflicts, _) = staged(instance).await;
    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();
    resolve_to(instance, &conflicts, Side::Theirs).await;
    let merged = commit(instance, "Merge").await.expect("the merge commits");
    let parent = revision_state(instance, merged).await.parent_self();

    let entries = delta_entries(instance, merged).await;
    let mut failures = Vec::new();
    if !entries.iter().any(|(action, moved, flags, file)| {
        *file
            && *action == change::FileAction::Move as u16
            && moved == path
            && (flags & change::Flags::Modify.bits() != 0) == edited
    }) {
        failures.push(format!(
            "{context}: the delta records no move of the file to {path}, edited {edited}: \
             {entries:?}"
        ));
    }
    for (action, at, _, file) in &entries {
        if !file && *action == change::FileAction::Move as u16 {
            failures.push(format!(
                "{context}: the delta records the directory {at} as moved: {entries:?}"
            ));
        }
    }
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    if node_id_at(instance, parent, directory).await.is_err()
        && !entries.iter().any(|(action, at, _, file)| {
            !file && *action == change::FileAction::Add as u16 && at == directory
        })
    {
        failures.push(format!(
            "{context}: the delta records the new directory {directory} otherwise than added: \
             {entries:?}"
        ));
    }
    failures
}

/// A resolve as theirs that moves the current branch's node of a file back into a directory the
/// current revision lacks, where the current branch renamed the directory and edited the file and
/// the merged branch edited it, marks the directory added and in no conflict: marking the file
/// unresolved again reopens and reports the file alone, and once it is resolved again the merge
/// commits with the directory recorded as added.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_a_resolve_adds_for_the_current_branchs_node_carries_no_conflict() {
    run(
        "a_directory_a_resolve_adds_for_the_current_branchs_node_carries_no_conflict",
        &TREE,
        |instance| async move {
            let feature = [Edit::Write("Dir/Sub/c.txt", "feature")];
            let main = [
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Dir/Zub/c.txt", "main"),
            ];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            resolve_to(&instance, &["Dir/Sub/c.txt"], Side::Theirs).await;
            let directory = node_at(&instance, staged_revision(&instance).await, "Dir/Sub").await;
            assert!(
                directory.is_staged_add()
                    && directory.is_staged_merge()
                    && !directory.is_staged_merge_conflict()
                    && !directory.is_staged_merge_theirs(),
                "the directory is staged as {:#x}",
                directory.flags
            );

            let ((), events) = recorded(
                LoreGlobalArgs::default().set_offline(),
                Box::pin(settle_all(
                    &instance,
                    &["Dir/Sub/c.txt"],
                    branch_merge_unresolve,
                )),
            )
            .await;
            let reported: Vec<String> = events
                .into_iter()
                .filter_map(|event| match event {
                    LoreEvent::BranchMergeUnresolveFile(unresolved) => {
                        Some(unresolved.path.to_string())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(reported, ["Dir/Sub/c.txt"]);
            assert_eq!(unresolved(&instance).await, ["Dir/Sub/c.txt"]);

            resolve_to(&instance, &["Dir/Sub/c.txt"], Side::Theirs).await;
            let merged = commit(&instance, "Merge").await.expect("the merge commits");
            let entries = delta_entries(&instance, merged).await;
            assert!(
                entries.iter().any(|(action, at, _, file)| !*file
                    && *action == change::FileAction::Add as u16
                    && at == "Dir/Sub"),
                "{entries:?}"
            );
        },
    )
    .await;
}

/// A conflict over a file one branch moved and edited while the other edited it in place: the
/// edits of the feature branch and of main, the path the merge marks as in conflict, and the path
/// the current branch holds the file at.
struct MovedAndEdited {
    feature: &'static [Edit],
    main: &'static [Edit],
    conflict: &'static str,
    current: &'static str,
}

/// [`MovedAndEdited`] with the move on either branch.
const MOVED_AND_EDITED: [MovedAndEdited; 2] = [
    MovedAndEdited {
        feature: &[Edit::Write("Dir/a.txt", "feature")],
        main: &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "main"),
        ],
        conflict: "Dir/a.txt",
        current: "Dir/z.txt",
    },
    MovedAndEdited {
        feature: &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "feature"),
        ],
        main: &[Edit::Write("Dir/a.txt", "main")],
        conflict: "Dir/z.txt",
        current: "Dir/a.txt",
    },
];

/// Resolves the conflicts at `paths` of the merge in progress as the working tree holds them, in
/// one call, answering what the resolve answers.
pub(super) async fn try_resolve_plainly(
    instance: &Instance,
    paths: &[&str],
) -> Result<(), lore_revision::branch::merge::MergeError> {
    let named = named_all(instance, paths);
    branch::merge::branch_merge_resolve(instance.repository.clone(), &instance.write_token, named)
        .await
}

/// Resolves the conflicts at `paths` of the merge in progress as the working tree holds them, in
/// one call, answering the paths the resolve reports resolved, in their order.
async fn resolve_plainly_reporting(instance: &Instance, paths: &[&str]) -> Vec<String> {
    let (resolved, events) = recorded(
        LoreGlobalArgs::default().set_offline(),
        Box::pin(try_resolve_plainly(instance, paths)),
    )
    .await;
    resolved.expect("Failed to resolve");
    events
        .into_iter()
        .filter_map(|event| match event {
            LoreEvent::BranchMergeResolveFile(resolved) => Some(resolved.path.to_string()),
            _ => None,
        })
        .collect()
}

/// A conflict over a file one branch moved and edited while the other edited it in place, the
/// move on either branch, resolved as the working tree holds it after an edit by hand at the
/// conflicted path, or after writing the current branch's content there, leaves the file once, at
/// that path: the merge revision holds it there on the current branch's node, with its file ID and
/// the content written, and nothing at the path the current branch held it at, and its delta
/// records the move, with an edit where the content differs from the current branch's. The working
/// tree holds the file at the conflicted path alone, and the resolve reports the path resolved
/// once. So it is where the resolve names the directory as well as the path.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_of_a_moved_and_edited_file_keeps_it_once_at_the_resolved_path() {
    for (case, (content, edited), directory) in MOVED_AND_EDITED.iter().flat_map(|case| {
        [
            (("Top.txt", true), None),
            (("main", false), None),
            (("Top.txt", true), Some("Dir")),
        ]
        .map(|(written, directory)| (case, written, directory))
    }) {
        run(
            "a_plain_resolve_of_a_moved_and_edited_file_keeps_it_once_at_the_resolved_path",
            &TREE,
            move |instance| async move {
                let context = format!(
                    "{:?} into {:?}, edited: {edited}, directory named: {directory:?}",
                    case.feature, case.main
                );
                let file_id = node_at(&instance, current(&instance).await, "Dir/a.txt")
                    .await
                    .address
                    .context;
                let (committed, _) = merge(&instance, case.feature, case.main).await;
                assert!(!committed, "{context}: the merge committed");
                let node = node_id_at(&instance, current(&instance).await, case.current)
                    .await
                    .expect("the current branch's file");
                assert_eq!(
                    staged(&instance).await.0,
                    vec![case.conflict.to_string()],
                    "{context}"
                );
                let current_content = node_at(&instance, current(&instance).await, case.current)
                    .await
                    .address
                    .hash;
                write(&instance, case.conflict, content);

                let named: &[&str] = match directory {
                    Some(directory) => &[directory, case.conflict],
                    None => &[case.conflict],
                };
                assert_eq!(
                    resolve_plainly_reporting(&instance, named).await,
                    [case.conflict],
                    "{context}: the paths reported resolved"
                );
                let merged = commit(&instance, "Merge").await.expect("the merge commits");

                let mut expected: BTreeMap<String, Vec<u8>> = TREE
                    .iter()
                    .filter(|path| **path != "Dir/a.txt")
                    .map(|path| (path.to_string(), path.as_bytes().to_vec()))
                    .collect();
                expected.insert(case.conflict.to_string(), content.as_bytes().to_vec());
                assert_eq!(working_tree(&instance.path), expected, "{context}");
                let (_, files) = held(&instance, merged).await;
                assert_eq!(
                    files,
                    expected.keys().cloned().collect::<Vec<_>>(),
                    "{context}"
                );
                assert_eq!(
                    node_id_at(&instance, merged, case.conflict).await.ok(),
                    Some(node),
                    "{context}: the file is on the current branch's node"
                );
                let kept = node_at(&instance, merged, case.conflict).await;
                assert_eq!(kept.address.context, file_id, "{context}");
                assert_eq!(
                    kept.address.hash,
                    if edited {
                        node_at(&instance, merged, "Top.txt").await.address.hash
                    } else {
                        current_content
                    },
                    "{context}: the file holds the content written"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_the_move_alone(&entries, case.conflict, edited),
                    "{context}: {entries:?}"
                );
            },
        )
        .await;
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, whose conflicted path the view comes to leave
/// out, resolved as the working tree holds it: the resolve would keep the file at that path while
/// the current branch's node keeps it at the other, so it is refused and writes and stages nothing.
/// So it is where the current branch's file was moved to another path with the move staged during
/// the merge, which only a lookup of that node by its ID finds. The conflict resolved as theirs
/// then keeps the file once.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_of_a_moved_and_edited_file_the_view_leaves_out_is_refused() {
    for (case, moved_during_the_merge) in MOVED_AND_EDITED
        .iter()
        .flat_map(|case| [false, true].map(|moved| (case, moved)))
    {
        run(
            "a_plain_resolve_of_a_moved_and_edited_file_the_view_leaves_out_is_refused",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!(
                    "{:?} into {:?}, moved during the merge: {moved_during_the_merge}",
                    case.feature, case.main
                );
                let (committed, _) = merge(&instance, case.feature, case.main).await;
                assert!(!committed, "{context}: the merge committed");
                if moved_during_the_merge {
                    stage_move(&instance, case.current, "Dir/y.txt").await;
                }
                set_view(&mut instance, &format!("/{}\n", case.conflict));
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_plainly(&instance, &[case.conflict]).await;

                assert!(
                    resolved.as_ref().is_err_and(|err| err.is_not_supported()),
                    "{context}: {resolved:?}"
                );
                assert_eq!(working_tree(&instance.path), tree, "{context}");
                assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                resolve_to(&instance, &[case.conflict], Side::Theirs).await;
                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, whose conflicted path the view comes to leave
/// out, resolved to either side, writes nothing there and keeps the file once, on one node of the
/// path that side holds it at, with that side's content: as theirs, on the current branch's node,
/// which the resolve moves there, with the merge's node of the file deleted, the current branch's
/// file leaving the working tree, and the move with the edit recorded.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_and_edited_file_the_view_leaves_out_resolved_to_either_side_stays_once() {
    for case in &MOVED_AND_EDITED {
        for side in [Side::Mine, Side::Theirs] {
            run(
                "a_moved_and_edited_file_the_view_leaves_out_resolved_to_either_side_stays_once",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!("{:?} into {:?}, {side:?}", case.feature, case.main);
                    create_branch(&instance, "feature").await;
                    let theirs = commit_edits(&instance, case.feature, "Feature").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let mine = commit_edits(&instance, case.main, "Main").await;
                    let node = node_id_at(&instance, mine, case.current)
                        .await
                        .expect("the current branch's file");
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge conflicts"
                    );
                    set_view(&mut instance, &format!("/{}\n", case.conflict));
                    remove(&instance, case.conflict);

                    resolve_to(&instance, &[case.conflict], side).await;

                    let tree = working_tree(&instance.path);
                    assert_eq!(tree.get(case.conflict), None, "{context}");
                    assert_eq!(
                        tree.get(case.current).map(Vec::as_slice),
                        match side {
                            Side::Mine => Some(b"main".as_slice()),
                            Side::Theirs => None,
                        },
                        "{context}"
                    );
                    let (chosen, at) = match side {
                        Side::Mine => (mine, case.current),
                        Side::Theirs => (theirs, case.conflict),
                    };
                    let expected = [(at.to_string(), node_at(&instance, chosen, at).await.address)];
                    let held = async |revision| {
                        nodes(&instance, revision)
                            .await
                            .into_iter()
                            .filter(|(path, held)| {
                                (path == case.conflict || path == case.current)
                                    && held.is_file()
                                    && !held.is_staged_delete()
                            })
                            .map(|(path, held)| (path, held.address))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        held(staged_revision(&instance).await).await,
                        expected,
                        "{context}: staged"
                    );
                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    assert_eq!(
                        shared_file_ids(&instance, merged).await,
                        Vec::new(),
                        "{context}"
                    );
                    assert_eq!(held(merged).await, expected, "{context}: committed");
                    if matches!(side, Side::Theirs) {
                        let entries = delta_entries(&instance, merged).await;
                        assert!(
                            records_the_move_alone(&entries, case.conflict, true),
                            "{context}: {entries:?}"
                        );
                    }
                    assert_eq!(
                        node_id_at(&instance, merged, at).await.ok(),
                        Some(node),
                        "{context}: the file is not on the current branch's node"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, under a view that leaves out the current
/// branch's path of the file, resolved as theirs, which moves the current branch's node to the
/// conflicted path, then as mine, which moves the node back in the staged tree alone: the staged
/// revision holds the file on that node at the current branch's path with its content, and nothing
/// live at the conflicted path, which leaves the working tree, and the merge commits the file once.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_and_edited_file_moved_back_where_the_view_leaves_it_out_is_staged_there() {
    for case in &MOVED_AND_EDITED {
        run(
            "a_moved_and_edited_file_moved_back_where_the_view_leaves_it_out_is_staged_there",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("{:?} into {:?}", case.feature, case.main);
                create_branch(&instance, "feature").await;
                commit_edits(&instance, case.feature, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let mine = commit_edits(&instance, case.main, "Main").await;
                let node = node_id_at(&instance, mine, case.current)
                    .await
                    .expect("the current branch's file");
                set_view(&mut instance, &format!("/{}\n", case.current));
                remove(&instance, case.current);
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{context}: the merge conflicts"
                );
                resolve_to(&instance, &[case.conflict], Side::Theirs).await;

                resolve_to(&instance, &[case.conflict], Side::Mine).await;

                let staged = staged_revision(&instance).await;
                assert_eq!(
                    node_id_at(&instance, staged, case.current).await.ok(),
                    Some(node),
                    "{context}"
                );
                let held = node_at(&instance, staged, case.current).await;
                assert_eq!(
                    held.address,
                    node_at(&instance, mine, case.current).await.address,
                    "{context}"
                );
                assert!(
                    node_id_at(&instance, staged, case.conflict)
                        .await
                        .is_err_and(|err| err.is_node_not_found())
                        || node_at(&instance, staged, case.conflict)
                            .await
                            .is_staged_delete(),
                    "{context}: the conflicted path holds a live node"
                );
                let tree = working_tree(&instance.path);
                assert_eq!(tree.get(case.conflict), None, "{context}");
                assert_eq!(
                    tree.get(case.current),
                    None,
                    "{context}: written out of view"
                );
                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                assert_eq!(
                    node_id_at(&instance, merged, case.current).await.ok(),
                    Some(node),
                    "{context}"
                );
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, resolved as theirs, or as the working tree
/// holds it, which moves the current branch's node onto the merge's node of the file at the
/// conflicted path, then, once the view leaves that path out, resolved as theirs again there: the
/// staged revision holds one live node there, the current branch's, with the merged branch's
/// content, and the merge commits the file once.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_node_resolved_again_where_the_view_leaves_it_out_stays_one_node() {
    for case in &MOVED_AND_EDITED {
        for earlier in [Some(Side::Theirs), None] {
            run(
                "a_moved_node_resolved_again_where_the_view_leaves_it_out_stays_one_node",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!("{:?} into {:?}, {earlier:?}", case.feature, case.main);
                    create_branch(&instance, "feature").await;
                    let theirs = commit_edits(&instance, case.feature, "Feature").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let mine = commit_edits(&instance, case.main, "Main").await;
                    let node = node_id_at(&instance, mine, case.current)
                        .await
                        .expect("the current branch's file");
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge conflicts"
                    );
                    if let Some(side) = earlier {
                        resolve_to(&instance, &[case.conflict], side).await;
                    } else {
                        write(&instance, case.conflict, "edited by hand");
                        try_resolve_plainly(&instance, &[case.conflict])
                            .await
                            .expect("Failed to resolve");
                    }
                    set_view(&mut instance, &format!("/{}\n", case.conflict));
                    let held_by_hand = working_tree(&instance.path).get(case.conflict).cloned();

                    resolve_to(&instance, &[case.conflict], Side::Theirs).await;

                    assert_eq!(
                        working_tree(&instance.path).get(case.conflict),
                        held_by_hand.as_ref(),
                        "{context}: written out of view"
                    );
                    let live = async |revision| {
                        nodes(&instance, revision)
                            .await
                            .into_iter()
                            .filter(|(path, held)| {
                                path == case.conflict && held.is_file() && !held.is_staged_delete()
                            })
                            .map(|(_, held)| held.address)
                            .collect::<Vec<_>>()
                    };
                    let expected = [node_at(&instance, theirs, case.conflict).await.address];
                    assert_eq!(
                        live(staged_revision(&instance).await).await,
                        expected,
                        "{context}"
                    );
                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    assert_eq!(live(merged).await, expected, "{context}");
                    assert_eq!(
                        node_id_at(&instance, merged, case.conflict).await.ok(),
                        Some(node),
                        "{context}"
                    );
                    assert_eq!(
                        shared_file_ids(&instance, merged).await,
                        Vec::new(),
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), resolved as the working tree holds it where the current branch's file,
/// which the resolve removes, holds local work, is refused with local modifications before the
/// resolve writes anything: the working tree and the staged revision stay as they were, also where
/// the call names first another such conflict, whose resolve would remove the current branch's
/// file at the path main moved it to.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_removing_the_current_branchs_file_with_local_work_writes_nothing() {
    for case in &MOVED_AND_EDITED {
        for another in [false, true] {
            run(
                "a_plain_resolve_removing_the_current_branchs_file_with_local_work_writes_nothing",
                &TREE,
                move |instance| async move {
                    let context = format!(
                        "{:?} into {:?}, another: {another}",
                        case.feature, case.main
                    );
                    let (feature, main): (Vec<Edit>, Vec<Edit>) = if another {
                        (
                            case.feature
                                .iter()
                                .copied()
                                .chain([Edit::Write("Dir/b.txt", "feature")])
                                .collect(),
                            case.main
                                .iter()
                                .copied()
                                .chain([
                                    Edit::Move("Dir/b.txt", "Dir/y.txt"),
                                    Edit::Write("Dir/y.txt", "main"),
                                ])
                                .collect(),
                        )
                    } else {
                        (case.feature.to_vec(), case.main.to_vec())
                    };
                    let (committed, _) = merge(&instance, &feature, &main).await;
                    assert!(!committed, "{context}: the merge committed");
                    write(&instance, "Dir/b.txt", "Top.txt");
                    write(&instance, case.conflict, "Top.txt");
                    write(&instance, case.current, "local");
                    let tree = working_tree(&instance.path);
                    let staged_before = staged_revision(&instance).await;
                    let named: &[&str] = if another {
                        &["Dir/b.txt", case.conflict]
                    } else {
                        &[case.conflict]
                    };

                    let resolved = try_resolve_plainly(&instance, named).await;

                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                },
            )
            .await;
        }
    }
}

/// Whether `entries`, a delta's ([`delta_entries`]), record the file at `path` as moved there and
/// nothing else of it, with an edit where `edited` says.
fn records_the_move_alone(entries: &[(u16, String, u16, bool)], path: &str, edited: bool) -> bool {
    let mut at = entries
        .iter()
        .filter(|(_, held, _, file)| *file && held == path);
    matches!(
        (at.next(), at.next()),
        (Some((action, _, flags, _)), None)
            if *action == change::FileAction::Move as u16
                && (flags & change::Flags::Modify.bits() != 0) == edited
    )
}

/// Resolves the conflict at `path` of the merge in progress taking `side`, or, where no side is
/// given, as the working tree holds it after an edit by hand to the content of `Top.txt`.
async fn resolve_conflict(instance: &Instance, path: &str, side: Option<Side>) {
    if let Some(side) = side {
        resolve_to(instance, &[path], side).await;
    } else {
        write(instance, path, "Top.txt");
        try_resolve_plainly(instance, &[path])
            .await
            .expect("Failed to resolve");
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, the current branch's file then moved to
/// another path with the move staged during the merge, and, where `refilled` says, a new file
/// staged at the path it left, resolved as theirs, as the working tree holds it, or as mine. The
/// staged revision and the merge revision hold the file once, on the current branch's node: at the
/// conflicted path where the resolve keeps the file there, which leaves nothing at the path the
/// staged move took it to, and, resolved as mine, at that path, which leaves nothing at the
/// conflicted path. A new file at the path the staged move left stays. So it is where the staged
/// move took the file onto a path whose file the current revision holds and whose deletion is
/// staged, which the merge then lacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_after_a_move_staged_during_the_merge_keeps_the_file_once() {
    for case in &MOVED_AND_EDITED {
        for (onto, refilled) in [
            ("Dir/y.txt", false),
            ("Dir/y.txt", true),
            ("Dir/b.txt", false),
        ] {
            for side in [Some(Side::Theirs), None, Some(Side::Mine)] {
                run(
                    "a_resolve_after_a_move_staged_during_the_merge_keeps_the_file_once",
                    &TREE,
                    move |instance| async move {
                        let context = format!(
                            "{:?} into {:?}, onto {onto}, refilled: {refilled}, {side:?}",
                            case.feature, case.main
                        );
                        let first = current(&instance).await;
                        let moved = node_id_at(&instance, first, "Dir/a.txt")
                            .await
                            .expect("the moved file");
                        let (committed, _) = merge(&instance, case.feature, case.main).await;
                        assert!(!committed, "{context}: the merge committed");
                        if onto == "Dir/b.txt" {
                            remove(&instance, onto);
                            stage(&instance, &instance.path.join(onto)).await;
                        }
                        stage_move(&instance, case.current, onto).await;
                        if refilled {
                            write(&instance, case.current, "new");
                            stage(&instance, &instance.path.join(case.current)).await;
                        }

                        resolve_conflict(&instance, case.conflict, side).await;

                        let resolved = staged_revision(&instance).await;
                        assert_eq!(
                            shared_file_ids(&instance, resolved).await,
                            Vec::new(),
                            "{context}"
                        );
                        let merged = commit(&instance, "Merge")
                            .await
                            .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                        assert_eq!(
                            shared_file_ids(&instance, merged).await,
                            Vec::new(),
                            "{context}"
                        );
                        let (at, left) = if matches!(side, Some(Side::Mine)) {
                            (onto, case.conflict)
                        } else {
                            (case.conflict, onto)
                        };
                        assert_eq!(
                            node_id_at(&instance, merged, at).await.ok(),
                            Some(moved),
                            "{context}: the file is not on the current branch's node at {at}"
                        );
                        let (_, files) = held(&instance, merged).await;
                        let mut expected = vec!["Dir/Sub/c.txt", at, "Top.txt"];
                        if onto != "Dir/b.txt" {
                            expected.push("Dir/b.txt");
                        }
                        if refilled {
                            expected.push(case.current);
                        }
                        expected.sort_unstable();
                        assert_eq!(files, expected, "{context}");
                        let tree = working_tree(&instance.path);
                        assert!(
                            tree.contains_key(at),
                            "{context}: {at} left the working tree"
                        );
                        assert!(!tree.contains_key(left), "{context}: {left} stayed");
                        assert_eq!(
                            refilled.then(|| b"new".to_vec()),
                            tree.get(case.current).cloned(),
                            "{context}"
                        );
                    },
                )
                .await;
            }
        }
    }
}

/// [`a_resolve_after_a_move_staged_during_the_merge_keeps_the_file_once`] with the file written
/// at the path the staged move took it to, after the move: resolving the conflict as theirs or as
/// the working tree holds it would remove that file, so it is refused before it writes anything,
/// and the working tree and the staged revision stay as they were. So it is where the staged move
/// took the file onto a path whose file the current revision holds and whose deletion is staged,
/// with the content written there that the current revision holds there.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_removing_local_work_at_a_move_staged_during_the_merge_is_refused() {
    for case in &MOVED_AND_EDITED {
        for (onto, written) in [("Dir/y.txt", "local work"), ("Dir/b.txt", "Dir/b.txt")] {
            for side in [Some(Side::Theirs), None] {
                run(
                    "a_resolve_removing_local_work_at_a_move_staged_during_the_merge_is_refused",
                    &TREE,
                    move |instance| async move {
                        let context = format!(
                            "{:?} into {:?}, onto {onto}, {side:?}",
                            case.feature, case.main
                        );
                        let (committed, _) = merge(&instance, case.feature, case.main).await;
                        assert!(!committed, "{context}: the merge committed");
                        if onto == "Dir/b.txt" {
                            remove(&instance, onto);
                            stage(&instance, &instance.path.join(onto)).await;
                        }
                        stage_move(&instance, case.current, onto).await;
                        write(&instance, onto, written);
                        if side.is_none() {
                            write(&instance, case.conflict, "Top.txt");
                        }
                        let (tree, staged_before) = (
                            working_tree(&instance.path),
                            staged_revision(&instance).await,
                        );

                        let refused = match side {
                            Some(side) => try_resolve_to(&instance, &[case.conflict], side)
                                .await
                                .is_err_and(|err| err.is_local_modifications()),
                            None => try_resolve_plainly(&instance, &[case.conflict])
                                .await
                                .is_err_and(|err| err.is_local_modifications()),
                        };

                        assert!(refused, "{context}");
                        assert_eq!(working_tree(&instance.path), tree, "{context}");
                        assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                    },
                )
                .await;
            }
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, resolved as theirs or as the working tree
/// holds it, which moves the current branch's node to the conflicted path, and then, where `back`
/// says, as mine, which moves the node back to the path the current branch holds it at: the merge
/// commits the file on that node where the last resolve put it, and its delta records no directory
/// as added, as both parents hold `Dir`.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_moving_the_current_branchs_node_records_no_directory_as_added() {
    for case in &MOVED_AND_EDITED {
        for (earlier, back) in [
            (Some(Side::Theirs), false),
            (None, false),
            (Some(Side::Theirs), true),
            (None, true),
        ] {
            run(
                "a_resolve_moving_the_current_branchs_node_records_no_directory_as_added",
                &TREE,
                move |instance| async move {
                    let context = format!(
                        "{:?} into {:?}, {earlier:?}, back: {back}",
                        case.feature, case.main
                    );
                    let first = current(&instance).await;
                    let moved = node_id_at(&instance, first, "Dir/a.txt")
                        .await
                        .expect("the moved file");
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    assert!(!committed, "{context}: the merge committed");
                    resolve_conflict(&instance, case.conflict, earlier).await;
                    if back {
                        resolve_to(&instance, &[case.conflict], Side::Mine).await;
                    }

                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                    let at = if back { case.current } else { case.conflict };
                    assert_eq!(
                        node_id_at(&instance, merged, at).await.ok(),
                        Some(moved),
                        "{context}"
                    );
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        !records_a_directory_add(&entries, "Dir"),
                        "{context}: the delta records Dir, which both parents hold, as added: \
                         {entries:?}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, resolved as theirs or as the working tree
/// holds it, which moves the current branch's node to the conflicted path, then as mine, which
/// moves it back, and then again as theirs or as the working tree holds it, keeps the file once:
/// the last resolve moves the node to the conflicted path again, and the merge revision holds the
/// file there on the current branch's node and nothing at the path it left, with the move and the
/// edit in its delta. So it is, resolved as theirs last, where the view comes to leave the
/// conflicted path out before the last resolve, which writes nothing there.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_after_resolves_moving_the_current_branchs_node_there_and_back_keeps_it_once() {
    const ORDERS: [(Option<Side>, Option<Side>, bool); 6] = [
        (Some(Side::Theirs), Some(Side::Theirs), false),
        (Some(Side::Theirs), None, false),
        (None, Some(Side::Theirs), false),
        (None, None, false),
        (Some(Side::Theirs), Some(Side::Theirs), true),
        (None, Some(Side::Theirs), true),
    ];
    for case in &MOVED_AND_EDITED {
        for (first, last, left_out) in ORDERS {
            run(
                "a_resolve_after_resolves_moving_the_current_branchs_node_there_and_back_keeps_it_once",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!(
                        "{:?} into {:?}, resolved {first:?}, then as mine, then {last:?}, left \
                         out: {left_out}",
                        case.feature, case.main
                    );
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let node = node_id_at(&instance, current(&instance).await, case.current)
                        .await
                        .expect("the current branch's file");
                    resolve_conflict(&instance, case.conflict, first).await;
                    resolve_to(&instance, &[case.conflict], Side::Mine).await;
                    if left_out {
                        set_view(&mut instance, &format!("/{}\n", case.conflict));
                    }
                    let held_before = working_tree(&instance.path).get(case.conflict).cloned();

                    if let Some(side) = last {
                        try_resolve_to(&instance, &[case.conflict], side)
                            .await
                            .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));
                    } else {
                        write(&instance, case.conflict, "edited by hand");
                        try_resolve_plainly(&instance, &[case.conflict])
                            .await
                            .unwrap_or_else(|err| panic!("{context}: the resolve failed: {err:?}"));
                    }

                    if left_out {
                        assert_eq!(
                            working_tree(&instance.path).get(case.conflict),
                            held_before.as_ref(),
                            "{context}: written out of view"
                        );
                    }
                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                    assert_eq!(
                        shared_file_ids(&instance, merged).await,
                        Vec::new(),
                        "{context}"
                    );
                    assert_eq!(
                        node_id_at(&instance, merged, case.conflict).await.ok(),
                        Some(node),
                        "{context}: the file is on the current branch's node"
                    );
                    let (_, files) = held(&instance, merged).await;
                    assert!(
                        !files.iter().any(|file| file == case.current),
                        "{context}: the merge revision holds {files:?}"
                    );
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        records_the_move_alone(&entries, case.conflict, true),
                        "{context}: the delta records no move with the edit alone: {entries:?}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, resolved as theirs or as the working tree
/// holds it, which moves the current branch's node to the conflicted path, then resolved as theirs
/// again, at that path or at every merged path, keeps the file on that node: the merge revision
/// holds it at the conflicted path with the merged branch's content, and its delta records the
/// move of the file there with the edit, not an add.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_theirs_after_one_moving_the_current_branchs_node_records_the_move() {
    const ORDERS: [(Option<Side>, bool); 3] = [
        (Some(Side::Theirs), true),
        (Some(Side::Theirs), false),
        (None, true),
    ];
    for case in &MOVED_AND_EDITED {
        for (earlier, at_the_path) in ORDERS {
            run(
                "a_resolve_as_theirs_after_one_moving_the_current_branchs_node_records_the_move",
                &TREE,
                move |instance| async move {
                    let context = format!(
                        "{:?} into {:?}, resolved {earlier:?}, then as theirs at the path \
                         {at_the_path}",
                        case.feature, case.main
                    );
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let node = node_id_at(&instance, current(&instance).await, case.current)
                        .await
                        .expect("the current branch's file");
                    resolve_conflict(&instance, case.conflict, earlier).await;

                    let later: &[&str] = if at_the_path { &[case.conflict] } else { &[] };
                    resolve_to(&instance, later, Side::Theirs).await;
                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));

                    assert_eq!(
                        node_id_at(&instance, merged, case.conflict).await.ok(),
                        Some(node),
                        "{context}: the file is on the current branch's node"
                    );
                    assert_eq!(
                        working_tree(&instance.path).get(case.conflict),
                        Some(&b"feature".to_vec()),
                        "{context}"
                    );
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        records_the_move_alone(&entries, case.conflict, true),
                        "{context}: the delta records no move with the edit alone: {entries:?}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, resolved as theirs or as the working tree
/// holds it, which moves the current branch's node to the conflicted path, then resolved as mine,
/// puts the node back at the path the current revision holds it at: the merge revision holds the
/// file there, on that node, with the current branch's content, and its delta records neither a
/// move nor an edit of the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_mine_after_one_moving_the_current_branchs_node_records_no_move() {
    for case in &MOVED_AND_EDITED {
        for earlier in [Some(Side::Theirs), None] {
            run(
                "a_resolve_as_mine_after_one_moving_the_current_branchs_node_records_no_move",
                &TREE,
                move |instance| async move {
                    let context = format!(
                        "{:?} into {:?}, resolved {earlier:?}, then as mine",
                        case.feature, case.main
                    );
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let node = node_id_at(&instance, current(&instance).await, case.current)
                        .await
                        .expect("the current branch's file");
                    resolve_conflict(&instance, case.conflict, earlier).await;

                    resolve_to(&instance, &[case.conflict], Side::Mine).await;
                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));

                    assert_eq!(
                        node_id_at(&instance, merged, case.current).await.ok(),
                        Some(node),
                        "{context}: the file is on the current branch's node"
                    );
                    let tree = working_tree(&instance.path);
                    assert_eq!(tree.get(case.current), Some(&b"main".to_vec()), "{context}");
                    assert_eq!(tree.get(case.conflict), None, "{context}");
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        entries.iter().all(|(action, _, flags, file)| !*file
                            || (*action != change::FileAction::Move as u16
                                && *action != change::FileAction::Add as u16
                                && flags & change::Flags::Modify.bits() == 0)),
                        "{context}: the delta records a change of the file: {entries:?}"
                    );
                },
            )
            .await;
        }
    }
}

/// A conflict over a file whose directory the merged branch moved, edited on both branches,
/// resolved as the working tree holds it after an edit by hand at the conflicted path: the current
/// branch's file at the directory's old path leaves the working tree, with the directory it
/// empties, whose deletion is staged, and the merge revision holds the file once, at the conflicted
/// path, on the current branch's node. Where that file holds local work, the resolve is refused,
/// and the working tree and the staged revision stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_below_a_directory_the_merged_branch_moved_removes_the_current_file() {
    for local_work in [false, true] {
        run(
            "a_plain_resolve_below_a_directory_the_merged_branch_moved_removes_the_current_file",
            &TREE,
            move |instance| async move {
                let context = format!("local work: {local_work}");
                let feature = moving(&MOVES[2], Some("feature"));
                let main = [Edit::Write("Dir/Sub/c.txt", "main")];
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{context}: the merge committed");
                let node = node_id_at(&instance, current(&instance).await, "Dir/Sub/c.txt")
                    .await
                    .expect("the current branch's file");
                assert_eq!(
                    staged(&instance).await.0,
                    vec!["Dir/Zub/c.txt".to_string()],
                    "{context}"
                );
                if local_work {
                    write(&instance, "Dir/Sub/c.txt", "local edit");
                }
                write(&instance, "Dir/Zub/c.txt", "by hand");
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_plainly(&instance, &["Dir/Zub/c.txt"]).await;

                if local_work {
                    assert!(
                        resolved
                            .as_ref()
                            .is_err_and(|err| err.is_local_modifications()),
                        "{context}: {resolved:?}"
                    );
                    assert_eq!(working_tree(&instance.path), tree, "{context}");
                    assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                    return;
                }
                resolved.expect("Failed to resolve");
                let mut expected = tree;
                expected.remove("Dir/Sub/c.txt");
                assert_eq!(working_tree(&instance.path), expected, "{context}");
                assert!(!instance.path.join("Dir/Sub").exists(), "{context}");
                let emptied = node_at(&instance, staged_revision(&instance).await, "Dir/Sub").await;
                assert!(emptied.is_staged_delete(), "{context}: {:?}", emptied.flags);
                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                let (_, files) = held(&instance, merged).await;
                assert!(files.contains(&"Dir/Zub/c.txt".to_string()), "{files:?}");
                assert!(!files.contains(&"Dir/Sub/c.txt".to_string()), "{files:?}");
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/Zub/c.txt").await.ok(),
                    Some(node)
                );
                assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            },
        )
        .await;
    }
}

/// How a test resolves the conflicts of a cherry-pick or a revert in progress.
#[derive(Clone, Copy, Debug)]
enum Picked {
    /// A cherry-pick.
    CherryPick,
    /// A revert.
    Revert,
}

/// Resolves `paths` of the cherry-pick or revert `picked` names, or every conflict where `paths`
/// is empty, taking `side`, or as the working tree holds them where `side` is `None`.
async fn resolve_picked(instance: &Instance, picked: Picked, side: Option<Side>, paths: &[&str]) {
    let (conflicts, _) = staged(instance).await;
    let paths = if paths.is_empty() {
        conflicts.iter().map(String::as_str).collect()
    } else {
        paths.to_vec()
    };
    try_resolve_in(instance, Some(picked), side, &paths)
        .await
        .expect("Failed to resolve");
}

/// Resolves `paths` of the merge in progress, or of the cherry-pick or revert `picked` names,
/// taking `side`, or as the working tree holds them where `side` is `None`. A refusal answers
/// whether the resolve was refused as not supported, with the error.
async fn try_resolve_in(
    instance: &Instance,
    picked: Option<Picked>,
    side: Option<Side>,
    paths: &[&str],
) -> Result<(), (bool, String)> {
    let named = named_all(instance, paths);
    let (repository, token) = (instance.repository.clone(), &instance.write_token);
    let refused =
        |not_supported: bool, err: &dyn std::fmt::Debug| (not_supported, format!("{err:?}"));
    match (picked, side) {
        (None, None) => try_resolve_plainly(instance, paths)
            .await
            .map_err(|err| refused(err.is_not_supported(), &err)),
        (None, Some(side)) => try_resolve_to(instance, paths, side)
            .await
            .map_err(|err| refused(err.is_not_supported(), &err)),
        (Some(Picked::CherryPick), None) => {
            lore_revision::revision::cherry_pick::cherry_pick_resolve_boxed(
                repository, token, named,
            )
            .await
            .map_err(|err| refused(err.is_not_supported(), &err))
        }
        (Some(Picked::Revert), None) => {
            lore_revision::revision::revert::revert_resolve_boxed(repository, token, named)
                .await
                .map_err(|err| refused(err.is_not_supported(), &err))
        }
        (Some(Picked::CherryPick), Some(Side::Mine)) => {
            lore_revision::revision::cherry_pick::cherry_pick_resolve_mine_boxed(
                repository, token, named,
            )
            .await
            .map_err(|err| refused(err.is_not_supported(), &err))
        }
        (Some(Picked::CherryPick), Some(Side::Theirs)) => {
            lore_revision::revision::cherry_pick::cherry_pick_resolve_theirs_boxed(
                repository, token, named,
            )
            .await
            .map_err(|err| refused(err.is_not_supported(), &err))
        }
        (Some(Picked::Revert), Some(Side::Mine)) => {
            lore_revision::revision::revert::revert_resolve_mine_boxed(repository, token, named)
                .await
                .map_err(|err| refused(err.is_not_supported(), &err))
        }
        (Some(Picked::Revert), Some(Side::Theirs)) => {
            lore_revision::revision::revert::revert_resolve_theirs_boxed(repository, token, named)
                .await
                .map_err(|err| refused(err.is_not_supported(), &err))
        }
    }
}

/// A cherry-pick of a revision that moved and edited a file, or moved its directory and edited it,
/// onto a branch that edited it, and a revert of such a revision the branch edited the file since,
/// each conflicting, resolved to either side or as the working tree holds the conflicted path after
/// an edit by hand, leave the file once, with its file ID, as that side holds it or at the
/// conflicted path, in the working tree and in the revision committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_or_a_revert_resolved_to_a_side_or_plainly_keeps_the_file_once() {
    for moved in [&MOVES[0], &MOVES[2]] {
        for picked in [Picked::CherryPick, Picked::Revert] {
            for side in [Some(Side::Mine), Some(Side::Theirs), None] {
                run(
                    "a_cherry_pick_or_a_revert_resolved_to_a_side_or_plainly_keeps_the_file_once",
                    &TREE,
                    move |instance| async move {
                        let file_id = node_at(&instance, current(&instance).await, moved.file)
                            .await
                            .address
                            .context;
                        let moving = moving(moved, Some("moved"));
                        let (file, file_moved) = (moved.file, moved.file_moved);
                        let sides = match picked {
                            Picked::CherryPick => {
                                create_branch(&instance, "feature").await;
                                let picked_revision =
                                    commit_edits(&instance, &moving, "Move").await;
                                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                                commit_edits(&instance, &[Edit::Write(file, "main")], "Edit").await;
                                cherry_pick_boxed(
                                    instance.repository.clone(),
                                    &instance.write_token,
                                    picked_revision,
                                    CherryPickOptions {
                                        message: "Cherry-pick".to_string(),
                                        no_commit: false,
                                        inherit_metadata: MetadataInherit::default(),
                                    },
                                )
                                .await
                                .expect("Failed to cherry-pick");
                                [(file, "main", file_moved), (file_moved, "moved", file)]
                            }
                            Picked::Revert => {
                                let reverted = commit_edits(&instance, &moving, "Move").await;
                                commit_edits(&instance, &[Edit::Write(file_moved, "main")], "Edit")
                                    .await;
                                revert_boxed(
                                    instance.repository.clone(),
                                    &instance.write_token,
                                    reverted,
                                    RevertOptions {
                                        message: "Revert".to_string(),
                                        no_commit: false,
                                    },
                                )
                                .await
                                .expect("Failed to revert");
                                [(file_moved, "main", file), (file, file, file_moved)]
                            }
                        };
                        let context = format!("{moved:?}, {picked:?} resolved {side:?}");
                        let (conflicts, _) = staged(&instance).await;
                        assert!(!conflicts.is_empty(), "{context}: no conflict");
                        let (kept, content, gone) = match side {
                            Some(Side::Mine) => sides[0],
                            Some(Side::Theirs) => sides[1],
                            None => {
                                let [(at, ..), (other, ..)] = sides;
                                let (kept, gone) = if conflicts.iter().any(|path| path == at) {
                                    (at, other)
                                } else {
                                    (other, at)
                                };
                                write(&instance, kept, "by hand");
                                (kept, "by hand", gone)
                            }
                        };

                        resolve_picked(&instance, picked, side, &[]).await;
                        let committed = commit(&instance, "Resolved").await.expect("the commit");

                        let tree = working_tree(&instance.path);
                        assert_eq!(
                            tree.get(kept),
                            Some(&content.as_bytes().to_vec()),
                            "{context}"
                        );
                        assert_eq!(tree.get(gone), None, "{context}");
                        let (_, files) = held(&instance, committed).await;
                        assert!(files.contains(&kept.to_string()), "{context}: {files:?}");
                        assert!(!files.contains(&gone.to_string()), "{context}: {files:?}");
                        assert_eq!(
                            node_at(&instance, committed, kept).await.address.context,
                            file_id,
                            "{context}"
                        );
                        assert_eq!(
                            shared_file_ids(&instance, committed).await,
                            Vec::new(),
                            "{context}"
                        );
                    },
                )
                .await;
            }
        }
    }
}

/// A conflict over a file whose directory one branch moved, resolved where the view leaves out
/// the current branch's directory: as mine, the file is staged where the current branch holds it
/// and not written there; as theirs, where the current branch moved the directory, the file is
/// staged where the merged branch holds it. Each merge commits the file once, on the current
/// branch's node, which its history records the merge keeping, and the directories the side taken
/// holds alone, as with no view.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_below_a_moved_directory_the_view_leaves_out_stages_the_file_without_writing_it()
{
    for side in [Side::Mine, Side::Theirs] {
        run(
            "a_resolve_below_a_moved_directory_the_view_leaves_out_stages_the_file_without_writing_it",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let (feature, main, excluded, kept, gone, current_at) = match side {
                    Side::Mine => (
                        moving(&MOVES[2], Some("feature")),
                        vec![Edit::Write("Dir/Sub/c.txt", "main")],
                        "Dir/Sub",
                        "Dir/Sub/c.txt",
                        "Dir/Zub/c.txt",
                        "Dir/Sub/c.txt",
                    ),
                    Side::Theirs => (
                        vec![Edit::Write("Dir/Sub/c.txt", "feature")],
                        moving(&MOVES[2], Some("main")),
                        "Dir/Zub",
                        "Dir/Sub/c.txt",
                        "Dir/Zub/c.txt",
                        "Dir/Zub/c.txt",
                    ),
                };
                create_branch(&instance, "feature").await;
                commit_edits(&instance, &feature, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let mine = commit_edits(&instance, &main, "Main").await;
                let node = node_id_at(&instance, mine, current_at)
                    .await
                    .expect("the current branch's file");
                exclude(&mut instance, excluded);
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "the merge conflicts"
                );
                let (conflicts, _) = staged(&instance).await;
                let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();

                resolve_to(&instance, &conflicts, side).await;
                let merged = commit(&instance, "Merge").await.expect("the merge commits");

                let context = format!("resolved {side:?}");
                let (_, files) = held(&instance, merged).await;
                assert!(files.contains(&kept.to_string()), "{context}: {files:?}");
                assert!(!files.contains(&gone.to_string()), "{context}: {files:?}");
                assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
                assert_eq!(
                    node_id_at(&instance, merged, kept).await.ok(),
                    Some(node),
                    "{context}: the file kept isn't the current branch's node"
                );
                let history = file_history(&instance, merged, kept).await;
                assert!(
                    history
                        .iter()
                        .all(|(revision, action, ..)| *revision != merged
                            || !matches!(action, LoreFileAction::Add | LoreFileAction::Delete)),
                    "{context}: {history:?}"
                );
                let mut directories: Vec<String> = nodes(&instance, merged)
                    .await
                    .into_iter()
                    .filter(|(_, node)| node.is_directory() && !node.is_staged_delete())
                    .map(|(path, _)| path)
                    .collect();
                directories.sort();
                assert_eq!(directories, ["Dir", "Dir/Sub"], "{context}");
                let tree = working_tree(&instance.path);
                assert!(
                    tree.keys()
                        .all(|path| !path.starts_with(&format!("{excluded}/"))),
                    "{context}: {tree:?}"
                );
                if let Side::Mine = side {
                    assert_eq!(
                        node_at(&instance, merged, kept).await.address.hash,
                        node_at(&instance, mine, kept).await.address.hash,
                        "{context}"
                    );
                }
            },
        )
        .await;
    }
}

/// A conflict over a file whose directory the merged branch moved, resolved as theirs, which moves
/// the current branch's node to the moved path, and then as mine after the view comes to leave out
/// the moved directory, moves the node back to the current branch's path and leaves the working
/// tree's file at the path the view leaves out alone: a file the user put there keeps its content,
/// and the staged revision holds the file at the current branch's path alone, on its node, and
/// stages the deletion of the moved directory it empties.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_mine_moving_the_node_back_leaves_a_file_the_view_leaves_out_alone() {
    run(
        "a_resolve_as_mine_moving_the_node_back_leaves_a_file_the_view_leaves_out_alone",
        &TREE,
        |instance| async move {
            let mut instance = instance;
            let feature = moving(&MOVES[2], Some("feature"));
            let main = [Edit::Write("Dir/Sub/c.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let node = node_id_at(&instance, current(&instance).await, "Dir/Sub/c.txt")
                .await
                .expect("the current branch's file");
            resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Theirs).await;
            exclude(&mut instance, "Dir/Zub");
            write(&instance, "Dir/Zub/c.txt", "local");

            resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Mine).await;

            assert_eq!(
                working_tree(&instance.path).get("Dir/Zub/c.txt"),
                Some(&b"local".to_vec())
            );
            let resolved = staged_revision(&instance).await;
            assert_eq!(
                node_id_at(&instance, resolved, "Dir/Sub/c.txt").await.ok(),
                Some(node)
            );
            let (_, files) = held(&instance, resolved).await;
            assert!(
                files.iter().all(|path| !path.starts_with("Dir/Zub/")),
                "{files:?}"
            );
            let emptied = node_at(&instance, resolved, "Dir/Zub").await;
            assert!(emptied.is_staged_delete(), "{:?}", emptied.flags);
        },
    )
    .await;
}

/// A conflict over a file whose directory the merged branch moved and both branches edited, resolved
/// as theirs, which moves the current branch's node to the moved path and stages the current
/// branch's directory deleted, and as theirs again after the view comes to leave out that
/// directory, keeps the file at the moved path alone and leaves a file the user put at the path the
/// view leaves out alone, edited or not: the resolve neither refuses over it nor removes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_as_theirs_leaves_the_current_branchs_file_the_view_leaves_out_alone() {
    for content in ["main", "local"] {
        run(
            "a_resolve_as_theirs_leaves_the_current_branchs_file_the_view_leaves_out_alone",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let feature = moving(&MOVES[2], Some("feature"));
                let main = [Edit::Write("Dir/Sub/c.txt", "main")];
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "{content}: the merge committed");
                resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Theirs).await;
                set_view(&mut instance, "/Dir/Sub\n");
                write(&instance, "Dir/Sub/c.txt", content);

                resolve_to(&instance, &["Dir/Zub/c.txt"], Side::Theirs).await;

                assert_eq!(
                    working_tree(&instance.path).get("Dir/Sub/c.txt"),
                    Some(&content.as_bytes().to_vec()),
                    "{content}"
                );
                let (_, files) = held(&instance, staged_revision(&instance).await).await;
                assert!(
                    files.contains(&"Dir/Zub/c.txt".to_string()),
                    "{content}: {files:?}"
                );
                assert!(
                    files.iter().all(|path| !path.starts_with("Dir/Sub/")),
                    "{content}: {files:?}"
                );
            },
        )
        .await;
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place
/// ([`MOVED_AND_EDITED`]), the move on either branch, where the view comes to leave out the path the
/// current branch holds the file at while the working tree holds a file written there, resolved as
/// theirs or as the working tree holds it, moves the current branch's node to the conflicted path
/// in the staged tree and leaves that file alone: it keeps its content, the merge revision holds
/// the file at the conflicted path alone, on that node, and its delta records the move with the
/// edit.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_moving_the_node_from_a_path_the_view_leaves_out_leaves_the_file_there_alone() {
    for case in &MOVED_AND_EDITED {
        for side in [Some(Side::Theirs), None] {
            run(
                "a_resolve_moving_the_node_from_a_path_the_view_leaves_out_leaves_the_file_there_alone",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context =
                        format!("{:?} into {:?}, resolved {side:?}", case.feature, case.main);
                    let (committed, _) = merge(&instance, case.feature, case.main).await;
                    assert!(!committed, "{context}: the merge committed");
                    let node = node_id_at(&instance, current(&instance).await, case.current)
                        .await
                        .expect("the current branch's file");
                    set_view(&mut instance, &format!("/{}\n", case.current));
                    write(&instance, case.current, "local");

                    resolve_conflict(&instance, case.conflict, side).await;

                    assert_eq!(
                        working_tree(&instance.path).get(case.current),
                        Some(&b"local".to_vec()),
                        "{context}"
                    );
                    let merged = commit(&instance, "Merge")
                        .await
                        .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                    assert_eq!(
                        node_id_at(&instance, merged, case.conflict).await.ok(),
                        Some(node),
                        "{context}: the file is on the current branch's node"
                    );
                    let (_, files) = held(&instance, merged).await;
                    assert!(
                        !files.contains(&case.current.to_string()),
                        "{context}: {files:?}"
                    );
                    let entries = delta_entries(&instance, merged).await;
                    assert!(
                        records_the_move_alone(&entries, case.conflict, true),
                        "{context}: the delta records no move with the edit alone: {entries:?}"
                    );
                },
            )
            .await;
        }
    }
}

/// A resolve as theirs of every merged path, where the current branch moved a directory and the
/// merged branch edited a file in it, which the merge took at the moved path, and the view leaves
/// out the directory's path on the merged branch, stages the file there on the current branch's
/// node with the merged branch's content, without writing it, and the directory the current branch
/// moved goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_every_path_as_theirs_takes_a_file_back_where_the_view_leaves_it_out() {
    run(
        "a_resolve_of_every_path_as_theirs_takes_a_file_back_where_the_view_leaves_it_out",
        &TREE,
        |instance| async move {
            let mut instance = instance;
            let feature = [
                Edit::Write("Dir/Sub/c.txt", "feature"),
                Edit::Write("Top.txt", "feature"),
            ];
            let main = [
                Edit::Move("Dir/Sub", "Dir/Zub"),
                Edit::Write("Top.txt", "main"),
            ];
            create_branch(&instance, "feature").await;
            let theirs = commit_edits(&instance, &feature, "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let mine = commit_edits(&instance, &main, "Main").await;
            let node = node_id_at(&instance, mine, "Dir/Zub/c.txt")
                .await
                .expect("the current branch's file");
            set_view(&mut instance, "/Dir/Sub\n");
            assert!(
                !merge_branch(&instance, "feature").await,
                "the merge conflicts"
            );

            resolve_to(&instance, &[], Side::Theirs).await;
            let merged = commit(&instance, "Merge").await.expect("the merge commits");

            assert_eq!(
                node_id_at(&instance, merged, "Dir/Sub/c.txt").await.ok(),
                Some(node),
                "the file isn't on the current branch's node"
            );
            assert_eq!(
                node_at(&instance, merged, "Dir/Sub/c.txt").await.address,
                node_at(&instance, theirs, "Dir/Sub/c.txt").await.address
            );
            let (_, files) = held(&instance, merged).await;
            assert!(!files.contains(&"Dir/Zub/c.txt".to_string()), "{files:?}");
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            let tree = working_tree(&instance.path);
            assert!(
                tree.keys()
                    .all(|path| !path.starts_with("Dir/Sub/") && !path.starts_with("Dir/Zub/")),
                "{tree:?}"
            );
            assert_eq!(tree.get("Top.txt"), Some(&b"feature".to_vec()));
        },
    )
    .await;
}

/// A change the merged branch makes at a path the view leaves out, beside the edits of `Top.txt` on
/// both branches that keep the merge from committing: the edits of each branch, the directory the
/// view leaves out, and the path of the file as the current branch and as the merged branch hold
/// it, `None` where a branch lacks it.
struct LeftOut {
    feature: &'static [Edit],
    main: &'static [Edit],
    excluded: &'static str,
    file: [Option<&'static str>; 2],
}

/// Changes at paths the view leaves out: the merged branch's edit alone; edits on both branches;
/// different files added on both; an edit against a deletion, either way round; and the deletion
/// of the file's directory against an edit.
const LEFT_OUT: [LeftOut; 6] = [
    LeftOut {
        feature: &[Edit::Write("Dir/Sub/c.txt", "feature")],
        main: &[],
        excluded: "Dir/Sub",
        file: [Some("Dir/Sub/c.txt"), Some("Dir/Sub/c.txt")],
    },
    LeftOut {
        feature: &[Edit::Write("Dir/Sub/c.txt", "feature")],
        main: &[Edit::Write("Dir/Sub/c.txt", "main")],
        excluded: "Dir/Sub",
        file: [Some("Dir/Sub/c.txt"), Some("Dir/Sub/c.txt")],
    },
    LeftOut {
        feature: &[Edit::Write("Dir/Sub/new.txt", "feature")],
        main: &[Edit::Write("Dir/Sub/new.txt", "main")],
        excluded: "Dir/Sub",
        file: [Some("Dir/Sub/new.txt"), Some("Dir/Sub/new.txt")],
    },
    LeftOut {
        feature: &[Edit::Delete("Dir/Sub/c.txt")],
        main: &[Edit::Write("Dir/Sub/c.txt", "main")],
        excluded: "Dir/Sub",
        file: [Some("Dir/Sub/c.txt"), None],
    },
    LeftOut {
        feature: &[Edit::Write("Dir/Sub/c.txt", "feature")],
        main: &[Edit::Delete("Dir/Sub/c.txt")],
        excluded: "Dir/Sub",
        file: [None, Some("Dir/Sub/c.txt")],
    },
    LeftOut {
        feature: &[Edit::Delete("Dir/Sub")],
        main: &[Edit::Write("Dir/Sub/c.txt", "main")],
        excluded: "Dir/Sub",
        file: [Some("Dir/Sub/c.txt"), None],
    },
];

/// The paths `revision` holds, each with its content hash where it holds a file, `None` for a
/// directory, sorted.
async fn tree_held(instance: &Instance, revision: Hash) -> Vec<(String, Option<Hash>)> {
    let mut paths: Vec<(String, Option<Hash>)> = nodes(instance, revision)
        .await
        .into_iter()
        .filter(|(_, node)| !node.is_staged_delete())
        .map(|(path, node)| {
            let hash = (!node.is_directory()).then_some(node.address.hash);
            (path, hash)
        })
        .collect();
    paths.sort();
    paths
}

/// A resolve of every merged path to either side, where the merged branch changed a file the view
/// leaves out ([`LEFT_OUT`]), which the merge staged with the merged branch's side taken, stages
/// the file there as the side taken holds it, without writing it: the working tree holds nothing
/// the view leaves out, after the resolve and after the commit, and the merge revision holds the
/// side's file, or no file where the side lacks it. The file keeps the current branch's file ID
/// where that branch holds a file there, so a file both branches added stays the current branch's
/// file. The merge revision holds the paths and contents the same merge and resolve hold with no
/// view, directories included.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_every_path_stages_a_file_the_view_leaves_out_without_writing_it() {
    for case in &LEFT_OUT {
        for side in [Side::Mine, Side::Theirs] {
            let trees = Arc::new(parking_lot::Mutex::new([None, None]));
            for left_out in [false, true] {
                let held_trees = trees.clone();
                run(
                    "a_resolve_of_every_path_stages_a_file_the_view_leaves_out_without_writing_it",
                    &TREE,
                    move |instance| async move {
                        let tree = resolved_left_out(instance, case, side, left_out).await;
                        held_trees.lock()[usize::from(left_out)] = Some(tree);
                    },
                )
                .await;
            }
            let [in_view, left_out] = &*trees.lock();
            assert_eq!(
                in_view, left_out,
                "{:?} into {:?}, resolved {side:?}: the trees with no view and with the view",
                case.feature, case.main
            );
        }
    }
}

/// Merges the feature branch into main with `case`'s edits ([`LeftOut`]), with the view leaving
/// out its directory where `left_out` says, resolves every merged path taking `side` and commits,
/// checking what [`a_resolve_of_every_path_stages_a_file_the_view_leaves_out_without_writing_it`]
/// describes. Answers the tree of the merge revision ([`tree_held`]).
async fn resolved_left_out(
    instance: Instance,
    case: &LeftOut,
    side: Side,
    left_out: bool,
) -> Vec<(String, Option<Hash>)> {
    let mut instance = instance;
    let context = format!(
        "{:?} into {:?}, resolved {side:?}, left out: {left_out}",
        case.feature, case.main
    );
    let feature: Vec<Edit> = case
        .feature
        .iter()
        .copied()
        .chain([Edit::Write("Top.txt", "feature")])
        .collect();
    let main: Vec<Edit> = case
        .main
        .iter()
        .copied()
        .chain([Edit::Write("Top.txt", "main")])
        .collect();
    create_branch(&instance, "feature").await;
    let theirs = commit_edits(&instance, &feature, "Feature").await;
    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
    let mine = commit_edits(&instance, &main, "Main").await;
    if left_out {
        exclude(&mut instance, case.excluded);
    }
    assert!(
        !merge_branch(&instance, "feature").await,
        "{context}: the merge committed"
    );
    let excluded = format!("{}/", case.excluded);
    let on_disk = |instance: &Instance| -> Vec<String> {
        working_tree(&instance.path)
            .into_keys()
            .filter(|path| left_out && path.starts_with(&excluded))
            .collect()
    };

    resolve_to(&instance, &[], side).await;

    assert_eq!(on_disk(&instance), Vec::<String>::new(), "{context}");
    let merged = commit(&instance, "Merge").await.expect("the merge commits");
    assert_eq!(on_disk(&instance), Vec::<String>::new(), "{context}");
    let (taken, held_at, other_at) = match side {
        Side::Mine => (mine, case.file[0], case.file[1]),
        Side::Theirs => (theirs, case.file[1], case.file[0]),
    };
    let (_, files) = held(&instance, merged).await;
    if let Some(path) = held_at {
        assert!(files.contains(&path.to_string()), "{context}: {files:?}");
        let file_id = match case.file[0] {
            Some(current_at) => node_at(&instance, mine, current_at).await,
            None => node_at(&instance, theirs, path).await,
        }
        .address
        .context;
        let kept = node_at(&instance, merged, path).await.address;
        assert_eq!(
            kept.hash,
            node_at(&instance, taken, path).await.address.hash,
            "{context}"
        );
        assert_eq!(kept.context, file_id, "{context}");
    } else {
        let gone = other_at.expect("a branch holds the file");
        assert!(
            files.iter().all(|held| !held.eq_ignore_ascii_case(gone)),
            "{context}: {files:?}"
        );
    }
    assert_eq!(
        shared_file_ids(&instance, merged).await,
        Vec::new(),
        "{context}"
    );
    tree_held(&instance, merged).await
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, after which the view leaves
/// out the directory of both files, resolved as theirs at both paths in one call, writes nothing
/// in the directory, and the merge revision holds each file once, as the merged branch holds it,
/// on the nodes a resolve in the view keeps them on: the moved file on the current branch's node,
/// the other on a node of its own, with the move of the moved file and its edit, and the add of
/// the other, in the merge revision's delta.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_where_the_view_leaves_them_out_write_nothing() {
    run(
        "edits_at_both_ends_of_a_move_resolved_where_the_view_leaves_them_out_write_nothing",
        &TREE,
        |instance| async move {
            let mut instance = instance;
            let moved = node_id_at(&instance, current(&instance).await, "Dir/a.txt")
                .await
                .expect("the moved file");
            let (feature, main) = &EDITS_AT_BOTH_ENDS;
            create_branch(&instance, "feature").await;
            let theirs = commit_edits(&instance, feature, "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, main, "Main").await;
            assert!(
                !merge_branch(&instance, "feature").await,
                "the merge conflicts"
            );
            exclude(&mut instance, "Dir");
            let on_disk = |instance: &Instance| -> Vec<String> {
                working_tree(&instance.path)
                    .into_keys()
                    .filter(|path| path.starts_with("Dir/"))
                    .collect()
            };

            resolve_to(&instance, &["Dir/a.txt", "Dir/b.txt"], Side::Theirs).await;

            assert_eq!(on_disk(&instance), Vec::<String>::new());
            let merged = commit(&instance, "Merge").await.expect("the merge commits");
            assert_eq!(on_disk(&instance), Vec::<String>::new());
            for path in ["Dir/a.txt", "Dir/b.txt"] {
                assert_eq!(
                    node_at(&instance, merged, path).await.address,
                    node_at(&instance, theirs, path).await.address,
                    "{path}"
                );
            }
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
            assert_eq!(
                node_id_at(&instance, merged, "Dir/a.txt").await.ok(),
                Some(moved),
                "the moved file is on the current branch's node"
            );
            assert_ne!(
                node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                Some(moved),
                "the other file is on the current branch's node of the moved file"
            );
            let entries = delta_entries(&instance, merged).await;
            assert!(
                records_the_move_alone(&entries, "Dir/a.txt", true)
                    && records_an_add(&entries, "Dir/b.txt"),
                "the delta records no move of the moved file with its edit and add of the other: \
                 {entries:?}"
            );
            assert!(
                !records_a_directory_add(&entries, "Dir"),
                "the delta records Dir, which both parents hold, as added: {entries:?}"
            );
        },
    )
    .await;
}

/// A resolve of every path as theirs, where the view leaves out a directory holding a file both
/// branches edited, stages the merged branch's file there and leaves alone an entry of the working
/// tree beside it named as one of the copies a conflicted merge writes.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_at_a_path_the_view_leaves_out_leaves_an_entry_named_as_a_merge_copy_alone() {
    run(
        "a_resolve_at_a_path_the_view_leaves_out_leaves_an_entry_named_as_a_merge_copy_alone",
        &TREE,
        |instance| async move {
            let mut instance = instance;
            create_branch(&instance, "feature").await;
            let theirs = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/Sub/c.txt", "feature"),
                    Edit::Write("Top.txt", "feature"),
                ],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/Sub/c.txt", "main"),
                    Edit::Write("Top.txt", "main"),
                ],
                "Main",
            )
            .await;
            exclude(&mut instance, "Dir/Sub");
            assert!(
                !merge_branch(&instance, "feature").await,
                "the merge conflicts"
            );
            let beside = instance.path.join("Dir/Sub/c.txt~mine");
            std::fs::create_dir_all(&beside).expect("Failed to create the directory");

            resolve_to(&instance, &[], Side::Theirs).await;

            assert!(beside.is_dir(), "the entry beside the path was removed");
            let merged = commit(&instance, "Merge").await.expect("the merge commits");
            assert_eq!(
                node_at(&instance, merged, "Dir/Sub/c.txt").await.address,
                node_at(&instance, theirs, "Dir/Sub/c.txt").await.address
            );
        },
    )
    .await;
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, or the cherry-pick of the
/// merged branch's edits, where the branches hold the moved file at different node IDs, its two
/// paths resolved one after the other to different sides, the path the move replaced as theirs and
/// the path the file left as mine, in either order: the resolve as theirs keeps the current
/// branch's file ID at the path the move replaced with the merged branch's other file, which no
/// read by node ID connects to the moved file, and the resolve as mine deletes the merge's node of
/// the moved file at the path it left, which would leave the moved file's content nowhere. The
/// later resolve is refused before it writes anything, in the view and where the view comes to
/// leave out either path: the working tree and the staged revision stay as the earlier resolve
/// left them.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_at_different_node_ids_resolved_to_different_sides_are_refused()
 {
    type Resolve = (&'static str, Side);
    const ORDERS: [(Resolve, Resolve); 2] = [
        (("Dir/b.txt", Side::Theirs), ("Dir/new.txt", Side::Mine)),
        (("Dir/new.txt", Side::Mine), ("Dir/b.txt", Side::Theirs)),
    ];
    let mut failures = Vec::new();
    for (picked, left_out) in [
        (None, None),
        (Some(Picked::CherryPick), None),
        (None, Some("Dir/b.txt")),
        (None, Some("Dir/new.txt")),
    ] {
        for (earlier, later) in ORDERS {
            failures.extend(
                run(
                    "edits_at_both_ends_of_a_move_at_different_node_ids_resolved_to_different_sides_are_refused",
                    &TREE,
                    move |instance| async move {
                        let mut instance = instance;
                        let context = format!(
                            "{earlier:?}, then {later:?}, {picked:?}, left out: {left_out:?}"
                        );
                        let (_, theirs, _) = commit_edits_at_both_ends(&instance, true).await;
                        if picked.is_some() {
                            cherry_pick(&instance, theirs, "Cherry-pick").await;
                        } else {
                            assert!(
                                !merge_branch(&instance, "feature").await,
                                "{context}: the merge committed"
                            );
                        }
                        if let Some(path) = left_out {
                            set_view(&mut instance, &format!("/{path}\n"));
                        }
                        if let Err(err) =
                            try_resolve_in(&instance, picked, Some(earlier.1), &[earlier.0]).await
                        {
                            return vec![format!("{context}: the earlier resolve failed: {err:?}")];
                        }
                        let (tree, staged_before) = (
                            working_tree(&instance.path),
                            staged_revision(&instance).await,
                        );

                        let resolved =
                            try_resolve_in(&instance, picked, Some(later.1), &[later.0]).await;

                        let mut failures = Vec::new();
                        if !resolved
                            .as_ref()
                            .is_err_and(|(not_supported, _)| *not_supported)
                        {
                            failures.push(format!(
                                "{context}: the later resolve answered {resolved:?}"
                            ));
                        }
                        if working_tree(&instance.path) != tree {
                            failures.push(format!("{context}: the working tree changed"));
                        }
                        if staged_revision(&instance).await != staged_before {
                            failures.push(format!("{context}: the staged revision changed"));
                        }
                        failures
                    },
                )
                .await,
            );
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, where the branches hold the
/// moved file at one node ID or at different ones, the path the move replaced resolved as the
/// working tree holds it and then the path the file left as mine: both settle the move to the
/// current branch's side, so the later resolve goes through, and the merge keeps the file once, at
/// the path the move replaced with the content written there, and nothing at the path it left.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_plainly_then_as_mine_keep_each_file_once() {
    for at_another_node_id in [false, true] {
        run(
            "edits_at_both_ends_of_a_move_resolved_plainly_then_as_mine_keep_each_file_once",
            &TREE,
            move |instance| async move {
                let context = format!("at another node ID: {at_another_node_id}");
                let (moved, _, mine) =
                    commit_edits_at_both_ends(&instance, at_another_node_id).await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{context}: the merge committed"
                );
                write(&instance, "Dir/b.txt", "edited by hand");
                try_resolve_plainly(&instance, &["Dir/b.txt"])
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the plain resolve failed: {err:?}"));

                try_resolve_to(&instance, &[moved], Side::Mine)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve as mine failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let (_, files) = held(&instance, merged).await;
                assert!(
                    files.contains(&"Dir/b.txt".to_string()) && !files.contains(&moved.to_string()),
                    "{context}: {files:?}"
                );
                assert_eq!(
                    node_at(&instance, merged, "Dir/b.txt")
                        .await
                        .address
                        .context,
                    node_at(&instance, mine, "Dir/b.txt").await.address.context,
                    "{context}"
                );
                assert_eq!(
                    working_tree(&instance.path).get("Dir/b.txt"),
                    Some(&b"edited by hand".to_vec()),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// The merge [`edits_at_both_ends_of_a_move_at_different_node_ids_resolved_to_different_sides_are_refused`]
/// makes, the path the move replaced resolved as theirs and then both paths as mine in one call,
/// named or as every path: the later call settles both paths to the current branch's side, so it
/// goes through, and the merge keeps the current branch's moved file once, at the path the move
/// replaced, and nothing at the path it left.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_at_different_node_ids_resolved_as_theirs_then_both_as_mine_keep_each_file_once()
 {
    for later in [&["Dir/new.txt", "Dir/b.txt"][..], &[]] {
        run(
            "edits_at_both_ends_of_a_move_at_different_node_ids_resolved_as_theirs_then_both_as_mine_keep_each_file_once",
            &TREE,
            move |instance| async move {
                let context = format!("then as mine: {later:?}");
                let (moved, _, mine) = commit_edits_at_both_ends(&instance, true).await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{context}: the merge committed"
                );
                try_resolve_to(&instance, &["Dir/b.txt"], Side::Theirs)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve as theirs failed: {err:?}"));

                try_resolve_to(&instance, later, Side::Mine)
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the resolve as mine failed: {err:?}"));

                let merged = commit(&instance, "Merge")
                    .await
                    .unwrap_or_else(|err| panic!("{context}: the merge failed: {err:?}"));
                assert_eq!(
                    shared_file_ids(&instance, merged).await,
                    Vec::new(),
                    "{context}"
                );
                let (_, files) = held(&instance, merged).await;
                assert!(
                    files.contains(&"Dir/b.txt".to_string()) && !files.contains(&moved.to_string()),
                    "{context}: {files:?}"
                );
                assert_eq!(
                    node_at(&instance, merged, "Dir/b.txt")
                        .await
                        .address
                        .context,
                    node_at(&instance, mine, "Dir/b.txt").await.address.context,
                    "{context}"
                );
                assert_eq!(
                    working_tree(&instance.path).get("Dir/b.txt"),
                    Some(&b"new".to_vec()),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A merge like [`edits_at_both_ends_of_a_move_at_different_node_ids_resolved_to_different_sides_are_refused`]'s,
/// where the moved file left a directory of its own, `Dir/New`, which the current branch deleted
/// with the move: the path the file left resolved as mine stages the deletion of the merge's node
/// of the file and of the directory it empties, and the path the move replaced resolved as theirs,
/// in either order, would leave the moved file's content nowhere, so the later resolve is refused
/// before it writes anything.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_out_of_a_directory_at_different_node_ids_resolved_to_different_sides_are_refused()
 {
    const MOVED: &str = "Dir/New/new.txt";
    type Resolve = (&'static str, Side);
    const ORDERS: [(Resolve, Resolve); 2] = [
        ((MOVED, Side::Mine), ("Dir/b.txt", Side::Theirs)),
        (("Dir/b.txt", Side::Theirs), (MOVED, Side::Mine)),
    ];
    let mut failures = Vec::new();
    for (earlier, later) in ORDERS {
        failures.extend(
            run(
                "edits_at_both_ends_of_a_move_out_of_a_directory_at_different_node_ids_resolved_to_different_sides_are_refused",
                &TREE,
                move |instance| async move {
                    let context = format!("{earlier:?}, then {later:?}");
                    create_branch(&instance, "feature").await;
                    let added = commit_edits(&instance, &[Edit::Write(MOVED, "new")], "Add").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    commit_edits(&instance, &[Edit::Write("Dir/other.txt", "other")], "Other")
                        .await;
                    assert!(
                        merge_branch(&instance, "feature").await,
                        "{context}: the first merge did not commit"
                    );
                    assert_ne!(
                        node_id_at(&instance, current(&instance).await, MOVED)
                            .await
                            .expect("the added file"),
                        node_id_at(&instance, added, MOVED)
                            .await
                            .expect("the added file"),
                        "{context}: the branches hold the file at one node ID"
                    );
                    switch_to(&instance, "feature").await;
                    commit_edits(
                        &instance,
                        &[
                            Edit::Write(MOVED, "edited"),
                            Edit::Write("Dir/b.txt", "feature"),
                        ],
                        "Feature",
                    )
                    .await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    commit_edits(
                        &instance,
                        &[
                            Edit::Delete("Dir/b.txt"),
                            Edit::Move(MOVED, "Dir/b.txt"),
                            Edit::Delete("Dir/New"),
                        ],
                        "Main",
                    )
                    .await;
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                    if let Err(err) = try_resolve_to(&instance, &[earlier.0], earlier.1).await {
                        return vec![format!("{context}: the earlier resolve failed: {err:?}")];
                    }
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let resolved = try_resolve_to(&instance, &[later.0], later.1).await;

                    let mut failures = Vec::new();
                    if !resolved.as_ref().is_err_and(|err| err.is_not_supported()) {
                        failures.push(format!("{context}: the later resolve answered {resolved:?}"));
                    }
                    if working_tree(&instance.path) != tree {
                        failures.push(format!("{context}: the working tree changed"));
                    }
                    if staged_revision(&instance).await != staged_before {
                        failures.push(format!("{context}: the staged revision changed"));
                    }
                    failures
                },
            )
            .await,
        );
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes under a view that leaves out
/// the path the current branch moved the file onto, which the merge takes the merged branch's other
/// file at, or the cherry-pick of the merged branch's edits: the path the file left resolved as mine
/// would keep the moved file at neither path, so it is refused, writing and staging nothing.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_with_the_replaced_path_left_out_resolved_as_mine_are_refused()
{
    for picked in [None, Some(Picked::CherryPick)] {
        run(
            "edits_at_both_ends_of_a_move_with_the_replaced_path_left_out_resolved_as_mine_are_refused",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("{picked:?}");
                let (moved, theirs, _) = commit_edits_at_both_ends(&instance, false).await;
                set_view(&mut instance, "/Dir/b.txt\n");
                remove(&instance, "Dir/b.txt");
                if picked.is_some() {
                    cherry_pick(&instance, theirs, "Cherry-pick").await;
                } else {
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                }
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved = try_resolve_in(&instance, picked, Some(Side::Mine), &[moved]).await;

                assert!(
                    resolved
                        .as_ref()
                        .is_err_and(|(not_supported, _)| *not_supported),
                    "{context}: {resolved:?}"
                );
                assert_eq!(working_tree(&instance.path), tree, "{context}");
                assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
            },
        )
        .await;
    }
}

/// A file the current branch moved to a path where the merged branch, which edited the file, put a
/// directory, under a view that leaves that path out, so the merge takes the merged branch's
/// directory there, on a merge and on a cherry-pick of the merged branch's edits: the path the file
/// left resolved as mine would keep the moved file nowhere, so it is refused, writing and staging
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_where_the_merge_took_a_directory_out_of_view_resolved_as_mine_is_refused() {
    for picked in [None, Some(Picked::CherryPick)] {
        run(
            "a_file_moved_where_the_merge_took_a_directory_out_of_view_resolved_as_mine_is_refused",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("{picked:?}");
                create_branch(&instance, "feature").await;
                let theirs = commit_edits(
                    &instance,
                    &[
                        Edit::Write("Dir/a.txt", "edited"),
                        Edit::Write("Dir/z.txt/x.txt", "x"),
                    ],
                    "Feature",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[Edit::Move("Dir/a.txt", "Dir/z.txt")], "Main").await;
                set_view(&mut instance, "/Dir/z.txt\n");
                remove(&instance, "Dir/z.txt");
                if picked.is_some() {
                    cherry_pick(&instance, theirs, "Cherry-pick").await;
                } else {
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                }
                let (tree, staged_before) = (
                    working_tree(&instance.path),
                    staged_revision(&instance).await,
                );

                let resolved =
                    try_resolve_in(&instance, picked, Some(Side::Mine), &["Dir/a.txt"]).await;

                assert!(
                    resolved
                        .as_ref()
                        .is_err_and(|(not_supported, _)| *not_supported),
                    "{context}: {resolved:?}"
                );
                assert_eq!(working_tree(&instance.path), tree, "{context}");
                assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
            },
        )
        .await;
    }
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes under a view that leaves out
/// the path the current branch moved the file onto, which the merge takes the merged branch's file
/// at, with its conflict at the path the file left alone: also where the branches hold the moved
/// file at different node IDs, as the current branch took it from the merged branch through a
/// merge after adding another file, and where the merged branch's edits are cherry-picked. Both
/// paths resolved to either side hold that side's files with their file IDs, each file once.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_with_one_end_left_out_keep_each_file_once() {
    for (at_another_node_id, picked) in [(false, false), (true, false), (false, true), (true, true)]
    {
        for side in [Side::Mine, Side::Theirs] {
            run(
                "edits_at_both_ends_of_a_move_resolved_with_one_end_left_out_keep_each_file_once",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!(
                        "{side:?}, at another node ID: {at_another_node_id}, picked: {picked}"
                    );
                    let (moved, theirs, mine) =
                        commit_edits_at_both_ends(&instance, at_another_node_id).await;
                    set_view(&mut instance, "/Dir/b.txt\n");
                    remove(&instance, "Dir/b.txt");
                    if picked {
                        cherry_pick_boxed(
                            instance.repository.clone(),
                            &instance.write_token,
                            theirs,
                            CherryPickOptions {
                                message: "Cherry-pick".to_string(),
                                no_commit: false,
                                inherit_metadata: MetadataInherit::default(),
                            },
                        )
                        .await
                        .expect("Failed to cherry-pick");
                        resolve_picked(
                            &instance,
                            Picked::CherryPick,
                            Some(side),
                            &[moved, "Dir/b.txt"],
                        )
                        .await;
                    } else {
                        assert!(
                            !merge_branch(&instance, "feature").await,
                            "{context}: the merge conflicts"
                        );
                        resolve_to(&instance, &[moved, "Dir/b.txt"], side).await;
                    }

                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    assert_eq!(
                        shared_file_ids(&instance, merged).await,
                        Vec::new(),
                        "{context}"
                    );
                    let chosen = match side {
                        Side::Mine => mine,
                        Side::Theirs => theirs,
                    };
                    let addresses = async |revision| {
                        nodes(&instance, revision)
                            .await
                            .into_iter()
                            .filter(|(path, node)| {
                                (path == moved || path == "Dir/b.txt") && node.is_file()
                            })
                            .map(|(path, node)| (path, node.address))
                            .collect::<BTreeMap<_, _>>()
                    };
                    assert_eq!(
                        addresses(merged).await,
                        addresses(chosen).await,
                        "{context}"
                    );
                    assert_eq!(
                        working_tree(&instance.path).get("Dir/b.txt"),
                        None,
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes under a view that leaves out
/// the path the current branch moved the file onto, which the merge takes the merged branch's file
/// at, its two paths resolved one after the other to different sides: the path the view keeps as
/// theirs or as the working tree holds it, which keeps the moved file at the path it left, and the
/// path the view leaves out as mine, which keeps the current branch's file there. So it is also
/// where the branches hold the moved file at different node IDs. The staged revision would hold
/// the file twice, so the later resolve is refused before it writes anything, whichever path comes
/// first: the working tree and the staged revision stay as the earlier resolve left them.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_resolved_to_different_sides_with_one_end_left_out_refuse_the_later_resolve()
 {
    type Resolve = (&'static str, Option<Side>);
    const ORDERS: [(bool, Resolve, Resolve); 8] = [
        (
            false,
            ("Dir/a.txt", Some(Side::Theirs)),
            ("Dir/b.txt", Some(Side::Mine)),
        ),
        (false, ("Dir/a.txt", None), ("Dir/b.txt", Some(Side::Mine))),
        (
            false,
            ("Dir/b.txt", Some(Side::Mine)),
            ("Dir/a.txt", Some(Side::Theirs)),
        ),
        (false, ("Dir/b.txt", Some(Side::Mine)), ("Dir/a.txt", None)),
        (
            true,
            ("Dir/new.txt", Some(Side::Theirs)),
            ("Dir/b.txt", Some(Side::Mine)),
        ),
        (true, ("Dir/new.txt", None), ("Dir/b.txt", Some(Side::Mine))),
        (
            true,
            ("Dir/b.txt", Some(Side::Mine)),
            ("Dir/new.txt", Some(Side::Theirs)),
        ),
        (true, ("Dir/b.txt", Some(Side::Mine)), ("Dir/new.txt", None)),
    ];
    let mut failures = Vec::new();
    for (at_another_node_id, earlier, later) in ORDERS {
        failures.extend(
            run(
                "edits_at_both_ends_of_a_move_resolved_to_different_sides_with_one_end_left_out_refuse_the_later_resolve",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!(
                        "{earlier:?}, then {later:?}, at another node ID: {at_another_node_id}"
                    );
                    commit_edits_at_both_ends(&instance, at_another_node_id).await;
                    set_view(&mut instance, "/Dir/b.txt\n");
                    remove(&instance, "Dir/b.txt");
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge conflicts"
                    );
                    for (path, side) in [earlier, later] {
                        if side.is_none() {
                            write(&instance, path, "edited by hand");
                        }
                    }
                    if let Err(err) = try_resolve_in(&instance, None, earlier.1, &[earlier.0]).await
                    {
                        return vec![format!("{context}: the earlier resolve failed: {err:?}")];
                    }
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let resolved = try_resolve_in(&instance, None, later.1, &[later.0]).await;

                    let mut failures = Vec::new();
                    if !resolved
                        .as_ref()
                        .is_err_and(|(not_supported, _)| *not_supported)
                    {
                        failures.push(format!("{context}: the later resolve answered {resolved:?}"));
                    }
                    if working_tree(&instance.path) != tree {
                        failures.push(format!("{context}: the working tree changed"));
                    }
                    if staged_revision(&instance).await != staged_before {
                        failures.push(format!("{context}: the staged revision changed"));
                    }
                    failures
                },
            )
            .await,
        );
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, or the cherry-pick of the
/// merged branch's edits, under a view that leaves out the path the moved file left, which the
/// merge takes the merged branch's file at with no conflict. A resolve as mine, or as the working
/// tree holds it, of the path the current branch moved the file onto keeps the current branch's
/// file there while the path the view leaves out keeps the merged branch's: the staged revision
/// would hold the file twice, so the resolve is refused and writes and stages nothing. Both paths
/// resolved as mine in one call, or the conflict resolved as theirs, keep each file once.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_with_the_left_path_left_out_refuse_keeping_the_file_twice() {
    for picked in [false, true] {
        for (side, refused) in [
            (Some(Side::Mine), true),
            (None, true),
            (Some(Side::Theirs), false),
        ] {
            run(
                "edits_at_both_ends_of_a_move_with_the_left_path_left_out_refuse_keeping_the_file_twice",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!("{side:?}, picked: {picked}");
                    let moved = node_id_at(&instance, current(&instance).await, "Dir/a.txt")
                        .await
                        .expect("the moved file");
                    let (feature, main) = &EDITS_AT_BOTH_ENDS;
                    create_branch(&instance, "feature").await;
                    let theirs = commit_edits(&instance, feature, "Feature").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let mine = commit_edits(&instance, main, "Main").await;
                    set_view(&mut instance, "/Dir/a.txt\n");
                    let picked = picked.then_some(Picked::CherryPick);
                    if picked.is_some() {
                        cherry_pick(&instance, theirs, "Cherry-pick").await;
                    } else {
                        assert!(
                            !merge_branch(&instance, "feature").await,
                            "{context}: the merge conflicts"
                        );
                    }
                    let (conflicts, _) = staged(&instance).await;
                    assert_eq!(conflicts, ["Dir/b.txt"], "{context}");
                    if side.is_none() {
                        write(&instance, "Dir/b.txt", "edited by hand");
                    }
                    let (tree, staged_before) = (
                        working_tree(&instance.path),
                        staged_revision(&instance).await,
                    );

                    let resolved = try_resolve_in(&instance, picked, side, &["Dir/b.txt"]).await;

                    if refused {
                        assert!(
                            resolved.as_ref().is_err_and(|(not_supported, _)| *not_supported),
                            "{context}: {resolved:?}"
                        );
                        assert_eq!(working_tree(&instance.path), tree, "{context}");
                        assert_eq!(staged_revision(&instance).await, staged_before, "{context}");
                        try_resolve_in(
                            &instance,
                            picked,
                            Some(Side::Mine),
                            &["Dir/a.txt", "Dir/b.txt"],
                        )
                        .await
                        .expect("Failed to resolve both paths as mine");
                    } else {
                        resolved.expect("Failed to resolve");
                    }
                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    assert_eq!(
                        shared_file_ids(&instance, merged).await,
                        Vec::new(),
                        "{context}"
                    );
                    let chosen = if refused { mine } else { theirs };
                    let addresses = async |revision| {
                        nodes(&instance, revision)
                            .await
                            .into_iter()
                            .filter(|(path, node)| {
                                (path == "Dir/a.txt" || path == "Dir/b.txt")
                                    && node.is_file()
                                    && !node.is_staged_delete()
                            })
                            .map(|(path, node)| (path, node.address))
                            .collect::<BTreeMap<_, _>>()
                    };
                    assert_eq!(
                        addresses(merged).await,
                        addresses(chosen).await,
                        "{context}"
                    );
                    if !refused {
                        assert_eq!(
                            node_id_at(&instance, merged, "Dir/a.txt").await.ok(),
                            Some(moved),
                            "{context}: the moved file is on the current branch's node"
                        );
                        assert_ne!(
                            node_id_at(&instance, merged, "Dir/b.txt").await.ok(),
                            Some(moved),
                            "{context}: the other file is on the current branch's node of the \
                             moved file"
                        );
                        let entries = delta_entries(&instance, merged).await;
                        assert!(
                            records_the_move_alone(&entries, "Dir/a.txt", true)
                                && records_an_add(&entries, "Dir/b.txt"),
                            "{context}: the delta records no move of the moved file with its \
                             edit and add of the other: {entries:?}"
                        );
                        assert!(
                            !records_a_directory_add(&entries, "Dir"),
                            "{context}: the delta records Dir, which both parents hold, as \
                             added: {entries:?}"
                        );
                    }
                },
            )
            .await;
        }
    }
}

/// The merge [`edits_at_both_ends_of_a_move_conflict_at_both`] makes, or the cherry-pick of the
/// merged branch's edits, under a view that leaves out the path the moved file left, which the
/// merge takes the merged branch's file at with no conflict, its two paths resolved one after the
/// other to different sides: the path the view leaves out as mine, which removes the merged
/// branch's file there, and the path the file was moved onto as theirs, which would put it back,
/// or the other order, which would remove the file the resolve as theirs moved there. The later
/// resolve is refused before it writes anything, and the working tree and the staged revision stay
/// as the earlier resolve left them.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_with_the_left_path_left_out_resolved_to_different_sides_refuse_the_later_resolve()
 {
    type Resolve = (&'static str, Side);
    const ORDERS: [(Resolve, Resolve); 2] = [
        (("Dir/a.txt", Side::Mine), ("Dir/b.txt", Side::Theirs)),
        (("Dir/b.txt", Side::Theirs), ("Dir/a.txt", Side::Mine)),
    ];
    let mut failures = Vec::new();
    for picked in [None, Some(Picked::CherryPick)] {
        for (earlier, later) in ORDERS {
            failures.extend(
                run(
                    "edits_at_both_ends_of_a_move_with_the_left_path_left_out_resolved_to_different_sides_refuse_the_later_resolve",
                    &TREE,
                    move |instance| async move {
                        let mut instance = instance;
                        let context = format!("{earlier:?}, then {later:?}, {picked:?}");
                        let (feature, main) = &EDITS_AT_BOTH_ENDS;
                        create_branch(&instance, "feature").await;
                        let theirs = commit_edits(&instance, feature, "Feature").await;
                        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                        commit_edits(&instance, main, "Main").await;
                        set_view(&mut instance, "/Dir/a.txt\n");
                        if picked.is_some() {
                            cherry_pick(&instance, theirs, "Cherry-pick").await;
                        } else {
                            assert!(
                                !merge_branch(&instance, "feature").await,
                                "{context}: the merge conflicts"
                            );
                        }
                        if let Err(err) =
                            try_resolve_in(&instance, picked, Some(earlier.1), &[earlier.0]).await
                        {
                            return vec![format!("{context}: the earlier resolve failed: {err:?}")];
                        }
                        let (tree, staged_before) = (
                            working_tree(&instance.path),
                            staged_revision(&instance).await,
                        );

                        let resolved =
                            try_resolve_in(&instance, picked, Some(later.1), &[later.0]).await;

                        let mut failures = Vec::new();
                        if !resolved
                            .as_ref()
                            .is_err_and(|(not_supported, _)| *not_supported)
                        {
                            failures
                                .push(format!("{context}: the later resolve answered {resolved:?}"));
                        }
                        if working_tree(&instance.path) != tree {
                            failures.push(format!("{context}: the working tree changed"));
                        }
                        if staged_revision(&instance).await != staged_before {
                            failures.push(format!("{context}: the staged revision changed"));
                        }
                        failures
                    },
                )
                .await,
            );
        }
    }
    assert_eq!(failures, Vec::<String>::new());
}

/// A conflict over a file whose directory and name the merged branch renamed only in case, edited
/// on both branches: a resolve to either side keeps the directory as the merge renamed it, and the
/// file takes that side's spelling of its name.
#[cfg(target_os = "linux")]
const RESPELLED_TWICE: AtTwoPaths = AtTwoPaths {
    feature: &[
        Edit::Move("Dir/Sub", "Dir/sub"),
        Edit::Move("Dir/sub/c.txt", "Dir/sub/C.txt"),
        Edit::Write("Dir/sub/C.txt", "feature"),
    ],
    main: &[Edit::Write("Dir/Sub/c.txt", "main")],
    file: "Dir/Sub/c.txt",
    mine: ("Dir/sub/c.txt", "main"),
    theirs: ("Dir/sub/C.txt", "feature"),
};

/// A conflict over a file at two spellings ([`AT_TWO_SPELLINGS`], [`RESPELLED_TWICE`]), after which
/// the view leaves out the directory the file is in, resolved to either side, writes nothing there
/// and stages the file as the side taken spells it, as with no view: the merge revision holds it
/// once, at that side's spelling, with that side's content and the file's file ID. Where the
/// working tree still holds both spellings there, the resolve removes neither.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_at_two_spellings_resolved_where_the_view_leaves_it_out_takes_the_sides_spelling() {
    for case in AT_TWO_SPELLINGS.iter().chain([&RESPELLED_TWICE]) {
        for (side, kept_on_disk) in [
            (Side::Mine, false),
            (Side::Theirs, false),
            (Side::Mine, true),
            (Side::Theirs, true),
        ] {
            run(
                "a_file_at_two_spellings_resolved_where_the_view_leaves_it_out_takes_the_sides_spelling",
                &TREE,
                move |instance| async move {
                    let mut instance = instance;
                    let context = format!(
                        "{:?} into {:?}, resolved {side:?}, kept on disk: {kept_on_disk}",
                        case.feature, case.main
                    );
                    create_branch(&instance, "feature").await;
                    let theirs = commit_edits(&instance, case.feature, "Feature").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let mine = commit_edits(&instance, case.main, "Main").await;
                    assert!(
                        !merge_branch(&instance, "feature").await,
                        "{context}: the merge committed"
                    );
                    let (conflicts, _) = staged(&instance).await;
                    let conflicts: Vec<&str> = conflicts.iter().map(String::as_str).collect();
                    if kept_on_disk {
                        set_view(&mut instance, "/Dir\n");
                    } else {
                        exclude(&mut instance, "Dir");
                    }
                    let before = working_tree(&instance.path);

                    resolve_to(&instance, &conflicts, side).await;

                    assert_eq!(working_tree(&instance.path), before, "{context}");
                    let merged = commit(&instance, "Merge").await.expect("the merge commits");
                    let (taken, path) = match side {
                        Side::Mine => (mine, case.mine.0),
                        Side::Theirs => (theirs, case.theirs.0),
                    };
                    let (_, files) = held(&instance, merged).await;
                    let spellings: Vec<&String> = files
                        .iter()
                        .filter(|held| held.eq_ignore_ascii_case(path))
                        .collect();
                    assert_eq!(spellings, [path], "{context}");
                    assert_eq!(
                        node_at(&instance, merged, path).await.address,
                        node_at(&instance, taken, path).await.address,
                        "{context}"
                    );
                    assert_eq!(shared_file_ids(&instance, merged).await, Vec::new(), "{context}");
                },
            )
            .await;
        }
    }
}

/// A resolve as mine of every merged path, where the merged branch moved a file and the merge
/// moved it cleanly, takes the file back to the path the current branch holds it at.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_every_path_as_mine_takes_a_file_the_merge_moved_back() {
    run(
        "a_resolve_of_every_path_as_mine_takes_a_file_the_merge_moved_back",
        &TREE,
        |instance| async move {
            let file_id = node_at(&instance, current(&instance).await, "Dir/a.txt")
                .await
                .address
                .context;
            let feature = [
                Edit::Move("Dir/a.txt", "Dir/z.txt"),
                Edit::Write("Top.txt", "feature"),
            ];
            let main = [Edit::Write("Top.txt", "main")];
            let (committed, _) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");

            resolve_to(&instance, &[], Side::Mine).await;
            let merged = commit(&instance, "Merge").await.expect("the merge commits");

            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("Dir/a.txt"), Some(&b"Dir/a.txt".to_vec()));
            assert_eq!(tree.get("Dir/z.txt"), None);
            assert_eq!(tree.get("Top.txt"), Some(&b"main".to_vec()));
            assert_eq!(
                node_at(&instance, merged, "Dir/a.txt")
                    .await
                    .address
                    .context,
                file_id
            );
            let (_, files) = held(&instance, merged).await;
            assert!(!files.contains(&"Dir/z.txt".to_string()), "{files:?}");
            assert_eq!(shared_file_ids(&instance, merged).await, Vec::new());
        },
    )
    .await;
}

/// The history of the file at `path` from `revision`: each entry's revision, action, path and the
/// path it was moved from.
async fn file_history(
    instance: &Instance,
    revision: Hash,
    path: &str,
) -> Vec<(Hash, LoreFileAction, String, String)> {
    crate::helper::file_history(&instance.repository, &instance.path.join(path), revision)
        .await
        .into_iter()
        .map(|entry| {
            (
                entry.revision,
                entry.action,
                entry.path.to_string(),
                entry.from_path.to_string(),
            )
        })
        .collect()
}

/// Whether `entries`, the delta of a merge revision ([`delta_entries`]), record the file at `path`
/// once, as merged where its parent holds it: kept in place, with the merge's flag, and not moved.
fn records_the_merge_in_place(entries: &[(u16, String, u16, bool)], path: &str) -> bool {
    let mut at = entries
        .iter()
        .filter(|(_, held, _, file)| *file && held == path);
    matches!(
        (at.next(), at.next()),
        (Some((action, _, flags, _)), None)
            if *action == change::FileAction::Keep as u16
                && flags & change::Flags::Merge.bits() != 0
    )
}

/// Moves of one file to one path on both branches, each editing it otherwise, conflict at that
/// path. Resolved to either side, or resolved after an edit by hand, the merge keeps the file on
/// the current branch's node at that path with the content resolved. The merge revision records
/// the file as merged in place, and its history records no move of the file from that path to
/// itself.
#[tokio::test(flavor = "multi_thread")]
async fn alike_moves_with_conflicting_edits_keep_the_node_in_place_on_every_resolve() {
    const RESOLVES: [(Option<Side>, &str); 3] = [
        (Some(Side::Mine), "main"),
        (Some(Side::Theirs), "feature"),
        (None, "edited by hand"),
    ];
    for (side, content) in RESOLVES {
        run(
            "alike_moves_with_conflicting_edits_keep_the_node_in_place_on_every_resolve",
            &TREE,
            move |instance| async move {
                let feature = moving(&MOVES[0], Some("feature"));
                let main = moving(&MOVES[0], Some("main"));
                let (committed, _) = merge(&instance, &feature, &main).await;
                assert!(!committed, "the merge committed");
                let node = node_id_at(&instance, current(&instance).await, "Dir/z.txt")
                    .await
                    .expect("the current branch's file");
                let (conflicts, _) = staged(&instance).await;
                assert_eq!(conflicts, ["Dir/z.txt"]);

                if let Some(side) = side {
                    resolve_to(&instance, &["Dir/z.txt"], side).await;
                } else {
                    write(&instance, "Dir/z.txt", content);
                    try_resolve_plainly(&instance, &["Dir/z.txt"])
                        .await
                        .expect("Failed to resolve");
                }
                let merged = commit(&instance, "Merge").await.expect("the merge commits");

                let context = format!("resolved {side:?}");
                assert_eq!(
                    working_tree(&instance.path).get("Dir/z.txt"),
                    Some(&content.as_bytes().to_vec()),
                    "{context}"
                );
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/z.txt").await.ok(),
                    Some(node),
                    "{context}: the file isn't on the current branch's node"
                );
                let history = file_history(&instance, merged, "Dir/z.txt").await;
                assert!(
                    history.iter().all(|(_, action, path, from)| {
                        *action != LoreFileAction::Move || path != from
                    }),
                    "{context}: {history:?}"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_the_merge_in_place(&entries, "Dir/z.txt"),
                    "{context}: {entries:?}"
                );
            },
        )
        .await;
    }
}

/// Moves of one file to one path on both branches that merge without a conflict: each editing
/// other lines of it, or editing it otherwise under a view that leaves the file out, where the
/// merge takes the merged branch's file. The merge commits the file on the current branch's node at
/// that path, records it as merged in place, and its history records no move of the file from that
/// path to itself.
#[tokio::test(flavor = "multi_thread")]
async fn alike_moves_that_merge_without_a_conflict_keep_the_node_in_place() {
    const MERGES: [(&str, &str, bool); 2] = [
        ("feature\n2\n3\n4\n5\n", "1\n2\n3\n4\nmain\n", false),
        ("feature\n", "main\n", true),
    ];
    for (theirs, mine, left_out) in MERGES {
        run(
            "alike_moves_that_merge_without_a_conflict_keep_the_node_in_place",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("left out: {left_out}");
                commit_edits(
                    &instance,
                    &[Edit::Write("Dir/a.txt", "1\n2\n3\n4\n5\n")],
                    "Lines",
                )
                .await;
                let feature = [
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/z.txt", theirs),
                ];
                let main = [
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/z.txt", mine),
                ];
                create_branch(&instance, "feature").await;
                let theirs_revision = commit_edits(&instance, &feature, "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let main_revision = commit_edits(&instance, &main, "Main").await;
                if left_out {
                    exclude(&mut instance, "Dir");
                }
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{context}: the merge conflicted"
                );
                let merged = current(&instance).await;
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/z.txt").await.ok(),
                    node_id_at(&instance, main_revision, "Dir/z.txt").await.ok(),
                    "{context}: the file isn't on the current branch's node"
                );
                if left_out {
                    assert_eq!(
                        node_at(&instance, merged, "Dir/z.txt").await.address.hash,
                        node_at(&instance, theirs_revision, "Dir/z.txt")
                            .await
                            .address
                            .hash,
                        "{context}"
                    );
                } else {
                    assert_eq!(
                        working_tree(&instance.path).get("Dir/z.txt"),
                        Some(&b"feature\n2\n3\n4\nmain\n".to_vec()),
                        "{context}"
                    );
                }
                let history = file_history(&instance, merged, "Dir/z.txt").await;
                assert!(
                    history.iter().all(|(_, action, path, from)| {
                        *action != LoreFileAction::Move || path != from
                    }),
                    "{context}: {history:?}"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_the_merge_in_place(&entries, "Dir/z.txt"),
                    "{context}: {entries:?}"
                );
            },
        )
        .await;
    }
}

/// Moves `Dir/a.txt` on both branches for each of `cases`: where the feature branch moves it,
/// where main does, and what the merge leaves. Each case runs in an instance of its own, named for
/// `name`.
async fn moves_conflict(name: &str, cases: &'static [(&'static str, &'static str, Conflicted)]) {
    for (feature, main, expected) in cases {
        run(name, &TREE, move |instance| async move {
            let feature = [Edit::Move("Dir/a.txt", feature)];
            let main = [Edit::Move("Dir/a.txt", main)];
            merge_conflicts(&instance, &feature, &main, expected).await;
        })
        .await;
    }
}

/// Moves of one file to different names on the two branches conflict.
#[tokio::test(flavor = "multi_thread")]
async fn moves_to_different_names_conflict() {
    const CASES: [(&str, &str, Conflicted); 1] = [(
        "Dir/z.txt",
        "Dir/y.txt",
        Conflicted {
            conflict: "Dir/z.txt",
            tree: &[
                ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                ("Dir/b.txt", "Dir/b.txt"),
                ("Dir/y.txt", "Dir/a.txt"),
                ("Dir/z.txt", "Dir/a.txt"),
                ("Top.txt", "Top.txt"),
            ],
            staged: &[
                "Dir/Sub/c.txt",
                "Dir/b.txt",
                "Dir/y.txt",
                "Dir/z.txt",
                "Top.txt",
            ],
        },
    )];
    moves_conflict("moves_to_different_names_conflict", &CASES).await;
}

/// Moves of one file to names differing only in case on the two branches conflict, and the merge
/// keeps both spellings, which only a case-sensitive file system holds.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn moves_to_names_differing_only_in_case_conflict() {
    const CASES: [(&str, &str, Conflicted); 1] = [(
        "Dir/A.txt",
        "Dir/A.TXT",
        Conflicted {
            conflict: "Dir/A.TXT",
            tree: &[
                ("Dir/A.TXT", "Dir/a.txt"),
                ("Dir/A.txt", "Dir/a.txt"),
                ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                ("Dir/b.txt", "Dir/b.txt"),
                ("Top.txt", "Top.txt"),
            ],
            staged: &["Dir/A.TXT", "Dir/Sub/c.txt", "Dir/b.txt", "Top.txt"],
        },
    )];
    moves_conflict("moves_to_names_differing_only_in_case_conflict", &CASES).await;
}

/// A file deleted on one branch conflicts with the other branch's move of it, where the move put
/// it, whichever branch deletes, and the base's copy beside it holds the base's content where the
/// move edited the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_against_a_move_conflicts() {
    const DELETE: [Edit; 1] = [Edit::Delete("Dir/a.txt")];
    const MOVE: [Edit; 1] = [Edit::Move("Dir/a.txt", "Dir/z.txt")];
    const MOVE_EDITED: [Edit; 2] = [
        Edit::Move("Dir/a.txt", "Dir/z.txt"),
        Edit::Write("Dir/z.txt", "main"),
    ];
    const CASES: [(&[Edit], &[Edit], Conflicted); 3] = [
        (
            &DELETE,
            &MOVE,
            Conflicted {
                conflict: "Dir/z.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/z.txt", "Dir/a.txt"),
                    ("Dir/z.txt~base", "Dir/a.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/z.txt", "Top.txt"],
            },
        ),
        (
            &MOVE,
            &DELETE,
            Conflicted {
                conflict: "Dir/z.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/z.txt", "Dir/a.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/z.txt", "Top.txt"],
            },
        ),
        (
            &DELETE,
            &MOVE_EDITED,
            Conflicted {
                conflict: "Dir/z.txt",
                tree: &[
                    ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/z.txt", "main"),
                    ("Dir/z.txt~base", "Dir/a.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/z.txt", "Top.txt"],
            },
        ),
    ];
    for (feature, main, expected) in &CASES {
        run(
            "a_delete_against_a_move_conflicts",
            &TREE,
            move |instance| async move {
                merge_conflicts(&instance, feature, main, expected).await;
            },
        )
        .await;
    }
}

/// A file one branch replaces, by moving another file onto its path, conflicts with the other
/// branch's move of it, whichever branch replaces it.
#[tokio::test(flavor = "multi_thread")]
async fn a_replacement_against_a_move_conflicts() {
    const REPLACE: [Edit; 2] = [
        Edit::Delete("Dir/b.txt"),
        Edit::Move("Dir/a.txt", "Dir/b.txt"),
    ];
    const MOVE: [Edit; 1] = [Edit::Move("Dir/b.txt", "Dir/y.txt")];
    const MERGED: &[(&str, &str)] = &[
        ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
        ("Dir/b.txt", "Dir/a.txt"),
        ("Dir/y.txt", "Dir/b.txt"),
        ("Top.txt", "Top.txt"),
    ];
    const STAGED: &[&str] = &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/y.txt", "Top.txt"];
    const CASES: [(&[Edit], &[Edit], Conflicted); 2] = [
        (
            &REPLACE,
            &MOVE,
            Conflicted {
                conflict: "Dir/b.txt",
                tree: MERGED,
                staged: STAGED,
            },
        ),
        (
            &MOVE,
            &REPLACE,
            Conflicted {
                conflict: "Dir/y.txt",
                tree: MERGED,
                staged: STAGED,
            },
        ),
    ];
    for (feature, main, expected) in &CASES {
        run(
            "a_replacement_against_a_move_conflicts",
            &TREE,
            move |instance| async move {
                merge_conflicts(&instance, feature, main, expected).await;
            },
        )
        .await;
    }
}

/// A branch editing a file and the file at the path the other branch moves it onto, replacing
/// that file, conflicts at both paths, as it does with no move: neither edit can follow the move.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_move_conflict_at_both() {
    run(
        "edits_at_both_ends_of_a_move_conflict_at_both",
        &TREE,
        |instance| async move {
            let feature = [
                Edit::Write("Dir/a.txt", "edited"),
                Edit::Write("Dir/b.txt", "feature"),
            ];
            let main = [
                Edit::Delete("Dir/b.txt"),
                Edit::Move("Dir/a.txt", "Dir/b.txt"),
            ];
            let (committed, tree) = merge(&instance, &feature, &main).await;
            assert!(!committed, "the merge committed");
            let expected: BTreeMap<String, Vec<u8>> = [
                ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
                ("Dir/a.txt~theirs", "edited"),
                (
                    "Dir/b.txt",
                    "<<<<<<< ours\nDir/a.txt\n||||||| original\nDir/b.txt\n=======\nfeature\n>>>>>>> theirs\n",
                ),
                ("Dir/b.txt~base", "Dir/b.txt"),
                ("Dir/b.txt~mine", "Dir/a.txt"),
                ("Dir/b.txt~theirs", "feature"),
                ("Top.txt", "Top.txt"),
            ]
            .iter()
            .map(|(path, content)| (path.to_string(), content.as_bytes().to_vec()))
            .collect();
            assert_eq!(tree, expected);
            assert_eq!(
                staged(&instance).await,
                (
                    vec!["Dir/a.txt".to_string(), "Dir/b.txt".to_string()],
                    ["Dir/Sub/c.txt", "Dir/b.txt", "Top.txt"]
                        .iter()
                        .map(|path| path.to_string())
                        .collect()
                )
            );
        },
    )
    .await;
}

/// A directory one branch deletes conflicts with the other branch's rename of it that only changes
/// case, whichever branch deletes. The delete of the files below the directory waits for the
/// conflict, so they stay as the working tree holds them.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_delete_against_a_case_only_rename_keeps_its_files() {
    const DELETE: [Edit; 1] = [Edit::Delete("Dir/Sub")];
    const RENAME: [Edit; 1] = [Edit::Move("Dir/Sub", "Dir/sub")];
    const CASES: [(&[Edit], &[Edit], Conflicted); 2] = [
        (
            &DELETE,
            &RENAME,
            Conflicted {
                conflict: "Dir/sub",
                tree: &[
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Dir/sub/c.txt", "Dir/Sub/c.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/a.txt", "Dir/b.txt", "Dir/sub/c.txt", "Top.txt"],
            },
        ),
        (
            &RENAME,
            &DELETE,
            Conflicted {
                conflict: "Dir/sub",
                tree: &[
                    ("Dir/a.txt", "Dir/a.txt"),
                    ("Dir/b.txt", "Dir/b.txt"),
                    ("Top.txt", "Top.txt"),
                ],
                staged: &["Dir/a.txt", "Dir/b.txt", "Top.txt"],
            },
        ),
    ];
    for (feature, main, expected) in &CASES {
        run(
            "a_directory_delete_against_a_case_only_rename_keeps_its_files",
            &TREE,
            move |instance| async move {
                merge_conflicts(&instance, feature, main, expected).await;
            },
        )
        .await;
    }
}

/// A directory one branch deletes after moving its file out merges, and cherry-picks, onto the
/// other branch's edit of the file, where that branch moved the directory's files out, deleted it,
/// added a file that takes the directory's node ID in the tree, and moved the files back: the working
/// tree and the revision committed hold the edited file where the move put it and the other
/// branch's added file, and the directory goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_delete_reaches_the_directory_the_other_branch_holds_again() {
    for pick in [false, true] {
        run(
            "a_directory_delete_reaches_the_directory_the_other_branch_holds_again",
            &["Dir/a.txt", "Dir/b.txt", "Top.txt"],
            move |instance| async move {
                let base = current(&instance).await;
                create_branch(&instance, "feature").await;
                let feature = commit_edits(
                    &instance,
                    &[Edit::Move("Dir/a.txt", "a.txt"), Edit::Delete("Dir")],
                    "Feature",
                )
                .await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let main: [&[Edit]; 3] = [
                    &[
                        Edit::Write("Out/keep.txt", "keep"),
                        Edit::Move("Dir/a.txt", "Out/a.txt"),
                        Edit::Move("Dir/b.txt", "Out/b.txt"),
                        Edit::Delete("Dir"),
                    ],
                    &[Edit::Write("New.txt", "New.txt")],
                    &[
                        Edit::Move("Out", "Dir"),
                        Edit::Delete("Dir/keep.txt"),
                        Edit::Write("Dir/a.txt", "edited"),
                    ],
                ];
                let mut latest = base;
                for edits in main {
                    latest = commit_edits(&instance, edits, "Main").await;
                }
                let node =
                    async |revision: Hash, path: &str| node_id_at(&instance, revision, path).await;
                assert_eq!(
                    node(base, "Dir").await.expect("the directory"),
                    node(latest, "New.txt").await.expect("the added file")
                );
                if pick {
                    cherry_pick(&instance, feature, "Cherry-pick").await;
                } else {
                    assert!(merge_branch(&instance, "feature").await);
                }
                let committed = current(&instance).await;
                let files = ["New.txt", "Top.txt", "a.txt"];
                assert_eq!(
                    held(&instance, committed).await,
                    (Vec::new(), files.map(String::from).to_vec())
                );
                assert!(node(committed, "Dir").await.is_err());
                assert!(!instance.path.join("Dir").exists());
                assert_eq!(
                    working_tree(&instance.path),
                    BTreeMap::from([
                        ("New.txt".to_string(), b"New.txt".to_vec()),
                        ("Top.txt".to_string(), b"Top.txt".to_vec()),
                        ("a.txt".to_string(), b"edited".to_vec()),
                    ])
                );
            },
        )
        .await;
    }
}

/// A revert of a revision that moved a file into a new directory reaches the directory where the
/// branch later moved the directory's files out, deleted it, added a file that takes the
/// directory's node ID in the tree, moved the files back and edited the moved file: the working
/// tree and the revision committed hold the edited file where it stood before the revision and
/// the added file, and the directory goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_reaches_the_directory_the_branch_holds_again() {
    run(
        "a_revert_reaches_the_directory_the_branch_holds_again",
        &["a.txt", "Top.txt"],
        |instance| async move {
            let reverted = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/k.txt", "k"),
                    Edit::Move("a.txt", "Dir/a.txt"),
                    Edit::Delete("Dir/k.txt"),
                ],
                "Move in",
            )
            .await;
            let main: [&[Edit]; 3] = [
                &[
                    Edit::Write("Out/keep.txt", "keep"),
                    Edit::Move("Dir/a.txt", "Out/a.txt"),
                    Edit::Delete("Dir"),
                ],
                &[Edit::Write("New.txt", "New.txt")],
                &[
                    Edit::Move("Out", "Dir"),
                    Edit::Delete("Dir/keep.txt"),
                    Edit::Write("Dir/a.txt", "edited"),
                ],
            ];
            let mut latest = reverted;
            for edits in main {
                latest = commit_edits(&instance, edits, "Main").await;
            }
            assert_eq!(
                node_id_at(&instance, reverted, "Dir")
                    .await
                    .expect("the directory"),
                node_id_at(&instance, latest, "New.txt")
                    .await
                    .expect("the added file")
            );
            revert(&instance, reverted).await;
            let committed = current(&instance).await;
            let files = ["New.txt", "Top.txt", "a.txt"];
            assert_eq!(
                held(&instance, committed).await,
                (Vec::new(), files.map(String::from).to_vec())
            );
            assert!(node_id_at(&instance, committed, "Dir").await.is_err());
            assert!(!instance.path.join("Dir").exists());
            assert_eq!(
                working_tree(&instance.path),
                BTreeMap::from([
                    ("New.txt".to_string(), b"New.txt".to_vec()),
                    ("Top.txt".to_string(), b"Top.txt".to_vec()),
                    ("a.txt".to_string(), b"edited".to_vec()),
                ])
            );
        },
    )
    .await;
}

/// A directory a revision deletes after moving its file out cherry-picks onto a revision that
/// deleted the directory and gave its node ID to a file in another directory: the other directory and
/// its files stay in the working tree and in the revision committed, and the deleted directory is
/// in neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_delete_cherry_picks_onto_a_revision_without_the_directory() {
    run(
        "a_directory_delete_cherry_picks_onto_a_revision_without_the_directory",
        &["Dir/a.txt", "Dir/b.txt", "Top.txt"],
        |instance| async move {
            let base = current(&instance).await;
            create_branch(&instance, "feature").await;
            let picked = commit_edits(
                &instance,
                &[Edit::Move("Dir/a.txt", "a.txt"), Edit::Delete("Dir")],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Delete("Dir")], "Main").await;
            commit_edits(&instance, &[Edit::Write("New/x.txt", "x")], "Main").await;
            let latest = commit_edits(&instance, &[Edit::Write("New/y.txt", "y")], "Main").await;
            let node =
                async |revision: Hash, path: &str| node_id_at(&instance, revision, path).await;
            assert_eq!(
                node(base, "Dir").await.expect("the directory"),
                node(latest, "New/y.txt").await.expect("the added file")
            );
            cherry_pick(&instance, picked, "Cherry-pick").await;
            let committed = current(&instance).await;
            assert!(node(committed, "New/x.txt").await.is_ok());
            assert!(node(committed, "New/y.txt").await.is_ok());
            assert!(node(committed, "Dir").await.is_err());
            let tree = working_tree(&instance.path);
            assert_eq!(tree.get("New/x.txt").map(Vec::as_slice), Some(&b"x"[..]));
            assert_eq!(tree.get("New/y.txt").map(Vec::as_slice), Some(&b"y"[..]));
            assert!(!instance.path.join("Dir").exists());
        },
    )
    .await;
}

/// A move or a delete of a file, and a rename only in case of a directory, below a directory both
/// branches rename only in case to one name, take the node from where the working tree holds it:
/// the merged working tree holds the node where the change put it, or no longer, and nothing at its
/// old path.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_or_delete_below_a_rename_both_branches_make_reaches_the_working_tree() {
    type Case = (
        Edit,
        Edit,
        &'static [(&'static str, &'static str)],
        Option<&'static str>,
    );
    const CASES: [Case; 3] = [
        (
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Move("Dir/sub/c.txt", "Dir/sub/d.txt"),
            &[("Dir/Sub", "Dir/sub"), ("Dir/sub/c.txt", "Dir/sub/d.txt")],
            None,
        ),
        (
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Delete("Dir/sub/c.txt"),
            &[("Dir/Sub", "Dir/sub")],
            Some("Dir/sub/c.txt"),
        ),
        (
            Edit::Move("Dir", "dir"),
            Edit::Move("dir/Sub", "dir/sub"),
            &[("Dir", "dir"), ("dir/Sub", "dir/sub")],
            None,
        ),
    ];
    for (rename, change, renames, deleted) in CASES {
        run(
            "a_move_or_delete_below_a_rename_both_branches_make_reaches_the_working_tree",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, &[rename], "Main").await;
                switch_to(&instance, "feature").await;
                commit_edits(&instance, &[rename, change], "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let tree: BTreeMap<String, Vec<u8>> = TREE
                    .iter()
                    .map(|path| (path.to_string(), path.as_bytes().to_vec()))
                    .collect();
                let mut expected = renamed_all(&tree, renames);
                if let Some(deleted) = deleted {
                    expected.remove(deleted);
                }
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{change:?}: the merge did not commit"
                );
                assert_eq!(working_tree(&instance.path), expected, "{change:?}");
            },
        )
        .await;
    }
}

/// A move of a file the view excludes that also edits it merges with the edit: the merge revision
/// holds the file where the move put it with the content the moving branch gave it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edited_move_out_of_view_takes_the_edit() {
    run(
        "an_edited_move_out_of_view_takes_the_edit",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let feature =
                commit_edits(&instance, &moving(&MOVES[0], Some("edited")), "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Dir/b.txt", "main")], "Main").await;
            instance.repository = Arc::new(
                instance
                    .repository
                    .to_filter_context(Arc::new(test_filter(&[], &["/Dir"]))),
            );
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge committed"
            );

            assert_eq!(
                address_at(
                    &instance,
                    &revision_state(&instance, current(&instance).await).await,
                    MOVES[0].to
                )
                .await,
                address_at(
                    &instance,
                    &revision_state(&instance, feature).await,
                    MOVES[0].to
                )
                .await
            );
        },
    )
    .await;
}

/// The address of the node `state` holds at `path`.
async fn address_at(instance: &Instance, state: &Arc<State>, path: &str) -> Address {
    let node = state
        .find_node_link(instance.repository.clone(), path)
        .await
        .expect("Failed to find the node")
        .node;
    state
        .node(instance.repository.clone(), node)
        .await
        .expect("Failed to read the node")
        .address
}

/// The tree of `onto` with the 2-way diff from `onto` to `revision` staged on it as
/// `lore revision restore` stages it, or as `lore branch merge into` stages it where `merge` says:
/// the diff realized on the tree alone.
async fn staged_onto(instance: &Instance, onto: Hash, revision: Hash, merge: bool) -> Arc<State> {
    let (onto, revision) = (
        revision_state(instance, onto).await,
        revision_state(instance, revision).await,
    );
    let mut changes = diff_collect(
        instance.repository.clone(),
        onto.clone(),
        instance.repository.clone(),
        revision,
        None,
        FilterMode::View,
    )
    .await
    .expect("Failed to diff the revisions");
    change::sort_by_path(&mut changes);
    let staged = revision_state(instance, onto.revision()).await;
    sync::realize_changes(
        instance.repository.clone(),
        &instance.write_token,
        Arc::new(changes),
        Some(staged.clone()),
        true,
        merge.then_some(onto),
        Arc::new(sync::SyncRealizeStats::default()),
    )
    .await
    .expect("Failed to realize the changes on the tree");
    staged
}

/// `lore branch merge into` of a branch that moved and edited a file stages the file where the
/// move put it with the content the moving branch gave it.
#[tokio::test(flavor = "multi_thread")]
async fn merging_an_edited_move_into_a_branch_takes_the_edit() {
    run(
        "merging_an_edited_move_into_a_branch_takes_the_edit",
        &TREE,
        |instance| async move {
            let base = current(&instance).await;
            create_branch(&instance, "feature").await;
            let feature =
                commit_edits(&instance, &moving(&MOVES[0], Some("edited")), "Feature").await;
            assert_eq!(
                address_at(
                    &instance,
                    &staged_onto(&instance, base, feature, true).await,
                    MOVES[0].to
                )
                .await,
                address_at(
                    &instance,
                    &revision_state(&instance, feature).await,
                    MOVES[0].to
                )
                .await
            );
        },
    )
    .await;
}

/// `lore revision restore` of a revision from before a move that edited the file stages the file
/// where the revision held it with the content it held.
#[tokio::test(flavor = "multi_thread")]
async fn restoring_across_an_edited_move_takes_the_restored_content() {
    run(
        "restoring_across_an_edited_move_takes_the_restored_content",
        &TREE,
        |instance| async move {
            let restored = current(&instance).await;
            let moved = commit_edits(&instance, &moving(&MOVES[0], Some("edited")), "Move").await;
            assert_eq!(
                address_at(
                    &instance,
                    &staged_onto(&instance, moved, restored, false).await,
                    MOVES[0].from
                )
                .await,
                address_at(
                    &instance,
                    &revision_state(&instance, restored).await,
                    MOVES[0].from
                )
                .await
            );
        },
    )
    .await;
}

/// `lore revision restore` of a revision from before a directory's deletion stages the directory
/// as the add it is, and leaves the directory above it, which the current revision holds, not
/// staged as added. The command itself needs the remote's latest, which the offline instance
/// lacks, so the test stages the diff as the command stages it ([`staged_onto`]).
#[tokio::test(flavor = "multi_thread")]
async fn restoring_a_deleted_directory_stages_it_as_added() {
    run(
        "restoring_a_deleted_directory_stages_it_as_added",
        &TREE,
        |instance| async move {
            let restored = current(&instance).await;
            let deleted = commit_edits(&instance, &[Edit::Delete("Dir/Sub")], "Delete").await;
            let staged = staged_onto(&instance, deleted, restored, false).await;
            assert!(node_in(&instance, &staged, "Dir/Sub").await.is_staged_add());
            let above = node_in(&instance, &staged, "Dir").await;
            assert!(!above.is_staged_add(), "flags {:#x}", above.flags);
        },
    )
    .await;
}

/// A file the current branch deleted and the merged branch edited, resolved as theirs, comes back
/// in the merge revision as added, with the merged branch's content, and the directory above it,
/// which both parents hold, is not recorded as added: in view, and where the view comes to leave
/// the file out.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_file_the_merged_branch_edited_resolved_as_theirs_adds_no_directory_above_it() {
    for left_out in [false, true] {
        run(
            "a_deleted_file_the_merged_branch_edited_resolved_as_theirs_adds_no_directory_above_it",
            &TREE,
            move |instance| async move {
                let mut instance = instance;
                let context = format!("left out of the view: {left_out}");
                let (theirs, _) = commit_branches(
                    &instance,
                    &[Edit::Write("Dir/b.txt", "feature")],
                    &[Edit::Delete("Dir/b.txt")],
                )
                .await;
                assert!(
                    !merge_branch(&instance, "feature").await,
                    "{context}: the merge conflicts"
                );
                assert!(
                    !instance.path.join("Dir/b.txt").exists(),
                    "{context}: the working tree holds the current branch's deletion"
                );
                if left_out {
                    set_view(&mut instance, "/Dir/b.txt\n");
                }

                resolve_to(&instance, &["Dir/b.txt"], Side::Theirs).await;

                let merged = commit(&instance, "Merge").await.expect("the merge commits");
                assert_eq!(
                    node_at(&instance, merged, "Dir/b.txt").await.address,
                    node_at(&instance, theirs, "Dir/b.txt").await.address,
                    "{context}"
                );
                let entries = delta_entries(&instance, merged).await;
                assert!(
                    records_an_add(&entries, "Dir/b.txt"),
                    "{context}: the delta records no add of the file: {entries:?}"
                );
                assert!(
                    !records_a_directory_add(&entries, "Dir"),
                    "{context}: the delta records Dir, which both parents hold, as added: \
                     {entries:?}"
                );
            },
        )
        .await;
    }
}

/// A conflict over a file one branch moved and edited while the other edited it in place, where
/// the merged branch's side holds the file in `Dir/sub`, a directory carrying a conflict of its
/// own: the edits of the feature branch and of main, the path the merge marks as in conflict, the
/// path the current branch holds the file at, and whether the current revision lacks the directory.
struct MovedIntoConflict {
    feature: &'static [Edit],
    main: &'static [Edit],
    conflict: &'static str,
    current: &'static str,
    added: bool,
}

/// [`MovedIntoConflict`] where both branches rename `Dir/Sub` in case alone, to different
/// spellings, with the file moved into the directory on the feature branch, out of it on main,
/// and within it on either branch, and where main moves the file out of `Dir/Sub` and deletes the
/// directory while the feature branch renames it in case alone.
const MOVED_INTO_CONFLICT: [MovedIntoConflict; 5] = [
    MovedIntoConflict {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/SUB"),
            Edit::Move("Dir/a.txt", "Dir/SUB/a.txt"),
            Edit::Write("Dir/SUB/a.txt", "feature"),
        ],
        main: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/a.txt", "main"),
        ],
        conflict: "Dir/sub/a.txt",
        current: "Dir/a.txt",
        added: false,
    },
    MovedIntoConflict {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/SUB"),
            Edit::Write("Dir/SUB/c.txt", "feature"),
        ],
        main: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Move("Dir/sub/c.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "main"),
        ],
        conflict: "Dir/sub/c.txt",
        current: "Dir/z.txt",
        added: false,
    },
    MovedIntoConflict {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/SUB"),
            Edit::Move("Dir/SUB/c.txt", "Dir/SUB/z.txt"),
            Edit::Write("Dir/SUB/z.txt", "feature"),
        ],
        main: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/sub/c.txt", "main"),
        ],
        conflict: "Dir/sub/z.txt",
        current: "Dir/sub/c.txt",
        added: false,
    },
    MovedIntoConflict {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/SUB"),
            Edit::Write("Dir/SUB/c.txt", "feature"),
        ],
        main: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Move("Dir/sub/c.txt", "Dir/sub/z.txt"),
            Edit::Write("Dir/sub/z.txt", "main"),
        ],
        conflict: "Dir/sub/c.txt",
        current: "Dir/sub/z.txt",
        added: false,
    },
    MovedIntoConflict {
        feature: &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/sub/c.txt", "feature"),
        ],
        main: &[
            Edit::Move("Dir/Sub/c.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "main"),
            Edit::Delete("Dir/Sub"),
        ],
        conflict: "Dir/sub/c.txt",
        current: "Dir/z.txt",
        added: true,
    },
];

/// Merges `case`'s branches over [`TREE_WITH_TWO_IN_SUB`], resolves its conflict with `resolve`,
/// which keeps the file on the current branch's node and so moves the node to the conflicted path
/// in `Dir/sub`, and asserts that the directory keeps the action the merge staged it with, with no
/// modification, beside the base dirty mark the moved node gives the directories above it, and is
/// marked resolved, and that the merge commits with it recorded as added where the current
/// revision lacks it, else as kept, and unmodified.
async fn move_into_conflicted_directory(
    instance: &Instance,
    case: &MovedIntoConflict,
    resolve: impl AsyncFnOnce(&Instance, &str),
) {
    let context = format!("{:?} into {:?}", case.feature, case.main);
    let (committed, _) = merge(instance, case.feature, case.main).await;
    assert!(!committed, "{context}: the merge committed");
    assert_eq!(
        staged(instance).await.0,
        ["Dir/sub", case.conflict],
        "{context}"
    );
    let node = node_id_at(instance, current(instance).await, case.current)
        .await
        .expect("the current branch's file");
    let merged_action = node_at(instance, staged_revision(instance).await, "Dir/sub")
        .await
        .flags
        & NodeFlags::ActionBits.bits();
    resolve(instance, case.conflict).await;
    let staged_tree = staged_revision(instance).await;
    assert_eq!(
        node_id_at(instance, staged_tree, case.conflict).await.ok(),
        Some(node),
        "{context}: the resolve keeps the file on the current branch's node"
    );
    let directory = node_at(instance, staged_tree, "Dir/sub").await;
    assert!(
        directory.is_staged_merge_resolved()
            && directory.flags & NodeFlags::ActionBits.bits() == merged_action
            && directory.is_staged_add() == case.added,
        "{context}: the directory is staged as {:#x}",
        directory.flags
    );
    let merged = commit(instance, "Merge")
        .await
        .unwrap_or_else(|err| panic!("{context}: {err}"));
    let action = if case.added {
        change::FileAction::Add
    } else {
        change::FileAction::Keep
    };
    let entries = delta_entries(instance, merged).await;
    assert!(
        entries.iter().any(|(recorded, at, flags, file)| !*file
            && *recorded == action as u16
            && flags & change::Flags::Modify.bits() == 0
            && at == "Dir/sub"),
        "{context}: {entries:?}"
    );
}

/// A plain resolve of a file written by hand at the conflicted path, where the current branch
/// holds its copy of the file at another path, moves the current branch's node to that path, in a
/// directory with a conflict of its own ([`MOVED_INTO_CONFLICT`]): the directory is left as the
/// merge staged it, unmodified, then marked resolved, and the merge commits with it unmodified.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_resolve_moving_a_node_into_a_conflicted_directory_leaves_it_unmodified() {
    for case in &MOVED_INTO_CONFLICT {
        run(
            "a_plain_resolve_moving_a_node_into_a_conflicted_directory_leaves_it_unmodified",
            &TREE_WITH_TWO_IN_SUB,
            move |instance| async move {
                move_into_conflicted_directory(&instance, case, async |instance, conflict| {
                    write(instance, conflict, "resolved");
                    try_resolve_plainly(instance, &[conflict])
                        .await
                        .expect("Failed to resolve");
                })
                .await;
            },
        )
        .await;
    }
}

/// A resolve taking their side, where the current branch holds its copy of the file at another
/// path, moves the current branch's node to the conflicted path, in a directory with a conflict of
/// its own ([`MOVED_INTO_CONFLICT`]): the directory is left as the merge staged it, unmodified,
/// then marked resolved, and the merge commits with it unmodified.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_moving_a_node_into_a_conflicted_directory_leaves_it_unmodified() {
    for case in &MOVED_INTO_CONFLICT {
        run(
            "a_resolve_moving_a_node_into_a_conflicted_directory_leaves_it_unmodified",
            &TREE_WITH_TWO_IN_SUB,
            move |instance| async move {
                move_into_conflicted_directory(&instance, case, async |instance, conflict| {
                    resolve_to(instance, &[conflict], Side::Theirs).await;
                })
                .await;
            },
        )
        .await;
    }
}

/// Eight files of one directory, each of which one branch moves within the directory to its name in
/// [`SIBLINGS_MOVED`] and edits, and the other edits in place ([`moved_siblings`]).
const SIBLINGS: [&str; 8] = [
    "Dir/f0.txt",
    "Dir/f1.txt",
    "Dir/f2.txt",
    "Dir/f3.txt",
    "Dir/f4.txt",
    "Dir/f5.txt",
    "Dir/f6.txt",
    "Dir/f7.txt",
];

/// Where main moves each file of [`SIBLINGS`].
const SIBLINGS_MOVED: [&str; 8] = [
    "Dir/g0.txt",
    "Dir/g1.txt",
    "Dir/g2.txt",
    "Dir/g3.txt",
    "Dir/g4.txt",
    "Dir/g5.txt",
    "Dir/g6.txt",
    "Dir/g7.txt",
];

/// Merges a feature branch editing each file of [`SIBLINGS`] into main, which moved each to its
/// name in [`SIBLINGS_MOVED`] and edited it, leaving a conflict at each file's first path, where
/// the current branch's copy stands at the other.
async fn moved_siblings(instance: &Instance) {
    let feature: Vec<Edit> = SIBLINGS
        .iter()
        .map(|file| Edit::Write(file, "feature"))
        .collect();
    let main: Vec<Edit> = SIBLINGS
        .iter()
        .zip(SIBLINGS_MOVED)
        .flat_map(|(file, moved)| [Edit::Move(file, moved), Edit::Write(moved, "main")])
        .collect();
    let (committed, _) = merge(instance, &feature, &main).await;
    assert!(!committed, "the merge committed");
    assert_eq!(staged(instance).await.0, SIBLINGS);
}

/// A resolve of conflicts over files one branch moved within a directory and the other edited
/// ([`moved_siblings`]), taking their side or as the working tree holds them, in one call, checks
/// each current branch's copy it removes for local work, and lists the directory holding the copies
/// and the root above it once each, for eight files as for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_lists_each_directory_above_the_copies_it_removes_once() {
    for (theirs, count) in [(true, 1), (true, 8), (false, 1), (false, 8)] {
        run(
            "a_resolve_lists_each_directory_above_the_copies_it_removes_once",
            &SIBLINGS,
            move |instance| async move {
                moved_siblings(&instance).await;
                let (calls, hook) = recorded_calls();
                let provider = TestFilesystemProvider::reading(&instance.path).with_path_hook(hook);
                let repository = context_over(&instance.repository, Arc::new(provider));
                let named = named_all(&instance, &SIBLINGS[..count]);
                if theirs {
                    branch::merge::merge_resolve_theirs(repository, &instance.write_token, named)
                        .await
                        .expect("Failed to resolve");
                } else {
                    for file in &SIBLINGS[..count] {
                        write(&instance, file, "resolved");
                    }
                    branch::merge::branch_merge_resolve(repository, &instance.write_token, named)
                        .await
                        .expect("Failed to resolve");
                }
                let mut listed: Vec<String> = calls
                    .lock()
                    .iter()
                    .filter(|(call, _)| *call == PathCall::Listing)
                    .map(|(_, path)| path.clone())
                    .collect();
                listed.sort();
                assert_eq!(
                    listed,
                    ["", "Dir"],
                    "{count} files, taking their side: {theirs}"
                );
            },
        )
        .await;
    }
}

/// A resolve taking their side of the conflicts of [`moved_siblings`] in one call, where the
/// working tree holds at one of the current branch's copies a symbolic link to another copy, which
/// holds the same content, is refused as local work: the check finds the link in the listing of
/// the directory it read for the copies checked before it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_of_many_copies_refuses_a_symbolic_link_among_them() {
    run(
        "a_resolve_of_many_copies_refuses_a_symbolic_link_among_them",
        &SIBLINGS,
        |instance| async move {
            moved_siblings(&instance).await;
            remove(&instance, SIBLINGS_MOVED[5]);
            std::os::unix::fs::symlink(
                instance.path.join(SIBLINGS_MOVED[4]),
                instance.path.join(SIBLINGS_MOVED[5]),
            )
            .expect("Failed to link");
            let staged_before = staged_revision(&instance).await;
            let resolved = try_resolve_to(&instance, &SIBLINGS, Side::Theirs).await;
            assert!(
                resolved
                    .as_ref()
                    .is_err_and(|err| err.is_local_modifications()),
                "{resolved:?}"
            );
            assert_eq!(staged_revision(&instance).await, staged_before);
        },
    )
    .await;
}

/// The paths `instance` holds staged in an unresolved conflict, in order.
async fn unresolved(instance: &Instance) -> Vec<String> {
    let mut open: Vec<String> = nodes(instance, staged_revision(instance).await)
        .await
        .into_iter()
        .filter(|(_, node)| node.is_staged_merge_unresolved())
        .map(|(path, _)| path)
        .collect();
    open.sort();
    open
}

/// A branch renaming `Dir/Sub` only in case to `Dir/SUB` and editing `Dir/SUB/c.txt`
/// ([`a_resolve_settling_the_conflict_at_the_moved_files_path_settles_the_directory_above_it`]).
const C_EDITED_IN_RESPELLED_SUB: [Edit; 2] = [
    Edit::Move("Dir/Sub", "Dir/SUB"),
    Edit::Write("Dir/SUB/c.txt", "edited"),
];

/// [`C_EDITED_IN_RESPELLED_SUB`] with an edit of `Dir/b.txt` too.
const EDITS_IN_RESPELLED_SUB: [Edit; 3] = [
    C_EDITED_IN_RESPELLED_SUB[0],
    C_EDITED_IN_RESPELLED_SUB[1],
    Edit::Write("Dir/b.txt", "feature"),
];

/// [`EDITS_IN_RESPELLED_SUB`] undone, for a revert to bring back.
const EDITS_IN_RESPELLED_SUB_UNDONE: [Edit; 3] = [
    Edit::Move("Dir/SUB", "Dir/Sub"),
    Edit::Write("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
    Edit::Write("Dir/b.txt", "Dir/b.txt"),
];

/// A branch deleting `Dir/b.txt`, moving `Dir/Sub/c.txt` onto it and renaming `Dir/Sub` only in
/// case to `Dir/sub`.
const MOVE_OUT_OF_RESPELLED_SUB: [Edit; 3] = [
    Edit::Delete("Dir/b.txt"),
    Edit::Move("Dir/Sub/c.txt", "Dir/b.txt"),
    Edit::Move("Dir/Sub", "Dir/sub"),
];

/// [`MOVE_OUT_OF_RESPELLED_SUB`] undone, for a revert to bring back: `Dir/b.txt` comes back as
/// another file.
const MOVE_OUT_OF_RESPELLED_SUB_UNDONE: [Edit; 3] = [
    Edit::Move("Dir/sub", "Dir/Sub"),
    Edit::Move("Dir/b.txt", "Dir/Sub/c.txt"),
    Edit::Write("Dir/b.txt", "Dir/b.txt"),
];

/// The edit of `Dir/Sub/d.txt` by the branch of [`C_EDITED_IN_RESPELLED_SUB`] or
/// [`EDITS_IN_RESPELLED_SUB`], which, with [`D_DELETED`], leaves a conflict at `d.txt` below the
/// renamed directory.
const D_EDITED: Edit = Edit::Write("Dir/SUB/d.txt", "edited");

/// The deletion of `Dir/Sub/d.txt` by the branch of [`MOVE_OUT_OF_RESPELLED_SUB`].
const D_DELETED: Edit = Edit::Delete("Dir/sub/d.txt");

/// `Dir/Sub/d.txt` holding its own path, as [`TREE_WITH_TWO_IN_SUB`] starts it, written where its
/// edit or its deletion is undone: after the deletion, it comes back as another file.
const D_BACK: Edit = Edit::Write("Dir/Sub/d.txt", "Dir/Sub/d.txt");

/// A side a resolve of `Dir/b.txt` takes in
/// [`a_resolve_settling_the_conflict_at_the_moved_files_path_settles_the_directory_above_it`].
struct SettlingSide {
    /// The index of the resolution taking it in an operation's resolutions.
    resolution: usize,
    /// The edits the operation brings in, the merged branch's, the picked revision's or those the
    /// reverted revision undoes, with its edit of `d.txt`.
    incoming: (&'static [Edit], Edit),
    /// [`Self::incoming`]'s edits undone: the revision a revert reverts.
    undone: &'static [Edit],
    /// The edits of the current branch, with its edit of `d.txt`.
    current: (&'static [Edit], Edit),
    /// The conflicts open before the resolve, except `d.txt`'s.
    open: &'static [&'static str],
    /// The renamed directory, as the staged tree spells it.
    directory: &'static str,
}

/// One side deletes `Dir/b.txt`, moves `Dir/Sub/c.txt` onto it and renames `Dir/Sub` only in
/// case; the other renames `Dir/Sub` to another spelling and edits `c.txt` in it, and, where it is
/// the incoming side, `Dir/b.txt` too. A resolve of `Dir/b.txt` to the side that holds another file
/// there, and `c.txt` in the directory, settles the conflict this leaves at `c.txt`'s path in the
/// directory: their side where the current branch moved the file, our side where the incoming side
/// did. It moves the node staged at `Dir/b.txt`, with its file ID, to `c.txt`'s path in the
/// directory, and stages the side's other file at `Dir/b.txt`. The directory carries a conflict of
/// its own: where it holds no other conflict, the resolve marks it resolved and sends the
/// operation's resolve event for it alone; where a conflict at `d.txt`, which one side edited and
/// the other deleted, is left in it, it stays in conflict, and the resolve sends no event, until
/// `d.txt`, marked resolved, leaves nothing in conflict below it, and that resolve marks it
/// resolved and reports it after the file. The merge, cherry-pick or revert then commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolve_settling_the_conflict_at_the_moved_files_path_settles_the_directory_above_it() {
    let operations: [(&str, [Resolution; 3]); 3] = [
        ("merge", MERGE_RESOLUTIONS),
        ("cherry-pick", CHERRY_PICK_RESOLUTIONS),
        ("revert", REVERT_RESOLUTIONS),
    ];
    let sides = [
        SettlingSide {
            resolution: 2,
            incoming: (&EDITS_IN_RESPELLED_SUB, D_EDITED),
            undone: &EDITS_IN_RESPELLED_SUB_UNDONE,
            current: (&MOVE_OUT_OF_RESPELLED_SUB, D_DELETED),
            open: &["Dir/b.txt", "Dir/sub", "Dir/sub/c.txt"],
            directory: "Dir/sub",
        },
        SettlingSide {
            resolution: 0,
            incoming: (&MOVE_OUT_OF_RESPELLED_SUB, D_DELETED),
            undone: &MOVE_OUT_OF_RESPELLED_SUB_UNDONE,
            current: (&C_EDITED_IN_RESPELLED_SUB, D_EDITED),
            open: &["Dir/SUB", "Dir/SUB/c.txt"],
            directory: "Dir/SUB",
        },
    ];
    for (operation, resolutions) in operations {
        for side in &sides {
            for d_in_conflict in [false, true] {
                let with_d = |(edits, d): (&[Edit], Edit)| {
                    let mut edits = edits.to_vec();
                    if d_in_conflict {
                        edits.push(d);
                    }
                    edits
                };
                let (incoming, current_edits, undone) = (
                    with_d(side.incoming),
                    with_d(side.current),
                    with_d((side.undone, D_BACK)),
                );
                let (open, directory) = (side.open, side.directory);
                let below = d_in_conflict.then(|| format!("{directory}/d.txt"));
                let [_, mark_resolved, _] = resolutions;
                let resolve = resolutions[side.resolution];
                let context = format!(
                    "{operation} {}, d.txt in conflict: {d_in_conflict}",
                    RESOLUTION_NAMES[side.resolution]
                );
                run(
                    "a_resolve_settling_the_conflict_at_the_moved_files_path_settles_the_directory_above_it",
                    &TREE_WITH_TWO_IN_SUB,
                    move |instance| async move {
                        let committed = match operation {
                            "merge" => merge(&instance, &incoming, &current_edits).await.0,
                            "cherry-pick" => {
                                cherry_pick_onto(&instance, &incoming, &current_edits).await
                            }
                            "revert" => {
                                revert_after(&instance, &incoming, &undone, &current_edits).await
                            }
                            other => panic!("no operation {other}"),
                        };
                        assert!(!committed, "{context}");
                        let mut expected: Vec<String> =
                            open.iter().map(|path| path.to_string()).collect();
                        expected.extend(below.clone());
                        assert_eq!(unresolved(&instance).await, expected, "{context}");
                        let staged_tree = staged_revision(&instance).await;
                        let moved = node_id_at(&instance, staged_tree, "Dir/b.txt")
                            .await
                            .expect("the node staged at the path the resolve names");
                        let file_id = node_at(&instance, staged_tree, "Dir/b.txt")
                            .await
                            .address
                            .context;
                        let marked = vec![(operation, true, directory.to_string())];

                        let events = resolve_events(resolve(&instance, "Dir/b.txt")).await;
                        let (left_open, reported) = match &below {
                            None => (Vec::new(), marked.clone()),
                            Some(d) => (vec![directory.to_string(), d.clone()], Vec::new()),
                        };
                        assert_eq!(unresolved(&instance).await, left_open, "{context}");
                        assert_eq!(events, reported, "{context}");
                        let staged_tree = staged_revision(&instance).await;
                        let held_path = format!("{directory}/c.txt");
                        assert_eq!(
                            node_id_at(&instance, staged_tree, &held_path).await.ok(),
                            Some(moved),
                            "{context}: the moved node is not in the directory"
                        );
                        assert_eq!(
                            node_at(&instance, staged_tree, &held_path)
                                .await
                                .address
                                .context,
                            file_id,
                            "{context}"
                        );
                        assert_ne!(
                            node_at(&instance, staged_tree, "Dir/b.txt")
                                .await
                                .address
                                .context,
                            file_id,
                            "{context}: the resolved path holds the moved file"
                        );
                        if let Some(d) = &below {
                            let events = resolve_events(mark_resolved(&instance, d)).await;
                            let mut reported = vec![(operation, true, d.clone())];
                            reported.extend(marked.iter().cloned());
                            assert_eq!(events, reported, "{context}");
                            assert_eq!(
                                unresolved(&instance).await,
                                Vec::<String>::new(),
                                "{context}"
                            );
                        }
                        assert!(
                            node_at(&instance, staged_revision(&instance).await, directory)
                                .await
                                .is_staged_merge_resolved(),
                            "{context}: the directory is not marked resolved"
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
}
