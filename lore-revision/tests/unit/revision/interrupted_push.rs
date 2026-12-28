// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A push that finds the peer holding its revision while the branch's local latest is behind it,
//! as a commit or a sync killed before its latest reached disk, then a push killed after the peer
//! accepted, leave it.

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::branch::push::RecordedLocalLatest;
use lore_revision::branch::push::record_pushed_latest;
use lore_revision::find;
use lore_revision::find::HistoryPosition;

use super::instance::Instance;
use super::instance::create_branch;
use super::instance::current;
use super::instance::merge_branch;
use super::instance::revision_state;
use super::instance::run;
use super::instance::run_on_disk;
use super::instance::stage_and_commit;
use super::instance::switch_to;
use super::instance::write;

const TREE: [&str; 2] = ["a.txt", "b.txt"];

/// The branch's local latest, whether it is marked divergent, and its last synchronized revision,
/// zero when there is none.
async fn records(instance: &Instance) -> (Hash, bool, Hash) {
    let repository = &instance.repository;
    let latest = branch::load_latest(repository.clone(), instance.main)
        .await
        .expect("Failed to load the branch latest");
    let diverged = branch::load_latest_divergent(repository.clone(), instance.main)
        .await
        .expect("Failed to load the branch latest status");
    let last_sync = branch::load_last_sync(repository.clone(), instance.main)
        .await
        .unwrap_or_default();
    (latest, diverged, last_sync)
}

/// Commits a change to `path`, answering the revision committed.
async fn commit_change(instance: &Instance, path: &str, message: &str) -> Hash {
    write(instance, path, message);
    stage_and_commit(instance, &instance.path, message).await
}

/// Writes `latest` as the branch's local latest in place of `previous`, and as its last
/// synchronized revision, as a commit or a sync whose latest never reached disk leaves them.
async fn store_records_as_on_disk(instance: &Instance, previous: Hash, latest: Hash) {
    let repository = &instance.repository;
    branch::store_latest(
        repository.clone(),
        instance.main,
        previous,
        latest,
        BranchLatestStatus::Convergent,
    )
    .await
    .expect("Failed to store the branch latest");
    branch::store_last_sync(repository.clone(), instance.main, latest).await;
}

/// Records `pushed` over a local latest `accepted` names, answering whether the local latest is one.
async fn record_over(instance: &Instance, pushed: Hash, accepted: RecordedLocalLatest) -> bool {
    record_pushed_latest(&instance.repository, instance.main, pushed, accepted, false)
        .await
        .expect("Failed to record the pushed revision")
}

/// Records `pushed`, answering whether the local latest is `pushed` or on its history.
async fn record(instance: &Instance, pushed: Hash) -> bool {
    record_over(instance, pushed, RecordedLocalLatest::AtOrBehind).await
}

#[tokio::test]
async fn a_local_latest_behind_the_pushed_revision_is_advanced_to_it() {
    run_on_disk("interrupted-push-behind", &TREE, |instance| async move {
        let (parent, _, _) = records(&instance).await;
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        store_records_as_on_disk(&instance, pushed, parent).await;

        assert!(record(&instance, pushed).await);

        assert_eq!(records(&instance).await, (pushed, false, pushed));
    })
    .await;
}

#[tokio::test]
async fn a_local_latest_several_revisions_behind_is_advanced_to_the_pushed_revision() {
    run_on_disk(
        "interrupted-push-far-behind",
        &TREE,
        |instance| async move {
            let (behind, _, _) = records(&instance).await;
            commit_change(&instance, "a.txt", "Second").await;
            commit_change(&instance, "b.txt", "Third").await;
            let pushed = commit_change(&instance, "a.txt", "Fourth").await;
            store_records_as_on_disk(&instance, pushed, behind).await;

            assert!(record(&instance, pushed).await);

            assert_eq!(records(&instance).await, (pushed, false, pushed));
        },
    )
    .await;
}

