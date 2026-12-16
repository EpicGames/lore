// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The commands that resolve a base revision, each run on a history where only one side holds
//! the candidate.

use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::file;
use lore_revision::file::diff::DiffOptions;
use lore_revision::state::State;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::cherry_pick;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::run;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::try_merge_branch;
use super::instance::working_tree;

/// The files the fixture starts from.
const TREE: [&str; 3] = ["Dir/a.txt", "Dir/b.txt", "Top.txt"];

/// Stores local metadata of branch `name` whose stack records `revision` of the main branch as
/// its branch point.
async fn record_branch_point(instance: &Instance, name: &str, revision: Hash) {
    let id = branch::resolve(instance.repository.clone(), name)
        .await
        .expect("Failed to resolve the branch")
        .id;
    crate::branch::store_local_metadata(
        &instance.repository,
        id,
        vec![BranchPoint {
            branch: instance.main,
            revision,
        }],
        None,
    )
    .await;
}

/// A branch `feature` that changed `Dir/b.txt`, and two revisions the main branch made after
/// `feature` was created: one that changed `Dir/a.txt`, then one that changed `Top.txt`. The
/// stack of `feature` records the first of those as its branch point, which the history of
/// `feature` does not hold. The instance is on the main branch. Answers the revision of
/// `feature` and the main branch's latest.
async fn branch_point_outside_the_branch(instance: &Instance) -> (Hash, Hash) {
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, &[Edit::Write("Dir/b.txt", "feature")], "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let after_branching = commit_edits(instance, &[Edit::Write("Dir/a.txt", "main")], "Main").await;
    let latest = commit_edits(instance, &[Edit::Write("Top.txt", "main")], "Main").await;
    record_branch_point(instance, "feature", after_branching).await;
    (feature, latest)
}

/// The merged branch's stack records as its branch point a revision that the target made after
/// the branch was created. That revision changed `Dir/a.txt`. With it as the base, the branch
/// appears to have changed `Dir/a.txt` back to what it held when the branch was created. The
/// merge would then revert the target's change without a conflict, so it is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_is_refused_where_the_merged_branch_does_not_hold_its_recorded_branch_point() {
    run(
        "a_merge_is_refused_where_the_merged_branch_does_not_hold_its_recorded_branch_point",
        &TREE,
        |instance| async move {
            let (_, latest) = branch_point_outside_the_branch(&instance).await;

            let refused = try_merge_branch(&instance, "feature")
                .await
                .expect_err("A merge does not revert what the target changed");

            assert!(refused.is_divergent(), "{refused}");
            assert_eq!(
                current(&instance).await,
                latest,
                "The merge commits nothing"
            );
            assert_eq!(
                working_tree(&instance.path).get("Dir/a.txt"),
                Some(&b"main".to_vec()),
                "The target's change stays in place"
            );
        },
    )
    .await;
}

/// The history of `feature` does not hold the branch point its stack records. A branch diff of
/// `feature` against the main branch is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_diff_is_refused_where_the_branch_does_not_hold_its_recorded_branch_point() {
    run(
        "a_branch_diff_is_refused_where_the_branch_does_not_hold_its_recorded_branch_point",
        &TREE,
        |instance| async move {
            branch_point_outside_the_branch(&instance).await;

            let refused = branch::diff::diff(
                instance.repository.clone(),
                "feature".to_string(),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                String::new(),
                false,
            )
            .await
            .expect_err("A branch diff has no base in one history only");

            assert!(refused.is_divergent(), "{refused}");
        },
    )
    .await;
}

/// The history of `feature` does not hold the branch point its stack records. A three-way file
/// diff between the revision of `feature` and the main branch's latest is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_three_way_file_diff_is_refused_where_a_branch_does_not_hold_its_recorded_branch_point() {
    run(
        "a_three_way_file_diff_is_refused_where_a_branch_does_not_hold_its_recorded_branch_point",
        &TREE,
        |instance| async move {
            let (feature, latest) = branch_point_outside_the_branch(&instance).await;

            let refused = file::diff::diff(
                instance.repository.clone(),
                Some(latest.to_string()),
                Some(feature.to_string()),
                Vec::new(),
                true,
                DiffOptions {
                    context_lines: 3,
                    ignore_whitespace_eol: false,
                    ignore_whitespace_inline: false,
                },
            )
            .await
            .expect_err("A three-way file diff has no base in one history only");

            assert!(refused.is_divergent(), "{refused}");
        },
    )
    .await;
}

/// A cherry-pick takes the first parent of the revision it picks as its base, and does not read
/// the branch's stack. It applies the revision of `feature`, whose stack records a branch point
/// its history does not hold, and keeps what the main branch changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_applies_a_revision_of_a_branch_that_does_not_hold_its_recorded_branch_point()
{
    run(
        "a_cherry_pick_applies_a_revision_of_a_branch_that_does_not_hold_its_recorded_branch_point",
        &TREE,
        |instance| async move {
            let (feature, _) = branch_point_outside_the_branch(&instance).await;

            cherry_pick(&instance, feature, "Pick").await;

            let tree = working_tree(&instance.path);
            assert_eq!(
                tree.get("Dir/b.txt"),
                Some(&b"feature".to_vec()),
                "The picked change is applied"
            );
            assert_eq!(
                tree.get("Dir/a.txt"),
                Some(&b"main".to_vec()),
                "The current branch's change stays in place"
            );
        },
    )
    .await;
}

/// A sync of a diverged branch merges the branch's latest into the local revision. This test
/// runs that merge. Here the latest shares no history with the local revision, so the branch
/// point is in the local revision's history only, and the merge is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_a_diverged_latest_is_refused_where_it_shares_no_history_with_the_local_revision()
 {
    run(
        "a_merge_of_a_diverged_latest_is_refused_where_it_shares_no_history_with_the_local_revision",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let local =
                commit_edits(&instance, &[Edit::Write("Dir/b.txt", "feature")], "Feature").await;
            let elsewhere = State::new();
            elsewhere.set_revision_number(9);
            let latest = elsewhere
                .serialize(instance.repository.clone(), &instance.write_token)
                .await
                .expect("Failed to write a revision with no history");
            let feature = branch::resolve(instance.repository.clone(), "feature")
                .await
                .expect("Failed to resolve the branch")
                .id;
            branch::store_latest(
                instance.repository.clone(),
                feature,
                local,
                latest,
                BranchLatestStatus::Divergent,
            )
            .await
            .expect("Failed to move the branch");

            let refused = start_merge(&instance, "feature", true)
                .await
                .expect_err("A merge has no base in one history only");

            assert!(refused.is_divergent(), "{refused}");
            assert_eq!(
                working_tree(&instance.path).get("Dir/b.txt"),
                Some(&b"feature".to_vec()),
                "The local revision's change stays in place"
            );
        },
    )
    .await;
}
