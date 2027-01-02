// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of a sync that merges, over the served remote.
//!
//! The remote serves a source instance. An instance cloned from it through the remote commits a
//! change of its own, and the source commits another, so the instance's local latest and the remote
//! latest have diverged and a sync of the instance merges them. Each run starts from a copy of the
//! instance, and each stop leaves what the sweeps of the merge family assert
//! ([`super::stop_merge`]): a sync stopped before the merge's apply completes as cancelled and
//! leaves the records, the merge state and the working tree as they were, but for the record of the
//! dirty marks the merge stores, once it has stored it; a sync stopped from the apply on completes
//! with its own status and leaves what the sync run to its end leaves. Each sweep stops the sync at
//! each of its checks in the order counted ([`super::sweep_merge_at_each_check`]). The new process
//! of a sweep serves copies of the repositories the remote serves.

use std::path::Path;
use std::path::PathBuf;

use lore_base::test_util::TempDir;
use lore_revision::interface::LoreGlobalArgs;

use super::super::clone::clone_args;
use super::super::clone::clone_with;
use super::super::clone::create_args;
use super::super::clone::served_source_with_link;
use super::super::globals_at;
use super::super::online_at;
use super::super::served_remote::ServedRemote;
use super::super::served_remote::serve;
use super::super::stage_and_commit;
use super::super::stage_and_commit_with;
use super::Checks;
use super::MergeSweep;
use super::SweptCall;
use super::marked_dirty;
use super::sweep_merge_at_each_check;
use super::write_base;
use super::write_feature_changes;
use super::write_main_changes;

/// An instance whose local latest and the remote latest have diverged, and the remote serving its
/// source ([`clone_and_diverge`]).
struct DivergedFromTheRemote {
    _remote: ServedRemote,
    /// The instance the sweeps sync.
    instance: PathBuf,
    /// The instances whose repositories the remote serves, each with the name it serves it under.
    sources: Vec<(PathBuf, &'static str)>,
}

impl DivergedFromTheRemote {
    /// The repositories the remote serves, as [`MergeSweep::served`] names them.
    fn served(&self) -> Vec<(&Path, &str)> {
        self.sources
            .iter()
            .map(|(source, name)| (source.as_path(), *name))
            .collect()
    }
}

/// Clones an instance at `root/instance` through `remote` from its source at `root/source`, one of
/// the `sources` the remote serves. The instance then commits the changes of
/// [`write_main_changes`] through the remote, which serves what its store lacks, keeping the
/// payloads it writes in its store, as the served remote keeps none of what it is sent. The source
/// commits those of [`write_feature_changes`], which the remote serves as the branch's latest.
/// With `conflicting`, both change [`super::BOTH`].
async fn clone_and_diverge(
    root: &Path,
    remote: ServedRemote,
    sources: Vec<(PathBuf, &'static str)>,
    conflicting: bool,
) -> DivergedFromTheRemote {
    let source = root.join("source");
    let instance = root.join("instance");
    let (cloned, _events) = clone_with(&instance, 0, false, &clone_args(&remote.url, None)).await;
    assert_eq!(cloned, 0, "clone the instance");
    write_main_changes(&instance, conflicting);
    stage_and_commit_with(
        LoreGlobalArgs {
            cache: 1,
            ..online_at(&instance)
        },
        "local",
    )
    .await;
    write_feature_changes(&source, conflicting);
    stage_and_commit(&source, "remote").await;
    DivergedFromTheRemote {
        _remote: remote,
        instance,
        sources,
    }
}

/// An instance under `root` diverged from the remote ([`clone_and_diverge`]), whose source's first
/// revision holds the files of [`write_base`]. With `conflicting`, both change [`super::BOTH`].
async fn diverged_from_the_remote(root: &Path, conflicting: bool) -> DivergedFromTheRemote {
    let source = root.join("source");
    let created = lore::repository::create(globals_at(&source), create_args("source"), None).await;
    assert_eq!(created, 0, "create the source");
    write_base(&source);
    stage_and_commit(&source, "base").await;
    let remote = serve(&[(&source, "source")]).await;
    clone_and_diverge(root, remote, vec![(source, "source")], conflicting).await
}

/// An instance under `root` diverged from the remote ([`clone_and_diverge`]), whose source mounts a
/// linked repository the remote also serves ([`served_source_with_link`]).
async fn diverged_from_the_remote_with_a_link(root: &Path) -> DivergedFromTheRemote {
    let remote = served_source_with_link(root).await;
    let sources = vec![
        (root.join("source"), "source"),
        (root.join("linked"), "linked"),
    ];
    clone_and_diverge(root, remote, sources, false).await
}

/// Where a sync that merges checks: before the merge, each taking a cancel, in the search for the
/// revision the local and the remote latest branched from, before it reports the revision it
/// carries the working tree to, in the walk of the history from the remote latest, and just before
/// the merge; in the merge, each taking a cancel, in the walks of the history between the local and
/// the remote latest, the search for their common ancestor and the three-way diff, before the fetch
/// beside that diff of the blocks in which the local and the remote latest differ, and at the check
/// before the apply; and, where it takes no cancel, in the realize of the apply, between the
/// fragments of the file it writes, and in the commit of the merge, the fragments of the file it
/// commits, each change its history weave takes from either parent, its read of the second parent,
/// the fetch of the blocks in which the merged tree and the remote latest differ, and the one block
/// there is, once for its directories and once for its histories, included.
const SYNC_MERGE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 38),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 10),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    carried: &[],
};

