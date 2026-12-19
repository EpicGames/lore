// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps that stop the calls of the merge family at each place they can stop, and what each
//! stop leaves.
//!
//! The instance holds a revision on its default branch and a branch made from it, and each branch
//! then changes files of its own; in the instance with a conflict, both change one file. Each sweep
//! puts an instance where its call starts from with no token, then starts each run from a copy of
//! it, makes the swept call with a token, and stops it once at each site where it checks or waits.
//! A call stopped where it takes a cancel completes as cancelled and leaves the instance's records
//! and working tree as they were before it; a merge, cherry-pick or revert whose staged changes
//! hold dirty marks alone, stopped after it stores the record of the marks it carries to its
//! commit, leaves that record too. A call stopped where it takes no cancel, and a call not stopped,
//! completes with its own status and leaves what the call leaves run to its end. Nothing of the
//! call changes the instance once it has completed.
//!
//! After each run the process carries on with a fixed set of calls: a status with scan, the swept
//! call with no token, the listing of the working tree, a status with scan, the abort of a merge
//! left in progress, and a stage and commit of a new file. A new process makes the same calls on a
//! copy of the instance taken where the run left it, and each call reports there what it reports in
//! this process. After a cancelled run, the swept call made again succeeds.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::errors::UnhandledError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;

use super::PASSES;
use super::assert_completed_once;
use super::by_file;
use super::copy_directory;
use super::digests;
use super::distinct_sites;
use super::flushed;
use super::globals_at;
use super::globals_with_token;
use super::stage_and_commit;
use super::working_tree;
use super::write;
use crate::call::test_support::recording_callback;

/// The branch the sweeps merge into the default branch.
const FEATURE: &str = "feature";
/// The file both branches change in the instance with a conflict.
const BOTH: &str = "dir0/file0.txt";
/// The file of several fragments the branch the sweeps merge rewrites, and its size: past the size
/// from which a file is stored as a list of fragments, so that writing it checks between them.
const LISTED: &str = "listed.bin";
const LISTED_SIZE: usize = 640 * 1024;
/// The variables naming, to a new process of this binary, the instance it carries on in, the call
/// it makes, and the file it writes what its calls report to.
const NEW_PROCESS_INSTANCE: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_INSTANCE";
const NEW_PROCESS_CALL: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_CALL";
const NEW_PROCESS_REPORT: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_REPORT";
/// The test a new process of this binary runs.
const NEW_PROCESS_TEST: &str = "check_sweep::merge::later_calls_in_a_new_process";

