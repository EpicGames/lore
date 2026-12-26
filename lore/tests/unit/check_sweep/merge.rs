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
//! this process. After a cancelled run, the swept call made again succeeds. The sweeps on an
//! instance with a link, whose calls reach a remote, are in [`link`], and the sweeps of a sync that
//! merges, over a remote, in [`sync`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::Location;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore_base::cancellation::test_util::Sweep;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_error_set::FfiError;
use lore_revision::errors::UnhandledError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::runtime::Cancellation;

use super::assert_completed_once;
use super::by_file;
use super::copy_of;
use super::create_branch;
use super::digests;
use super::distinct_sites;
use super::flushed;
use super::globals_at;
use super::globals_with_token;
use super::online_at;
use super::served_remote::described;
use super::served_remote::serve_copies;
use super::served_remote::while_at_rest;
use super::stage_and_commit;
use super::stop_once_at_each;
use super::switch;
use super::working_tree;
use super::write;
use crate::call::test_support::recording_callback;

mod link;
mod sync;

/// The branch the sweeps merge into the default branch.
const FEATURE: &str = "feature";
/// The path at which the instance of the link sweeps mounts its linked repository.
const LINK: &str = "lib";
/// The prefix of the directory of each run's copy of the instance.
const MERGE_RUN: &str = "lore-check-sweep-merge-run-";
/// The file both branches change in the instance with a conflict.
const BOTH: &str = "dir0/file0.txt";
/// The path of the conflict of [`respelled_instance`], below the default branch's spelling of a
/// directory both branches renamed in letter case alone.
#[cfg(target_os = "linux")]
const RESPELLED: &str = "DIR3/file3.txt";
/// The file of several fragments the branch the sweeps merge rewrites, and its size: past the size
/// from which a file is stored as a list of fragments, so that writing it checks between them.
const LISTED: &str = "listed.bin";
const LISTED_SIZE: usize = 640 * 1024;
/// The variables naming, to a new process of this binary, the instance it carries on in, the call
/// it makes, and the file it writes what its calls report to.
const NEW_PROCESS_INSTANCE: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_INSTANCE";
const NEW_PROCESS_CALL: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_CALL";
const NEW_PROCESS_REPORT: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_REPORT";
/// The variable naming, to a new process of this binary, the repositories the remote of the
/// sweep's online calls serves, a line each of the name it serves one under and the path of the
/// instance holding it, empty where the calls run offline.
const NEW_PROCESS_SERVED: &str = "LORE_SWEEP_MERGE_NEW_PROCESS_SERVED";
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

/// Writes the files of the revision [`FEATURE`] is made from in the working tree at `root`: a file
/// in each of four directories, and [`LISTED`].
fn write_base(root: &Path) {
    for index in 0..4 {
        write(
            root,
            &format!("dir{index}/file{index}.txt"),
            format!("base {index}"),
        );
    }
    write(root, LISTED, content_of_fragments(1, LISTED_SIZE));
}

/// Writes the changes [`FEATURE`] makes in the working tree at `root`: one file changed, one added
/// and [`LISTED`] rewritten, and, where `conflicting`, [`BOTH`] changed.
fn write_feature_changes(root: &Path, conflicting: bool) {
    write(root, "dir1/file1.txt", "feature 1");
    write(root, "dir5/added.txt", "feature added");
    write(root, LISTED, content_of_fragments(2, LISTED_SIZE));
    if conflicting {
        write(root, BOTH, "feature 0");
    }
}

/// Writes the changes the default branch makes after [`FEATURE`] is made in the working tree at
/// `root`: one file changed, and, where `conflicting`, [`BOTH`] changed otherwise.
fn write_main_changes(root: &Path, conflicting: bool) {
    write(root, "dir2/file2.txt", "main 2");
    if conflicting {
        write(root, BOTH, "main 0");
    }
}

