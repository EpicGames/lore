// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of commit and amend.
//!
//! Each run stages a change of every file of the instance, or names a message of its own, and makes
//! the call with a token. A call stopped before it publishes its revision completes as cancelled,
//! with `COMPLETE` and `END` once each, and leaves the current revision, the staged revision, the
//! branch's latest and the staged changes as they were, which they stay once the library's work
//! after the call has ended. The process carries on: a status with scan of a copy of the instance
//! at a path no call of this process opened reports what the instance reports, and the same call
//! made again with no token succeeds, on the instance and on the copy.
//!
//! An amend of a revision that another instance over the same store has committed on top of fails
//! as the branch advanced, and replaces that instance's revision where forced. An amend on a branch
//! with no local latest records the amended revision as the latest.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::BranchAdvanced;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreEventCallbackConfig;
use lore_revision::interface::LoreGlobalArgs;

use super::PASSES;
use super::assert_completed_once;
use super::by_file;
use super::clone::without_the_local_latest;
use super::copy_directory;
use super::distinct_sites;
use super::globals_at;
use super::globals_with_token;
use super::instance_with_changes;
use super::instances::clone_args;
use super::instances::shared_store_instance;
use super::instances::write_files;
use super::resolved_revision;
use super::stage_and_commit;
use crate::call::test_support::recording_callback;

/// The files of the instance of [`instance_with_changes`].
const FILES: [&str; 4] = [
    "dir0/file0.txt",
    "dir1/file1.txt",
    "dir2/file2.txt",
    "dir3/file3.txt",
];

/// What a status reports of an instance: its branch, its current and staged revisions, the
/// branch's local latest, and each changed file with its action and whether it is staged.
#[derive(Debug, PartialEq, Eq)]
struct Reported {
    branch: BranchId,
    revision: Hash,
    staged: Hash,
    local_latest: Hash,
    files: BTreeSet<(String, u32, bool)>,
}

