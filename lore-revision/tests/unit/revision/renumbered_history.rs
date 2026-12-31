// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The history of a file that a revision renumbered to another node ID: `lore file history` of the
//! path it was renamed from, the history weave of a merge reconciling divergent history whose
//! tree holds it at another ID than its first parent, and the weave of a merge's second parent
//! into a file the merge holds at another path or node ID, which find the file by its file ID
//! before its path, and a directory and a file whose file ID changed alone by path. Also the weave
//! of a merge's second parent into a file that parent lacks, into a file each branch added at one
//! path, and into a file the current branch moved and the merge kept, which one diff of the merge
//! against the second parent finds for all of them.

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::commit::test_util::RenumberTarget;
use lore_revision::commit::test_util::Renumbering;
use lore_revision::commit::test_util::arm_renumbering;
use lore_revision::commit::test_util::count_second_parent_diffs_in;
use lore_revision::commit::test_util::second_parent_diffs;
use lore_revision::commit::test_util::second_parent_diffs_stopped;
use lore_revision::interface::LoreFileAction;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeBlock;

use super::caught_up::commit_diverged_sync;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::delta;
use super::instance::merge_branch;
use super::instance::node_at;
use super::instance::node_history;
use super::instance::node_id_at;
use super::instance::parent_history;
use super::instance::revision_state;
use super::instance::run;
use super::instance::switch_to;
use crate::commit::cancel_tests::assert_weave_stops_at_each_check;
use crate::helper::in_memory::try_weave_as_divergent_merge;
use crate::helper::in_memory::try_weave_as_merge;
use crate::helper::in_memory::weave_as_divergent_merge;
use crate::helper::in_memory::weave_as_divergent_merge_changing;
use crate::helper::in_memory::weave_as_merge;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 4] = ["Dir/a.txt", "Dir/b.txt", "Dir/Sub/c.txt", "Top.txt"];

