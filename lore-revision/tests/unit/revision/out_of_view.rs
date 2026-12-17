// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Cherry-pick, revert and the content divergence check under a view that excludes the paths they
//! change: cherry-pick and revert take the changes at paths the view excludes and take the incoming
//! side of a conflict there, and the view decides only what the working tree gets. The divergence
//! check counts the changes the view excludes.

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::merge::MergeError;
use lore_revision::link;
use lore_revision::revision::revert;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::cherry_pick;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::exclude;
use super::instance::node_at;
use super::instance::node_id_at;
use super::instance::remove;
use super::instance::run;
use super::instance::set_view;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::try_cherry_pick;
use super::instance::working_tree;
use super::instance::write;

/// The files a fixture starts from unless its test passes its own list: `a` is the directory the
/// view excludes.
const TREE: [&str; 2] = ["Top.txt", "a/x.txt"];

/// The directory the view excludes.
const OUT_OF_VIEW: &str = "a";

/// The files a fixture that moves files across the view starts from: `in.txt` in view, and
/// `a/out.txt` and `a/p.txt` out of it.
const MOVES_TREE: [&str; 4] = ["Top.txt", "in.txt", "a/out.txt", "a/p.txt"];

/// Asserts that `revision` holds `path` with the content `expected` holds there.
async fn assert_holds_as(instance: &Instance, revision: Hash, expected: Hash, path: &str) {
    assert!(
        node_id_at(instance, revision, path).await.is_ok(),
        "{path} is missing from the revision"
    );
    assert_eq!(
        node_at(instance, revision, path).await.address.hash,
        node_at(instance, expected, path).await.address.hash,
        "{path} holds other content than expected"
    );
}

/// Asserts that `revision` holds nothing at `path`.
async fn assert_holds_nothing_at(instance: &Instance, revision: Hash, path: &str) {
    assert!(
        node_id_at(instance, revision, path).await.is_err(),
        "the revision holds {path}"
    );
}

/// Reverts `reverted` and commits the revert, answering the revision committed.
async fn revert(instance: &Instance, reverted: Hash) -> Hash {
    try_revert(instance, reverted)
        .await
        .expect("Failed to revert")
}

/// Reverts `reverted` and commits the revert, answering what the revert answers.
async fn try_revert(instance: &Instance, reverted: Hash) -> Result<Hash, MergeError> {
    revert::revert_boxed(
        instance.repository.clone(),
        &instance.write_token,
        reverted,
        revert::RevertOptions {
            message: "Revert".to_string(),
            no_commit: false,
        },
    )
    .await
}

/// Asserts that `refused` refuses the command for local work, that the working tree still holds
/// `local` at `path`, and that the branch still stands at `before`.
async fn assert_refused_keeping(
    instance: &Instance,
    refused: Result<Hash, MergeError>,
    before: Hash,
    path: &str,
    local: &str,
) {
    let refused = refused.expect_err("The command does not write over local work");
    assert!(refused.is_local_modifications(), "{refused}");
    assert_eq!(
        working_tree(&instance.path).get(path).map(Vec::as_slice),
        Some(local.as_bytes()),
        "the local file at {path} is left as it is"
    );
    assert_eq!(current(instance).await, before, "nothing is committed");
}

/// Asserts that the working tree holds nothing at the directory the view excludes.
fn assert_nothing_written_out_of_view(instance: &Instance) {
    assert!(
        !instance.path.join(OUT_OF_VIEW).exists(),
        "nothing is written past the view"
    );
}