/// What a status of the instance at `root` reports, with a scan where `scan`.
async fn reported(root: &Path, scan: bool) -> Reported {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(
        globals_at(root),
        lore::repository::LoreRepositoryStatusArgs {
            staged: 0,
            scan: u8::from(scan),
            check_dirty: 0,
            reset: 0,
            sync_point: 0,
            revision_only: 0,
            count: 0,
            paths: LoreArray::default(),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "the status of {}", root.display());
    let mut reported = Reported {
        branch: BranchId::default(),
        revision: Hash::default(),
        staged: Hash::default(),
        local_latest: Hash::default(),
        files: BTreeSet::new(),
    };
    for event in events.lock().unwrap().iter() {
        match event {
            LoreEvent::RepositoryStatusRevision(data) => {
                reported.branch = data.branch;
                reported.revision = data.revision;
                reported.staged = data.revision_staged;
                reported.local_latest = data.revision_local;
            }
            LoreEvent::RepositoryStatusFile(data) => {
                reported.files.insert((
                    data.path.to_string(),
                    data.action as u32,
                    data.flag_staged != 0,
                ));
            }
            _ => {}
        }
    }
    reported
}

/// Writes `content` to every file of the instance at `root` and stages them.
async fn stage_changes(root: &Path, content: &str) {
    for file in FILES {
        std::fs::write(root.join(file), content).expect("change a file");
    }
    let staged = lore::file::stage(
        globals_at(root),
        lore::file::LoreFileStageArgs {
            paths: LoreArray::from(vec![LoreString::from_str(".")].into_boxed_slice()),
            case_change: 0,
            scan: 1,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "stage the files");
}

/// The commit of what the instance at `root` holds staged, carrying `token`.
fn commit(
    root: &Path,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    lore::revision::commit(
        globals_with_token(root, token),
        lore::revision::LoreRevisionCommitArgs {
            message: "swept".into(),
            ..Default::default()
        },
        callback,
    )
}

/// The amend of the latest revision of the instance at `root` with `message`, carrying `token`.
fn amend(
    root: &Path,
    token: u32,
    message: &str,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    lore::revision::amend(
        globals_with_token(root, token),
        lore::revision::LoreRevisionAmendArgs {
            message: message.into(),
        },
        callback,
    )
}

/// Waits for the work the library runs after the calls on the instance at `root`, such as the flush
/// after a commit, so that a copy of the instance reads it as it rests.
async fn settled(root: &Path) {
    let flushed = lore::repository::flush(
        globals_at(root),
        lore::repository::LoreRepositoryFlushArgs {},
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush of the library's work");
}

/// Asserts what a call stopped as cancelled left on the instance at `root`, as `before` reported
/// it: the status reports the same once the call completed and once the library's work after it
/// has ended. Then carries on: a status with scan of a copy at `copy`, which no call of this
/// process opened, reports what the instance reports, and `again`, the call made again with no
/// token, succeeds on both.
async fn assert_left_and_carry_on<Again, Fut>(
    root: &Path,
    copy: &Path,
    before: &Reported,
    again: Again,
) where
    Again: Fn(&Path) -> Fut,
    Fut: Future<Output = i32>,
{
    assert_eq!(
        &reported(root, false).await,
        before,
        "the call left nothing"
    );
    settled(root).await;
    assert_eq!(
        &reported(root, false).await,
        before,
        "nothing of the call runs after it completed"
    );
    copy_directory(root, copy);
    assert_eq!(
        reported(copy, true).await,
        reported(root, true).await,
        "a copy no call of this process opened reports what the instance reports"
    );
    assert_eq!(again(root).await, 0, "the call made again");
    assert_eq!(again(copy).await, 0, "the call made again on the copy");
    assert_eq!(
        reported(copy, false).await.files,
        reported(root, false).await.files,
        "the call made again leaves the copy as it leaves the instance"
    );
}

/// Where a commit of the four files of [`instance_with_changes`] checks run to its end: at its
/// start, before it checks the staged links; before it loads the staged and current states to
/// commit them; in the walk, before each child of the root and of each of its four directories and
/// once each finds none left, thirteen times; before each of the four files the fragmenting takes;
/// before the rehash; in the history weave, before each change the commit it is made on recorded,
/// the four files and their four directories; and before it saves the revision's state.
const COMMIT_CHECKS: &[(&str, usize)] =
    &[("lore-revision/src/commit.rs", 1 + 1 + 13 + 4 + 1 + 8 + 1)];

/// Sweeps the commit of a change of every file: each stopped commit completes as cancelled and
/// leaves the instance as [`assert_left_and_carry_on`] asserts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_commit_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-commit-");
    let copies = TempDir::new("lore-check-sweep-commit-copies-");
    instance_with_changes(root.path()).await;
    stage_changes(root.path(), "connected").await;
    assert_eq!(commit(root.path(), 0, None).await, 0, "the commit succeeds");

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    stage_changes(root.path(), "counted").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    assert_eq!(
        lore_revision::test_util::open_connected(commit(root.path(), token, callback)).await,
        0
    );
    end_sweep(&counting);
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        COMMIT_CHECKS
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the commit checks where it is documented to"
    );
    let sites = distinct_sites(&counted);

    let mut stopped = BTreeSet::new();
    let mut round = 0;
    for _ in 0..PASSES {
        for (site, &location) in &sites {
            if stopped.contains(site) {
                continue;
            }
            stage_changes(root.path(), &format!("round {round}")).await;
            let before = reported(root.path(), false).await;
            let sweep = start_sweep_at(&within, location);
            let (events, callback) = recording_callback();
            let status = commit(root.path(), token, callback).await;
            end_sweep(&sweep);
            assert_completed_once(&events, status);
            if let Some(site) = sweep.stopped_at() {
                stopped.insert(site.to_string());
                assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
                assert_left_and_carry_on(
                    root.path(),
                    &copies.path().join(format!("copy-{round}")),
                    &before,
                    |root| commit(root, 0, None),
                )
                .await;
            } else {
                assert_eq!(status, 0, "a commit not stopped commits");
            }
            round += 1;
        }
        if stopped.len() == sites.len() {
            break;
        }
    }
    lore::cancel::destroy(token);
    let never: Vec<_> = sites
        .keys()
        .filter(|site| !stopped.contains(*site))
        .collect();
    assert!(never.is_empty(), "never stopped at {never:#?}");
}

/// Where an amend checks run to its end: before it loads the current revision's state.
const AMEND_CHECKS: &[(&str, usize)] = &[("lore-revision/src/revision/amend.rs", 1)];

/// Sweeps the amend of the latest revision: each stopped amend completes as cancelled and leaves
/// the instance as [`assert_left_and_carry_on`] asserts, its latest revision with the message it
/// had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_amend_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-amend-");
    let copies = TempDir::new("lore-check-sweep-amend-copies-");
    instance_with_changes(root.path()).await;
    assert_eq!(amend(root.path(), 0, "connected", None).await, 0);

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    assert_eq!(
        lore_revision::test_util::open_connected(amend(root.path(), token, "counted", callback))
            .await,
        0
    );
    end_sweep(&counting);
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        AMEND_CHECKS
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the amend checks where it is documented to"
    );

    for (round, (site, location)) in distinct_sites(&counted).into_iter().enumerate() {
        let before = reported(root.path(), false).await;
        let sweep = start_sweep_at(&within, location);
        let (events, callback) = recording_callback();
        let status = amend(root.path(), token, &format!("stopped {round}"), callback).await;
        end_sweep(&sweep);
        assert_completed_once(&events, status);
        assert_eq!(
            sweep.stopped_at().map(ToString::to_string).as_ref(),
            Some(&site)
        );
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
        let message = format!("after a stop {round}");
        assert_left_and_carry_on(
            root.path(),
            &copies.path().join(format!("copy-{round}")),
            &before,
            |root| amend(root, 0, &message, None),
        )
        .await;
    }
    lore::cancel::destroy(token);
}