/// The history of the file at `path` from `revision`, as each entry's revision, action, path and the
/// path a move took it from ([`crate::helper::file_history`]).
async fn file_history(
    repository: &std::sync::Arc<lore_revision::repository::RepositoryContext>,
    path: &std::path::Path,
    revision: Hash,
) -> Vec<(Hash, LoreFileAction, String, String)> {
    crate::helper::file_history(repository, path, revision)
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

/// Commits `edits` on the current branch with `renumberings` armed, answering the revision.
async fn commit_renumbering(
    instance: &Instance,
    edits: &[Edit],
    renumberings: Vec<Renumbering>,
) -> Hash {
    arm_renumbering(instance.repository.id, renumberings);
    commit_edits(instance, edits, "Renumber").await
}

/// The history of the path a revision renamed a file from, with the file renumbered to another
/// node ID, follows the file: the rename at its new path, then its add.
#[tokio::test(flavor = "multi_thread")]
async fn the_history_of_a_path_a_renumbered_file_left_follows_the_file() {
    run(
        "the_history_of_a_path_a_renumbered_file_left_follows_the_file",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let renamed = commit_renumbering(
                &instance,
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                vec![Renumbering {
                    path: "Dir/z.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            assert_ne!(
                node_id_at(&instance, renamed, "Dir/z.txt")
                    .await
                    .expect("z.txt"),
                node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                "the rename took another node ID"
            );

            let found = file_history(
                &instance.repository,
                &instance.path.join("Dir/a.txt"),
                renamed,
            )
            .await;
            assert_eq!(
                found,
                vec![
                    (
                        renamed,
                        LoreFileAction::Move,
                        "Dir/z.txt".to_string(),
                        "Dir/a.txt".to_string()
                    ),
                    (
                        first,
                        LoreFileAction::Add,
                        "Dir/a.txt".to_string(),
                        String::new()
                    ),
                ]
            );
        },
    )
    .await;
}

/// The history of the path a merge reconciling divergent history moved a file from, onto the path
/// of a file the merge deleted, keeping the file's node ID or giving it another, follows the file:
/// the change of the file at its new path, then its add. The merge's delta, its change from its
/// first parent, records the file's node there as deleted, and the file as kept in place of the
/// deleted one, which its file ID finds before the deletion is taken.
#[tokio::test(flavor = "multi_thread")]
async fn the_history_of_a_path_a_divergent_merge_moved_a_file_from_follows_the_file() {
    for renumberings in [
        Vec::new(),
        vec![Renumbering {
            path: "Dir/b.txt".into(),
            to: RenumberTarget::FreshBlock,
        }],
    ] {
        let renumbered = !renumberings.is_empty();
        run(
            "the_history_of_a_path_a_divergent_merge_moved_a_file_from_follows_the_file",
            &TREE,
            move |instance| async move {
                let first = current(&instance).await;
                let left = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                create_branch(&instance, "remote").await;
                let remote =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Remote").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local = commit_renumbering(
                    &instance,
                    &[
                        Edit::Delete("Dir/b.txt"),
                        Edit::Move("Dir/a.txt", "Dir/b.txt"),
                    ],
                    renumberings,
                )
                .await;
                let merged =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Merge").await;
                assert_eq!(
                    node_id_at(&instance, merged, "Dir/b.txt")
                        .await
                        .expect("b.txt")
                        != left,
                    renumbered,
                    "renumbered {renumbered}: the move's node ID"
                );

                let state =
                    weave_as_divergent_merge(&instance.repository, merged, remote, local).await;
                let revision = state
                    .serialize(instance.repository.clone(), &instance.write_token)
                    .await
                    .expect("Failed to write the merge");
                assert!(
                    delta(&instance, revision)
                        .await
                        .iter()
                        .any(|&(node, action, _)| node == left
                            && action == FileAction::Delete as u16),
                    "renumbered {renumbered}: the merge's delta records the file's node in the \
                     first parent as deleted"
                );
                let found = file_history(
                    &instance.repository,
                    &instance.path.join("Dir/a.txt"),
                    revision,
                )
                .await;
                assert_eq!(
                    found,
                    vec![
                        (
                            revision,
                            LoreFileAction::Keep,
                            "Dir/b.txt".to_string(),
                            String::new()
                        ),
                        (
                            first,
                            LoreFileAction::Add,
                            "Dir/a.txt".to_string(),
                            String::new()
                        ),
                    ],
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge reconciling divergent history records the first parent's edit of a file
/// on the file where the merged tree renamed it and gave it another node ID, and not on another
/// file the merged tree holds at the path the file left, spelled as it was or in another case, with
/// an ID of its own or the ID the file had: the file ID finds the renamed file before the path. The
/// diff of the first parent against the merged tree pairs the two paths as the other file kept in
/// place of the renamed one, or, spelled in another case, as a move from the renamed file to the
/// other, which puts the other file in its place all the same. The history `lore file history`
/// reports of each file in the merge holds the edit on the renamed file alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_records_an_edit_on_the_renamed_file_and_not_on_the_file_at_its_old_path() {
    for (other_path, old_id) in [
        ("Dir/a.txt", false),
        ("Dir/a.txt", true),
        ("Dir/A.txt", false),
        ("Dir/A.txt", true),
    ] {
        let mut renumberings = vec![Renumbering {
            path: "Dir/z.txt".into(),
            to: RenumberTarget::FreshBlock,
        }];
        if old_id {
            renumberings.push(Renumbering {
                path: other_path.into(),
                to: RenumberTarget::BlockLeftBy(0),
            });
        }
        run(
            "the_weave_records_an_edit_on_the_renamed_file_and_not_on_the_file_at_its_old_path",
            &TREE,
            move |instance| async move {
                let case = format!("{other_path}, old ID {old_id}");
                let first = current(&instance).await;
                let edited = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                create_branch(&instance, "remote").await;
                let remote =
                    commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Remote").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local = commit_renumbering(
                    &instance,
                    &[
                        Edit::Move("Dir/a.txt", "Dir/z.txt"),
                        Edit::Write(other_path, "another file"),
                    ],
                    renumberings,
                )
                .await;
                let merged =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "merged")], "Merge").await;
                let renamed = node_id_at(&instance, merged, "Dir/z.txt")
                    .await
                    .expect("z.txt");
                let other = node_id_at(&instance, merged, other_path)
                    .await
                    .expect("the other file");
                assert_ne!(renamed, edited, "{case}: the rename took another node ID");
                assert_eq!(
                    other == edited,
                    old_id,
                    "{case}: the other file holds the renamed file's old ID"
                );

                let state =
                    weave_as_divergent_merge(&instance.repository, merged, remote, local).await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 0).await,
                    (remote, edited),
                    "{case}: the renamed file's history"
                );
                assert_eq!(
                    node_history(&instance, &state, other, 0).await,
                    (local, other),
                    "{case}: the other file's history"
                );
                let revision = state
                    .serialize(instance.repository.clone(), &instance.write_token)
                    .await
                    .expect("Failed to write the merge");
                let history = |path: &'static str| {
                    let (repository, path) =
                        (instance.repository.clone(), instance.path.join(path));
                    async move { file_history(&repository, &path, revision).await }
                };
                assert_eq!(
                    history("Dir/z.txt").await,
                    vec![
                        (
                            remote,
                            LoreFileAction::Keep,
                            "Dir/a.txt".to_string(),
                            String::new()
                        ),
                        (
                            first,
                            LoreFileAction::Add,
                            "Dir/a.txt".to_string(),
                            String::new()
                        ),
                    ],
                    "{case}: the renamed file's history"
                );
                let other_history = history(other_path).await;
                assert_eq!(
                    other_history
                        .iter()
                        .map(|(revision, _, path, _)| (*revision, path.as_str()))
                        .collect::<Vec<_>>(),
                    vec![(revision, other_path), (local, other_path)],
                    "{case}: the other file's history"
                );
                assert_eq!(
                    other_history.last().map(|(_, action, ..)| *action),
                    Some(LoreFileAction::Add),
                    "{case}: the other file's add"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge reconciling divergent history gives a file the merge changed the history
/// the first parent holds for it, where the merged tree renamed it and gave it another node ID and
/// another file stands at the path it left, holding the ID it had: the file ID finds it among the
/// files the change from the first parent put in place of another, before the path.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_gives_a_merged_file_the_first_parents_history_of_the_renamed_file() {
    run(
        "the_weave_gives_a_merged_file_the_first_parents_history_of_the_renamed_file",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let edited = node_id_at(&instance, first, "Dir/a.txt")
                .await
                .expect("a.txt");
            create_branch(&instance, "remote").await;
            let remote_edit =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Remote").await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Remote").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_renumbering(
                &instance,
                &[
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/a.txt", "another file"),
                ],
                vec![
                    Renumbering {
                        path: "Dir/z.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                    Renumbering {
                        path: "Dir/a.txt".into(),
                        to: RenumberTarget::BlockLeftBy(0),
                    },
                ],
            )
            .await;
            assert_eq!(
                node_id_at(&instance, local, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                edited,
                "the other file holds the renamed file's old ID"
            );
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/z.txt", "merged")], "Merge").await;
            let renamed = node_id_at(&instance, merged, "Dir/z.txt")
                .await
                .expect("z.txt");

            let state = weave_as_divergent_merge_changing(
                &instance.repository,
                merged,
                (remote, local),
                &[renamed],
            )
            .await;
            assert_eq!(
                node_history(&instance, &state, renamed, 0).await,
                (remote_edit, edited)
            );
        },
    )
    .await;
}

/// The weave of a merge reconciling divergent history gives a file the merge changed the history
/// the first parent holds for it, where the merged tree moved it onto the path of a file it
/// deleted, spelled in another case, and gave it another node ID: the diff of the first parent
/// against the merged tree pairs the two paths as a move from the deleted file to the moved one,
/// which puts the moved file in the deleted one's place, so the moved file's ID finds it among the
/// files the change deleted at another path, before the path finds the deleted file. The history
/// `lore file history` reports of the file in the merge follows it to its edit and its add.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_gives_a_merged_file_moved_onto_a_path_in_another_case_its_history() {
    run(
        "the_weave_gives_a_merged_file_moved_onto_a_path_in_another_case_its_history",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let edited = node_id_at(&instance, first, "Dir/b.txt")
                .await
                .expect("b.txt");
            create_branch(&instance, "remote").await;
            let remote_edit =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "edited")], "Remote").await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Remote").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_renumbering(
                &instance,
                &[
                    Edit::Delete("Dir/a.txt"),
                    Edit::Move("Dir/b.txt", "Dir/A.txt"),
                ],
                vec![Renumbering {
                    path: "Dir/A.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/A.txt", "merged")], "Merge").await;
            let moved = node_id_at(&instance, merged, "Dir/A.txt")
                .await
                .expect("A.txt");
            assert_ne!(moved, edited, "the move took another node ID");
            assert_eq!(
                node_at(&instance, merged, "Dir/A.txt")
                    .await
                    .address
                    .context,
                node_at(&instance, first, "Dir/b.txt").await.address.context,
                "the merged tree holds the moved file at A.txt"
            );

            let state = weave_as_divergent_merge_changing(
                &instance.repository,
                merged,
                (remote, local),
                &[moved],
            )
            .await;
            assert_eq!(
                node_history(&instance, &state, moved, 0).await,
                (remote_edit, edited)
            );
            let revision = state
                .serialize(instance.repository.clone(), &instance.write_token)
                .await
                .expect("Failed to write the merge");
            assert_eq!(
                file_history(
                    &instance.repository,
                    &instance.path.join("Dir/A.txt"),
                    revision
                )
                .await,
                vec![
                    (
                        revision,
                        LoreFileAction::Move,
                        "Dir/A.txt".to_string(),
                        "Dir/b.txt".to_string()
                    ),
                    (
                        remote_edit,
                        LoreFileAction::Keep,
                        "Dir/b.txt".to_string(),
                        String::new()
                    ),
                    (
                        first,
                        LoreFileAction::Add,
                        "Dir/b.txt".to_string(),
                        String::new()
                    ),
                ]
            );
        },
    )
    .await;
}