/// A sync that merges stops before the merge applies and leaves the records, the merge state and
/// the working tree as they were, and from the apply on runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_that_merges_before_the_merge_applies() {
    let root = TempDir::new("lore-check-sweep-sync-merge-");
    let diverged = diverged_from_the_remote(root.path(), false).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &diverged.instance,
        call: SweptCall::Sync,
        checks: SYNC_MERGE_CHECKS,
        served: &diverged.served(),
    })
    .await;
}

/// Where a sync that merges checks with dirty marks alone staged: as without them, and once more
/// before the merge stores the record of the dirty marks, which a stop at any later check before
/// the apply leaves.
const SYNC_MERGE_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/commit.rs", 38),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 10),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    carried: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/find.rs", 2),
        ("lore-revision/src/repository/prefetch.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
    ],
};

/// A sync whose staged changes hold dirty marks alone stops before the merge applies, and a stop
/// after the merge stores the marks it carries leaves them carried and changes nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_that_merges_carrying_dirty_marks_only_before_the_merge_applies() {
    let root = TempDir::new("lore-check-sweep-sync-merge-carrying-");
    let diverged = diverged_from_the_remote(root.path(), false).await;
    marked_dirty(&diverged.instance).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &diverged.instance,
        call: SweptCall::Sync,
        checks: SYNC_MERGE_CARRYING_CHECKS,
        served: &diverged.served(),
    })
    .await;
}

/// Where a sync whose merge stops on a conflict checks: before the apply, each taking a cancel,
/// where a sync whose merge commits checks, and at more checks of the three-way diff; and, where it
/// takes no cancel, in the realize of the apply, between the fragments of the file it writes, and as
/// it reads ahead of the commit: in the diff of the staged tree against the remote latest, before the
/// fetch of the blocks in which the two differ, and in the history weave of the staged tree, where the
/// weave of a merge that commits checks. The merge commits nothing.
const SYNC_MERGE_CONFLICT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 15),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 2),
        ("lore-revision/src/revision.rs", 4),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 20),
        ("lore-storage/src/defragment.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 1),
        ("lore-revision/src/revision.rs", 4),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 10),
    ],
    carried: &[],
};

/// A sync whose merge stops on a conflict stops before the merge applies, and from the apply on
/// leaves the merge in progress, as the sync run to its end does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_that_merges_with_a_conflict_before_the_merge_applies() {
    let root = TempDir::new("lore-check-sweep-sync-merge-conflict-");
    let diverged = diverged_from_the_remote(root.path(), true).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &diverged.instance,
        call: SweptCall::Sync,
        checks: SYNC_MERGE_CONFLICT_CHECKS,
        served: &diverged.served(),
    })
    .await;
}

/// Where a sync that merges on an instance with a link checks: as a sync that merges on an instance
/// with none, and at seven more checks in the commit of the merge, one of them before the link's
/// change its history weave takes, and one before the pair of blocks between which the directory and
/// the file the remote added, which hold each other's node IDs in the merged tree, take their
/// history, where it takes no cancel, and at five in the merge of the dependencies of the file it
/// merges, which another file depends on.
const SYNC_MERGE_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 45),
        ("lore-revision/src/dependency/lists.rs", 1),
        ("lore-revision/src/dependency/merge.rs", 3),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/counterpart.rs", 1),
        ("lore-revision/src/state/diff.rs", 10),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/find.rs", 3),
        ("lore-revision/src/history.rs", 1),
        ("lore-revision/src/repository/prefetch.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/sync.rs", 2),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    carried: &[],
};

/// A sync that merges on an instance with a link stops before the merge applies, and leaves the
/// link's row, pin and mount as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_that_merges_on_an_instance_with_a_link_before_the_merge_applies() {
    let root = TempDir::new("lore-check-sweep-sync-merge-link-");
    let diverged = diverged_from_the_remote_with_a_link(root.path()).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &diverged.instance,
        call: SweptCall::Sync,
        checks: SYNC_MERGE_LINK_CHECKS,
        served: &diverged.served(),
    })
    .await;
}
