// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // The tests read the working tree's modes directly.

//! A file's unmergeability decision, held in its node's mode, through committing, editing, moving,
//! merging and aborting a merge, and as a change of the revision in its own right.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::change::Flags;
use lore_revision::filter::FilterMode;
use lore_revision::metadata::MetadataInherit;
use lore_revision::node::NodeFileMode;
use lore_revision::repository::load_filter;
use lore_revision::revision::cherry_pick::CherryPickOptions;
use lore_revision::revision::cherry_pick::cherry_pick_boxed;
use lore_revision::revision::cherry_pick::cherry_pick_resolve_mine_boxed;
use lore_revision::revision::cherry_pick::cherry_pick_resolve_theirs_boxed;
use lore_revision::revision::revert::RevertOptions;
use lore_revision::revision::revert::revert_boxed;
use lore_revision::revision::revert::revert_resolve_mine_boxed;
use lore_revision::revision::revert::revert_resolve_theirs_boxed;
use lore_revision::state::diff_collect;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::merge_branch;
use super::instance::named;
use super::instance::node_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::sync_to;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 3] = ["Dir/a.txt", "Dir/b.txt", "Top.txt"];

/// The decision that makes a file unmergeable.
const UNMERGEABLE: u16 = NodeFileMode::UNMERGEABLE;

/// The decision that makes a file mergeable.
const MERGEABLE: u16 = NodeFileMode::UnmergeableSet.bits();

/// The unmergeability decision the current revision holds for the file at `path`.
async fn decision(instance: &Instance, path: &str) -> u16 {
    node_at(instance, current(instance).await, path).await.mode & NodeFileMode::UNMERGEABLE
}

/// The mode the current revision holds for the file at `path`.
async fn mode(instance: &Instance, path: &str) -> u16 {
    node_at(instance, current(instance).await, path).await.mode
}

/// The changes from the revision `from` to the revision `to`, as status and diff walk them.
async fn changes(instance: &Instance, from: Hash, to: Hash) -> Vec<(String, FileAction, bool)> {
    let mut changes: Vec<(String, FileAction, bool)> = diff_collect(
        instance.repository.clone(),
        revision_state(instance, from).await,
        instance.repository.clone(),
        revision_state(instance, to).await,
        None,
        FilterMode::Full,
    )
    .await
    .expect("Failed to diff the revisions")
    .iter()
    .map(|change| {
        (
            change.path().to_string(),
            change.action,
            change.flags.contains(Flags::Modify),
        )
    })
    .collect();
    changes.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
    changes
}

/// A decision staged alone commits as a modify of the file, which the diff of the two revisions
/// lists and which gives the directory above it another hash. Committing rebuilds the file's mode
/// from the working tree, which holds no decision, and keeps it; taking the decision away again
/// gives the tree the hash it had before.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_alone_is_a_change_of_the_revision() {
    run(
        "a_decision_alone_is_a_change_of_the_revision",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let decided = commit_edits(
                &instance,
                &[Edit::Unmergeable("Dir/a.txt", UNMERGEABLE)],
                "Set",
            )
            .await;
            assert_ne!(decided, first, "the decision must commit a revision");
            assert_eq!(decision(&instance, "Dir/a.txt").await, UNMERGEABLE);
            assert_eq!(
                changes(&instance, first, decided).await,
                vec![("Dir/a.txt".to_string(), FileAction::Keep, true)]
            );
            let directory = |revision| node_at(&instance, revision, "Dir");
            assert_ne!(
                directory(decided).await.address.hash,
                directory(first).await.address.hash,
                "the decision must enter the directory's hash"
            );

            let cleared =
                commit_edits(&instance, &[Edit::Unmergeable("Dir/a.txt", 0)], "Auto").await;
            assert_eq!(decision(&instance, "Dir/a.txt").await, 0);
            assert_eq!(
                directory(cleared).await.address.hash,
                directory(first).await.address.hash,
                "a file with no decision must hash as it did"
            );
        },
    )
    .await;
}