/// The weave of a merge reconciling divergent history gives a file the merged tree renamed, onto
/// the path of a file it deleted, and gave another node ID, the first parent's edit of it: where
/// the merge didn't change the file, the first parent's latest revision edited it and the file at
/// that path, and its delta records the edit on the file, and the edit of the deleted file, which
/// finds the renamed file at that path alone, records nothing over it; where the merge changed it,
/// a revision before the first parent's latest edited the two, and the file takes the first
/// parent's history of it, found by its file ID among the files the change from the first parent
/// deleted, the path it left.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_records_an_edit_on_a_file_renamed_onto_a_deleted_files_path() {
    for merging in [false, true] {
        run(
            "the_weave_records_an_edit_on_a_file_renamed_onto_a_deleted_files_path",
            &TREE,
            move |instance| async move {
                let first = current(&instance).await;
                let edited = node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                create_branch(&instance, "remote").await;
                let remote_edit = commit_edits(
                    &instance,
                    &[
                        Edit::Write("Dir/a.txt", "edited"),
                        Edit::Write("Dir/b.txt", "edited"),
                    ],
                    "Remote",
                )
                .await;
                let remote = if merging {
                    commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Later").await
                } else {
                    remote_edit
                };
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local = commit_renumbering(
                    &instance,
                    &[
                        Edit::Delete("Dir/b.txt"),
                        Edit::Move("Dir/a.txt", "Dir/b.txt"),
                    ],
                    vec![Renumbering {
                        path: "Dir/b.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    }],
                )
                .await;
                let merge: &[Edit] = if merging {
                    &[Edit::Write("Dir/b.txt", "merged")]
                } else {
                    &[Edit::Write("Top.txt", "merged")]
                };
                let merged = commit_edits(&instance, merge, "Merge").await;
                let renamed = node_id_at(&instance, merged, "Dir/b.txt")
                    .await
                    .expect("b.txt");
                assert_ne!(renamed, edited, "the rename took another node ID");
                let changed: &[lore_revision::node::NodeID] =
                    if merging { &[renamed] } else { &[] };

                let state = weave_as_divergent_merge_changing(
                    &instance.repository,
                    merged,
                    (remote, local),
                    changed,
                )
                .await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 0).await,
                    (remote_edit, edited),
                    "merging {merging}"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge reconciling divergent history records the first parent's change below a
/// directory the merged tree renumbered on the directory's new node ID, which its path finds.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_records_a_change_below_a_renumbered_directory_on_it_by_path() {
    run(
        "the_weave_records_a_change_below_a_renumbered_directory_on_it_by_path",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let directory = node_id_at(&instance, first, "Dir/Sub").await.expect("Sub");
            create_branch(&instance, "remote").await;
            let remote = commit_edits(
                &instance,
                &[Edit::Write("Dir/Sub/c.txt", "edited")],
                "Remote",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_renumbering(
                &instance,
                &[Edit::Write("Top.txt", "local")],
                vec![Renumbering {
                    path: "Dir/Sub".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "merged")], "Merge").await;

            let state = weave_as_divergent_merge(&instance.repository, merged, remote, local).await;
            let renumbered = node_id_at(&instance, merged, "Dir/Sub").await.expect("Sub");
            assert_ne!(renumbered, directory);
            assert_eq!(
                node_history(&instance, &state, renumbered, 0).await,
                (remote, directory)
            );
        },
    )
    .await;
}

/// The weave of a merge reconciling divergent history records the first parent's add of a file
/// on the file the merged tree holds at that path with the same content and another file ID,
/// which its path finds.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_records_an_add_on_a_file_whose_file_id_changed_alone_by_path() {
    run(
        "the_weave_records_an_add_on_a_file_whose_file_id_changed_alone_by_path",
        &TREE,
        |instance| async move {
            create_branch(&instance, "remote").await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Dir/new.txt", "same")], "Remote").await;
            let added = node_id_at(&instance, remote, "Dir/new.txt")
                .await
                .expect("new.txt");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local =
                commit_edits(&instance, &[Edit::Write("Dir/new.txt", "same")], "Local").await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Top.txt", "merged")], "Merge").await;

            let state = weave_as_divergent_merge(&instance.repository, merged, remote, local).await;
            let held = node_id_at(&instance, merged, "Dir/new.txt")
                .await
                .expect("new.txt");
            assert_eq!(
                node_history(&instance, &state, held, 0).await,
                (remote, added)
            );
        },
    )
    .await;
}

/// A merge of a branch whose latest revision edited a file into one that moved it, whether the move
/// kept the file's node ID or gave it another, records the merged branch's edit on the moved file:
/// the merged branch's revision, and the file's node there.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_records_the_merged_branchs_latest_edit_on_a_file_the_current_branch_moved() {
    for renumbered in [false, true] {
        run(
            "a_merge_records_the_merged_branchs_latest_edit_on_a_file_the_current_branch_moved",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let theirs =
                    commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature")
                        .await;
                let node_theirs = node_id_at(&instance, theirs, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let moving = [Edit::Move("Dir/a.txt", "Dir/z.txt")];
                if renumbered {
                    commit_renumbering(
                        &instance,
                        &moving,
                        vec![Renumbering {
                            path: "Dir/z.txt".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await;
                } else {
                    commit_edits(&instance, &moving, "Main").await;
                }
                assert!(
                    merge_branch(&instance, "feature").await,
                    "renumbered {renumbered}: the merge commits"
                );
                let merged = current(&instance).await;
                assert_eq!(
                    parent_history(&instance, merged, "Dir/z.txt", 1).await,
                    (theirs, node_theirs),
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// A merge of a branch that edited a file in a revision before its latest into one that moved the
/// file, keeping its node ID, gives the moved file the merged branch's history of it: the revision
/// that edited it, and the file's node there.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_gives_a_file_the_current_branch_moved_the_merged_branchs_history_of_it() {
    run(
        "a_merge_gives_a_file_the_current_branch_moved_the_merged_branchs_history_of_it",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let edit =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Edit").await;
            let node_edit = node_id_at(&instance, edit, "Dir/a.txt")
                .await
                .expect("a.txt");
            commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Later").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Move("Dir/a.txt", "Dir/z.txt")], "Main").await;
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge commits"
            );
            let merged = current(&instance).await;
            assert_eq!(
                parent_history(&instance, merged, "Dir/z.txt", 1).await,
                (edit, node_edit)
            );
        },
    )
    .await;
}

/// The weave of a merge's second parent records the merged branch's edit of a file on the file
/// where the current branch moved it, keeping its node ID or giving it another, and not on another
/// file the current branch put at the path the file left.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_records_an_edit_on_the_moved_file_and_not_at_its_old_path() {
    for renumbered in [false, true] {
        run(
            "the_second_parent_weave_records_an_edit_on_the_moved_file_and_not_at_its_old_path",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let feature =
                    commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature")
                        .await;
                let edited = node_id_at(&instance, feature, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let moving = [
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/a.txt", "another file"),
                ];
                let moved = if renumbered {
                    commit_renumbering(
                        &instance,
                        &moving,
                        vec![Renumbering {
                            path: "Dir/z.txt".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await
                } else {
                    commit_edits(&instance, &moving, "Move").await
                };
                let merged =
                    commit_edits(&instance, &[Edit::Write("Dir/z.txt", "feature")], "Merge").await;
                let (renamed, other) = (
                    node_id_at(&instance, merged, "Dir/z.txt")
                        .await
                        .expect("z.txt"),
                    node_id_at(&instance, merged, "Dir/a.txt")
                        .await
                        .expect("a.txt"),
                );
                let other_history = node_history(
                    &instance,
                    &*revision_state(&instance, merged).await,
                    other,
                    1,
                )
                .await;

                let state =
                    weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 1).await,
                    (feature, edited),
                    "renumbered {renumbered}"
                );
                assert_eq!(
                    node_history(&instance, &state, other, 1).await,
                    other_history,
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge's second parent, where the merged branch's latest revision edited a file
/// and the file at the path the current branch moved it onto, deleting that file, records the edit
/// of the moved file on it, which its node ID finds, and not the edit of the deleted file, which
/// finds the moved file at that path alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_keeps_a_file_match_over_a_path_match() {
    run(
        "the_second_parent_weave_keeps_a_file_match_over_a_path_match",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let feature = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "feature"),
                    Edit::Write("Dir/b.txt", "feature"),
                ],
                "Feature",
            )
            .await;
            let edited = node_id_at(&instance, feature, "Dir/a.txt")
                .await
                .expect("a.txt");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let moved = commit_edits(
                &instance,
                &[
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ],
                "Move",
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "merged")], "Merge").await;
            let renamed = node_id_at(&instance, merged, "Dir/b.txt")
                .await
                .expect("b.txt");

            let state = weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
            assert_eq!(
                node_history(&instance, &state, renamed, 1).await,
                (feature, edited)
            );
        },
    )
    .await;
}

/// The weave of a merge's second parent, where the merged branch's latest revision edited two files
/// and the current branch deleted one and moved the other onto its path, giving it another node ID,
/// records the edit of the moved file on it, which a diff of the merge against the second parent
/// finds by its file ID, over the edit of the deleted file, which finds the moved file at its path
/// alone: with the files either way round, the change found at the path comes before the change
/// found by file ID in the second parent's delta in one of the two. The diff runs to its end, as
/// the merge lacks the deleted file.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_records_a_file_match_over_an_earlier_path_match() {
    for (deleted, moving) in [("Dir/a.txt", "Dir/b.txt"), ("Dir/b.txt", "Dir/a.txt")] {
        run(
            "the_second_parent_weave_records_a_file_match_over_an_earlier_path_match",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let feature = commit_edits(
                    &instance,
                    &[
                        Edit::Write("Dir/a.txt", "feature"),
                        Edit::Write("Dir/b.txt", "feature"),
                    ],
                    "Feature",
                )
                .await;
                let edited = node_id_at(&instance, feature, moving)
                    .await
                    .expect("the moved file");
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let moved = commit_renumbering(
                    &instance,
                    &[Edit::Delete(deleted), Edit::Move(moving, deleted)],
                    vec![Renumbering {
                        path: deleted.into(),
                        to: RenumberTarget::FreshBlock,
                    }],
                )
                .await;
                let merged =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "merged")], "Merge").await;
                let renamed = node_id_at(&instance, merged, deleted)
                    .await
                    .expect("the moved file");
                assert_ne!(renamed, edited, "the move gave the file another node ID");
                weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
                count_second_parent_diffs_in(instance.repository.id);
                let before = second_parent_diffs(instance.repository.id);
                assert_eq!(
                    before, 0,
                    "a weave before the repository was named is not counted"
                );
                let stopped = second_parent_diffs_stopped(instance.repository.id);

                let state =
                    weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 1).await,
                    (feature, edited),
                    "{moving} moved onto {deleted}"
                );
                assert_eq!(second_parent_diffs(instance.repository.id), before + 1);
                assert_eq!(
                    second_parent_diffs_stopped(instance.repository.id),
                    stopped,
                    "the diff runs to its end, as the merge lacks the deleted file"
                );
            },
        )
        .await;
    }
}