/// An instance at `root` whose default branch and [`FEATURE`] each changed files after the
/// revision [`FEATURE`] was made from. With `conflicting`, both changed [`BOTH`].
async fn diverged_instance(root: &Path, conflicting: bool) -> Diverged {
    crate::call::new_local_repository(root).await;
    write_base(root);
    stage_and_commit(root, "base").await;
    create_branch(globals_at(root), FEATURE, None).await;
    switch(globals_at(root), FEATURE).await;
    write_feature_changes(root, conflicting);
    stage_and_commit(root, "feature").await;
    let feature = super::latest_revision(root).await;
    switch(
        globals_at(root),
        lore_revision::branch::DEFAULT_DEFAULT_NAME,
    )
    .await;
    write_main_changes(root, conflicting);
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
    /// A merge of [`FEATURE`] into the default branch of the link at [`LINK`] alone, committed or
    /// left staged.
    MergeLink {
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
    /// The abort of the merge of the link at [`LINK`] alone.
    MergeAbortLink,
    MergeResolve,
    MergeResolveMine,
    MergeResolveTheirs,
    /// A resolve of [`RESPELLED`] taking the merged branch's side.
    #[cfg(target_os = "linux")]
    MergeResolveTheirsRespelled,
    MergeUnresolve,
    RevertRestart,
    RevertAbort,
    RevertResolve,
    RevertResolveMine,
    RevertUnresolve,
    /// A sync of the instance's branch with no revision named, which merges where the local and
    /// the remote latest have diverged.
    Sync,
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
                    merge_start_args(LoreString::default(), ignore_links, no_commit),
                    callback,
                )
                .await
            }
            SweptCall::MergeLink { no_commit } => {
                lore::branch::merge_start(
                    globals,
                    merge_start_args(LINK.into(), false, no_commit),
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
            SweptCall::MergeAbortLink => {
                lore::branch::merge_abort(
                    globals,
                    lore::branch::LoreBranchMergeAbortArgs {
                        link: LINK.into(),
                        ignore_links: 0,
                    },
                    callback,
                )
                .await
            }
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
            SweptCall::MergeResolveTheirs => {
                lore::branch::merge_resolve_theirs(
                    globals,
                    lore::branch::LoreBranchMergeResolveTheirsArgs { paths: both },
                    callback,
                )
                .await
            }
            #[cfg(target_os = "linux")]
            SweptCall::MergeResolveTheirsRespelled => {
                lore::branch::merge_resolve_theirs(
                    globals.clone(),
                    lore::branch::LoreBranchMergeResolveTheirsArgs {
                        paths: named(&globals, RESPELLED),
                    },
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
            SweptCall::Sync => {
                lore::revision::sync(
                    globals,
                    lore::revision::LoreRevisionSyncArgs::default(),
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
            SweptCall::MergeLink { no_commit } => format!("merge-link {}", u8::from(no_commit)),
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
            "merge-link" => SweptCall::MergeLink {
                no_commit: parts[1] == "1",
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
            "MergeAbortLink" => SweptCall::MergeAbortLink,
            "MergeResolve" => SweptCall::MergeResolve,
            "MergeResolveMine" => SweptCall::MergeResolveMine,
            "MergeResolveTheirs" => SweptCall::MergeResolveTheirs,
            #[cfg(target_os = "linux")]
            "MergeResolveTheirsRespelled" => SweptCall::MergeResolveTheirsRespelled,
            "MergeUnresolve" => SweptCall::MergeUnresolve,
            "RevertRestart" => SweptCall::RevertRestart,
            "RevertAbort" => SweptCall::RevertAbort,
            "RevertResolve" => SweptCall::RevertResolve,
            "RevertResolveMine" => SweptCall::RevertResolveMine,
            "RevertUnresolve" => SweptCall::RevertUnresolve,
            "Sync" => SweptCall::Sync,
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

/// The arguments of a merge of [`FEATURE`] into the instance's branch, of the link at `link` alone
/// where `link` names one, of the instance's repository alone where `ignore_links`, and committed
/// unless `no_commit`.
fn merge_start_args(
    link: LoreString,
    ignore_links: bool,
    no_commit: bool,
) -> lore::branch::LoreBranchMergeStartArgs {
    lore::branch::LoreBranchMergeStartArgs {
        branch: FEATURE.into(),
        message: "merge".into(),
        no_commit: no_commit.into(),
        link,
        ignore_links: ignore_links.into(),
        inherit_metadata: LoreArray::default(),
        link_paths: LoreArray::default(),
        link_messages: LoreArray::default(),
        metadata_keys: LoreArray::default(),
        metadata_values: LoreArray::default(),
        metadata_formats: LoreArray::default(),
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

/// The records of the instance at `root` a status without scan reports, its links as a link
/// listing reports them, and its working tree, the files of the links' mounts included.
#[derive(Clone, Debug, PartialEq)]
struct InstanceState {
    branch: String,
    revision: Hash,
    staged: Hash,
    local_latest: Hash,
    links: Vec<LinkRow>,
    tree: BTreeMap<String, u64>,
}

/// A link of an instance: where it mounts which repository, the branch it reads, whether it
/// follows the branch of the repository holding it, the revision it pins and its flags.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LinkRow {
    path: String,
    repository: RepositoryId,
    branch: BranchId,
    tracking: bool,
    revision: Hash,
    flags: u32,
}

impl InstanceState {
    /// What the state holds that a call run in another copy of the instance leaves alike: the
    /// branch, the working tree, whether anything is staged, whether the revision moved from that
    /// of `before`, and each link with whether its pin moved from the one it has in `before`. A
    /// revision a call commits differs between two copies by the time it records.
    fn outcome(&self, before: &InstanceState) -> Outcome {
        Outcome {
            branch: self.branch.clone(),
            tree: self.tree.clone(),
            staged: !self.staged.is_zero() && self.staged != self.revision,
            moved: self.revision != before.revision,
            links: self
                .links
                .iter()
                .map(|link| LinkOutcome {
                    path: link.path.clone(),
                    repository: link.repository,
                    branch: link.branch,
                    tracking: link.tracking,
                    moved: before
                        .links
                        .iter()
                        .find(|held| held.path == link.path)
                        .is_none_or(|held| held.revision != link.revision),
                })
                .collect(),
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
    links: Vec<LinkOutcome>,
}

/// What [`InstanceState::outcome`] answers of a link: its row without the revision it pins, and
/// whether the pin moved.
#[derive(Clone, Debug, PartialEq)]
struct LinkOutcome {
    path: String,
    repository: RepositoryId,
    branch: BranchId,
    tracking: bool,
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
        links: links(root).await,
        tree: digests(&working_tree(root)),
    }
}

/// The links of the instance at `root`, staged or current, as a link listing reports them.
pub(super) async fn links(root: &Path) -> Vec<LinkRow> {
    let (events, callback) = recording_callback();
    let status =
        lore::link::list(globals_at(root), lore::link::LoreLinkListArgs {}, callback).await;
    assert_eq!(status, 0, "the listing of the links");
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LinkEntry(link) => Some(LinkRow {
                path: link.link_path.to_string(),
                repository: link.link,
                branch: link.branch,
                tracking: link.tracking != 0,
                revision: link.revision,
                flags: link.flags,
            }),
            _ => None,
        })
        .collect()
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
/// the swept call made with no token, what the working tree, the records and the links hold then,
/// the files a status with scan then reports, the status of the abort of a merge left in progress,
/// and the number of the revision a stage and commit of a new file commits.
#[derive(Debug, PartialEq)]
struct LaterCalls {
    scanned_before: BTreeSet<(String, u32)>,
    call: i32,
    state: Outcome,
    scanned_after: BTreeSet<(String, u32)>,
    abort: i32,
    committed: u64,
}

/// Makes the fixed set of later calls on the instance at `root`, the swept call and the abort of
/// what it leaves in progress online where `online`, and the others offline.
async fn later_calls(root: &Path, call: SweptCall, online: bool) -> LaterCalls {
    let swept_globals = if online {
        online_at(root)
    } else {
        globals_at(root)
    };
    let scanned_before = scanned(root).await;
    let before = instance_state(root).await;
    let status = call.run(swept_globals.clone(), None).await;
    let state = instance_state(root).await.outcome(&before);
    let scanned_after = scanned(root).await;
    let aborted = call.finish(swept_globals).await;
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
/// the instance at `root` as it stands, where `served` names the repositories of the remote the
/// online calls reach, as [`MergeSweep::served`] does.
async fn reported_by_a_new_process(
    root: &Path,
    call: SweptCall,
    served: &[(&Path, &str)],
) -> String {
    let (copies, copy) = copy_of(root, "lore-check-sweep-merge-copy-").await;
    let report = copies.path().join("report");
    let sources: Vec<&Path> = served.iter().map(|&(source, _)| source).collect();
    let output = while_at_rest(&sources, || {
        std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([NEW_PROCESS_TEST, "--exact", "--ignored", "--nocapture"])
            .env(NEW_PROCESS_INSTANCE, &copy)
            .env(NEW_PROCESS_CALL, call.line())
            .env(NEW_PROCESS_SERVED, described(served))
            .env(NEW_PROCESS_REPORT, &report)
            .output()
    })
    .await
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
/// other run. Where the sweep's calls reach a remote, the process serves copies of the instances
/// holding the repositories that remote serves, and names its own remote as the remote of the
/// instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "the new process of the merge sweeps, which starts it"]
async fn later_calls_in_a_new_process() {
    let (Ok(root), Ok(call), Ok(served), Ok(report)) = (
        std::env::var(NEW_PROCESS_INSTANCE),
        std::env::var(NEW_PROCESS_CALL),
        std::env::var(NEW_PROCESS_SERVED),
        std::env::var(NEW_PROCESS_REPORT),
    ) else {
        return;
    };
    let root = Path::new(&root);
    let sources = TempDir::new("lore-check-sweep-merge-sources-");
    let remote = serve_copies(&served, sources.path(), root).await;
    let reported = later_calls(root, SweptCall::parse(&call), remote.is_some()).await;
    std::fs::write(report, format!("{reported:?}")).expect("write the report");
}

/// The files a call checks or waits in: with how many times it does so there run to its end, at
/// how many of the stops the sweep makes there the call ends as cancelled, the others lying where
/// the call takes no cancel, and at how many of those it leaves the record of the dirty marks the
/// call carries to its commit.
struct Checks {
    counted: &'static [(&'static str, usize)],
    cancelled: &'static [(&'static str, usize)],
    carried: &'static [(&'static str, usize)],
}

/// A sweep of a call of the merge family: the instance each run starts from a copy of, the call it
/// stops, where the call checks, and the repositories of the remote its calls reach, each by the
/// path of the instance holding it and the name it is served under, none where they run offline.
struct MergeSweep<'a> {
    template: &'a Path,
    call: SweptCall,
    checks: Checks,
    served: &'a [(&'a Path, &'a str)],
}

impl MergeSweep<'_> {
    /// The globals of the swept call on the instance at `root`, carrying `token`: online where the
    /// sweep's calls reach a remote.
    fn globals(&self, root: &Path, token: u32) -> LoreGlobalArgs {
        if self.served.is_empty() {
            globals_with_token(root, token)
        } else {
            LoreGlobalArgs {
                cancel_token: token,
                ..online_at(root)
            }
        }
    }
}

/// A stop of a sweep: the site it stopped the call at, whether the call ended as cancelled, whether
/// it left the record of the dirty marks it carries to its commit, and how many links it reported
/// skipped.
struct Stopped {
    site: &'static Location<'static>,
    cancelled: bool,
    carrying: bool,
    skipped: usize,
}

/// How many links `events` report skipped.
fn skipped_links(events: &super::Recorded) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, LoreEvent::BranchMergeLinkSkipped(_)))
        .count()
}

