// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of a sync and a branch switch that add or move a link, over the served remote.
//!
//! The instance is cloned from a remote serving a source instance and a linked repository
//! ([`served_source_and_linked`]). The source then commits, on its default branch, a link at
//! [`LINK`] pinned at the first revision of the linked repository, then the link moved to its
//! second revision; on [`OTHER_BRANCH`], made from the revision the instance cloned, two revisions
//! that make the same two changes; and on [`CHILD`], made from the latest of [`OTHER_BRANCH`], a
//! rewritten file. The links are added with branching disabled, as the served remote refuses to
//! create a branch. Each sweep starts
//! every run from a copy of an instance put where its call starts from, and stops the call at each
//! of its checks ([`super::sweep_change_at_each_check`]), as the checks in the linked tree share
//! their sites with those in the tree holding it. Every check of these calls takes a cancel. A
//! stopped call leaves what the sync's sweeps assert, the mount standing between the link's two
//! pins included. The new process of a sweep serves copies of the same repositories.
//!
//! Two sweeps switch to a branch only the remote holds: [`OTHER_BRANCH`], and [`CHILD`], whose
//! parent only the remote holds too. Such a switch reads the branch's latest through the remote's
//! metadata and takes the path of a branch the instance holds, so the remote answers that read, the
//! fourth query of the branch a switch by its ID makes, as a remote that can't be reached answers
//! it, and the switch takes the path that creates the branch locally. A create on that path finds
//! the branch at the remote and fails, so the remote answers the create's lookups of the branch's
//! ID and name as unreachable too: the sixth and seventh queries of the branch, and the second and
//! third of the parent. A switch that queries the branch once more or once less before its latest
//! read fails the run to its end. A stop at the check before a branch's create leaves the branch
//! absent from the local store, and every later stop leaves it created.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::test_util::BranchStep;

use super::super::add_and_commit_link;
use super::super::assert_completed_once;
use super::super::clone::LINK;
use super::super::clone::SourceAndLinked;
use super::super::clone::clone_args;
use super::super::clone::clone_with;
use super::super::clone::served_source_and_linked;
use super::super::copy_instance;
use super::super::create_branch;
use super::super::globals_at;
use super::super::latest_revision;
use super::super::move_link_pin;
use super::super::online_at;
use super::super::served_remote::Unreachable;
use super::super::stage_and_commit;
use super::super::switch;
use super::CopiedChange;
use super::OTHER_BRANCH;
use super::SweptCall;
use super::SweptRemote;
use super::held_locally;
use super::records;
use super::run_swept;
use super::sweep_change_at_each_check;
use super::sync_to;
use super::write;
use crate::call::test_support::recording_callback;

/// The branch the source makes from the latest of [`OTHER_BRANCH`].
const CHILD: &str = "child";

/// The source's revisions and branches, and the instance cloned before the source added the link.
struct Linked {
    /// The remote, and the source and the linked instance it serves.
    served: SourceAndLinked,
    /// The instance, on the source's default branch at the revision it cloned.
    cloned: PathBuf,
    /// The revisions of the source's default branch: the one cloned, the one that adds the link,
    /// and the one that moves it.
    main: [Hash; 3],
    /// [`OTHER_BRANCH`], and its revisions: the one that adds the link, and the one that moves it.
    other: (BranchId, [Hash; 2]),
    /// [`CHILD`], and its revision.
    child: (BranchId, Hash),
}

/// Commits on the source at `source` a link at [`LINK`], then the link moved to the second revision
/// of the linked repository, and answers the two revisions.
async fn add_and_move_link(source: &Path) -> [Hash; 2] {
    add_and_commit_link(source, LINK, true).await;
    let added = latest_revision(source).await;
    move_link_pin(source, LINK).await;
    stage_and_commit(source, "the link moved").await;
    [added, latest_revision(source).await]
}