/// A merge of a branch that edited a file in a revision before its latest into one that moved the
/// file, where either branch gave the file another node ID, gives the moved file the merged
/// branch's history of it: neither the node ID nor the path finds the file in the merged branch,
/// and its file ID does.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_gives_a_moved_and_renumbered_file_the_merged_branchs_history_of_it() {
    for renumbered_on_current in [true, false] {
        run(
            "a_merge_gives_a_moved_and_renumbered_file_the_merged_branchs_history_of_it",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let editing = [Edit::Write("Dir/a.txt", "feature")];
                let edit = if renumbered_on_current {
                    commit_edits(&instance, &editing, "Edit").await
                } else {
                    commit_renumbering(
                        &instance,
                        &editing,
                        vec![Renumbering {
                            path: "Dir/a.txt".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await
                };
                let node_edit = node_id_at(&instance, edit, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Later").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let moving = [Edit::Move("Dir/a.txt", "Dir/z.txt")];
                if renumbered_on_current {
                    commit_renumbering(
                        &instance,
                        &moving,
                        vec![Renumbering {
                            path: "Dir/z.txt".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await;
                } else {
                    commit_edits(&instance, &moving, "Main").await;
                }
                let context = format!("renumbered on the current branch {renumbered_on_current}");
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{context}: the merge commits"
                );
                let merged = current(&instance).await;
                assert_eq!(
                    parent_history(&instance, merged, "Dir/z.txt", 1).await,
                    (edit, node_edit),
                    "{context}"
                );
            },
        )
        .await;
    }
}

/// A merge of a branch that edited a file in a revision before its latest into one that deleted
/// another file and moved the file onto its path, giving it another node ID, gives the moved file
/// the merged branch's history of it, and not that of the other file, which the merged branch
/// holds at that path: a diff of the merge against the merged branch finds the file by its file
/// ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_gives_a_file_moved_onto_a_deleted_files_path_the_merged_branchs_history_of_it() {
    run(
        "a_merge_gives_a_file_moved_onto_a_deleted_files_path_the_merged_branchs_history_of_it",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let edit =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Edit").await;
            let node_edit = node_id_at(&instance, edit, "Dir/a.txt")
                .await
                .expect("a.txt");
            commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Later").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let moved = commit_renumbering(
                &instance,
                &[
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ],
                vec![Renumbering {
                    path: "Dir/b.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            assert_ne!(
                node_id_at(&instance, moved, "Dir/b.txt")
                    .await
                    .expect("b.txt"),
                node_edit,
                "the move took another node ID"
            );
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge commits"
            );
            let merged = current(&instance).await;
            assert_eq!(
                parent_history(&instance, merged, "Dir/b.txt", 1).await,
                (edit, node_edit)
            );
        },
    )
    .await;
}

/// The weave of a merge reconciling divergent history gives a file the merged tree gave another
/// node ID the first parent's edit of it, in place, where the node at the file's path holds the
/// file's ID, and renamed, with nothing at the path it left, where the file ID finds it among the
/// files the change from the first parent moved. Each of the weave's loops over the first parent
/// finds it: where the merge changed the file and a revision before the first parent's latest
/// edited it, the file takes the first parent's history of it; where the first parent's latest
/// revision edited it, the first parent's delta records the edit on the file, whether or not the
/// merge changed the file.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_gives_a_renumbered_file_the_first_parents_edit_in_place_or_moved() {
    for path in ["Dir/a.txt", "Dir/z.txt"] {
        for (merging, edited_in_latest) in [(true, false), (false, true), (true, true)] {
            run(
                "the_weave_gives_a_renumbered_file_the_first_parents_edit_in_place_or_moved",
                &TREE,
                move |instance| async move {
                    let case = format!(
                        "at {path}, merging {merging}, edited in the latest {edited_in_latest}"
                    );
                    let first = current(&instance).await;
                    let edited = node_id_at(&instance, first, "Dir/a.txt")
                        .await
                        .expect("a.txt");
                    create_branch(&instance, "remote").await;
                    let remote_edit =
                        commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Remote")
                            .await;
                    let remote = if edited_in_latest {
                        remote_edit
                    } else {
                        commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Later").await
                    };
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let local_edit = if path == "Dir/a.txt" {
                        Edit::Write("Top.txt", "local")
                    } else {
                        Edit::Move("Dir/a.txt", path)
                    };
                    let local = commit_renumbering(
                        &instance,
                        &[local_edit],
                        vec![Renumbering {
                            path: path.into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await;
                    let merge = if merging {
                        Edit::Write(path, "merged")
                    } else {
                        Edit::Write("Top.txt", "merged")
                    };
                    let merged = commit_edits(&instance, &[merge], "Merge").await;
                    let renumbered = node_id_at(&instance, merged, path).await.expect(path);
                    assert_ne!(
                        renumbered, edited,
                        "{case}: the local branch gave the file another node ID"
                    );
                    let changed: &[lore_revision::node::NodeID] =
                        if merging { &[renumbered] } else { &[] };

                    let state = weave_as_divergent_merge_changing(
                        &instance.repository,
                        merged,
                        (remote, local),
                        changed,
                    )
                    .await;
                    assert_eq!(
                        node_history(&instance, &state, renumbered, 0).await,
                        (remote_edit, edited),
                        "{case}"
                    );
                },
            )
            .await;
        }
    }
}

/// Where the local branch adds a file of its own at the path the remote branch adds one at, in
/// [`the_weave_of_a_merge_built_on_its_second_parent_runs_no_diff_for_an_add`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalAdd {
    /// Nowhere.
    None,
    /// In a revision before its latest.
    Earlier,
    /// In its latest revision, whose delta names the file.
    Latest,
}

/// The weave of a merge reconciling divergent history, whose tree is built on its second parent
/// and so shares that parent's node IDs, runs no diff for a file that neither its node ID nor its
/// path finds in the other tree: a file the merge took from the first parent, where the second
/// parent holds nothing at the path, and where it holds another file there, which each branch added
/// at that path and whose history the file takes, and the file the second parent's latest revision
/// added at that path, which the merge doesn't hold and whose add the file at the path takes.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_of_a_merge_built_on_its_second_parent_runs_no_diff_for_an_add() {
    for local_adds in [LocalAdd::None, LocalAdd::Earlier, LocalAdd::Latest] {
        run(
            "the_weave_of_a_merge_built_on_its_second_parent_runs_no_diff_for_an_add",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "remote").await;
                let remote =
                    commit_edits(&instance, &[Edit::Write("Dir/new.txt", "new")], "Remote").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local_add = if local_adds == LocalAdd::None {
                    None
                } else {
                    let add =
                        commit_edits(&instance, &[Edit::Write("Dir/new.txt", "local")], "Add")
                            .await;
                    Some((
                        add,
                        node_id_at(&instance, add, "Dir/new.txt")
                            .await
                            .expect("new.txt"),
                    ))
                };
                let local = match local_add {
                    Some((add, _)) if local_adds == LocalAdd::Latest => add,
                    _ => commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local").await,
                };
                if local_add.is_some() {
                    commit_edits(&instance, &[Edit::Delete("Dir/new.txt")], "Delete").await;
                }
                let merged =
                    commit_edits(&instance, &[Edit::Write("Dir/new.txt", "new")], "Merge").await;
                let added = node_id_at(&instance, merged, "Dir/new.txt")
                    .await
                    .expect("new.txt");
                count_second_parent_diffs_in(instance.repository.id);
                let before = second_parent_diffs(instance.repository.id);

                let state = weave_as_divergent_merge_changing(
                    &instance.repository,
                    merged,
                    (remote, local),
                    &[added],
                )
                .await;
                assert_eq!(
                    second_parent_diffs(instance.repository.id),
                    before,
                    "the local branch adds {local_adds:?}"
                );
                if let Some(local_add) = local_add {
                    assert_ne!(
                        node_at(&instance, merged, "Dir/new.txt")
                            .await
                            .address
                            .context,
                        node_at(&instance, local_add.0, "Dir/new.txt")
                            .await
                            .address
                            .context,
                        "the merge holds another file than the local branch"
                    );
                    assert_eq!(
                        node_history(&instance, &state, added, 1).await,
                        local_add,
                        "the local branch adds {local_adds:?}"
                    );
                }
            },
        )
        .await;
    }
}