/// Two instances of one repository on one branch over the shared store in `dir`: the first at
/// `dir/first`, and the second, cloned from it at `dir/second`, which commits on top of the
/// revision the first has current. Answers the paths of the first and the second.
async fn advanced_by_another_instance(dir: &Path) -> (PathBuf, PathBuf) {
    let first = dir.join("first");
    let second = dir.join("second");
    shared_store_instance(&first, &dir.join("store")).await;
    let cloned =
        lore::repository::instance_clone(globals_at(&first), clone_args(&second), None).await;
    assert_eq!(cloned, 0, "clone a second instance of the repository");
    write_files(&second, "committed by the second instance");
    stage_and_commit(&second, "second instance").await;
    (first, second)
}

/// The parent of `revision`, as the instance at `root` resolves it.
async fn parent_of(root: &Path, revision: Hash) -> Hash {
    resolved_revision(root, &format!("{revision}~1")).await
}

/// An amend on an instance whose revision another instance over the same store has committed on
/// top of fails as the branch advanced, before it writes anything: the branch's latest stays the
/// other instance's revision, and what each instance reports stays as it was. Once a sync has
/// taken the latest, the amend made again amends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_amend_over_a_branch_another_instance_advanced_fails_as_advanced() {
    let dir = TempDir::new("lore-amend-advanced-");
    let (first, second) = advanced_by_another_instance(dir.path()).await;
    let before = (
        reported(&first, false).await,
        reported(&second, false).await,
    );
    assert_eq!(
        before.0.local_latest, before.1.revision,
        "the second instance's revision is the latest"
    );
    assert_ne!(before.0.revision, before.0.local_latest);

    assert_eq!(
        amend(&first, 0, "amended", None).await,
        BranchAdvanced::SYNC.ffi_code()
    );
    assert_eq!(
        (
            reported(&first, false).await,
            reported(&second, false).await
        ),
        before,
        "the refused amend left nothing"
    );

    let synced = lore::revision::sync(
        globals_at(&first),
        lore::revision::LoreRevisionSyncArgs::default(),
        None,
    )
    .await;
    assert_eq!(synced, 0, "the sync to the latest");
    assert_eq!(amend(&first, 0, "amended after the sync", None).await, 0);
    let after = reported(&first, false).await;
    assert_eq!(after.revision, after.local_latest);
    assert_eq!(
        parent_of(&first, after.revision).await,
        before.0.revision,
        "the amend replaces the second instance's revision"
    );
}

/// A forced amend on an instance whose revision another instance over the same store has committed
/// on top of amends the revision the instance has current, and replaces the latest with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_amend_over_a_branch_another_instance_advanced_replaces_the_latest() {
    let dir = TempDir::new("lore-amend-advanced-forced-");
    let (first, _second) = advanced_by_another_instance(dir.path()).await;
    let before = reported(&first, false).await;

    let forced = lore::revision::amend(
        LoreGlobalArgs {
            force: 1,
            ..globals_at(&first)
        },
        lore::revision::LoreRevisionAmendArgs {
            message: "amended".into(),
        },
        None,
    )
    .await;
    assert_eq!(forced, 0, "the forced amend");
    let after = reported(&first, false).await;
    assert_eq!(after.revision, after.local_latest);
    assert_eq!(
        parent_of(&first, after.revision).await,
        parent_of(&first, before.revision).await,
        "the amend replaces the revision the instance had current"
    );
}