/// The source, its remote and the instance under `root`, as [`Linked`] describes them.
async fn linked(root: &Path) -> Linked {
    let served = served_source_and_linked(root).await;
    let source = served.source.clone();
    let cloned = root.join("cloned");
    let (status, _events) =
        clone_with(&cloned, 0, false, &clone_args(&served.remote.url, None)).await;
    assert_eq!(status, 0, "clone the instance");
    let first = latest_revision(&source).await;

    let other = BranchId::from(uuid::Uuid::now_v7());
    create_branch(globals_at(&source), OTHER_BRANCH, Some(other)).await;
    switch(online_at(&source), OTHER_BRANCH).await;
    let on_other = add_and_move_link(&source).await;
    let child = BranchId::from(uuid::Uuid::now_v7());
    create_branch(globals_at(&source), CHILD, Some(child)).await;
    switch(online_at(&source), CHILD).await;
    write(&source, "dir0/file0.txt", b"on the child");
    stage_and_commit(&source, "child").await;
    let on_child = latest_revision(&source).await;
    switch(
        online_at(&source),
        lore_revision::branch::DEFAULT_DEFAULT_NAME,
    )
    .await;
    let [added, moved] = add_and_move_link(&source).await;
    Linked {
        served,
        cloned,
        main: [first, added, moved],
        other: (other, on_other),
        child: (child, on_child),
    }
}

/// A copy, at `name` under `root`, of the instance of `linked`, on which `calls` are then made
/// with no token, online, each of which succeeds.
async fn instance_after(root: &Path, name: &str, linked: &Linked, calls: &[SweptCall]) -> PathBuf {
    let instance = root.join(name);
    copy_instance(&linked.cloned, &instance).await;
    for call in calls {
        let (_events, callback) = recording_callback();
        assert_eq!(
            call.run(online_at(&instance), callback).await,
            0,
            "{call:?} succeeds"
        );
    }
    instance
}

/// A switch to [`OTHER_BRANCH`] at `revision`.
fn switch_to_other(revision: Hash) -> SweptCall {
    SweptCall::Switch {
        branch: OTHER_BRANCH,
        revision,
    }
}

/// A switch to the source's default branch at `revision`.
fn switch_to_main(revision: Hash) -> SweptCall {
    SweptCall::Switch {
        branch: lore_revision::branch::DEFAULT_DEFAULT_NAME,
        revision,
    }
}

/// The remote of `linked`, serving `sources`, as the sweeps reach it, answering the queries of
/// `unreachable` as unreachable.
fn reaching<'a>(
    linked: &'a Linked,
    sources: &'a [(&'a Path, &'a str)],
    unreachable: &'a [Unreachable],
) -> SweptRemote<'a> {
    SweptRemote {
        remote: &linked.served.remote,
        sources,
        unreachable,
    }
}

/// Where a sync or a branch switch that adds the link checks: before it sends the target and once
/// after its last change; in the walk of the diff of the two trees, before the subtree it takes and
/// once it finds none left; before it checks the link's change against the working tree, before it
/// writes it and before its consumer takes it; before each of the eight entries of the linked tree
/// it clones and once after the last entry of each of the tree's four directories; and before each
/// of the four fragments of the linked file of several fragments, and once it has reserved each
/// fragment's budget.
const ADDING_A_LINK_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/fs/realize.rs", 3),
    ("lore-revision/src/repository/clone.rs", 12),
    ("lore-revision/src/revision/sync.rs", 2),
    ("lore-revision/src/state/diff.rs", 2),
    ("lore-storage/src/defragment.rs", 8),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_adding_a_link_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-link-add-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-sync-link-add-run-",
        template: &linked.cloned,
        call: sync_to(linked.main[1]),
        checks: ADDING_A_LINK_CHECKS,
        remote: reaching(&linked, &sources, &[]),
        created: &[],
    })
    .await;
}