/// The weave of a merge's second parent, where the merged branch edited a file in a revision
/// before its latest and the file at the path the current branch moved it onto, deleting that
/// file, in its latest, keeps the history of the moved file it gives the moved file: found by its
/// node ID, or, where the move gave the file another node ID, by a diff of the merge against the
/// second parent, as the path holds the deleted file there. The edit of the deleted file, which
/// finds the moved file at that path alone, records nothing over it.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_keeps_a_merged_files_history_over_a_later_path_match() {
    for renumbered in [false, true] {
        run(
            "the_second_parent_weave_keeps_a_merged_files_history_over_a_later_path_match",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let feature_edit =
                    commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature")
                        .await;
                let edited = node_id_at(&instance, feature_edit, "Dir/a.txt")
                    .await
                    .expect("a.txt");
                let feature =
                    commit_edits(&instance, &[Edit::Write("Dir/b.txt", "feature")], "Later").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let moving = [
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ];
                let moved = if renumbered {
                    commit_renumbering(
                        &instance,
                        &moving,
                        vec![Renumbering {
                            path: "Dir/b.txt".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await
                } else {
                    commit_edits(&instance, &moving, "Move").await
                };
                let merged =
                    commit_edits(&instance, &[Edit::Write("Dir/b.txt", "merged")], "Merge").await;
                let renamed = node_id_at(&instance, merged, "Dir/b.txt")
                    .await
                    .expect("b.txt");
                assert_eq!(
                    renamed != edited,
                    renumbered,
                    "renumbered {renumbered}: the move's node ID"
                );

                let state =
                    weave_as_merge(&instance.repository, merged, (moved, feature), &[renamed])
                        .await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 1).await,
                    (feature_edit, edited),
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge reconciling divergent history, where the first parent edited a file in a
/// revision before its latest and the file at the path the merged tree moved it onto, deleting
/// that file, in its latest, keeps the first parent's history it gives the moved file the merge
/// changed, found by its node ID: the edit of the deleted file, which finds the moved file at that
/// path alone, records nothing over it.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_keeps_a_merged_files_first_parent_history_over_a_later_path_match() {
    run(
        "the_weave_keeps_a_merged_files_first_parent_history_over_a_later_path_match",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let edited = node_id_at(&instance, first, "Dir/a.txt")
                .await
                .expect("a.txt");
            create_branch(&instance, "remote").await;
            let remote_edit =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Remote").await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "edited")], "Later").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_edits(
                &instance,
                &[
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ],
                "Move",
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "merged")], "Merge").await;
            let renamed = node_id_at(&instance, merged, "Dir/b.txt")
                .await
                .expect("b.txt");
            assert_eq!(renamed, edited, "the move kept the node ID");

            let state = weave_as_divergent_merge_changing(
                &instance.repository,
                merged,
                (remote, local),
                &[renamed],
            )
            .await;
            assert_eq!(
                node_history(&instance, &state, renamed, 0).await,
                (remote_edit, edited)
            );
        },
    )
    .await;
}