#[tokio::test]
async fn a_local_latest_merged_into_the_pushed_revision_is_advanced_to_it() {
    run_on_disk("interrupted-push-merged", &TREE, |instance| async move {
        create_branch(&instance, "feature").await;
        let merged = commit_change(&instance, "b.txt", "Feature").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_change(&instance, "a.txt", "Remote").await;
        assert!(merge_branch(&instance, "feature").await);
        let pushed = current(&instance).await;
        assert_eq!(
            revision_state(&instance, pushed).await.parent_other(),
            merged
        );
        store_records_as_on_disk(&instance, pushed, merged).await;

        assert!(record(&instance, pushed).await);

        assert_eq!(records(&instance).await, (pushed, false, pushed));
    })
    .await;
}

#[tokio::test]
async fn a_zero_local_latest_is_advanced_to_the_pushed_revision() {
    run_on_disk("interrupted-push-zero", &TREE, |instance| async move {
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        store_records_as_on_disk(&instance, pushed, Hash::default()).await;

        assert!(record(&instance, pushed).await);

        assert_eq!(records(&instance).await, (pushed, false, pushed));
    })
    .await;
}

#[tokio::test]
async fn a_pushed_local_latest_still_marked_divergent_is_marked_convergent() {
    run_on_disk("interrupted-push-divergent", &TREE, |instance| async move {
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        let (latest, diverged, last_sync) = records(&instance).await;
        assert_eq!(latest, pushed);
        assert!(diverged, "A commit marks the local latest divergent");
        assert_ne!(last_sync, pushed);

        assert!(record(&instance, pushed).await);

        assert_eq!(records(&instance).await, (pushed, false, pushed));
    })
    .await;
}

#[tokio::test]
async fn a_recorded_pushed_revision_is_kept() {
    run_on_disk("interrupted-push-recorded", &TREE, |instance| async move {
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        assert!(record(&instance, pushed).await);

        assert!(record(&instance, pushed).await);

        assert_eq!(records(&instance).await, (pushed, false, pushed));
    })
    .await;
}

#[tokio::test]
async fn a_dry_run_records_nothing() {
    run_on_disk("interrupted-push-dry-run", &TREE, |instance| async move {
        let (parent, _, _) = records(&instance).await;
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        store_records_as_on_disk(&instance, pushed, parent).await;
        let before = records(&instance).await;

        let covered = record_pushed_latest(
            &instance.repository,
            instance.main,
            pushed,
            RecordedLocalLatest::AtOrBehind,
            true,
        )
        .await
        .expect("Failed to check the pushed revision");

        assert!(covered);
        assert_eq!(records(&instance).await, before);
    })
    .await;
}

#[tokio::test]
async fn a_local_latest_ahead_of_the_pushed_revision_is_kept() {
    run_on_disk("interrupted-push-ahead", &TREE, |instance| async move {
        let pushed = commit_change(&instance, "a.txt", "Second").await;
        assert!(record(&instance, pushed).await);
        let ahead = commit_change(&instance, "b.txt", "Third").await;
        let before = records(&instance).await;
        assert_eq!(before.0, ahead);

        assert!(!record(&instance, pushed).await);

        assert_eq!(records(&instance).await, before);
    })
    .await;
}

#[tokio::test]
async fn a_local_latest_on_another_line_numbered_below_the_pushed_revision_is_kept() {
    run_on_disk(
        "interrupted-push-other-line",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let elsewhere = commit_change(&instance, "b.txt", "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_change(&instance, "a.txt", "Second").await;
            commit_change(&instance, "b.txt", "Third").await;
            let pushed = commit_change(&instance, "a.txt", "Fourth").await;
            store_records_as_on_disk(&instance, pushed, elsewhere).await;
            let before = records(&instance).await;

            assert!(!record(&instance, pushed).await);

            assert_eq!(records(&instance).await, before);
        },
    )
    .await;
}