/// An edit, a change of the executable bit and a move of a file with a decision each keep the
/// decision through committing, as the file keeps its file ID.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_survives_an_edit_a_mode_change_and_a_move() {
    run(
        "a_decision_survives_an_edit_a_mode_change_and_a_move",
        &TREE,
        |instance| async move {
            commit_edits(
                &instance,
                &[Edit::Unmergeable("Dir/a.txt", MERGEABLE)],
                "Set",
            )
            .await;
            commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Edit").await;
            assert_eq!(decision(&instance, "Dir/a.txt").await, MERGEABLE, "edit");
            commit_edits(&instance, &[Edit::Chmod("Dir/a.txt", true)], "Chmod").await;
            assert_eq!(
                mode(&instance, "Dir/a.txt").await,
                MERGEABLE | NodeFileMode::Executable.bits(),
                "mode change"
            );
            commit_edits(&instance, &[Edit::Move("Dir/a.txt", "z.txt")], "Move").await;
            assert_eq!(decision(&instance, "z.txt").await, MERGEABLE, "move");
            let on_disk = std::fs::metadata(instance.path.join("z.txt"))
                .expect("Failed to read the file's mode")
                .permissions()
                .mode();
            assert_eq!(on_disk & 0o100, 0o100, "the disk holds the executable bit");
        },
    )
    .await;
}

/// Commits `feature` on a branch of that name and `main` on the main branch, both on the first
/// revision, and merges the feature branch into main, answering whether the merge committed.
async fn merge(instance: &Instance, feature: &[Edit], main: &[Edit]) -> bool {
    create_branch(instance, "feature").await;
    commit_edits(instance, feature, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, main, "Main").await;
    merge_branch(instance, "feature").await
}