/// A merge of a branch whose latest revision added a file, into one that added another file since,
/// gives the added file another node ID than the merged branch. The weave of the merge's second
/// parent finds the file at its path, where it holds the file's ID, and records the add on it
/// without diffing the merge against the second parent.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_finds_a_renumbered_add_at_its_path_running_no_diff() {
    run(
        "the_second_parent_weave_finds_a_renumbered_add_at_its_path_running_no_diff",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let feature = commit_edits(
                &instance,
                &[Edit::Write("Dir/new.txt", "feature")],
                "Feature",
            )
            .await;
            let added = node_id_at(&instance, feature, "Dir/new.txt")
                .await
                .expect("new.txt");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Dir/other.txt", "main")], "Main").await;
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge commits"
            );
            let merged = current(&instance).await;
            assert_ne!(
                node_id_at(&instance, merged, "Dir/new.txt")
                    .await
                    .expect("new.txt"),
                added,
                "the merge gave the file another node ID"
            );
            assert_eq!(
                parent_history(&instance, merged, "Dir/new.txt", 1).await,
                (feature, added)
            );
            assert_eq!(second_parent_diffs(instance.repository.id), before);
        },
    )
    .await;
}

/// A revision to weave as a merge, its parents and the node ID of `Dir/local.txt`, a file the
/// revision added that the second parent lacks at its node ID, its path and its file ID: the first
/// parent is the repository's first revision, and the second edits `Top.txt` on a branch of it.
async fn a_merge_of_a_file_the_second_parent_lacks(
    instance: &Instance,
) -> (Hash, (Hash, Hash), lore_revision::node::NodeID) {
    let first = current(instance).await;
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, &[Edit::Write("Top.txt", "feature")], "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let merged = commit_edits(instance, &[Edit::Write("Dir/local.txt", "local")], "Merge").await;
    let local = node_id_at(instance, merged, "Dir/local.txt")
        .await
        .expect("local.txt");
    (merged, (first, feature), local)
}

/// The weave of a merge's second parent, where the merge changed a file the second parent holds
/// at none of its node ID, its path and its file ID, diffs the merge against the second parent to
/// its end, leaves the file's second-parent history as it was, and succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_leaves_a_merged_file_the_second_parent_lacks_unset() {
    run(
        "the_second_parent_weave_leaves_a_merged_file_the_second_parent_lacks_unset",
        &TREE,
        |instance| async move {
            let (merged, (first, feature), local) =
                a_merge_of_a_file_the_second_parent_lacks(&instance).await;
            let unset = node_history(
                &instance,
                &*revision_state(&instance, merged).await,
                local,
                1,
            )
            .await;
            assert!(
                unset.0.is_zero(),
                "the revision records no second-parent history"
            );
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);
            let stopped = second_parent_diffs_stopped(instance.repository.id);

            let state =
                weave_as_merge(&instance.repository, merged, (first, feature), &[local]).await;
            assert_eq!(second_parent_diffs(instance.repository.id), before + 1);
            assert_eq!(
                second_parent_diffs_stopped(instance.repository.id),
                stopped,
                "the diff runs to its end, as the second parent lacks the file"
            );
            assert_eq!(node_history(&instance, &state, local, 1).await, unset);
        },
    )
    .await;
}

/// The diffs of a merge against its second parent count from when a test names the repository, so
/// a repository no test names keeps no count.
#[tokio::test(flavor = "multi_thread")]
async fn second_parent_diffs_count_from_when_the_repository_is_named() {
    run(
        "second_parent_diffs_count_from_when_the_repository_is_named",
        &TREE,
        |instance| async move {
            let (merged, (first, feature), local) =
                a_merge_of_a_file_the_second_parent_lacks(&instance).await;
            count_second_parent_diffs_in(RepositoryId::from(uuid::Uuid::now_v7()));

            weave_as_merge(&instance.repository, merged, (first, feature), &[local]).await;
            count_second_parent_diffs_in(instance.repository.id);
            assert_eq!(second_parent_diffs(instance.repository.id), 0);

            weave_as_merge(&instance.repository, merged, (first, feature), &[local]).await;
            assert_eq!(second_parent_diffs(instance.repository.id), 1);
        },
    )
    .await;
}

/// The weave of a merge's second parent, where each branch added a file at one path and the merge
/// holds the current branch's, gives that file the merged branch's add of the other file, found at
/// the path once one diff of the merge against the second parent finds the file of the one
/// revision nowhere in the other: from the merge's changes where the merge changed the file, and
/// from the second parent's delta where its latest revision is the add.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_pairs_an_add_against_an_add_by_path() {
    for through_delta in [false, true] {
        run(
            "the_second_parent_weave_pairs_an_add_against_an_add_by_path",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let add = commit_edits(
                    &instance,
                    &[Edit::Write("Dir/new.txt", "feature")],
                    "Feature",
                )
                .await;
                let added = node_id_at(&instance, add, "Dir/new.txt")
                    .await
                    .expect("new.txt");
                let feature = if through_delta {
                    add
                } else {
                    commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Later").await
                };
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let main =
                    commit_edits(&instance, &[Edit::Write("Dir/new.txt", "main")], "Main").await;
                let merged =
                    commit_edits(&instance, &[Edit::Write("Dir/new.txt", "merged")], "Merge").await;
                let kept = node_id_at(&instance, merged, "Dir/new.txt")
                    .await
                    .expect("new.txt");
                assert_ne!(
                    node_at(&instance, merged, "Dir/new.txt")
                        .await
                        .address
                        .context,
                    node_at(&instance, add, "Dir/new.txt").await.address.context,
                    "each branch added a file of its own"
                );
                let merging: &[lore_revision::node::NodeID] =
                    if through_delta { &[] } else { &[kept] };
                count_second_parent_diffs_in(instance.repository.id);
                let before = second_parent_diffs(instance.repository.id);

                let state =
                    weave_as_merge(&instance.repository, merged, (main, feature), merging).await;
                assert_eq!(
                    node_history(&instance, &state, kept, 1).await,
                    (add, added),
                    "through the delta {through_delta}"
                );
                assert_eq!(
                    second_parent_diffs(instance.repository.id) - before,
                    1,
                    "through the delta {through_delta}: the path holds another file, so the file \
                     is looked for in the other revision first"
                );
            },
        )
        .await;
    }
}