/// Runs the call of `sweep` to its end with no token on a copy of its instance, and then with
/// `token`, counting its checks and waits, which lie as the sweep's checks say, and answers what
/// the first run left, where the second checked, in the order counted, and how many links the first
/// run reported skipped.
async fn count_merge(
    sweep: &MergeSweep<'_>,
    token: u32,
) -> (InstanceState, Vec<&'static Location<'static>>, usize) {
    assert_eq!(
        carried(sweep.template).await,
        None,
        "the instance carries no dirty marks"
    );
    let (_done_directory, done_root) = copy_of(sweep.template, MERGE_RUN).await;
    let (events, callback) = recording_callback();
    assert_eq!(
        sweep.call.run(sweep.globals(&done_root, 0), callback).await,
        0,
        "the call succeeds"
    );
    assert_completed_once(&events, 0);
    let skipped = skipped_links(&events);
    let done = instance_state(&done_root).await;

    let within = lore::cancel::find(token).expect("the token exists");
    let (_counting_directory, counting_root) = copy_of(sweep.template, MERGE_RUN).await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let counted_status = sweep
        .call
        .run(sweep.globals(&counting_root, token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted_status, 0, "the call succeeds with a token");
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        sweep
            .checks
            .counted
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to"
    );
    (done, counted, skipped)
}