#[tokio::test]
async fn an_unreadable_local_latest_is_kept() {
    run_on_disk(
        "interrupted-push-unreadable",
        &TREE,
        |instance| async move {
            let pushed = commit_change(&instance, "a.txt", "Second").await;
            let unknown = Hash::from([7u8; 32]);
            store_records_as_on_disk(&instance, pushed, unknown).await;
            let before = records(&instance).await;

            assert!(!record(&instance, pushed).await);

            assert_eq!(records(&instance).await, before);
        },
    )
    .await;
}

#[tokio::test]
async fn a_history_walk_answers_where_it_decides_and_fails_where_it_cannot() {
    run_on_disk(
        "interrupted-push-history-walk",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let elsewhere = commit_change(&instance, "b.txt", "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let ancestor = current(&instance).await;
            let number = revision_state(&instance, ancestor).await.revision_number();
            let second = commit_change(&instance, "a.txt", "Second").await;
            let latest = commit_change(&instance, "b.txt", "Third").await;
            let repository = &instance.repository;
            let unread = Hash::from([7u8; 32]);
            let position = async |revision, latest| {
                find::try_history_position(repository, revision, latest)
                    .await
                    .ok()
            };

            assert!(
                find::try_is_on_history(repository.clone(), latest, ancestor, number, Some(3))
                    .await
                    .expect("Failed to walk the history")
            );
            assert!(
                !find::try_is_on_recent_history(repository, ancestor, second)
                    .await
                    .expect("Failed to walk the history")
            );
            assert!(
                find::try_is_on_history(repository.clone(), latest, ancestor, number, Some(2))
                    .await
                    .is_err()
            );
            assert!(
                find::try_is_on_recent_history(repository, latest, unread)
                    .await
                    .is_err()
            );

            assert_eq!(
                position(second, latest).await,
                Some(HistoryPosition::OnHistory)
            );
            assert_eq!(position(latest, second).await, Some(HistoryPosition::Ahead));
            assert_eq!(
                position(elsewhere, latest).await,
                Some(HistoryPosition::Diverged)
            );
            assert_eq!(position(latest, unread).await, None);
        },
    )
    .await;
}

#[tokio::test]
async fn a_local_latest_behind_the_pushed_revision_is_advanced_where_only_behind_is_accepted() {
    run_on_disk(
        "interrupted-push-behind-only",
        &TREE,
        |instance| async move {
            let (parent, _, _) = records(&instance).await;
            let pushed = commit_change(&instance, "a.txt", "Second").await;
            store_records_as_on_disk(&instance, pushed, parent).await;

            assert!(record_over(&instance, pushed, RecordedLocalLatest::Behind).await);

            assert_eq!(records(&instance).await, (pushed, false, pushed));
        },
    )
    .await;
}

#[tokio::test]
async fn a_local_latest_at_the_pushed_revision_is_kept_where_only_behind_is_accepted() {
    run_on_disk(
        "interrupted-push-at-behind-only",
        &TREE,
        |instance| async move {
            let pushed = commit_change(&instance, "a.txt", "Second").await;
            let before = records(&instance).await;
            assert!(before.1, "A commit marks the local latest divergent");

            assert!(!record_over(&instance, pushed, RecordedLocalLatest::Behind).await);

            assert_eq!(records(&instance).await, before);
        },
    )
    .await;
}

#[tokio::test]
async fn a_local_latest_past_the_search_limit_is_kept() {
    run(
        "interrupted-push-past-limit",
        &TREE,
        |instance| async move {
            let (behind, _, _) = records(&instance).await;
            let mut pushed = behind;
            for index in 0..branch::MAX_DIVERGENT_HISTORY_LENGTH {
                pushed = commit_change(&instance, "a.txt", &format!("Change {index}")).await;
            }
            store_records_as_on_disk(&instance, pushed, behind).await;
            let before = records(&instance).await;

            assert!(!record(&instance, pushed).await);

            assert_eq!(records(&instance).await, before);
        },
    )
    .await;
}