/// A branch giving a file a decision merges with one changing the file's executable bit, editing it
/// or moving it, whichever is merged into the other: the merge revision holds the decision and the
/// other branch's change.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_merges_with_a_mode_change_an_edit_or_a_move() {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut cases = vec![
        (Edit::Write("Dir/a.txt", "edited"), "Dir/a.txt", 0),
        (Edit::Move("Dir/a.txt", "Dir/z.txt"), "Dir/z.txt", 0),
    ];
    #[cfg(unix)]
    cases.push((Edit::Chmod("Dir/a.txt", true), "Dir/a.txt", 1));
    for (other, merged_at, executable) in cases {
        for decide_on_feature in [true, false] {
            run(
                "a_decision_merges_with_a_mode_change_an_edit_or_a_move",
                &TREE,
                move |instance| async move {
                    let decide = [Edit::Unmergeable("Dir/a.txt", UNMERGEABLE)];
                    let other = [other];
                    let (feature, main) = if decide_on_feature {
                        (&decide[..], &other[..])
                    } else {
                        (&other[..], &decide[..])
                    };
                    let context = format!("{feature:?} into {main:?}");
                    assert!(
                        merge(&instance, feature, main).await,
                        "{context}: the merge did not commit"
                    );
                    assert_eq!(
                        mode(&instance, merged_at).await,
                        UNMERGEABLE | executable,
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// Two branches giving one file different decisions merge with no conflict, though neither edits
/// it, to the stronger decision: unmergeable over mergeable over auto, whichever is merged into
/// the other, whether or not the first revision holds a decision.
#[tokio::test(flavor = "multi_thread")]
async fn different_decisions_merge_to_the_stronger() {
    const CASES: [(u16, u16, u16, u16); 6] = [
        (0, UNMERGEABLE, MERGEABLE, UNMERGEABLE),
        (0, MERGEABLE, UNMERGEABLE, UNMERGEABLE),
        (MERGEABLE, UNMERGEABLE, 0, UNMERGEABLE),
        (MERGEABLE, 0, UNMERGEABLE, UNMERGEABLE),
        (UNMERGEABLE, MERGEABLE, 0, MERGEABLE),
        (UNMERGEABLE, 0, MERGEABLE, MERGEABLE),
    ];
    for (base, feature, main, expected) in CASES {
        run(
            "different_decisions_merge_to_the_stronger",
            &TREE,
            move |instance| async move {
                if base != 0 {
                    commit_edits(&instance, &[Edit::Unmergeable("Dir/a.txt", base)], "Base").await;
                }
                let context = format!("{feature:#06x} into {main:#06x} on {base:#06x}");
                assert!(
                    merge(
                        &instance,
                        &[Edit::Unmergeable("Dir/a.txt", feature)],
                        &[Edit::Unmergeable("Dir/a.txt", main)],
                    )
                    .await,
                    "{context}: the merge must commit"
                );
                assert_eq!(
                    decision(&instance, "Dir/a.txt").await,
                    expected,
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A content conflict where one branch also gives the file a decision keeps the decision through
/// `resolve mine` and `resolve theirs` alike, whichever branch gives it: a resolve takes a side's
/// content and the mode the merge staged.
#[tokio::test(flavor = "multi_thread")]
async fn a_one_sided_decision_survives_a_resolve_of_a_content_conflict() {
    for decide_on_feature in [true, false] {
        for mine in [true, false] {
            run(
                "a_one_sided_decision_survives_a_resolve_of_a_content_conflict",
                &TREE,
                move |instance| async move {
                    let decide = Edit::Unmergeable("Dir/a.txt", UNMERGEABLE);
                    let feature = [Edit::Write("Dir/a.txt", "feature"), decide];
                    let main = [Edit::Write("Dir/a.txt", "main"), decide];
                    let (feature, main) = if decide_on_feature {
                        (&feature[..], &main[..1])
                    } else {
                        (&feature[..1], &main[..])
                    };
                    let context = format!("{feature:?} into {main:?}, resolving mine {mine}");
                    assert!(
                        !merge(&instance, feature, main).await,
                        "{context}: the merge must stop at the conflict"
                    );
                    let paths = named(&instance, "Dir/a.txt");
                    let resolved = if mine {
                        branch::merge::merge_resolve_mine(
                            instance.repository.clone(),
                            &instance.write_token,
                            paths,
                        )
                        .await
                    } else {
                        branch::merge::merge_resolve_theirs(
                            instance.repository.clone(),
                            &instance.write_token,
                            paths,
                        )
                        .await
                    };
                    resolved.expect("Failed to resolve");
                    commit(&instance, "Merge")
                        .await
                        .expect("Failed to commit the merge");
                    assert_eq!(
                        decision(&instance, "Dir/a.txt").await,
                        UNMERGEABLE,
                        "{context}"
                    );
                    let side = if mine { "main" } else { "feature" };
                    assert_eq!(
                        std::fs::read(instance.path.join("Dir/a.txt")).expect("Failed to read"),
                        side.as_bytes(),
                        "{context}"
                    );
                },
            )
            .await;
        }
    }
}

/// Aborting a merge that conflicts on a file with a decision leaves the file's decision as the
/// branch had it, through the next edit committed.
#[tokio::test(flavor = "multi_thread")]
async fn aborting_a_merge_keeps_the_decision() {
    run(
        "aborting_a_merge_keeps_the_decision",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "main"),
                    Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
                ],
                "Main",
            )
            .await;
            let before = current(&instance).await;
            start_merge(&instance, "feature", false)
                .await
                .expect("Failed to merge");
            assert_eq!(current(&instance).await, before, "the merge must conflict");
            branch::merge::branch_merge_abort(
                instance.repository.clone(),
                &instance.write_token,
                None,
                false,
            )
            .await
            .expect("Failed to abort the merge");
            commit_edits(&instance, &[Edit::Write("Dir/a.txt", "after")], "After").await;
            assert_eq!(decision(&instance, "Dir/a.txt").await, UNMERGEABLE);
        },
    )
    .await;
}

/// A branch giving a file a decision merges with one that leaves the file alone, changing another
/// file, and gives way to one deleting the file, whichever is merged into the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_merges_with_another_file_changed_and_gives_way_to_a_delete() {
    const OTHERS: [(Edit, bool); 2] = [
        (Edit::Write("Dir/b.txt", "edited"), true),
        (Edit::Delete("Dir/a.txt"), false),
    ];
    for (other, kept) in OTHERS {
        for decide_on_feature in [true, false] {
            run(
                "a_decision_merges_with_another_file_changed_and_gives_way_to_a_delete",
                &TREE,
                move |instance| async move {
                    let decide = [Edit::Unmergeable("Dir/a.txt", UNMERGEABLE)];
                    let other = [other];
                    let (feature, main) = if decide_on_feature {
                        (&decide[..], &other[..])
                    } else {
                        (&other[..], &decide[..])
                    };
                    let context = format!("{feature:?} into {main:?}");
                    assert!(
                        merge(&instance, feature, main).await,
                        "{context}: the merge did not commit"
                    );
                    let state = revision_state(&instance, current(&instance).await).await;
                    let found = state
                        .find_node_link(instance.repository.clone(), "Dir/a.txt")
                        .await;
                    if kept {
                        assert_eq!(
                            decision(&instance, "Dir/a.txt").await,
                            UNMERGEABLE,
                            "{context}"
                        );
                    } else {
                        assert!(found.is_err(), "{context}: the delete wins");
                    }
                },
            )
            .await;
        }
    }
}

/// A sync to a revision whose only change is a file's decision takes the decision, with the
/// working file as it stood, and an edit committed after it keeps the decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_takes_a_decision_alone() {
    run(
        "a_sync_takes_a_decision_alone",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let decided = commit_edits(
                &instance,
                &[Edit::Unmergeable("Dir/a.txt", MERGEABLE)],
                "Set",
            )
            .await;
            sync_to(&instance, first)
                .await
                .expect("Failed to sync back");
            assert_eq!(decision(&instance, "Dir/a.txt").await, 0);
            sync_to(&instance, decided)
                .await
                .expect("Failed to sync forward");
            assert_eq!(decision(&instance, "Dir/a.txt").await, MERGEABLE);
            assert_eq!(
                std::fs::read(instance.path.join("Dir/a.txt")).expect("Failed to read the file"),
                b"Dir/a.txt"
            );
            commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Edit").await;
            assert_eq!(decision(&instance, "Dir/a.txt").await, MERGEABLE);
        },
    )
    .await;
}

/// The unmergeability decision the staged revision holds for the file at `path`.
async fn staged_decision(instance: &Instance, path: &str) -> u16 {
    let staged = lore_revision::instance::load_staged_revision(&instance.repository)
        .await
        .expect("Failed to load the staged revision")
        .expect("A merge left a staged revision");
    node_at(instance, staged, path).await.mode & NodeFileMode::UNMERGEABLE
}

/// A branch editing a file and giving it a decision merges with one editing other lines of the
/// file, whichever is merged into the other: the merge of the text joins the two edits, and the
/// merge revision holds the joined file with the decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_with_an_edit_merges_into_a_merge_of_the_text() {
    const DECIDE: [Edit; 2] = [
        Edit::Write("Dir/a.txt", "one\n2\n3\n4\n5\n"),
        Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
    ];
    const EDIT: [Edit; 1] = [Edit::Write("Dir/a.txt", "1\n2\n3\n4\nfive\n")];
    for (feature, main) in [(&DECIDE[..], &EDIT[..]), (&EDIT[..], &DECIDE[..])] {
        run(
            "a_decision_with_an_edit_merges_into_a_merge_of_the_text",
            &TREE,
            move |instance| async move {
                commit_edits(
                    &instance,
                    &[Edit::Write("Dir/a.txt", "1\n2\n3\n4\n5\n")],
                    "Base",
                )
                .await;
                let context = format!("{feature:?} into {main:?}");
                assert!(
                    merge(&instance, feature, main).await,
                    "{context}: the merge did not commit"
                );
                assert_eq!(
                    decision(&instance, "Dir/a.txt").await,
                    UNMERGEABLE,
                    "{context}"
                );
                assert_eq!(
                    std::fs::read(instance.path.join("Dir/a.txt")).expect("Failed to read"),
                    b"one\n2\n3\n4\nfive\n",
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A resolve to one side of every path the merge touched keeps a decision the merge gave a file
/// merged cleanly beside a conflict elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn resolving_every_path_to_mine_keeps_a_decision_the_merge_gave_a_clean_file() {
    run(
        "resolving_every_path_to_mine_keeps_a_decision_the_merge_gave_a_clean_file",
        &TREE,
        |instance| async move {
            assert!(
                !merge(
                    &instance,
                    &[
                        Edit::Unmergeable("Top.txt", UNMERGEABLE),
                        Edit::Write("Dir/a.txt", "theirs"),
                    ],
                    &[Edit::Write("Dir/a.txt", "mine")],
                )
                .await,
                "the merge must stop at the conflict"
            );
            branch::merge::merge_resolve_mine(
                instance.repository.clone(),
                &instance.write_token,
                named(&instance, ""),
            )
            .await
            .expect("Failed to resolve the merge");
            commit(&instance, "Resolved")
                .await
                .expect("Failed to commit the merge");
            assert_eq!(decision(&instance, "Top.txt").await, UNMERGEABLE);
        },
    )
    .await;
}

/// A conflict at a file the view keeps out of the working tree adopts the merged branch's edit with
/// the decision the merge gives the file, here the one the branch merged into gave it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_out_of_view_is_adopted_with_the_merged_decision() {
    run(
        "an_edit_out_of_view_is_adopted_with_the_merged_decision",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "main"),
                    Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
                ],
                "Main",
            )
            .await;
            let dot = instance.path.join(lore_revision::repository::DOT_LORE);
            std::fs::write(dot.join(lore_revision::repository::VIEW_FILTER), "/Dir\n")
                .expect("Failed to write the view");
            let filter = load_filter(&instance.path).expect("Failed to load the filter");
            instance.repository =
                std::sync::Arc::new(instance.repository.to_filter_context(filter));
            start_merge(&instance, "feature", true)
                .await
                .expect("Failed to merge");
            assert_eq!(staged_decision(&instance, "Dir/a.txt").await, UNMERGEABLE);
        },
    )
    .await;
}

/// A conflict the branch diff's auto-resolve merges as text gives the file the decision the merge
/// gives it.
#[tokio::test(flavor = "multi_thread")]
async fn an_auto_resolved_conflict_takes_the_merged_decision() {
    run(
        "an_auto_resolved_conflict_takes_the_merged_decision",
        &TREE,
        |instance| async move {
            commit_edits(
                &instance,
                &[Edit::Write("Dir/a.txt", "1\n2\n3\n4\n5\n")],
                "Base",
            )
            .await;
            create_branch(&instance, "feature").await;
            let feature = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "one\n2\n3\n4\n5\n"),
                    Edit::Unmergeable("Dir/a.txt", MERGEABLE),
                ],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = commit_edits(
                &instance,
                &[Edit::Write("Dir/a.txt", "1\n2\n3\n4\nfive\n")],
                "Main",
            )
            .await;
            let id = |name: &'static str| {
                let repository = instance.repository.clone();
                async move {
                    branch::resolve(repository, name)
                        .await
                        .expect("Failed to resolve the branch")
                        .id
                }
            };
            let diff = branch::diff3_collect(
                instance.repository.clone(),
                id("feature").await,
                feature,
                id(branch::DEFAULT_DEFAULT_NAME).await,
                main,
                None,
                false,
                true,
            )
            .await
            .expect("Failed to diff the branches");
            assert!(diff.conflicts.is_empty(), "{:?}", diff.conflicts);
            let resolved = diff
                .changes
                .iter()
                .find(|change| change.path().as_str() == "Dir/a.txt")
                .expect("The diff lists the file");
            assert!(resolved.flags.is_conflict_automerged());
            assert_eq!(resolved.to.mode & NodeFileMode::UNMERGEABLE, MERGEABLE);
        },
    )
    .await;
}