/// `size` pseudo-random bytes from `seed`, so that the file is stored as a list of fragments with
/// no hole and shares no fragment with one of another seed.
fn content_of_fragments(seed: u64, size: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// The revisions [`diverged_instance`] commits.
#[derive(Clone, Copy)]
struct Diverged {
    /// The revision of [`FEATURE`], which changes files the default branch does not.
    feature: Hash,
    /// The latest revision of the default branch.
    main: Hash,
}

/// Switches the instance at `root` to `branch` at its latest revision.
async fn switch(root: &Path, branch: &str) {
    let switched = lore::branch::switch(
        globals_at(root),
        lore::branch::LoreBranchSwitchArgs {
            branch: branch.into(),
            revision: LoreString::default(),
            reset: 0,
            bare: 0,
        },
        None,
    )
    .await;
    assert_eq!(switched, 0, "switch to {branch}");
}

/// An instance at `root` whose default branch and [`FEATURE`] each changed files after the
/// revision [`FEATURE`] was made from. With `conflicting`, both changed [`BOTH`].
async fn diverged_instance(root: &Path, conflicting: bool) -> Diverged {
    crate::call::new_local_repository(root).await;
    for index in 0..4 {
        write(
            root,
            &format!("dir{index}/file{index}.txt"),
            format!("base {index}"),
        );
    }
    write(root, LISTED, content_of_fragments(1, LISTED_SIZE));
    stage_and_commit(root, "base").await;
    let created = lore::branch::create(
        globals_at(root),
        lore::branch::LoreBranchCreateArgs {
            branch: FEATURE.into(),
            category: LoreString::default(),
            id: LoreString::default(),
            scope: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "create the branch");
    switch(root, FEATURE).await;
    write(root, "dir1/file1.txt", "feature 1");
    write(root, "dir5/added.txt", "feature added");
    write(root, LISTED, content_of_fragments(2, LISTED_SIZE));
    if conflicting {
        write(root, BOTH, "feature 0");
    }
    stage_and_commit(root, "feature").await;
    let feature = super::latest_revision(root).await;
    switch(root, lore_revision::branch::DEFAULT_DEFAULT_NAME).await;
    write(root, "dir2/file2.txt", "main 2");
    if conflicting {
        write(root, BOTH, "main 0");
    }
    stage_and_commit(root, "main").await;
    let main = super::latest_revision(root).await;
    Diverged { feature, main }
}

/// An instance at `root` with a revert left in progress, whose conflict is in [`BOTH`]: the
/// reverted revision changed it, and the revision after it changed it again.
async fn reverting_instance(root: &Path) {
    crate::call::new_local_repository(root).await;
    for index in 0..4 {
        write(
            root,
            &format!("dir{index}/file{index}.txt"),
            format!("base {index}"),
        );
    }
    stage_and_commit(root, "base").await;
    write(root, BOTH, "first 0");
    write(root, "dir1/file1.txt", "first 1");
    stage_and_commit(root, "first").await;
    let first = super::latest_revision(root).await;
    write(root, BOTH, "second 0");
    stage_and_commit(root, "second").await;
    let reverted = lore::revision::revert(
        globals_at(root),
        lore::revision::LoreRevisionRevertArgs {
            revision: first.to_string().into(),
            message: "revert".into(),
            no_commit: 1,
        },
        None,
    )
    .await;
    assert_eq!(reverted, 0, "the revert");
}

/// The paths a call on the instance `globals` name names: `path` below the instance's root.
fn named(globals: &LoreGlobalArgs, path: &str) -> LoreArray<LoreString> {
    let path = Path::new(globals.repository_path.as_str()).join(path);
    LoreArray::from(vec![LoreString::from_str(&path.display().to_string())].into_boxed_slice())
}

/// A call the sweeps make.
#[derive(Clone, Copy, Debug)]
enum SweptCall {
    /// A merge of [`FEATURE`] into the default branch, of every link or of the instance's own
    /// repository alone, committed or left staged.
    MergeStart {
        ignore_links: bool,
        no_commit: bool,
    },
    CherryPick {
        revision: Hash,
    },
    Revert {
        revision: Hash,
    },
    MergeRestart,
    StageMerge,
    MergeAbort,
    MergeResolve,
    MergeResolveMine,
    MergeUnresolve,
    RevertRestart,
    RevertAbort,
    RevertResolve,
    RevertResolveMine,
    RevertUnresolve,
}

impl SweptCall {
    /// Makes the call on the instance `globals` name.
    async fn run(self, globals: LoreGlobalArgs, callback: LoreEventCallback) -> i32 {
        let both = named(&globals, BOTH);
        let unconflicted = named(&globals, "dir1/file1.txt");
        match self {
            SweptCall::MergeStart {
                ignore_links,
                no_commit,
            } => {
                lore::branch::merge_start(
                    globals,
                    lore::branch::LoreBranchMergeStartArgs {
                        branch: FEATURE.into(),
                        message: "merge".into(),
                        no_commit: no_commit.into(),
                        link: LoreString::default(),
                        ignore_links: ignore_links.into(),
                        inherit_metadata: LoreArray::default(),
                        link_paths: LoreArray::default(),
                        link_messages: LoreArray::default(),
                        metadata_keys: LoreArray::default(),
                        metadata_values: LoreArray::default(),
                        metadata_formats: LoreArray::default(),
                    },
                    callback,
                )
                .await
            }
            SweptCall::CherryPick { revision } => {
                lore::revision::cherry_pick(
                    globals,
                    lore::revision::LoreRevisionCherryPickArgs {
                        revision: revision.to_string().into(),
                        message: "pick".into(),
                        no_commit: 0,
                        inherit_metadata: LoreArray::default(),
                    },
                    callback,
                )
                .await
            }
            SweptCall::Revert { revision } => {
                lore::revision::revert(
                    globals,
                    lore::revision::LoreRevisionRevertArgs {
                        revision: revision.to_string().into(),
                        message: "revert".into(),
                        no_commit: 0,
                    },
                    callback,
                )
                .await
            }
            SweptCall::MergeRestart => {
                lore::branch::merge_restart(
                    globals,
                    lore::branch::LoreBranchMergeRestartArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::StageMerge => {
                lore::file::stage_merge(
                    globals,
                    lore::file::LoreFileStageMergeArgs {
                        paths: unconflicted,
                    },
                    callback,
                )
                .await
            }
            SweptCall::MergeAbort => abort(globals, callback).await,
            SweptCall::MergeResolve => {
                lore::branch::merge_resolve(
                    globals,
                    lore::branch::LoreBranchMergeResolveArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::MergeResolveMine => {
                lore::branch::merge_resolve_mine(
                    globals,
                    lore::branch::LoreBranchMergeResolveMineArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::MergeUnresolve => {
                lore::branch::merge_unresolve(
                    globals,
                    lore::branch::LoreBranchMergeUnresolveArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::RevertRestart => {
                lore::revision::revert_restart(
                    globals,
                    lore::revision::LoreRevisionRevertRestartArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::RevertAbort => revert_abort(globals, callback).await,
            SweptCall::RevertResolve => {
                lore::revision::revert_resolve(
                    globals,
                    lore::revision::LoreRevisionRevertResolveArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::RevertResolveMine => {
                lore::revision::revert_resolve_mine(
                    globals,
                    lore::revision::LoreRevisionRevertResolveMineArgs { paths: both },
                    callback,
                )
                .await
            }
            SweptCall::RevertUnresolve => {
                lore::revision::revert_unresolve(
                    globals,
                    lore::revision::LoreRevisionRevertUnresolveArgs { paths: both },
                    callback,
                )
                .await
            }
        }
    }

    /// The call as a line a new process reads back with [`Self::parse`].
    fn line(self) -> String {
        match self {
            SweptCall::MergeStart {
                ignore_links,
                no_commit,
            } => format!(
                "merge-start {} {}",
                u8::from(ignore_links),
                u8::from(no_commit)
            ),
            SweptCall::CherryPick { revision } => format!("cherry-pick {revision}"),
            SweptCall::Revert { revision } => format!("revert {revision}"),
            other => format!("{other:?}"),
        }
    }

    fn parse(line: &str) -> Self {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts[0] {
            "merge-start" => SweptCall::MergeStart {
                ignore_links: parts[1] == "1",
                no_commit: parts[2] == "1",
            },
            "cherry-pick" => SweptCall::CherryPick {
                revision: parts[1].parse().expect("a revision"),
            },
            "revert" => SweptCall::Revert {
                revision: parts[1].parse().expect("a revision"),
            },
            "MergeRestart" => SweptCall::MergeRestart,
            "StageMerge" => SweptCall::StageMerge,
            "MergeAbort" => SweptCall::MergeAbort,
            "MergeResolve" => SweptCall::MergeResolve,
            "MergeResolveMine" => SweptCall::MergeResolveMine,
            "MergeUnresolve" => SweptCall::MergeUnresolve,
            "RevertRestart" => SweptCall::RevertRestart,
            "RevertAbort" => SweptCall::RevertAbort,
            "RevertResolve" => SweptCall::RevertResolve,
            "RevertResolveMine" => SweptCall::RevertResolveMine,
            "RevertUnresolve" => SweptCall::RevertUnresolve,
            other => panic!("a call the sweeps do not make: {other}"),
        }
    }

    /// Ends what the call leaves in progress on the instance `globals` name: the revert of a
    /// revert's call, the merge of any other.
    async fn finish(self, globals: LoreGlobalArgs) -> i32 {
        match self {
            SweptCall::RevertRestart
            | SweptCall::RevertAbort
            | SweptCall::RevertResolve
            | SweptCall::RevertResolveMine
            | SweptCall::RevertUnresolve => revert_abort(globals, None).await,
            _ => abort(globals, None).await,
        }
    }
}

/// Aborts the merge in progress on the instance `globals` name.
async fn abort(globals: LoreGlobalArgs, callback: LoreEventCallback) -> i32 {
    lore::branch::merge_abort(
        globals,
        lore::branch::LoreBranchMergeAbortArgs {
            link: LoreString::default(),
            ignore_links: 0,
        },
        callback,
    )
    .await
}

/// Aborts the revert in progress on the instance `globals` name.
async fn revert_abort(globals: LoreGlobalArgs, callback: LoreEventCallback) -> i32 {
    lore::revision::revert_abort(
        globals,
        lore::revision::LoreRevisionRevertAbortArgs {},
        callback,
    )
    .await
}

/// The records of the instance at `root` a status without scan reports, and its working tree.
#[derive(Clone, Debug, PartialEq)]
struct InstanceState {
    branch: String,
    revision: Hash,
    staged: Hash,
    local_latest: Hash,
    tree: BTreeMap<String, u64>,
}

impl InstanceState {
    /// What the state holds that a call run in another copy of the instance leaves alike: the
    /// branch, the working tree, whether anything is staged, and whether the revision moved from
    /// `from`. A revision a call commits differs between two copies by the time it records.
    fn outcome(&self, from: Hash) -> Outcome {
        Outcome {
            branch: self.branch.clone(),
            tree: self.tree.clone(),
            staged: !self.staged.is_zero() && self.staged != self.revision,
            moved: self.revision != from,
        }
    }
}

/// What [`InstanceState::outcome`] answers.
#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    branch: String,
    tree: BTreeMap<String, u64>,
    staged: bool,
    moved: bool,
}

async fn instance_state(root: &Path) -> InstanceState {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(
        globals_at(root),
        lore::repository::LoreRepositoryStatusArgs {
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
    .await;
    assert_eq!(status, 0, "the status of the records");
    let reported = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::RepositoryStatusRevision(data) => Some(data.clone()),
            _ => None,
        })
        .expect("the status reports the revision");
    InstanceState {
        branch: reported.branch.to_string(),
        revision: reported.revision,
        staged: reported.revision_staged,
        local_latest: reported.revision_local,
        tree: digests(&working_tree(root)),
    }
}

/// The files a status with scan of the instance at `root` reports, each with its action.
async fn scanned(root: &Path) -> BTreeSet<(String, u32)> {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(
        globals_at(root),
        lore::repository::LoreRepositoryStatusArgs {
            staged: 0,
            scan: 1,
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
    assert_eq!(status, 0, "the status with scan");
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RepositoryStatusFile(data)
                if data.r#type == lore::interface::LoreNodeType::File =>
            {
                Some((data.path.to_string(), data.action as u32))
            }
            _ => None,
        })
        .collect()
}

/// The two parents of the record of the dirty marks a merge carries to its commit, where the
/// instance at `root` holds one.
async fn carried(root: &Path) -> Option<(Hash, Hash)> {
    let carry = Arc::new(Mutex::new(None));
    let loaded = carry.clone();
    let status = lore::call::repository_call_read(
        globals_at(root),
        None,
        (),
        "carried",
        move |repository, ()| async move {
            let read = lore_revision::merge_carry::load(repository).await?;
            *loaded.lock().unwrap() = read.map(|carry| (carry.parent_self, carry.parent_other));
            Ok::<(), UnhandledError>(())
        },
    )
    .await;
    assert_eq!(status, 0, "the read of the merge carry");
    carry.lock().unwrap().take()
}

/// What the fixed set of later calls reports: the files a status with scan reports, the status of
/// the swept call made with no token, what the working tree and the records hold then, the files
/// a status with scan then reports, the status of the abort of a merge left in progress, and the
/// number of the revision a stage and commit of a new file commits.
#[derive(Debug, PartialEq)]
struct LaterCalls {
    scanned_before: BTreeSet<(String, u32)>,
    call: i32,
    state: Outcome,
    scanned_after: BTreeSet<(String, u32)>,
    abort: i32,
    committed: u64,
}

/// Makes the fixed set of later calls on the instance at `root`.
async fn later_calls(root: &Path, call: SweptCall) -> LaterCalls {
    let scanned_before = scanned(root).await;
    let from = instance_state(root).await.revision;
    let status = call.run(globals_at(root), None).await;
    let state = instance_state(root).await.outcome(from);
    let scanned_after = scanned(root).await;
    let aborted = call.finish(globals_at(root)).await;
    write(root, "later.txt", "a later call");
    stage_and_commit(root, "later").await;
    let (events, callback) = recording_callback();
    let info = lore::revision::info(
        globals_at(root),
        super::revision_info_of("latest"),
        callback,
    )
    .await;
    assert_eq!(info, 0, "the committed revision's information");
    let committed = events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::RevisionInfo(data) => Some(data.revision_number),
            _ => None,
        })
        .expect("the call reports the revision");
    flushed(root).await;
    LaterCalls {
        scanned_before,
        call: status,
        state,
        scanned_after,
        abort: aborted,
        committed,
    }
}

/// What the fixed set of later calls reports in a new process of this binary, made on a copy of
/// the instance at `root` as it stands.
fn reported_by_a_new_process(root: &Path, call: SweptCall) -> String {
    let copies = TempDir::new("lore-check-sweep-merge-copy-");
    let copy = copies.path().join("instance");
    copy_directory(root, &copy);
    let report = copies.path().join("report");
    let output = std::process::Command::new(std::env::current_exe().expect("this test binary"))
        .args([NEW_PROCESS_TEST, "--exact", "--ignored", "--nocapture"])
        .env(NEW_PROCESS_INSTANCE, &copy)
        .env(NEW_PROCESS_CALL, call.line())
        .env(NEW_PROCESS_REPORT, &report)
        .output()
        .expect("run a new process of this binary");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "the new process makes the later calls: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read_to_string(report).expect("the new process reports its calls")
}

/// Run by a new process of this binary that [`reported_by_a_new_process`] starts, and by no
/// other run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "the new process of the merge sweeps, which starts it"]
async fn later_calls_in_a_new_process() {
    let (Ok(root), Ok(call), Ok(report)) = (
        std::env::var(NEW_PROCESS_INSTANCE),
        std::env::var(NEW_PROCESS_CALL),
        std::env::var(NEW_PROCESS_REPORT),
    ) else {
        return;
    };
    let reported = later_calls(Path::new(&root), SweptCall::parse(&call)).await;
    std::fs::write(report, format!("{reported:?}")).expect("write the report");
}

/// A copy of the instance at `template`, in a directory of its own.
fn copy_of(template: &Path) -> (TempDir, PathBuf) {
    let directory = TempDir::new("lore-check-sweep-merge-run-");
    let root = directory.path().join("instance");
    copy_directory(template, &root);
    (directory, root)
}

/// The files a call checks or waits in: with how many times it does so there run to its end, at
/// how many of the sites there a stop ends the call as cancelled, the others lying where the call
/// takes no cancel, and at how many of those a stop leaves the record of the dirty marks the call
/// carries to its commit.
struct Checks {
    counted: &'static [(&'static str, usize)],
    cancelled: &'static [(&'static str, usize)],
    carried: &'static [(&'static str, usize)],
}

/// Sweeps `call` on copies of the instance at `template`, which checks as `checks` says.
async fn sweep_merge(template: &Path, call: SweptCall, checks: Checks) {
    flushed(template).await;
    assert_eq!(
        carried(template).await,
        None,
        "the instance carries no dirty marks"
    );
    let (_done_directory, done_root) = copy_of(template);
    let (events, callback) = recording_callback();
    assert_eq!(
        call.run(globals_at(&done_root), callback).await,
        0,
        "the call succeeds"
    );
    assert_completed_once(&events, 0);
    let done = instance_state(&done_root).await;

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let (_counting_directory, counting_root) = copy_of(template);
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let counted_status = call
        .run(globals_with_token(&counting_root, token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted_status, 0, "the call succeeds with a token");
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        checks
            .counted
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to"
    );
    let sites = distinct_sites(&counted);

    let mut stopped = BTreeSet::new();
    let mut cancelled = Vec::new();
    let mut carrying = Vec::new();
    for _ in 0..PASSES {
        for (site, &location) in &sites {
            if stopped.contains(site) {
                continue;
            }
            let (_run_directory, root) = copy_of(template);
            let before = instance_state(&root).await;
            let sweep = start_sweep_at(&within, location);
            let (events, callback) = recording_callback();
            let status = call.run(globals_with_token(&root, token), callback).await;
            end_sweep(&sweep);
            assert_completed_once(&events, status);
            let after = instance_state(&root).await;
            flushed(&root).await;
            assert_eq!(
                instance_state(&root).await,
                after,
                "nothing of the call runs once it completed, stopped at {site}"
            );
            if sweep.stopped_at().is_none() {
                assert_eq!(status, 0, "a call not stopped reports its own status");
                continue;
            }
            stopped.insert(site.clone());
            if status == 0 {
                assert_eq!(
                    after.outcome(before.revision),
                    done.outcome(before.revision),
                    "a call stopped at {site} goes on"
                );
            } else {
                assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
                assert_eq!(
                    after, before,
                    "a call stopped at {site} changes nothing else"
                );
                if let Some((current, _)) = carried(&root).await {
                    assert_eq!(
                        current, before.revision,
                        "a call stopped at {site} carries the dirty marks from its revision"
                    );
                    carrying.push(location);
                }
                cancelled.push(location);
            }
            let in_a_new_process = reported_by_a_new_process(&root, call);
            let in_this_process = later_calls(&root, call).await;
            if status != 0 {
                assert_eq!(
                    in_this_process.call, 0,
                    "the call made again after a stop at {site} succeeds"
                );
            }
            assert_eq!(
                format!("{in_this_process:?}"),
                in_a_new_process,
                "later calls after a stop at {site} report what they report in a new process"
            );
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
    assert_eq!(
        by_file(&cancelled),
        checks
            .cancelled
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call takes a cancel where it is documented to, and no other"
    );
    assert_eq!(
        by_file(&carrying),
        checks
            .carried
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "a stop leaves the carry of the dirty marks at the sites after the call stores it"
    );
}

/// Where a merge of every link checks: the merged branch's history and the common ancestor, the
/// three-way diff, the check before the links' skip events and the one before the apply, and, where
/// it takes no cancel, between the fragments of the file it writes and of the file it commits.
const MERGE_START_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a merge of the instance's repository alone checks: as a merge of every link, with no check
/// before skip events, and no commit.
const MERGE_ALONE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a cherry-pick checks: the resolve of the revision, the three-way diff and the check before
/// the apply, and, where it takes no cancel, between the fragments of the file it writes and of the
/// file it commits.
const CHERRY_PICK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/cherry_pick.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/cherry_pick.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a revert checks: the resolve of the revision, the three-way diff and the check before the
/// apply.
const REVERT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/revert.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    cancelled: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/revert.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a restart checks: the merged branch's history and the common ancestor, the three-way diff,
/// and the check before the apply.
const RESTART_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 2),
        ("lore-revision/src/state/diff.rs", 10),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 2),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a stage of a merge checks: the three-way diff of the path it stages, the search for the
/// common ancestor included, and the check before it stores.
const STAGE_MERGE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/file/stage.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 4),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/file/stage.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where an abort checks: the diff it reverts and the check before its first write, and, where it takes
/// no cancel, between the fragments of the file it writes back.
const ABORT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 20),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a resolve checks: once before it reads the files it resolves.
const RESOLVE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 1)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

/// Where a resolve that takes a side checks: once before its first write.
const RESOLVE_SIDE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/stage.rs", 1)],
    cancelled: &[("lore-revision/src/stage.rs", 1)],
    carried: &[],
};

/// Where an unresolve checks: before the path it marks, and before it stores.
const UNRESOLVE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 2)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 2)],
    carried: &[],
};

