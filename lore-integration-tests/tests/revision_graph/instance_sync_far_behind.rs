// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Syncs of an instance whose latest is a merge it records divergent, after the remote carried the
//! branch far past that merge. The sync walks the remote's history from the remote latest back to
//! the merge before it takes the remote latest. In one test the revisions on the way each have one
//! parent. In the other, the remote merges a branch of its own every few revisions. Each sync takes
//! the remote latest, starts and stages no merge, and leaves an instance that verifies.

use std::path::Path;

use lore::repository::LoreRepositoryCloneArgs;
use lore::repository::LoreRepositoryStatusArgs;
use lore::repository::LoreRepositoryVerifyStateArgs;
use lore::revision::LoreRevisionSyncArgs;
use lore::revision_graph::branch_push::LoreRevisionGraphBranchPushOptions;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::repository::LoreSharedStoreMode;

use super::support::*;

/// The fewest revisions along its first parents by which the remote carries the branch past the
/// instance.
const FAR_BEHIND: usize = 520;

/// How many revisions with one parent the remote commits between two merges in the test where it
/// merges branches.
const RUN: usize = 3;

/// Publishes on the default branch a merge of a branch that holds one revision of its own, clones
/// an instance of the repository into a directory named for `prefix`, whose latest is that merge,
/// and records the instance's latest divergent. Returns the instance's directory and the merge.
async fn divergent_instance_at_a_merge(f: &Fixture, prefix: &str) -> (TempDir, Hash) {
    let base = seed_main(f).await;
    let side = create_branch_at_both_locations(
        f,
        "side",
        lore_revision::branch::default_category(),
        f.default_branch,
        CREATOR,
    )
    .await;
    let side_revision = commit_on(f.store, f.repository, side, base).await;
    publish(f, side, side_revision).await;
    let merge = commit_merge_on(f.store, f.repository, f.default_branch, base, side_revision).await;
    publish(f, f.default_branch, merge).await;

    let dir = TempDir::new(prefix);
    clone_into(
        f,
        dir.path(),
        LoreRepositoryCloneArgs {
            use_shared_store: LoreSharedStoreMode::Disabled,
            ..Default::default()
        },
    )
    .await;
    record_instance_divergent(dir.path(), f.default_branch).await;
    (dir, merge)
}

/// Pushes the default branch of `f`'s repository from the local store of `f`'s storage handle, and
/// asserts that the server's latest of it is then `latest`.
async fn push_default_branch(f: &Fixture, latest: Hash) {
    let (status, _) = push_branch_call(
        f,
        f.store,
        graph_globals(),
        f.default_branch,
        LoreRevisionGraphBranchPushOptions::default(),
    )
    .await;
    assert_eq!(status, 0, "pushing the default branch must succeed");
    assert_eq!(server_latest(f, f.default_branch).await, latest);
}

/// Syncs the instance at `dir` to the remote latest of its branch, and asserts that the sync
/// started and staged no merge and took `remote_latest`, that the instance then reads
/// `remote_latest` back as its revision and its latest, and that it verifies.
async fn assert_sync_takes_the_remote_latest(dir: &Path, remote_latest: Hash) {
    let globals = || LoreGlobalArgs {
        repository_path: dir.into(),
        ..graph_globals()
    };
    let synced = events_of("syncing the instance", |callback| {
        lore::revision::sync(globals(), LoreRevisionSyncArgs::default(), callback)
    })
    .await;

    assert!(
        !synced
            .iter()
            .any(|event| matches!(event, LoreEvent::BranchMergeStartBegin(_))),
        "the sync starts no merge"
    );
    let revision = synced
        .iter()
        .find_map(|event| match event {
            LoreEvent::RevisionSyncRevision(data) => Some(data),
            _ => None,
        })
        .expect("the sync reports the revision it took");
    assert_eq!(revision.flag_merge, 0, "the sync stages no merge");
    assert_eq!(
        revision.revision, remote_latest,
        "the sync takes the remote latest"
    );

    let status = events_of("reading the instance's status", |callback| {
        lore::repository::status(
            LoreGlobalArgs {
                offline: 1,
                ..globals()
            },
            LoreRepositoryStatusArgs {
                staged: 0,
                scan: 0,
                check_dirty: 0,
                reset: 0,
                sync_point: 0,
                revision_only: 1,
                count: 0,
                paths: LoreArray::default(),
            },
            callback,
        )
    })
    .await;
    let instance = status
        .iter()
        .find_map(|event| match event {
            LoreEvent::RepositoryStatusRevision(data) => Some(data),
            _ => None,
        })
        .expect("the status reports the instance's revision");
    assert_eq!(
        instance.revision, remote_latest,
        "the instance is at the remote latest"
    );
    assert_eq!(
        instance.revision_local, remote_latest,
        "the instance's latest is the remote latest"
    );

    events_of("verifying the instance", |callback| {
        lore::repository::verify_state(
            globals(),
            LoreRepositoryVerifyStateArgs {
                path: LoreString::from(""),
                heal: 0,
            },
            callback,
        )
    })
    .await;
}

/// An instance whose latest is a merge it records divergent, and whose remote has carried its
/// branch [`FAR_BEHIND`] revisions further along a line of revisions with one parent each, syncs
/// to the remote latest without merging.
#[tokio::test]
async fn a_divergent_merge_far_behind_a_line_of_revisions_syncs_to_the_remote_latest() {
    let f = fixture().await;
    let (dir, merge) = divergent_instance_at_a_merge(&f, "far-behind-line-").await;

    let latest =
        commit_line_locally_on(f.store, f.repository, f.default_branch, merge, FAR_BEHIND).await;
    push_default_branch(&f, latest).await;

    assert_sync_takes_the_remote_latest(dir.path(), latest).await;
    f.close().await;
}

/// An instance whose latest is a merge it records divergent, and whose remote has carried its
/// branch along a line that, after every [`RUN`] revisions, merges a branch created there with one
/// revision of its own, until the line holds more than [`FAR_BEHIND`] revisions along its first
/// parents, syncs to the remote latest without merging.
#[tokio::test]
async fn a_divergent_merge_far_behind_a_line_that_merges_branches_syncs_to_the_remote_latest() {
    let f = fixture().await;
    let (dir, merge) = divergent_instance_at_a_merge(&f, "far-behind-merges-").await;

    let mut latest = merge;
    for cycle in 0..FAR_BEHIND / (RUN + 1) + 1 {
        latest = commit_line_locally_on(f.store, f.repository, f.default_branch, latest, RUN).await;
        let side = create_local_branch(
            &f,
            &format!("remote-side-{cycle}"),
            f.default_branch,
            CREATOR,
        )
        .await;
        let side_revision = commit_line_locally_on(f.store, f.repository, side, latest, 1).await;
        latest = commit_merge_locally_on(
            f.store,
            f.repository,
            f.default_branch,
            latest,
            side_revision,
        )
        .await;
    }
    push_default_branch(&f, latest).await;

    assert_sync_takes_the_remote_latest(dir.path(), latest).await;
    f.close().await;
}