/// Runs the call of `sweep` on a copy of its instance, carrying `token`, under the sweep `start`
/// starts over the token's cancellation, and answers where that stopped it, `None` where it did
/// not. A call not stopped completes with its own status. A call stopped where it takes no cancel
/// completes with its own status and leaves what `done`, the instance the call left run to its
/// end, holds; a call stopped where it takes a cancel completes as cancelled and leaves the
/// instance's records, links and working tree as they were, apart from any record of the dirty
/// marks it carries from its revision. Nothing of the call changes the instance once it completed.
/// After a stop the fixed set of later calls reports here what it reports in a new process, and
/// the swept call made again after a cancel succeeds.
async fn stop_merge(
    sweep: &MergeSweep<'_>,
    token: u32,
    done: &InstanceState,
    start: impl FnOnce(&Cancellation) -> Arc<Sweep>,
) -> Option<Stopped> {
    let within = lore::cancel::find(token).expect("the token exists");
    let (_run_directory, root) = copy_of(sweep.template, MERGE_RUN).await;
    let before = instance_state(&root).await;
    let sweep_of_the_run = start(&within);
    let (events, callback) = recording_callback();
    let status = sweep.call.run(sweep.globals(&root, token), callback).await;
    end_sweep(&sweep_of_the_run);
    assert_completed_once(&events, status);
    let after = instance_state(&root).await;
    flushed(&root).await;
    let stop = sweep_of_the_run.stopped_at();
    assert_eq!(
        instance_state(&root).await,
        after,
        "nothing of the call runs once it completed, stopped at {stop:?}"
    );
    let Some(site) = stop else {
        assert_eq!(status, 0, "a call not stopped reports its own status");
        return None;
    };
    let mut carrying = false;
    if status == 0 {
        assert_eq!(
            after.outcome(&before),
            done.outcome(&before),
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
            carrying = true;
        }
    }
    let online = !sweep.served.is_empty();
    let in_a_new_process = reported_by_a_new_process(&root, sweep.call, sweep.served).await;
    let in_this_process = later_calls(&root, sweep.call, online).await;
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
    Some(Stopped {
        site,
        cancelled: status != 0,
        carrying,
        skipped: skipped_links(&events),
    })
}