/// A merge with no token, left staged, of the instance at `root`.
async fn merged_without_commit(root: &Path) {
    let status = SweptCall::MergeStart {
        ignore_links: false,
        no_commit: true,
    }
    .run(globals_at(root), None)
    .await;
    assert_eq!(status, 0, "the merge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-merge-start-");
    diverged_instance(template.path(), false).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeStart {
            ignore_links: false,
            no_commit: false,
        },
        MERGE_START_CHECKS,
    )
    .await;
}

/// Marks a file of the instance at `root` dirty, so that its staged changes hold dirty marks alone.
async fn marked_dirty(root: &Path) {
    let globals = globals_at(root);
    let paths = named(&globals, "dir3/file3.txt");
    let marked = lore::file::dirty(
        globals,
        lore::file::LoreFileDirtyArgs {
            paths,
            check_dirty: 0,
        },
        None,
    )
    .await;
    assert_eq!(marked, 0, "mark a file dirty");
}

/// Where a merge of every link checks with dirty marks alone staged: as without them, and once more
/// before it stores the marks it carries to its commit, which a stop at any later site before the
/// apply leaves.
const MERGE_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 3),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/branch/merge.rs", 3),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[
        ("lore-revision/src/branch.rs", 3),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
};

/// A merge whose staged changes hold dirty marks alone stops before it applies, and a stop after
/// it stores the marks it carries leaves them carried and changes nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_carrying_dirty_marks_only_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-merge-carrying-");
    diverged_instance(template.path(), false).await;
    marked_dirty(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeStart {
            ignore_links: false,
            no_commit: false,
        },
        MERGE_CARRYING_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_start_of_the_instances_repository_alone_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-merge-alone-");
    diverged_instance(template.path(), false).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeStart {
            ignore_links: true,
            no_commit: true,
        },
        MERGE_ALONE_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_cherry_pick_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-cherry-pick-");
    let revisions = diverged_instance(template.path(), false).await;
    sweep_merge(
        template.path(),
        SweptCall::CherryPick {
            revision: revisions.feature,
        },
        CHERRY_PICK_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-revert-");
    let revisions = diverged_instance(template.path(), false).await;
    sweep_merge(
        template.path(),
        SweptCall::Revert {
            revision: revisions.main,
        },
        REVERT_CHECKS,
    )
    .await;
}

/// Where a cherry-pick checks with dirty marks alone staged: as without them, and once more before
/// it stores the marks it carries to its commit, which a stop at any later site before the apply
/// leaves.
const CHERRY_PICK_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/cherry_pick.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 16),
        ("lore-storage/src/fragment_engine.rs", 16),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/cherry_pick.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/cherry_pick.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
};