/// A cherry-pick under a view takes the picked revision's changes at paths the view excludes.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_takes_changes_out_of_view() {
    run(
        "a_cherry_pick_takes_changes_out_of_view",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked = commit_edits(
                &instance,
                &[
                    Edit::Write("a/x.txt", "feature"),
                    Edit::Write("a/k.txt", "added"),
                ],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/x.txt").await;
            assert_holds_as(&instance, revision, picked, "a/k.txt").await;
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A revert under a view reverts the reverted revision's changes at paths the view excludes.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_takes_changes_out_of_view() {
    run(
        "a_revert_takes_changes_out_of_view",
        &["Top.txt", "a/x.txt", "a/y.txt"],
        |mut instance| async move {
            let before = commit_edits(&instance, &[Edit::Write("Top.txt", "top")], "Top").await;
            let reverted = commit_edits(
                &instance,
                &[Edit::Delete("a/x.txt"), Edit::Write("a/y.txt", "changed")],
                "Change a",
            )
            .await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = revert(&instance, reverted).await;

            assert_holds_as(&instance, revision, before, "a/x.txt").await;
            assert_holds_as(&instance, revision, before, "a/y.txt").await;
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A cherry-pick under a view takes the picked side of a conflict at a path the view excludes, as
/// a merge does, and commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_takes_the_picked_side_of_a_conflict_out_of_view() {
    run(
        "a_cherry_pick_takes_the_picked_side_of_a_conflict_out_of_view",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Write("a/x.txt", "feature")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("a/x.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/x.txt").await;
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A revert under a view takes the reverted revision's parent side of a conflict at a path the
/// view excludes, as a merge takes the incoming side, so a later edit there is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_takes_the_parent_side_of_a_conflict_out_of_view() {
    run(
        "a_revert_takes_the_parent_side_of_a_conflict_out_of_view",
        &TREE,
        |mut instance| async move {
            let before = commit_edits(&instance, &[Edit::Write("Top.txt", "top")], "Top").await;
            let reverted =
                commit_edits(&instance, &[Edit::Write("a/x.txt", "changed")], "Change a").await;
            commit_edits(
                &instance,
                &[Edit::Write("a/x.txt", "later")],
                "Change a again",
            )
            .await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = revert(&instance, reverted).await;

            assert_holds_as(&instance, revision, before, "a/x.txt").await;
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A cherry-pick under a view of a move into a path the view excludes moves the file in the
/// revision, and takes it out of the working tree without writing past the view.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_out_of_view_writes_nothing_past_the_view() {
    run(
        "a_cherry_pick_of_a_move_out_of_view_writes_nothing_past_the_view",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("in.txt", "a/in.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/in.txt").await;
            assert_holds_nothing_at(&instance, revision, "in.txt").await;
            assert!(
                !working_tree(&instance.path).contains_key("in.txt"),
                "the moved file stays in view"
            );
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A cherry-pick under a view of a directory's move into a path the view excludes moves the
/// directory in the revision, and takes it out of the working tree without writing past the view.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_directory_move_out_of_view_writes_nothing_past_the_view() {
    run(
        "a_cherry_pick_of_a_directory_move_out_of_view_writes_nothing_past_the_view",
        &["Top.txt", "d/f.txt", "a/x.txt"],
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked = commit_edits(&instance, &[Edit::Move("d", "a/d")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/d/f.txt").await;
            assert_holds_nothing_at(&instance, revision, "d").await;
            assert!(
                !instance.path.join("d").exists(),
                "the moved directory stays in view"
            );
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A cherry-pick under a view of a directory's move into a path the view excludes keeps the
/// files the tree does not track in the directory's source, as a deletion keeps them.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_directory_move_out_of_view_keeps_untracked_files() {
    run(
        "a_cherry_pick_of_a_directory_move_out_of_view_keeps_untracked_files",
        &["Top.txt", "d/f.txt", "a/x.txt"],
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked = commit_edits(&instance, &[Edit::Move("d", "a/d")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "d/untracked.txt", "local");

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/d/f.txt").await;
            let tree = working_tree(&instance.path);
            assert!(
                !tree.contains_key("d/f.txt"),
                "the moved file stays in view"
            );
            assert_eq!(
                tree.get("d/untracked.txt").map(Vec::as_slice),
                Some(b"local".as_slice()),
                "the untracked file is kept"
            );
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A cherry-pick under a view of a directory's move into a path the view re-includes only part of
/// writes only the files the view holds there, and keeps the files the tree does not track in the
/// directory's source.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_directory_move_partly_into_view_keeps_untracked_files() {
    run(
        "a_cherry_pick_of_a_directory_move_partly_into_view_keeps_untracked_files",
        &["Top.txt", "d/f.txt", "d/g.txt", "a/x.txt"],
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked = commit_edits(&instance, &[Edit::Move("d", "a/d")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            set_view(&mut instance, "/a\n!/a/d/f.txt\n");
            write(&instance, "d/untracked.txt", "local");

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/d/f.txt").await;
            assert_holds_as(&instance, revision, picked, "a/d/g.txt").await;
            let tree = working_tree(&instance.path);
            assert_eq!(
                tree.get("a/d/f.txt").map(Vec::as_slice),
                Some(b"d/f.txt".as_slice()),
                "the file the view re-includes is written"
            );
            assert!(
                !tree.contains_key("a/d/g.txt"),
                "nothing the view excludes is written"
            );
            assert!(
                !tree.contains_key("a/d/untracked.txt"),
                "the untracked file is not carried past the view"
            );
            assert_eq!(
                tree.get("d/untracked.txt").map(Vec::as_slice),
                Some(b"local".as_slice()),
                "the untracked file is kept"
            );
        },
    )
    .await;
}

/// A cherry-pick under a view of a move out of a path the view excludes, where the working tree
/// holds the moved file's committed content at the source, writes the destination from the
/// revision and leaves the file at the source as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_into_view_leaves_the_file_at_its_excluded_source() {
    run(
        "a_cherry_pick_of_a_move_into_view_leaves_the_file_at_its_excluded_source",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("a/out.txt", "out.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "a/out.txt", "a/out.txt");

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "out.txt").await;
            assert_holds_nothing_at(&instance, revision, "a/out.txt").await;
            let tree = working_tree(&instance.path);
            assert_eq!(
                tree.get("out.txt").map(Vec::as_slice),
                Some(b"a/out.txt".as_slice()),
                "the file moved into view is written"
            );
            assert_eq!(
                tree.get("a/out.txt").map(Vec::as_slice),
                Some(b"a/out.txt".as_slice()),
                "the file at the excluded source is left as it is"
            );
        },
    )
    .await;
}

/// A cherry-pick under a view of an add at a path the view excludes, where the working tree holds
/// a file the tree does not track there, is refused for it and leaves the file as it is: the disk
/// check reads every path a change touches, the view notwithstanding.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_an_add_out_of_view_is_refused_over_a_local_file_there() {
    run(
        "a_cherry_pick_of_an_add_out_of_view_is_refused_over_a_local_file_there",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked = commit_edits(
                &instance,
                &[
                    Edit::Write("Top.txt", "feature"),
                    Edit::Write("a/new.txt", "feature"),
                ],
                "Feature",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "a/new.txt", "local");

            let refused = try_cherry_pick(&instance, picked, "Pick").await;

            assert_refused_keeping(&instance, refused, before, "a/new.txt", "local").await;
        },
    )
    .await;
}

/// A cherry-pick under a view of a move into a path the view excludes, where the working tree
/// holds a file the tree does not track at the destination, is refused for it and leaves the file
/// as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_out_of_view_is_refused_over_a_local_file_at_its_destination() {
    run(
        "a_cherry_pick_of_a_move_out_of_view_is_refused_over_a_local_file_at_its_destination",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("in.txt", "a/in.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "a/in.txt", "local");

            let refused = try_cherry_pick(&instance, picked, "Pick").await;

            assert_refused_keeping(&instance, refused, before, "a/in.txt", "local").await;
        },
    )
    .await;
}

/// A cherry-pick under a view of a move out of a path the view excludes, where the working tree
/// holds a file of other content at the source, is refused for it and leaves the file as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_into_view_is_refused_over_a_local_file_at_its_excluded_source() {
    run(
        "a_cherry_pick_of_a_move_into_view_is_refused_over_a_local_file_at_its_excluded_source",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("a/out.txt", "out.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "a/out.txt", "local");

            let refused = try_cherry_pick(&instance, picked, "Pick").await;

            assert_refused_keeping(&instance, refused, before, "a/out.txt", "local").await;
        },
    )
    .await;
}

/// A cherry-pick under a view of a move into a path the view excludes, whose source holds a local
/// edit, is refused for it and leaves the edit as it is: the move would take the source off disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_out_of_view_is_refused_over_an_edit_at_its_source() {
    run(
        "a_cherry_pick_of_a_move_out_of_view_is_refused_over_an_edit_at_its_source",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("in.txt", "a/in.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "in.txt", "edited locally");

            let refused = try_cherry_pick(&instance, picked, "Pick").await;

            assert_refused_keeping(&instance, refused, before, "in.txt", "edited locally").await;
        },
    )
    .await;
}

/// A cherry-pick under a view of a move into a path the view excludes, whose source the working
/// tree no longer holds, moves the file in the revision and writes nothing past the view.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_of_a_move_out_of_view_takes_a_source_deleted_locally() {
    run(
        "a_cherry_pick_of_a_move_out_of_view_takes_a_source_deleted_locally",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let picked =
                commit_edits(&instance, &[Edit::Move("in.txt", "a/in.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);
            remove(&instance, "in.txt");

            let revision = cherry_pick(&instance, picked, "Pick").await;

            assert_holds_as(&instance, revision, picked, "a/in.txt").await;
            assert_holds_nothing_at(&instance, revision, "in.txt").await;
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A revert under a view of a move out of a path the view excludes, where the working tree holds
/// a file the tree does not track at the excluded destination, is refused for it and leaves the
/// file as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_of_a_move_into_view_is_refused_over_a_local_file_at_its_excluded_destination() {
    run(
        "a_revert_of_a_move_into_view_is_refused_over_a_local_file_at_its_excluded_destination",
        &MOVES_TREE,
        |mut instance| async move {
            commit_edits(&instance, &[Edit::Write("Top.txt", "top")], "Top").await;
            let reverted =
                commit_edits(&instance, &[Edit::Move("a/out.txt", "out.txt")], "Move out").await;
            exclude(&mut instance, OUT_OF_VIEW);
            write(&instance, "a/out.txt", "local");

            let refused = try_revert(&instance, reverted).await;

            assert_refused_keeping(&instance, refused, reverted, "a/out.txt", "local").await;
        },
    )
    .await;
}

/// A revert under a view of moves across the view moves the files back in the revision, and
/// realizes only the ends of the moves the view holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_of_moves_across_the_view_writes_only_in_view() {
    run(
        "a_revert_of_moves_across_the_view_writes_only_in_view",
        &MOVES_TREE,
        |mut instance| async move {
            let before = commit_edits(&instance, &[Edit::Write("Top.txt", "top")], "Top").await;
            let reverted = commit_edits(
                &instance,
                &[
                    Edit::Move("in.txt", "a/in.txt"),
                    Edit::Move("a/out.txt", "out.txt"),
                ],
                "Move across a",
            )
            .await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = revert(&instance, reverted).await;

            assert_holds_as(&instance, revision, before, "in.txt").await;
            assert_holds_as(&instance, revision, before, "a/out.txt").await;
            assert_holds_nothing_at(&instance, revision, "a/in.txt").await;
            assert_holds_nothing_at(&instance, revision, "out.txt").await;
            let tree = working_tree(&instance.path);
            assert_eq!(
                tree.get("in.txt").map(Vec::as_slice),
                Some(b"in.txt".as_slice()),
                "the file moved into view is written"
            );
            assert!(
                !tree.contains_key("out.txt"),
                "the file moved out of view stays in view"
            );
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// A merge under a view of a move into a directory the view excludes, which the current branch
/// changed too, moves the file in the revision, and takes it out of the working tree without
/// writing past the view.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_a_move_out_of_view_beside_a_change_here_writes_nothing_past_the_view() {
    run(
        "a_merge_of_a_move_out_of_view_beside_a_change_here_writes_nothing_past_the_view",
        &MOVES_TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let source =
                commit_edits(&instance, &[Edit::Move("in.txt", "a/in.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("a/p.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let revision = start_merge(&instance, "feature", false)
                .await
                .expect("Failed to merge");

            assert_holds_as(&instance, revision, source, "a/in.txt").await;
            assert_holds_nothing_at(&instance, revision, "in.txt").await;
            assert!(
                !working_tree(&instance.path).contains_key("in.txt"),
                "the moved file stays in view"
            );
            assert_nothing_written_out_of_view(&instance);
        },
    )
    .await;
}

/// The divergence check counts incoming changes at paths the view excludes.
#[tokio::test(flavor = "multi_thread")]
async fn content_divergence_counts_changes_out_of_view() {
    run(
        "content_divergence_counts_changes_out_of_view",
        &TREE,
        |mut instance| async move {
            create_branch(&instance, "feature").await;
            let source =
                commit_edits(&instance, &[Edit::Write("a/x.txt", "feature")], "Feature").await;
            let feature = branch::resolve(instance.repository.clone(), "feature")
                .await
                .expect("Failed to resolve the branch")
                .id;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("other.txt", "main")], "Main").await;
            exclude(&mut instance, OUT_OF_VIEW);

            let diverges = link::link_has_content_divergence(
                &instance.repository,
                feature,
                source,
                instance.main,
                current(&instance).await,
            )
            .await;

            assert!(diverges, "the change out of view is a divergence");
        },
    )
    .await;
}