/// What a test cherry-picks or reverts, and the side it resolves the conflict left to.
#[derive(Debug, Clone, Copy)]
enum Picked {
    CherryPickMine,
    CherryPickTheirs,
    RevertMine,
    RevertTheirs,
}

/// Resolving a conflict a cherry-pick or a revert leaves to one side takes only that side's
/// content and keeps the decision the cherry-pick or the revert gives the file: the one a picked
/// revision or this branch gives it, and none where the revert undoes the revision that gave it.
#[tokio::test(flavor = "multi_thread")]
async fn resolving_a_cherry_pick_or_a_revert_to_one_side_keeps_the_merged_decision() {
    type Case = (
        Picked,
        &'static [Edit],
        &'static [Edit],
        (u16, &'static [u8]),
    );
    const CASES: [Case; 4] = [
        (
            Picked::CherryPickMine,
            &[
                Edit::Write("Dir/a.txt", "theirs"),
                Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
            ],
            &[Edit::Write("Dir/a.txt", "mine")],
            (UNMERGEABLE, b"mine"),
        ),
        (
            Picked::CherryPickTheirs,
            &[Edit::Write("Dir/a.txt", "theirs")],
            &[
                Edit::Write("Dir/a.txt", "mine"),
                Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
            ],
            (UNMERGEABLE, b"theirs"),
        ),
        (
            Picked::RevertMine,
            &[
                Edit::Write("Dir/a.txt", "reverted"),
                Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
            ],
            &[Edit::Write("Dir/a.txt", "mine")],
            (0, b"mine"),
        ),
        (
            Picked::RevertTheirs,
            &[Edit::Write("Dir/a.txt", "reverted")],
            &[
                Edit::Write("Dir/a.txt", "mine"),
                Edit::Unmergeable("Dir/a.txt", UNMERGEABLE),
            ],
            (UNMERGEABLE, b"Dir/a.txt"),
        ),
    ];
    for (picked, edits, main, (expected, content)) in &CASES {
        run(
            "resolving_a_cherry_pick_or_a_revert_to_one_side_keeps_the_merged_decision",
            &TREE,
            move |instance| async move {
                let context = format!("{picked:?} of {edits:?} against {main:?}");
                let repository = || instance.repository.clone();
                let token = &instance.write_token;
                let paths = || named(&instance, "Dir/a.txt");
                let resolved =
                    if matches!(picked, Picked::CherryPickMine | Picked::CherryPickTheirs) {
                        create_branch(&instance, "feature").await;
                        let revision = commit_edits(&instance, edits, "Picked").await;
                        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                        let before = commit_edits(&instance, main, "Main").await;
                        let options = CherryPickOptions {
                            message: "Cherry-pick".to_string(),
                            no_commit: false,
                            inherit_metadata: MetadataInherit::default(),
                        };
                        cherry_pick_boxed(repository(), token, revision, options)
                            .await
                            .expect("Failed to cherry-pick");
                        assert_eq!(current(&instance).await, before, "{context}: committed");
                        if matches!(picked, Picked::CherryPickMine) {
                            cherry_pick_resolve_mine_boxed(repository(), token, paths()).await
                        } else {
                            cherry_pick_resolve_theirs_boxed(repository(), token, paths()).await
                        }
                    } else {
                        let revision = commit_edits(&instance, edits, "Reverted").await;
                        let before = commit_edits(&instance, main, "Main").await;
                        let options = RevertOptions {
                            message: "Revert".to_string(),
                            no_commit: false,
                        };
                        revert_boxed(repository(), token, revision, options)
                            .await
                            .expect("Failed to revert");
                        assert_eq!(current(&instance).await, before, "{context}: committed");
                        if matches!(picked, Picked::RevertMine) {
                            revert_resolve_mine_boxed(repository(), token, paths()).await
                        } else {
                            revert_resolve_theirs_boxed(repository(), token, paths()).await
                        }
                    };
                resolved.expect("Failed to resolve the conflict");
                commit(&instance, "Resolved")
                    .await
                    .expect("Failed to commit the resolution");
                assert_eq!(
                    decision(&instance, "Dir/a.txt").await,
                    *expected,
                    "{context}"
                );
                assert_eq!(
                    std::fs::read(instance.path.join("Dir/a.txt")).expect("Failed to read"),
                    content.to_vec(),
                    "{context}"
                );
            },
        )
        .await;
    }
}