/// A cherry-pick whose staged changes hold dirty marks alone stops before it applies, and a stop
/// after it stores the marks it carries leaves them carried and changes nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_cherry_pick_carrying_dirty_marks_only_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-cherry-pick-carrying-");
    let revisions = diverged_instance(template.path(), false).await;
    marked_dirty(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::CherryPick {
            revision: revisions.feature,
        },
        CHERRY_PICK_CARRYING_CHECKS,
    )
    .await;
}

/// Where a revert checks with dirty marks alone staged: as without them, and once more before it
/// stores the marks it carries to its commit, which a stop at any later site before the apply
/// leaves.
const REVERT_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/revert.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/revert.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[
        ("lore-revision/src/revision.rs", 1),
        ("lore-revision/src/revision/revert.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
};

/// A revert whose staged changes hold dirty marks alone stops before it applies, and a stop after
/// it stores the marks it carries leaves them carried and changes nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_carrying_dirty_marks_only_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-revert-carrying-");
    let revisions = diverged_instance(template.path(), false).await;
    marked_dirty(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::Revert {
            revision: revisions.main,
        },
        REVERT_CARRYING_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_restart_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-merge-restart-");
    diverged_instance(template.path(), true).await;
    merged_without_commit(template.path()).await;
    sweep_merge(template.path(), SweptCall::MergeRestart, RESTART_CHECKS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_stage_of_a_merge_before_it_stores() {
    let template = TempDir::new("lore-check-sweep-stage-merge-");
    diverged_instance(template.path(), false).await;
    merged_without_commit(template.path()).await;
    sweep_merge(template.path(), SweptCall::StageMerge, STAGE_MERGE_CHECKS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_abort_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-merge-abort-");
    diverged_instance(template.path(), true).await;
    merged_without_commit(template.path()).await;
    sweep_merge(template.path(), SweptCall::MergeAbort, ABORT_CHECKS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_resolve_before_it_resolves() {
    let template = TempDir::new("lore-check-sweep-merge-resolve-");
    diverged_instance(template.path(), true).await;
    merged_without_commit(template.path()).await;
    write(template.path(), BOTH, "resolved 0");
    sweep_merge(template.path(), SweptCall::MergeResolve, RESOLVE_CHECKS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_resolve_taking_a_side_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-merge-resolve-mine-");
    diverged_instance(template.path(), true).await;
    merged_without_commit(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeResolveMine,
        RESOLVE_SIDE_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_unresolve_before_it_stores() {
    let template = TempDir::new("lore-check-sweep-merge-unresolve-");
    diverged_instance(template.path(), true).await;
    merged_without_commit(template.path()).await;
    write(template.path(), BOTH, "resolved 0");
    let resolved = SweptCall::MergeResolve
        .run(globals_at(template.path()), None)
        .await;
    assert_eq!(resolved, 0, "resolve the conflict");
    sweep_merge(template.path(), SweptCall::MergeUnresolve, UNRESOLVE_CHECKS).await;
}

/// Where a revert's restart checks: the diff and the check before the apply.
const REVERT_RESTART_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 3),
        ("lore-revision/src/state/diff.rs", 10),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/revision.rs", 3),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a revert's abort checks: the diff it reverts and the check before its first write.
const REVERT_ABORT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a revert's resolve checks: once before it reads the files it resolves.
const REVERT_RESOLVE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 1)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 1)],
    carried: &[],
};

/// Where a revert's resolve that takes a side checks: once before its first write.
const REVERT_RESOLVE_SIDE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/stage.rs", 1)],
    cancelled: &[("lore-revision/src/stage.rs", 1)],
    carried: &[],
};

/// Where a revert's unresolve checks: before the path it marks, and before it stores.
const REVERT_UNRESOLVE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/branch/merge.rs", 2)],
    cancelled: &[("lore-revision/src/branch/merge.rs", 2)],
    carried: &[],
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_restart_before_it_applies() {
    let template = TempDir::new("lore-check-sweep-revert-restart-");
    reverting_instance(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::RevertRestart,
        REVERT_RESTART_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_abort_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-revert-abort-");
    reverting_instance(template.path()).await;
    sweep_merge(template.path(), SweptCall::RevertAbort, REVERT_ABORT_CHECKS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_resolve_before_it_resolves() {
    let template = TempDir::new("lore-check-sweep-revert-resolve-");
    reverting_instance(template.path()).await;
    write(template.path(), BOTH, "resolved 0");
    sweep_merge(
        template.path(),
        SweptCall::RevertResolve,
        REVERT_RESOLVE_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_resolve_taking_a_side_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-revert-resolve-mine-");
    reverting_instance(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::RevertResolveMine,
        REVERT_RESOLVE_SIDE_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_revert_unresolve_before_it_stores() {
    let template = TempDir::new("lore-check-sweep-revert-unresolve-");
    reverting_instance(template.path()).await;
    write(template.path(), BOTH, "resolved 0");
    let resolved = SweptCall::RevertResolve
        .run(globals_at(template.path()), None)
        .await;
    assert_eq!(resolved, 0, "resolve the conflict");
    sweep_merge(
        template.path(),
        SweptCall::RevertUnresolve,
        REVERT_UNRESOLVE_CHECKS,
    )
    .await;
}
