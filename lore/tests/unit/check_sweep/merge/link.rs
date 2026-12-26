// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of the merge family on an instance with a link, over the served remote.
//!
//! The instance holds a link at [`LINK`] that follows its branch, and is the source of a served
//! remote that serves its repository and the linked one; its calls reach that remote, as a link's
//! merge reads the linked repository's branches there. Each run starts from a copy of the instance,
//! and each stop leaves what the sweeps of the merge family assert ([`super::stop_merge`]): a call
//! stopped where it takes a cancel leaves the link rows, the pins and the files of the mount as
//! they were. The checks in the linked repository's tree share their sites with those in the tree
//! holding it, so each sweep stops the call at each of its checks
//! ([`super::sweep_merge_at_each_check`]). The new process of a sweep serves copies of the same
//! repositories.

use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;

use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_revision::interface::LoreGlobalArgs;

use super::super::add_and_commit_link;
use super::super::clone::create_args;
use super::super::copy_directory;
use super::super::create_branch;
use super::super::flushed;
use super::super::globals_at;
use super::super::name_the_remote_at;
use super::super::online_at;
use super::super::served_remote::ServedRemote;
use super::super::served_remote::serve;
use super::super::stage_and_commit;
use super::super::stage_and_commit_with;
use super::super::switch;
use super::super::write;
use super::BOTH;
use super::Checks;
use super::FEATURE;
use super::LINK;
use super::MergeSweep;
use super::Stopped;
use super::SweptCall;
use super::sweep_merge_at_each_check;
use super::write_base;
use super::write_feature_changes;
use super::write_main_changes;

/// Where the merged branch holds the work it brings to the linked repository.
#[derive(Clone, Copy, PartialEq)]
enum LinkWork {
    /// A change inside the link's mount, committed on the instance's merged branch, which pins the
    /// link at the linked revision it commits.
    InTheMount,
    /// A revision of the linked repository's own branch of the merged branch, which the instance's
    /// merged branch does not pin.
    OnTheLinkedBranch,
}

/// An instance with a link ([`instance_with_link`]) and the remote serving it.
struct InstanceWithLink {
    _remote: ServedRemote,
    /// The instance, the source of the remote's first repository.
    instance: PathBuf,
    /// The instance of the linked repository, the source of the remote's second repository.
    linked: PathBuf,
    /// A copy of the instance of the linked repository made before it held a branch of the
    /// merged branch.
    unbranched: PathBuf,
}

impl InstanceWithLink {
    /// The repositories the remote serves, as [`MergeSweep::served`] names them.
    fn served(&self) -> [(&Path, &str); 2] {
        [(&self.instance, "source"), (&self.linked, "linked")]
    }

    /// The repositories of a remote whose linked repository holds no branch of [`FEATURE`]: the
    /// instance's, and that of the copy of the linked repository made before it held one.
    fn served_without_the_linked_branch(&self) -> [(&Path, &str); 2] {
        [(&self.instance, "source"), (&self.unbranched, "linked")]
    }
}

/// An instance at `root` of a repository named `linked`, created offline, whose revision holds a
/// few files, and which then holds a branch of the ID `feature`, named [`FEATURE`], with `work` on
/// it where `work` says. A copy of it made before the branch is left at `unbranched`.
async fn linked_instance(root: &Path, unbranched: &Path, feature: BranchId, work: LinkWork) {
    let created = lore::repository::create(globals_at(root), create_args("linked"), None).await;
    assert_eq!(created, 0, "create the linked repository");
    write(root, "src/linked0.txt", "linked 0");
    write(root, "src/linked1.txt", "linked 1");
    write(root, "docs/linked.txt", "linked docs");
    stage_and_commit(root, "the linked files").await;
    flushed(root).await;
    copy_directory(root, unbranched);
    create_branch(globals_at(root), FEATURE, Some(feature)).await;
    if work == LinkWork::OnTheLinkedBranch {
        switch(globals_at(root), FEATURE).await;
        write(root, "src/linked0.txt", "linked feature 0");
        write(root, "src/added.txt", "linked feature added");
        stage_and_commit(root, "the linked feature").await;
        switch(
            globals_at(root),
            lore_revision::branch::DEFAULT_DEFAULT_NAME,
        )
        .await;
    }
    flushed(root).await;
}