/// Stops the call of `sweep`, carrying `token`, once at each of `sites` ([`stop_merge`]), and
/// answers the stops.
async fn stop_merge_once_at_each(
    sweep: &MergeSweep<'_>,
    token: u32,
    done: &InstanceState,
    sites: &BTreeMap<String, &'static Location<'static>>,
) -> Vec<Stopped> {
    let mut stops = Vec::new();
    stop_once_at_each(sites, async |location| {
        let stop = stop_merge(sweep, token, done, |within| {
            start_sweep_at(within, location)
        })
        .await?;
        let site = stop.site.to_string();
        stops.push(stop);
        Some(site)
    })
    .await;
    stops
}

/// Asserts that `stops`, each the site of a stop with whether it ended the call as cancelled and
/// whether it left the record of the dirty marks the call carries, take a cancel and leave that
/// record at as many sites in each file as `checks` says.
fn assert_stops(
    checks: &Checks,
    stops: impl Iterator<Item = (&'static Location<'static>, bool, bool)> + Clone,
) {
    let where_cancelled: Vec<_> = stops
        .clone()
        .filter(|&(_, cancelled, _)| cancelled)
        .map(|(site, ..)| site)
        .collect();
    assert_eq!(
        by_file(&where_cancelled),
        checks
            .cancelled
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call takes a cancel where it is documented to, and no other"
    );
    let where_carrying: Vec<_> = stops
        .filter(|&(.., carrying)| carrying)
        .map(|(site, ..)| site)
        .collect();
    assert_eq!(
        by_file(&where_carrying),
        checks
            .carried
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "a stop leaves the carry of the dirty marks at the sites after the call stores it"
    );
}