/// The merged branch's latest revision edited a file that the current branch moved, giving it
/// another node ID or keeping its own, and put another file at the path it left, and the merge
/// didn't change the file. The weave of the merge's second parent records the edit on the moved
/// file, which a diff of the merge against the second parent finds by its file ID where the node
/// ID doesn't, and leaves the other file's second-parent history as it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_records_an_edit_on_a_moved_file_the_merge_left_unchanged() {
    for renumberings in [Vec::new(), giving_the_moved_files_id_to_another()] {
        let renumbered = !renumberings.is_empty();
        run(
            "the_second_parent_weave_records_an_edit_on_a_moved_file_the_merge_left_unchanged",
            &TREE,
            move |instance| async move {
                let (feature, edited, moved) =
                    moving_a_file_the_merged_branch_edits(&instance, renumberings).await;
                assert_eq!(
                    node_id_at(&instance, moved, "Dir/a.txt")
                        .await
                        .expect("a.txt")
                        == edited,
                    renumbered,
                    "renumbered {renumbered}: the other file holds the moved file's old ID"
                );
                let merged =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "merged")], "Merge").await;
                let (renamed, other) = (
                    node_id_at(&instance, merged, "Dir/z.txt")
                        .await
                        .expect("z.txt"),
                    node_id_at(&instance, merged, "Dir/a.txt")
                        .await
                        .expect("a.txt"),
                );
                let other_history = node_history(
                    &instance,
                    &*revision_state(&instance, merged).await,
                    other,
                    1,
                )
                .await;
                count_second_parent_diffs_in(instance.repository.id);
                let before = second_parent_diffs(instance.repository.id);

                let state =
                    weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
                assert_eq!(
                    node_history(&instance, &state, renamed, 1).await,
                    (feature, edited),
                    "renumbered {renumbered}"
                );
                assert_eq!(
                    node_history(&instance, &state, other, 1).await,
                    other_history,
                    "renumbered {renumbered}"
                );
                assert_eq!(
                    second_parent_diffs(instance.repository.id) - before,
                    usize::from(renumbered),
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// The merged branch's latest revision edited a file that the current branch moved, giving it
/// another node ID and leaving nothing at the path it left, and the merge didn't change the file.
/// The weave of the merge's second parent records the edit on the moved file, which one diff of the
/// merge against the second parent finds by its file ID, stopping there.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_records_an_edit_on_a_moved_file_whose_old_path_holds_nothing() {
    run(
        "the_second_parent_weave_records_an_edit_on_a_moved_file_whose_old_path_holds_nothing",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let feature =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature").await;
            let edited = node_id_at(&instance, feature, "Dir/a.txt")
                .await
                .expect("a.txt");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let moved = commit_renumbering(
                &instance,
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                vec![Renumbering {
                    path: "Dir/z.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Top.txt", "merged")], "Merge").await;
            let renamed = node_id_at(&instance, merged, "Dir/z.txt")
                .await
                .expect("z.txt");
            assert_ne!(renamed, edited, "the move gave the file another node ID");
            assert!(
                node_id_at(&instance, merged, "Dir/a.txt")
                    .await
                    .is_err_and(|err| err.is_node_not_found()),
                "the merge holds nothing at the path the file left"
            );
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);
            let stopped = second_parent_diffs_stopped(instance.repository.id);

            let state = weave_as_merge(&instance.repository, merged, (moved, feature), &[]).await;
            assert_eq!(
                node_history(&instance, &state, renamed, 1).await,
                (feature, edited)
            );
            assert_eq!(second_parent_diffs(instance.repository.id), before + 1);
            assert_eq!(
                second_parent_diffs_stopped(instance.repository.id),
                stopped + 1,
                "the diff stops once it found the file"
            );
        },
    )
    .await;
}

/// The weave of a merge's second parent runs no diff of the merge against the second parent for a
/// directory the merge changed and the second parent holds nothing at the path of, which has no
/// file ID to look for, and leaves the directory's second-parent history as it was.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_runs_no_diff_for_a_merged_directory_the_second_parent_lacks() {
    run(
        "the_second_parent_weave_runs_no_diff_for_a_merged_directory_the_second_parent_lacks",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            create_branch(&instance, "feature").await;
            let feature =
                commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let merged = commit_edits(
                &instance,
                &[Edit::Write("Dir/New/local.txt", "local")],
                "Merge",
            )
            .await;
            let directory = node_id_at(&instance, merged, "Dir/New")
                .await
                .expect("Dir/New");
            assert!(
                !node_at(&instance, merged, "Dir/New").await.is_file(),
                "the node is a directory"
            );
            let unset = node_history(
                &instance,
                &*revision_state(&instance, merged).await,
                directory,
                1,
            )
            .await;
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);

            let state =
                weave_as_merge(&instance.repository, merged, (first, feature), &[directory]).await;
            assert_eq!(second_parent_diffs(instance.repository.id), before);
            assert_eq!(node_history(&instance, &state, directory, 1).await, unset);
        },
    )
    .await;
}

/// The weave of a merge's second parent gives a directory the merge changed the history the second
/// parent holds for the directory at its path, whether the current branch kept the directory's node
/// ID or gave it another: a directory has no file ID, so its path finds it, and no diff runs.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_gives_a_merged_directory_the_second_parents_history_at_its_path() {
    for renumbered in [false, true] {
        run(
            "the_second_parent_weave_gives_a_merged_directory_the_second_parents_history_at_its_path",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let feature_edit = commit_edits(
                    &instance,
                    &[Edit::Write("Dir/Sub/c.txt", "feature")],
                    "Feature",
                )
                .await;
                let feature =
                    commit_edits(&instance, &[Edit::Write("Top.txt", "feature")], "Later").await;
                let directory_feature = node_id_at(&instance, feature, "Dir/Sub")
                    .await
                    .expect("Sub");
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let main = [Edit::Write("Dir/b.txt", "main")];
                let current_latest = if renumbered {
                    commit_renumbering(
                        &instance,
                        &main,
                        vec![Renumbering {
                            path: "Dir/Sub".into(),
                            to: RenumberTarget::FreshBlock,
                        }],
                    )
                    .await
                } else {
                    commit_edits(&instance, &main, "Main").await
                };
                let merged = commit_edits(
                    &instance,
                    &[Edit::Write("Dir/Sub/c.txt", "merged")],
                    "Merge",
                )
                .await;
                let directory = node_id_at(&instance, merged, "Dir/Sub").await.expect("Sub");
                assert_eq!(
                    directory != directory_feature,
                    renumbered,
                    "renumbered {renumbered}: the directory's node ID"
                );
                count_second_parent_diffs_in(instance.repository.id);
                let before = second_parent_diffs(instance.repository.id);

                let state = weave_as_merge(
                    &instance.repository,
                    merged,
                    (current_latest, feature),
                    &[directory],
                )
                .await;
                assert_eq!(
                    node_history(&instance, &state, directory, 1).await,
                    (feature_edit, directory_feature),
                    "renumbered {renumbered}"
                );
                assert_eq!(
                    second_parent_diffs(instance.repository.id),
                    before,
                    "renumbered {renumbered}"
                );
            },
        )
        .await;
    }
}

/// The weave of a merge's second parent runs one diff of the merge against the second parent for
/// both a file the merge changed that the second parent holds at none of its node ID, its path and
/// its file ID, and an edit the merged branch's latest revision made to a file the current branch
/// moved, giving it another node ID, and put another file at the path it left.
#[tokio::test(flavor = "multi_thread")]
async fn the_second_parent_weave_runs_one_diff_for_a_merged_file_and_a_delta_change() {
    run(
        "the_second_parent_weave_runs_one_diff_for_a_merged_file_and_a_delta_change",
        &TREE,
        |instance| async move {
            let (feature, edited, moved) = moving_a_file_the_merged_branch_edits(
                &instance,
                giving_the_moved_files_id_to_another(),
            )
            .await;
            assert_eq!(
                node_id_at(&instance, moved, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                edited,
                "the other file holds the moved file's old ID"
            );
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/local.txt", "local")], "Merge").await;
            let (renamed, local) = (
                node_id_at(&instance, merged, "Dir/z.txt")
                    .await
                    .expect("z.txt"),
                node_id_at(&instance, merged, "Dir/local.txt")
                    .await
                    .expect("local.txt"),
            );
            let local_history = node_history(
                &instance,
                &*revision_state(&instance, merged).await,
                local,
                1,
            )
            .await;
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);
            let stopped = second_parent_diffs_stopped(instance.repository.id);

            let state =
                weave_as_merge(&instance.repository, merged, (moved, feature), &[local]).await;
            assert_eq!(second_parent_diffs(instance.repository.id), before + 1);
            assert_eq!(
                second_parent_diffs_stopped(instance.repository.id),
                stopped,
                "the diff runs to its end, as the second parent lacks the merged file"
            );
            assert_eq!(
                node_history(&instance, &state, renamed, 1).await,
                (feature, edited)
            );
            assert_eq!(
                node_history(&instance, &state, local, 1).await,
                local_history
            );
        },
    )
    .await;
}