/// An instance under `root` whose default branch and [`FEATURE`] each changed files of its own
/// after the revision [`FEATURE`] was made from, as those of [`super::diverged_instance`] do, and
/// which links, at [`LINK`], the first revision of a linked repository
/// ([`linked_instance`]), with the remote serving both. With `conflicting`, both branches changed
/// [`BOTH`]. The linked repository holds a branch of [`FEATURE`]'s ID, so the branch's create
/// reuses it and a merge of [`FEATURE`] finds the link eligible.
///
/// The instance's own changes are committed offline, and a change inside the mount through the
/// remote, as an offline commit of it fails, with the payloads it writes kept in the instance's
/// store, as the served remote keeps none of what it is sent.
async fn instance_with_link(root: &Path, conflicting: bool, work: LinkWork) -> InstanceWithLink {
    let instance = root.join("instance");
    let linked = root.join("linked");
    let unbranched = root.join("unbranched");
    let feature = BranchId::from(uuid::Uuid::now_v7());
    let created =
        lore::repository::create(globals_at(&instance), create_args("source"), None).await;
    assert_eq!(created, 0, "create the instance");
    write_base(&instance);
    stage_and_commit(&instance, "base").await;
    linked_instance(&linked, &unbranched, feature, work).await;
    let remote = serve(&[(&instance, "source"), (&linked, "linked")]).await;
    name_the_remote_at(&instance, &remote.server);
    add_and_commit_link(&instance, LINK, false).await;
    create_branch(online_at(&instance), FEATURE, Some(feature)).await;
    switch(online_at(&instance), FEATURE).await;
    write_feature_changes(&instance, conflicting);
    stage_and_commit(&instance, "feature").await;
    if work == LinkWork::InTheMount {
        write(
            &instance,
            &format!("{LINK}/src/linked0.txt"),
            "linked feature 0",
        );
        write(
            &instance,
            &format!("{LINK}/src/added.txt"),
            "linked feature added",
        );
        stage_and_commit_with(
            LoreGlobalArgs {
                cache: 1,
                ..online_at(&instance)
            },
            "feature in the link",
        )
        .await;
    }
    switch(
        online_at(&instance),
        lore_revision::branch::DEFAULT_DEFAULT_NAME,
    )
    .await;
    write_main_changes(&instance, conflicting);
    stage_and_commit(&instance, "main").await;
    InstanceWithLink {
        _remote: remote,
        instance,
        linked,
        unbranched,
    }
}

/// Runs `call` with no token on the instance at `root`, online, which succeeds.
async fn made_online(root: &Path, call: SweptCall) {
    let status = call.run(online_at(root), None).await;
    assert_eq!(status, 0, "{call:?}");
}