/// Sweeps `call` offline on copies of the instance at `template`, which checks as `checks` says,
/// stopping it once at each site it checks or waits at.
async fn sweep_merge(template: &Path, call: SweptCall, checks: Checks) {
    let sweep = MergeSweep {
        template,
        call,
        checks,
        served: &[],
    };
    let token = lore::cancel::create();
    let (done, counted, _) = count_merge(&sweep, token).await;
    let stops = stop_merge_once_at_each(&sweep, token, &done, &distinct_sites(&counted)).await;
    lore::cancel::destroy(token);
    assert_stops(
        &sweep.checks,
        stops
            .iter()
            .map(|stop| (stop.site, stop.cancelled, stop.carrying)),
    );
}

/// Sweeps the call of `sweep` at each of its checks and waits, however many lie at one site, as
/// the checks of a linked repository's tree share their sites with those of the tree holding it:
/// stops it once at each place in the order counted, and then once at each site none of those
/// stops reached, as the order can differ from run to run. The call stops at each place, and takes
/// a cancel at the places up to a point and at none after it, which, in the order counted, lie as
/// the sweep's checks say; a stop at a site no place reached takes a cancel only where the site
/// lies among those places. Answers the places counted and the stops at them, in that order, and
/// how many links the call run to its end reported skipped.
async fn sweep_merge_at_each_check(
    sweep: MergeSweep<'_>,
) -> (Vec<&'static Location<'static>>, Vec<Stopped>, usize) {
    let token = lore::cancel::create();
    let (done, counted, skipped) = count_merge(&sweep, token).await;
    let mut stops = Vec::new();
    for position in 1..=counted.len() {
        let stop = stop_merge(&sweep, token, &done, |within| start_sweep(within, position)).await;
        stops.push(stop.expect("each run checks as often as the counted one"));
    }
    let taken = stops.iter().take_while(|stop| stop.cancelled).count();
    assert!(
        stops[taken..].iter().all(|stop| !stop.cancelled),
        "the call takes a cancel up to a point and at no place after it"
    );
    assert_stops(
        &sweep.checks,
        counted
            .iter()
            .zip(&stops)
            .map(|(&site, stop)| (site, stop.cancelled, stop.carrying)),
    );
    let mut unreached = distinct_sites(&counted);
    unreached.retain(|site, _| !stops.iter().any(|stop| stop.site.to_string() == *site));
    let (before, after) = counted.split_at(taken);
    for stop in stop_merge_once_at_each(&sweep, token, &done, &unreached).await {
        assert!(
            if stop.cancelled { before } else { after }.contains(&stop.site),
            "the call stopped at {} takes a cancel where the places counted there do",
            stop.site
        );
    }
    lore::cancel::destroy(token);
    (counted, stops, skipped)
}

/// Where a merge of every link checks: the merged branch's history and the common ancestor, the
/// three-way diff, the check before the links' skip events and the one before the apply, and, where
/// it takes no cancel, in the realize of the apply, between the fragments of the file it writes,
/// and in the commit it makes, the fragments of the file it commits and its history weave included.
const MERGE_START_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 2),
        ("lore-revision/src/commit.rs", 32),
        ("lore-revision/src/fs/realize.rs", 8),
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
        ("lore-revision/src/fs/realize.rs", 8),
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
/// the apply, and, where it takes no cancel, in the realize of the apply, between the fragments of
/// the file it writes, and in the commit it makes, the fragments of the file it commits included.
const CHERRY_PICK_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/commit.rs", 20),
        ("lore-revision/src/fs/realize.rs", 8),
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
/// apply, and, where it takes no cancel, in the realize of the apply and in the commit it makes.
const REVERT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/commit.rs", 15),
        ("lore-revision/src/fs/realize.rs", 2),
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
/// the check before the apply, and, where it takes no cancel, the realize of the apply.
const RESTART_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/fs/realize.rs", 2),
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
/// no cancel, in the realize of what it writes back and between the fragments of the file it writes
/// back.
const ABORT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/fs/realize.rs", 8),
        ("lore-revision/src/state/diff.rs", 6),
        ("lore-storage/src/defragment.rs", 20),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a resolve checks: in its reads, once for each path it names, once for each file it reads,
/// once for each file as it looks for the current branch's copy, and once for each file it keeps
/// as it checks that it keeps each file once; and once before its first write.
const RESOLVE_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 3),
        ("lore-revision/src/stage.rs", 2),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 3),
        ("lore-revision/src/stage.rs", 2),
    ],
    carried: &[],
};