/// A sync merges an edit and an add below a directory whose own directory is in a later node block, on
/// a line that renamed another directory, so that each directory is looked up by its path. The two
/// files and the directories above them, which merging changed, have the last change on the fetched
/// line that the fetched revision records of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_gives_a_directory_below_one_in_a_later_block_the_fetched_history() {
    run(
        "a_sync_gives_a_directory_below_one_in_a_later_block_the_fetched_history",
        &TREE,
        |instance| async move {
            let base = commit_renumbering(
                &instance,
                &[Edit::Write("Beside/b.txt", "base")],
                vec![Renumbering {
                    path: "Dir".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            )
            .await;
            let block_of = async |path| {
                let node = node_id_at(&instance, base, path).await;
                NodeBlock::index(node.expect("The base holds it"))
            };
            assert!(block_of("Dir/Sub").await < block_of("Dir").await);
            create_branch(&instance, "remote").await;
            let edits = [
                Edit::Write("Dir/Sub/c.txt", "remote"),
                Edit::Write("Dir/Sub/added.txt", "added"),
            ];
            commit_edits(&instance, &edits, "Remote").await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Remote").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let edits = [
                Edit::Move("Beside", "Renamed"),
                Edit::Write("Dir/b.txt", "local"),
            ];
            let local = commit_edits(&instance, &edits, "Local").await;

            let merged = commit_diverged_sync(&instance, local, remote).await;
            for path in ["Dir", "Dir/Sub", "Dir/Sub/c.txt", "Dir/Sub/added.txt"] {
                let recorded = parent_history(&instance, remote, path, 0).await;
                assert_eq!(
                    parent_history(&instance, merged, path, 0).await,
                    recorded,
                    "{path}"
                );
            }
        },
    )
    .await;
}

/// The weave of a merge reconciling divergent history checks for a cancel before it reads the
/// second parent and in each of its loops that record a change here: the node the merge changed, the
/// one block whose directories it compares, as the first parent has one, the two blocks in which the
/// merged tree and the first parent differ, the block of the directory above the file the merge
/// leaves as the first parent holds it under another node ID, that file, the one pair of blocks
/// between which the two files take their history from the first parent, and the one change of the
/// first parent's delta; then the node the merge changed, the four changes of the second parent's
/// delta and the one deferred of them, whose counterparts it finds in the second parent, where none is
/// left unfound. The blocks are all read by one loop. A cancel at each of those checks fails it with
/// `Cancelled`.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_of_a_divergent_merge_stops_at_a_cancel_before_each_change() {
    run(
        "the_weave_of_a_divergent_merge_stops_at_a_cancel_before_each_change",
        &TREE,
        |instance| async move {
            create_branch(&instance, "remote").await;
            commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Write("Dir/b.txt", "alike"),
                ],
                "Remote",
            )
            .await;
            let remote =
                commit_edits(&instance, &[Edit::Write("Top.txt", "remote")], "Remote").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let mut renumberings = giving_the_moved_files_id_to_another();
            renumberings.push(Renumbering {
                path: "Dir/b.txt".into(),
                to: RenumberTarget::FreshBlock,
            });
            let local = commit_renumbering(
                &instance,
                &[
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/a.txt", "another file"),
                    Edit::Write("Dir/b.txt", "alike"),
                ],
                renumberings,
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/z.txt", "merged")], "Merge").await;
            let renamed = node_id_at(&instance, merged, "Dir/z.txt")
                .await
                .expect("z.txt");

            assert_weave_stops_at_each_check(
                || async {
                    try_weave_as_divergent_merge(
                        &instance.repository,
                        merged,
                        (remote, local),
                        &[renamed],
                    )
                    .await
                    .map(drop)
                },
                8,
                15,
            )
            .await;
        },
    )
    .await;
}

/// The weave of a merge whose second parent holds a file the merge changed at none of its node ID,
/// its path and its file ID, and edited a file the merge holds under another node ID and path, runs
/// its diff, and checks for a cancel before each change of the first parent's own delta, before it
/// reads the second parent and in each of its loops over the second parent's side: the nodes the
/// merge changed, the second parent's delta, the files neither the node ID nor the path found, and
/// the deferred changes of that delta. A cancel at each of those checks fails it with `Cancelled`.
#[tokio::test(flavor = "multi_thread")]
async fn the_weave_of_a_merge_that_runs_its_diff_stops_at_a_cancel_before_each_change() {
    run(
        "the_weave_of_a_merge_that_runs_its_diff_stops_at_a_cancel_before_each_change",
        &TREE,
        |instance| async move {
            let (feature, _, moved) = moving_a_file_the_merged_branch_edits(
                &instance,
                giving_the_moved_files_id_to_another(),
            )
            .await;
            let merged =
                commit_edits(&instance, &[Edit::Write("Dir/local.txt", "local")], "Merge").await;
            let local = node_id_at(&instance, merged, "Dir/local.txt")
                .await
                .expect("local.txt");
            count_second_parent_diffs_in(instance.repository.id);
            let before = second_parent_diffs(instance.repository.id);

            assert_weave_stops_at_each_check(
                || async {
                    try_weave_as_merge(&instance.repository, merged, (moved, feature), &[local])
                        .await
                        .map(drop)
                },
                6,
                10,
            )
            .await;
            assert!(
                second_parent_diffs(instance.repository.id) > before,
                "the weave runs its diff"
            );
        },
    )
    .await;
}

/// Edits `Dir/a.txt` on a branch `feature`, then, on the default branch, moves it to `Dir/z.txt`
/// and writes another file at `Dir/a.txt`, committed with `renumberings` armed. Answers the edit's
/// revision, the file's node there, and the move's revision, the default branch's latest.
async fn moving_a_file_the_merged_branch_edits(
    instance: &Instance,
    renumberings: Vec<Renumbering>,
) -> (Hash, lore_revision::node::NodeID, Hash) {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature").await;
    let edited = node_id_at(instance, feature, "Dir/a.txt")
        .await
        .expect("a.txt");
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let moved = commit_renumbering(
        instance,
        &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/a.txt", "another file"),
        ],
        renumberings,
    )
    .await;
    (feature, edited, moved)
}

/// The renumberings by which [`moving_a_file_the_merged_branch_edits`] gives the moved file
/// another node ID, and its old ID to the file it writes at the path the moved file left.
fn giving_the_moved_files_id_to_another() -> Vec<Renumbering> {
    vec![
        Renumbering {
            path: "Dir/z.txt".into(),
            to: RenumberTarget::FreshBlock,
        },
        Renumbering {
            path: "Dir/a.txt".into(),
            to: RenumberTarget::BlockLeftBy(0),
        },
    ]
}