/// Where a merge of every link that merges the link checks: before the apply, each taking a cancel,
/// in the merged branch's history, the search for the common ancestor and the three-way diff, at
/// the check before the links' skip events, in the searches of the linked repository's history,
/// in the history walks and three-way diffs of the linked repository's merge, and at the check
/// before the apply; and, where it takes no cancel, in the search for the common ancestor and the
/// diffs of the linked repository's merge it writes, in the realize of that merge in the mount and
/// of the apply, between the fragments of the file it writes, and in the commit it makes, the
/// fragments of the file it commits and its history weave included.
const MERGE_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 19),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/commit.rs", 51),
        ("lore-revision/src/find.rs", 2),
        ("lore-revision/src/fs/realize.rs", 18),
        ("lore-revision/src/revision.rs", 4),
        ("lore-revision/src/state/diff.rs", 32),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 15),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/find.rs", 2),
        ("lore-revision/src/revision.rs", 3),
        ("lore-revision/src/state/diff.rs", 22),
    ],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_merging_a_link_before_it_applies() {
    let root = TempDir::new("lore-check-sweep-merge-link-");
    let linked = instance_with_link(root.path(), false, LinkWork::InTheMount).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeStart {
            ignore_links: false,
            no_commit: false,
        },
        checks: MERGE_LINK_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// Where a merge of the link alone checks: before the apply, each taking a cancel, in the search
/// for the common ancestor and the three-way diff of the linked repository's merge, made twice, and
/// at the check before the apply; and, where it takes no cancel, in the search for the common
/// ancestor and the diffs of the merge it writes, in its realize in the mount, and in the commit it
/// makes, its history weave included.
const MERGE_LINK_ALONE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 12),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 36),
        ("lore-revision/src/fs/realize.rs", 10),
        ("lore-revision/src/revision.rs", 3),
        ("lore-revision/src/state/diff.rs", 22),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 8),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 2),
        ("lore-revision/src/state/diff.rs", 12),
    ],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_of_a_link_alone_before_it_applies() {
    let root = TempDir::new("lore-check-sweep-merge-link-alone-");
    let linked = instance_with_link(root.path(), false, LinkWork::OnTheLinkedBranch).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeLink { no_commit: false },
        checks: MERGE_LINK_ALONE_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// Names, as the remote of the instance of `linked`, a remote serving the repositories of
/// [`InstanceWithLink::served_without_the_linked_branch`], so that a merge of [`FEATURE`] finds the
/// link out of reach, and answers that remote.
async fn without_the_linked_branch(linked: &InstanceWithLink) -> ServedRemote {
    let remote = serve(&linked.served_without_the_linked_branch()).await;
    name_the_remote_at(&linked.instance, &remote.server);
    remote
}

/// Asserts that `skipped`, how many links the call run to its end reported skipped, is one, and
/// that each of `stops`, the stops at the places of `counted` in the order counted, up to the first
/// place in `merge.rs` reports no link skipped, and each after it reports one: the call checks
/// there just before it reports the links it skips.
fn assert_skipped_after_the_check(
    counted: &[&'static Location<'static>],
    stops: &[Stopped],
    skipped: usize,
) {
    assert_eq!(
        skipped, 1,
        "links reported skipped by the call run to its end"
    );
    let check = counted
        .iter()
        .position(|site| site.file().replace('\\', "/") == "lore-revision/src/branch/merge.rs")
        .expect("the check before the skip events");
    for (index, stop) in stops.iter().enumerate() {
        assert_eq!(
            stop.skipped,
            usize::from(index > check),
            "links reported skipped by the call stopped at {}",
            stop.site
        );
    }
}

/// Where a merge of every link that skips the link checks: in the merged branch's history, the
/// search for the common ancestor and the three-way diff, at the check before the links' skip
/// events and at the one before the apply, each taking a cancel; and, where it takes no cancel, in
/// the realize of the apply, between the fragments of the file it writes, and in the commit it
/// makes, the fragments of the file it commits and its history weave included.
const MERGE_SKIPPING_A_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 7),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/commit.rs", 28),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 10),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 7),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 10),
    ],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_skipping_a_link_out_of_reach_before_it_reports_it() {
    let root = TempDir::new("lore-check-sweep-merge-link-skipped-");
    let linked = instance_with_link(root.path(), false, LinkWork::InTheMount).await;
    let _remote = without_the_linked_branch(&linked).await;
    let (counted, stops, skipped) = sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeStart {
            ignore_links: false,
            no_commit: false,
        },
        checks: MERGE_SKIPPING_A_LINK_CHECKS,
        served: &linked.served_without_the_linked_branch(),
    })
    .await;
    assert_skipped_after_the_check(&counted, &stops, skipped);
}

/// Where a merge of the link alone checks that skips it: once before it reports it skipped.
const MERGE_LINK_ALONE_SKIPPED_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 1)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_of_a_link_alone_out_of_reach_before_it_reports_it() {
    let root = TempDir::new("lore-check-sweep-merge-link-alone-skipped-");
    let linked = instance_with_link(root.path(), false, LinkWork::OnTheLinkedBranch).await;
    let _remote = without_the_linked_branch(&linked).await;
    let (counted, stops, skipped) = sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeLink { no_commit: false },
        checks: MERGE_LINK_ALONE_SKIPPED_CHECKS,
        served: &linked.served_without_the_linked_branch(),
    })
    .await;
    assert_skipped_after_the_check(&counted, &stops, skipped);
}