/// Where a resolve that takes a side checks, in a merge holding no file a side spells otherwise and
/// none the branches hold under different node IDs: in its reads, once for each path as it finds
/// what it writes there, once for each path as it checks that writing there loses no local work,
/// and once for each file it keeps as it checks that it keeps each file once; and once before its
/// first write.
const RESOLVE_SIDE_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/stage.rs", 4)],
    cancelled: &[("lore-revision/src/stage.rs", 4)],
    carried: &[],
};

/// Where a resolve taking the merged branch's side of a file the default branch deleted checks: in
/// its reads, once for each path as it finds what it writes there, once for each path as it checks
/// that writing there loses no local work, once for each file it keeps as it checks that it keeps
/// each file once, which the default branch's side lacks, in the walk of the merge's staged
/// directories that looks for another node of the file, once for each directory it reads and once
/// before each read of that directory's children, the last, which finds none, included; after the
/// walk, once for each file; and once before its first write.
const RESOLVE_THEIRS_DELETED_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/stage.rs", 15)],
    cancelled: &[("lore-revision/src/stage.rs", 7)],
    carried: &[],
};

/// Where a resolve as mine of a file the default branch deleted checks, the merge's node of the
/// file staged for deletion: in its reads, once for each path as it finds what it writes there,
/// once for each path as it checks that writing there loses no local work, in the walk of the
/// merge's staged directories that looks for another node of the file a resolve kept, once for
/// each directory it reads and once before each read of that directory's children, the last,
/// which finds none, included; after the walk, once for each file it deletes; and once before its
/// first write.
const RESOLVE_MINE_DELETED_CHECKS: Checks = Checks {
    counted: &[("lore-revision/src/stage.rs", 14)],
    cancelled: &[("lore-revision/src/stage.rs", 6)],
    carried: &[],
};

/// Where a resolve of [`RESPELLED`] taking the merged branch's side checks: in its reads, once for
/// each path as it finds what it writes there, once for each path as it checks that writing there
/// loses no local work, and in that check's comparison with the working tree of the file's other
/// spelling, which it removes; once for each file it restores at another spelling as it checks
/// that merging the spellings of its directories loses no local work, and once for each file it
/// keeps as it checks that it keeps each file once; and once before its first write.
#[cfg(target_os = "linux")]
const RESOLVE_THEIRS_RESPELLED_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/stage.rs", 5),
        ("lore-revision/src/state/os_diff.rs", 1),
    ],
    cancelled: &[
        ("lore-revision/src/stage.rs", 5),
        ("lore-revision/src/state/os_diff.rs", 1),
    ],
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

/// Moves the entry at `from` to `to` in the working tree of the instance at `root`, stages the move
/// and commits it.
#[cfg(target_os = "linux")]
async fn commit_move(root: &Path, from: &str, to: &str) {
    std::fs::rename(root.join(from), root.join(to)).expect("move an entry");
    let at = |path: &str| LoreString::from(root.join(path).display().to_string().as_str());
    let moved = lore::file::stage_move(
        globals_at(root),
        lore::file::LoreFileStageMoveArgs {
            from_path: at(from),
            to_path: at(to),
        },
        None,
    )
    .await;
    assert_eq!(moved, 0, "stage the move");
    stage_and_commit(root, "move").await;
}

/// An instance at `root` with a merge of [`FEATURE`] left staged, whose conflict is at [`BOTH`],
/// which [`FEATURE`] changed and the default branch deleted.
async fn deleted_here_instance(root: &Path) {
    crate::call::new_local_repository(root).await;
    write_base(root);
    stage_and_commit(root, "base").await;
    create_branch(globals_at(root), FEATURE, None).await;
    switch(globals_at(root), FEATURE).await;
    write(root, BOTH, "feature 0");
    stage_and_commit(root, "feature").await;
    switch(
        globals_at(root),
        lore_revision::branch::DEFAULT_DEFAULT_NAME,
    )
    .await;
    std::fs::remove_file(root.join(BOTH)).expect("delete a file");
    stage_and_commit(root, "main").await;
    merged_without_commit(root).await;
}

