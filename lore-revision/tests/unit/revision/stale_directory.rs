// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Diffs from a stored revision whose staged directory keeps the address it held before the changes
//! staged below it, to a revision whose same directory holds that address clean.

use std::sync::Arc;

use lore_revision::change::FileAction;
use lore_revision::revision::DiffItem;
use lore_revision::revision::LinkSettlement;
use lore_revision::revision::MergesAcross;
use lore_revision::revision::diff3_collect;
use lore_revision::revision::diff3_with_source_cap;
use tokio::sync::mpsc;

use super::instance::Edit;
use super::instance::commit_edits;
use super::instance::run;
use super::instance::sync_to;
use super::instance::working_tree;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(in crate::revision) use fixture::*;

/// A sync from the revision holding the stale directory removes the file its target deleted below
/// it.
#[tokio::test]
async fn a_sync_from_a_stale_directory_removes_what_the_target_deleted_below_it() {
    run(
        "a_sync_from_a_stale_directory_removes_what_the_target_deleted_below_it",
        &TREE,
        |instance| async move {
            let Revisions { deleted, .. } = revisions(&instance).await;
            assert!(working_tree(&instance.path).contains_key("Dir/x.txt"));

            sync_to(&instance, deleted).await.expect("Failed to sync");

            assert!(
                !working_tree(&instance.path).contains_key("Dir/x.txt"),
                "the sync left the deleted file"
            );
        },
    )
    .await;
}

/// The 2-way diff from the revision holding the stale directory reports the delete below it.
#[tokio::test]
async fn a_diff_from_a_stale_directory_reports_the_delete_below_it() {
    run(
        "a_diff_from_a_stale_directory_reports_the_delete_below_it",
        &TREE,
        |instance| async move {
            let Revisions { stale, deleted } = revisions(&instance).await;

            let changes = changes_between(&instance, stale, deleted).await;

            assert_eq!(
                actions(&changes),
                vec![(FileAction::Delete, "Dir/x.txt".to_string())]
            );
        },
    )
    .await;
}

/// The 3-way diff based on the revision holding the stale directory reports the delete the source
/// made below it.
#[tokio::test]
async fn a_merge_based_on_a_stale_directory_takes_the_delete_below_it() {
    run(
        "a_merge_based_on_a_stale_directory_takes_the_delete_below_it",
        &TREE,
        |instance| async move {
            let Revisions { stale, deleted } = revisions(&instance).await;
            let target = commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Top").await;

            let diff = diff3_collect(
                instance.repository.clone(),
                stale,
                deleted,
                target,
                None,
                false,
            )
            .await
            .expect("Failed to diff the revisions");

            assert!(diff.conflicts.is_empty(), "{:?}", diff.conflicts);
            assert!(
                actions(&diff.changes).contains(&(FileAction::Delete, "Dir/x.txt".to_string())),
                "{:?}",
                actions(&diff.changes)
            );
        },
    )
    .await;
}

/// A merge whose view excludes the stale directory takes the source's edit below it, rather than
/// the source's directory whole over a target whose directory holds the stale address clean, which
/// would undo the target's delete below it.
#[tokio::test]
async fn a_merge_does_not_graft_over_a_target_matching_a_stale_base_directory() {
    run(
        "a_merge_does_not_graft_over_a_target_matching_a_stale_base_directory",
        &TREE,
        |instance| async move {
            let Revisions { stale, deleted } = revisions(&instance).await;
            let source = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "a")], "Edit").await;
            let mut view = (*instance.repository.filter).clone();
            view.view
                .add_exclusion("Dir/")
                .expect("Failed to add the rule");

            let (tx, mut rx) = mpsc::channel(64);
            let diff = diff3_with_source_cap(
                instance.repository.clone(),
                stale,
                source,
                deleted,
                None,
                false,
                None,
                None,
                Some(Arc::new(view)),
                MergesAcross::Unknown,
                LinkSettlement::Tree,
                tx,
            );
            let collect = async {
                let mut changes = Vec::new();
                while let Some(item) = rx.recv().await {
                    match item.expect("A diff item") {
                        DiffItem::Change(change) => changes.push(change),
                        DiffItem::Conflict(pair) | DiffItem::Resolved(pair) => {
                            panic!("A conflict: {pair:?}")
                        }
                        DiffItem::CarriedFolder(carried) => panic!("A carried folder: {carried:?}"),
                    }
                }
                changes
            };
            let (summary, changes) = tokio::join!(diff, collect);
            summary.expect("Failed to diff the revisions");

            assert_eq!(
                actions(&changes),
                vec![(FileAction::Keep, "Dir/a.txt".to_string())]
            );
        },
    )
    .await;
}