/// An amend on an instance whose branch has no local latest amends the revision the instance has
/// current and records the amended revision as the latest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_amend_where_the_branch_has_no_local_latest_records_the_amended_revision() {
    let root = TempDir::new("lore-amend-no-local-latest-");
    instance_with_changes(root.path()).await;
    let before = reported(root.path(), false).await;
    without_the_local_latest(root.path(), before.branch).await;
    assert_eq!(
        reported(root.path(), false).await.local_latest,
        Hash::default()
    );

    assert_eq!(amend(root.path(), 0, "amended", None).await, 0);
    let after = reported(root.path(), false).await;
    assert_eq!(after.revision, after.local_latest);
    assert_eq!(
        parent_of(root.path(), after.revision).await,
        parent_of(root.path(), before.revision).await,
        "the amend replaces the revision the instance had current"
    );
}

/// The token [`cancel_at_the_committed_revision`] cancels.
static CANCELLED_ONCE_PUBLISHED: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn cancel_at_the_committed_revision(event: &LoreEvent, _user_context: u64) {
    if matches!(event, LoreEvent::RevisionCommitRevision(_)) {
        lore::interface::lore_cancel(CANCELLED_ONCE_PUBLISHED.load(Ordering::Acquire));
    }
}

/// A commit sends its revision once the revision is the branch's latest and current, so a cancel
/// from the callback that receives it arrives in the stretch that takes none: the commit succeeds,
/// and the revision is current with nothing left staged.
#[test]
fn a_cancel_once_commit_published_its_revision_leaves_it_committed() {
    let root = TempDir::new("lore-check-sweep-commit-published-");
    let before = lore::runtime().block_on(async {
        instance_with_changes(root.path()).await;
        stage_changes(root.path(), "published").await;
        reported(root.path(), false).await
    });
    let token = lore::interface::lore_cancel_token_create();
    CANCELLED_ONCE_PUBLISHED.store(token, Ordering::Release);
    let status = lore::interface::lore_revision_commit(
        &globals_with_token(root.path(), token),
        &lore::revision::LoreRevisionCommitArgs {
            message: "published".into(),
            ..Default::default()
        },
        LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_at_the_committed_revision),
        },
    );
    assert!(
        lore::cancel::find(token).is_some_and(|cancellation| cancellation.is_cancelled()),
        "the token is cancelled"
    );
    lore::interface::lore_cancel_token_destroy(token);
    assert_eq!(status, 0);
    let after = lore::runtime().block_on(reported(root.path(), false));
    assert_ne!(after.revision, before.revision, "the revision is current");
    assert_eq!(
        after.local_latest, after.revision,
        "the revision is the latest"
    );
    assert_eq!(after.staged, Hash::default(), "nothing is left staged");
}

/// A commit and an amend on an instance whose config names a virtual file system take no cancel:
/// no check or wait of their calls is counted, whatever they complete with, where the same commit
/// on the instance as it is counts its checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_or_an_amend_on_a_virtual_instance_takes_no_cancel() {
    let root = TempDir::new("lore-check-sweep-commit-virtual-");
    instance_with_changes(root.path()).await;
    stage_changes(root.path(), "virtual").await;
    let config = root.path().join(".lore").join("config.toml");
    let ordinary = std::fs::read_to_string(&config).expect("read the config");
    let virtual_config = format!("{ordinary}\n[vfs]\nvfs_type = \"Swfs\"\n");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    std::fs::write(&config, &virtual_config).expect("name a virtual file system");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = lore::revision::commit_local(
        globals_with_token(root.path(), token),
        lore::revision::LoreRevisionCommitArgs {
            message: "virtual".into(),
            ..Default::default()
        },
        callback,
    )
    .await;
    end_sweep(&counting);
    assert_completed_once(&events, status);
    assert!(counting.sites().is_empty(), "no check or wait is counted");
    assert_ne!(status, Cancelled.ffi_code());

    std::fs::write(&config, &ordinary).expect("name no virtual file system");
    let counting = start_sweep(&within, 0);
    let committed = lore::revision::commit_local(
        globals_with_token(root.path(), token),
        lore::revision::LoreRevisionCommitArgs {
            message: "ordinary".into(),
            ..Default::default()
        },
        None,
    )
    .await;
    end_sweep(&counting);
    assert_eq!(committed, 0);
    assert!(
        !counting.sites().is_empty(),
        "the ordinary instance's commit checks"
    );

    std::fs::write(&config, &virtual_config).expect("name a virtual file system");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = lore::revision::amend_local(
        globals_with_token(root.path(), token),
        lore::revision::LoreRevisionAmendArgs {
            message: "virtual".into(),
        },
        callback,
    )
    .await;
    end_sweep(&counting);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert!(counting.sites().is_empty(), "no check or wait is counted");
    assert_ne!(status, Cancelled.ffi_code());
}