/// An instance at `root` with a merge of [`FEATURE`] left staged, in which both branches renamed
/// `dir3` in letter case alone, [`FEATURE`] to `Dir3` and the default branch to `DIR3`, and edited
/// the file below it, so the merge conflicts at the directory and at [`RESPELLED`].
#[cfg(target_os = "linux")]
async fn respelled_instance(root: &Path) {
    crate::call::new_local_repository(root).await;
    write_base(root);
    stage_and_commit(root, "base").await;
    create_branch(globals_at(root), FEATURE, None).await;
    switch(globals_at(root), FEATURE).await;
    commit_move(root, "dir3", "Dir3").await;
    write(root, "Dir3/file3.txt", "feature 3");
    stage_and_commit(root, "feature").await;
    switch(
        globals_at(root),
        lore_revision::branch::DEFAULT_DEFAULT_NAME,
    )
    .await;
    commit_move(root, "dir3", "DIR3").await;
    write(root, RESPELLED, "main 3");
    stage_and_commit(root, "main").await;
    merged_without_commit(root).await;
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

/// Where a merge of every link checks with dirty marks alone staged: as without them, once more
/// before it stores the marks it carries to its commit, which a stop at any later site before the
/// apply leaves, and, where it takes no cancel, as its commit marks the carried paths dirty again.
const MERGE_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch.rs", 6),
        ("lore-revision/src/branch/merge.rs", 3),
        ("lore-revision/src/commit.rs", 32),
        ("lore-revision/src/file/dirty.rs", 2),
        ("lore-revision/src/fs/realize.rs", 8),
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

/// Where a cherry-pick checks with dirty marks alone staged: as without them, once more before it
/// stores the marks it carries to its commit, which a stop at any later site before the apply
/// leaves, and, where it takes no cancel, as its commit marks the carried paths dirty again.
const CHERRY_PICK_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 20),
        ("lore-revision/src/file/dirty.rs", 2),
        ("lore-revision/src/fs/realize.rs", 8),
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

/// Where a revert checks with dirty marks alone staged: as without them, once more before it stores
/// the marks it carries to its commit, which a stop at any later site before the apply leaves, and,
/// where it takes no cancel, as its commit marks the carried paths dirty again.
const REVERT_CARRYING_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/commit.rs", 15),
        ("lore-revision/src/file/dirty.rs", 2),
        ("lore-revision/src/fs/realize.rs", 2),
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
async fn the_sweep_stops_a_merge_resolve_taking_theirs_of_a_file_deleted_here_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-merge-resolve-theirs-deleted-");
    deleted_here_instance(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeResolveTheirs,
        RESOLVE_THEIRS_DELETED_CHECKS,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_resolve_taking_mine_of_a_file_deleted_here_before_it_writes() {
    let template = TempDir::new("lore-check-sweep-merge-resolve-mine-deleted-");
    deleted_here_instance(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeResolveMine,
        RESOLVE_MINE_DELETED_CHECKS,
    )
    .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_merge_resolve_taking_theirs_below_a_respelled_directory_before_it_writes()
 {
    let template = TempDir::new("lore-check-sweep-merge-resolve-theirs-respelled-");
    respelled_instance(template.path()).await;
    sweep_merge(
        template.path(),
        SweptCall::MergeResolveTheirsRespelled,
        RESOLVE_THEIRS_RESPELLED_CHECKS,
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

/// Where a revert's restart checks: the diff, the check before the apply, and, where it takes no
/// cancel, the realize of the apply.
const REVERT_RESTART_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/fs/realize.rs", 2),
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

/// Where a revert's abort checks: the diff it reverts, the check before its first write, and, where
/// it takes no cancel, the realize of what it writes back.
const REVERT_ABORT_CHECKS: Checks = Checks {
    counted: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/fs/realize.rs", 4),
        ("lore-revision/src/state/diff.rs", 6),
    ],
    cancelled: &[
        ("lore-revision/src/branch/merge.rs", 1),
        ("lore-revision/src/state/diff.rs", 1),
    ],
    carried: &[],
};

/// Where a revert's resolve checks: as a merge's resolve ([`RESOLVE_CHECKS`]).
const REVERT_RESOLVE_CHECKS: Checks = RESOLVE_CHECKS;

/// Where a revert's resolve that takes a side checks: as a merge's ([`RESOLVE_SIDE_CHECKS`]).
const REVERT_RESOLVE_SIDE_CHECKS: Checks = RESOLVE_SIDE_CHECKS;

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