/// Where a sync or a branch switch that moves the link checks: before it sends the target and once
/// after its last change; in the walks of the diff of the two trees and of the link's two pins;
/// and before it checks the change of the file inside the link against the working tree, before it
/// writes it and before its consumer takes it.
const MOVING_A_LINK_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/fs/realize.rs", 3),
    ("lore-revision/src/revision/sync.rs", 2),
    ("lore-revision/src/state/diff.rs", 6),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_moving_a_link_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-link-move-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    let template = instance_after(
        root.path(),
        "with-link",
        &linked,
        &[sync_to(linked.main[1])],
    )
    .await;
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-sync-link-move-run-",
        template: &template,
        call: sync_to(linked.main[2]),
        checks: MOVING_A_LINK_CHECKS,
        remote: reaching(&linked, &sources, &[]),
        created: &[],
    })
    .await;
}

/// The instance of `linked` holding [`OTHER_BRANCH`] at its latest, after a switch there and back
/// to the default branch at the revision it cloned, at `name` under `root`, with `calls` then made.
async fn holding_other(root: &Path, name: &str, linked: &Linked, calls: &[SweptCall]) -> PathBuf {
    let mut made = vec![
        switch_to_other(linked.other.1[1]),
        switch_to_main(linked.main[0]),
    ];
    made.extend_from_slice(calls);
    instance_after(root, name, linked, &made).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_branch_switch_adding_a_link_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-switch-link-add-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    let template = holding_other(root.path(), "holding-other", &linked, &[]).await;
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-switch-link-add-run-",
        template: &template,
        call: switch_to_other(linked.other.1[0]),
        checks: ADDING_A_LINK_CHECKS,
        remote: reaching(&linked, &sources, &[]),
        created: &[],
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_branch_switch_moving_a_link_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-switch-link-move-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    let template = holding_other(
        root.path(),
        "holding-other",
        &linked,
        &[sync_to(linked.main[1])],
    )
    .await;
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-switch-link-move-run-",
        template: &template,
        call: switch_to_other(linked.other.1[1]),
        checks: MOVING_A_LINK_CHECKS,
        remote: reaching(&linked, &sources, &[]),
        created: &[],
    })
    .await;
}

/// The queries of `branch`, named `name`, the remote answers as unreachable for a switch by its ID
/// to it where only the remote holds it: the read of its latest, the fourth, and the create's
/// lookups of its ID and of its name, the sixth and the seventh.
fn unreachable_for_create(branch: BranchId, name: &str) -> Unreachable {
    Unreachable {
        branch,
        name: name.to_owned(),
        at: vec![4, 6, 7],
    }
}

/// The queries of `branch`, named `name`, the remote answers as unreachable for a switch to a child
/// of it where only the remote holds both: the create's lookups of its ID and of its name, its
/// second and third queries.
fn unreachable_for_parent_create(branch: BranchId, name: &str) -> Unreachable {
    Unreachable {
        branch,
        name: name.to_owned(),
        at: vec![2, 3],
    }
}

/// Where a switch to [`OTHER_BRANCH`], which only the remote holds, checks: before it creates the
/// branch locally, and then as [`ADDING_A_LINK_CHECKS`] says.
const SWITCH_TO_A_REMOTE_BRANCH_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/fs/realize.rs", 3),
    ("lore-revision/src/repository.rs", 1),
    ("lore-revision/src/repository/clone.rs", 12),
    ("lore-revision/src/revision/sync.rs", 2),
    ("lore-revision/src/state/diff.rs", 2),
    ("lore-storage/src/defragment.rs", 8),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_switch_to_a_branch_only_the_remote_holds_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-switch-remote-branch-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    let (other, [_, latest]) = linked.other;
    let unreachable = [unreachable_for_create(other, OTHER_BRANCH)];
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-switch-remote-branch-run-",
        template: &linked.cloned,
        call: SweptCall::SwitchToLatest {
            branch: other,
            latest,
        },
        checks: SWITCH_TO_A_REMOTE_BRANCH_CHECKS,
        remote: reaching(&linked, &sources, &unreachable),
        created: &[(other, 2)],
    })
    .await;
}