/// Where the abort of every link's merge, made after a merge of the link alone, checks: before it
/// aborts the merges of the links alone; where it takes no cancel, before the first write of the
/// link's abort, the diff and the realize it rolls the link back with, and its unstage of the link.
const ABORT_LINK_ALONE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/file/unstage.rs", 4),
        ("lore-revision/src/fs/realize.rs", 5),
        ("lore-revision/src/state/diff.rs", 4),
    ],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_abort_after_a_merge_of_a_link_alone_before_it_writes() {
    let root = TempDir::new("lore-check-sweep-merge-abort-link-alone-");
    let linked = instance_with_link(root.path(), false, LinkWork::OnTheLinkedBranch).await;
    made_online(&linked.instance, SweptCall::MergeLink { no_commit: true }).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeAbort,
        checks: ABORT_LINK_ALONE_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// Where the abort of the link's merge alone, made after a merge of the link alone, checks: before
/// its first write; where it takes no cancel, the diff and the realize it rolls the link back with
/// and its unstage of the link.
const ABORT_OF_THE_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/file/unstage.rs", 4),
        ("lore-revision/src/fs/realize.rs", 5),
        ("lore-revision/src/state/diff.rs", 4),
    ],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_abort_of_the_link_alone_before_it_writes() {
    let root = TempDir::new("lore-check-sweep-merge-abort-of-the-link-");
    let linked = instance_with_link(root.path(), false, LinkWork::OnTheLinkedBranch).await;
    made_online(&linked.instance, SweptCall::MergeLink { no_commit: true }).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeAbortLink,
        checks: ABORT_OF_THE_LINK_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// An instance under `root` with a merge of every link of [`FEATURE`] left in progress by the
/// conflict in [`BOTH`], whose link's merge is staged.
async fn merging_a_link(root: &Path) -> InstanceWithLink {
    let linked = instance_with_link(root, true, LinkWork::InTheMount).await;
    made_online(
        &linked.instance,
        SweptCall::MergeStart {
            ignore_links: false,
            no_commit: true,
        },
    )
    .await;
    linked
}

/// Where an abort of a merge of every link that merged the link checks: before its first write;
/// where it takes no cancel, in the diffs and the realizes it rolls the link and the instance's
/// repository back with, at the check of the repository's own abort, which runs inside that
/// stretch, and between the fragments of the file it writes back.
const ABORT_MERGED_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/fs/realize.rs", 15),
        ("lore-revision/src/state/diff.rs", 10),
        ("lore-storage/src/defragment.rs", 20),
    ],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_abort_of_a_merged_link_before_it_writes() {
    let root = TempDir::new("lore-check-sweep-merge-abort-link-");
    let linked = merging_a_link(root.path()).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeAbort,
        checks: ABORT_MERGED_LINK_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// Where a restart of the conflict of a merge that merged the link checks: in the merged branch's
/// history, the search for the common ancestor, the three-way diff and the history walk of the
/// conflict, and at the check before the apply, each taking a cancel; and, where it takes no
/// cancel, in the realize of the apply.
const RESTART_MERGED_LINK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 7),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/fs/realize.rs", 2),
        ("lore-revision/src/revision.rs", 2),
        ("lore-revision/src/state/diff.rs", 14),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 7),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 2),
        ("lore-revision/src/state/diff.rs", 14),
    ],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_restart_beside_a_merged_link_before_it_applies() {
    let root = TempDir::new("lore-check-sweep-merge-restart-link-");
    let linked = merging_a_link(root.path()).await;
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeRestart,
        checks: RESTART_MERGED_LINK_CHECKS,
        served: &linked.served(),
    })
    .await;
}

/// Where a resolve of the conflict of a merge that merged the link checks: once before it reads
/// the files it resolves.
const RESOLVE_MERGED_LINK_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 1)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_resolve_beside_a_merged_link_before_it_resolves() {
    let root = TempDir::new("lore-check-sweep-merge-resolve-link-");
    let linked = merging_a_link(root.path()).await;
    write(&linked.instance, BOTH, "resolved 0");
    sweep_merge_at_each_check(MergeSweep {
        template: &linked.instance,
        call: SweptCall::MergeResolve,
        checks: RESOLVE_MERGED_LINK_CHECKS,
        served: &linked.served(),
    })
    .await;
}