/// Where a switch to [`CHILD`], whose parent [`OTHER_BRANCH`] only the remote holds too, checks:
/// before it creates the parent locally and before it creates the child, and then as
/// [`ADDING_A_LINK_CHECKS`] says, with the checks of the rewritten file's change beside the link's:
/// before it checks it against the working tree, before it writes it and before its consumer takes
/// it, and in the walk of the diff.
const SWITCH_TO_A_REMOTE_CHILD_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/fs/realize.rs", 6),
    ("lore-revision/src/repository.rs", 2),
    ("lore-revision/src/repository/clone.rs", 12),
    ("lore-revision/src/revision/sync.rs", 2),
    ("lore-revision/src/state/diff.rs", 4),
    ("lore-storage/src/defragment.rs", 8),
];

/// A stop at the second check, the child's before its create, once the parent's create has run,
/// leaves the parent created and the child not, and the anchor as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_switch_whose_parent_only_the_remote_holds_too_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-switch-remote-child-");
    let linked = linked(root.path()).await;
    let sources = linked.served.served();
    let (child, latest) = linked.child;
    let unreachable = [
        unreachable_for_create(child, CHILD),
        unreachable_for_parent_create(linked.other.0, OTHER_BRANCH),
    ];
    sweep_change_at_each_check(CopiedChange {
        runs: "lore-check-sweep-switch-remote-child-run-",
        template: &linked.cloned,
        call: SweptCall::SwitchToLatest {
            branch: child,
            latest,
        },
        checks: SWITCH_TO_A_REMOTE_CHILD_CHECKS,
        remote: reaching(&linked, &sources, &unreachable),
        created: &[(linked.other.0, 2), (child, 3)],
    })
    .await;
}

/// A switch to [`OTHER_BRANCH`], which only the remote holds, cancelled as it creates the branch
/// locally, once it has claimed the branch's name, creates the branch whole, with the remote's
/// latest as its latest, and stops at the check after the create, before it sends the target of
/// its sync, leaving the anchor as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_cancelled_as_it_creates_a_branch_only_the_remote_holds_creates_it_whole() {
    let root = TempDir::new("lore-check-sweep-switch-remote-branch-create-");
    let linked = linked(root.path()).await;
    let (other, [_, latest]) = linked.other;
    let instance = instance_after(root.path(), "instance", &linked, &[]).await;
    let before = records(&instance).await;
    let unreachable = [unreachable_for_create(other, OTHER_BRANCH)];
    let remote = reaching(&linked, &[], &unreachable);
    let token = lore::cancel::create();
    let (steps, mut reached) = tokio::sync::mpsc::unbounded_channel();
    let resume = Arc::new(tokio::sync::Notify::new());
    let (events, callback) = recording_callback();
    let call = SweptCall::SwitchToLatest {
        branch: other,
        latest,
    };
    let switched = lore_revision::test_util::step_branch_writes(
        steps,
        resume.clone(),
        run_swept(&call, &instance, token, Some(&remote), callback),
    );
    let stepping = async {
        let mut cancelled = false;
        while let Some(step) = reached.recv().await {
            if step == BranchStep::CreateNameClaimed {
                lore::cancel::cancel(token);
                cancelled = true;
            }
            resume.notify_one();
        }
        cancelled
    };
    let (status, cancelled) = tokio::join!(switched, stepping);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    let sent = |kind: fn(&LoreEvent) -> bool| events.lock().unwrap().iter().any(kind);

    assert_eq!(
        (
            cancelled,
            status,
            sent(|event| matches!(event, LoreEvent::BranchSwitchBegin(_))),
            sent(|event| matches!(event, LoreEvent::RevisionSyncTarget(_))),
            held_locally(&instance, other).await,
            records(&instance).await
        ),
        (
            true,
            Cancelled.ffi_code(),
            true,
            false,
            Some(latest),
            before
        )
    );
}
