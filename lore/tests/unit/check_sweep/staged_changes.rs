// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps that stop a status with scan, check of dirty marks or reset, a stage, an unstage, a
//! marking of files dirty and their move and copy forms at each place they can stop, and what each
//! stop leaves.
//!
//! The instance holds three revisions of four files, one in each of four directories. Before each
//! run it is put back at the last of them, with nothing staged, its latest there, and the working
//! tree changed the same way: two files rewritten, two added and one deleted, and what the sweep
//! adds to that. A stopped call completes as cancelled once, and leaves the staged changes and
//! dirty marks the instance holds, and its working tree, as they were before it, but where a reset
//! of the staged changes stopped past their drop, which leaves nothing staged or marked. A call the
//! sweep does not stop completes with its own status, and one stopped where it takes no cancel
//! leaves what the call leaves run to its end. Nothing of the call changes the instance once it has
//! completed.
//!
//! After each stop the process carries on with a fixed set of calls: a status with scan, the swept
//! call with no token, a status of the staged changes, and a stage and commit of a new file. A new
//! process makes the same calls on a copy of the instance taken where the run left it, and each
//! call reports there what it reports in this process.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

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
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::revision_server::Reply;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;

use super::PASSES;
use super::assert_completed_once;
use super::by_file;
use super::copy_directory;
use super::distinct_sites;
use super::flushed;
use super::globals_at;
use super::globals_with_token;
use super::instance_with_changes;
use super::latest_revision;
use super::name_the_remote;
use super::online_globals_with_token;
use super::revision_info_of;
use super::stage_and_commit_with;
use super::stop_once_at_each;
use super::working_tree;
use super::write;
use crate::call::test_support::recording_callback;

/// The variables naming, to a new process of this binary, the instance it carries on in, the call
/// it makes, and the file it writes what its calls report to.
const NEW_PROCESS_INSTANCE: &str = "LORE_STAGING_SWEEP_INSTANCE";
const NEW_PROCESS_CALL: &str = "LORE_STAGING_SWEEP_CALL";
const NEW_PROCESS_REPORT: &str = "LORE_STAGING_SWEEP_REPORT";
/// The test a new process of this binary runs.
const NEW_PROCESS_TEST: &str = "check_sweep::staged_changes::later_calls_in_a_new_process";

/// The files the working tree changes before each run: two rewritten, two added, one deleted.
const REWRITTEN: [&str; 2] = ["dir0/file0.txt", "dir1/file1.txt"];
const ADDED: [&str; 2] = ["dir1/new.txt", "dir2/sub/deep.txt"];
const DELETED: &str = "dir3/file3.txt";

/// `path`, relative to `root`, as the C API takes it: the root itself as `.`, and any other path
/// absolute.
fn lore_path(root: &Path, path: &str) -> LoreString {
    if path == "." {
        return LoreString::from_str(path);
    }
    LoreString::from(root.join(path).display().to_string().as_str())
}

/// `paths`, relative to `root`, as the C API takes them.
fn lore_paths(root: &Path, paths: &[String]) -> LoreArray<LoreString> {
    LoreArray::from(
        paths
            .iter()
            .map(|path| lore_path(root, path))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

/// `paths` as owned strings.
fn owned(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| path.to_string()).collect()
}

/// A call the sweeps make.
#[derive(Clone, Debug)]
enum SweptCall {
    Status {
        scan: bool,
        check_dirty: bool,
        reset: bool,
    },
    Stage {
        scan: bool,
        paths: Vec<String>,
    },
    StageMove {
        from: String,
        to: String,
    },
    Unstage {
        paths: Vec<String>,
    },
    Dirty {
        check_dirty: bool,
        paths: Vec<String>,
    },
    DirtyMove {
        from: String,
        to: String,
    },
    DirtyCopy {
        from: String,
        to: String,
    },
}

impl SweptCall {
    /// Makes the call on the instance at `root`, which `globals` name.
    fn run(
        &self,
        root: &Path,
        globals: LoreGlobalArgs,
        callback: LoreEventCallback,
    ) -> impl Future<Output = i32> {
        let call = self.clone();
        let root = root.to_path_buf();
        async move {
            match call {
                SweptCall::Status {
                    scan,
                    check_dirty,
                    reset,
                } => {
                    lore::repository::status(
                        globals,
                        status_args(scan, check_dirty, reset),
                        callback,
                    )
                    .await
                }
                SweptCall::Stage { scan, paths } => {
                    lore::file::stage(
                        globals,
                        lore::file::LoreFileStageArgs {
                            paths: lore_paths(&root, &paths),
                            case_change: 0,
                            scan: scan.into(),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::StageMove { from, to } => {
                    lore::file::stage_move(
                        globals,
                        lore::file::LoreFileStageMoveArgs {
                            from_path: lore_path(&root, &from),
                            to_path: lore_path(&root, &to),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::Unstage { paths } => {
                    lore::file::unstage(
                        globals,
                        lore::file::LoreFileUnstageArgs {
                            paths: lore_paths(&root, &paths),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::Dirty { check_dirty, paths } => {
                    // Boxed: inline, this future takes the layout of `set_up`'s future past the
                    // compiler's query depth limit.
                    Box::pin(lore::file::dirty(
                        globals,
                        lore::file::LoreFileDirtyArgs {
                            paths: lore_paths(&root, &paths),
                            check_dirty: check_dirty.into(),
                        },
                        callback,
                    ))
                    .await
                }
                SweptCall::DirtyMove { from, to } => {
                    lore::file::dirty_move(
                        globals,
                        lore::file::LoreFileDirtyMoveArgs {
                            from_path: lore_path(&root, &from),
                            to_path: lore_path(&root, &to),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::DirtyCopy { from, to } => {
                    lore::file::dirty_copy(
                        globals,
                        lore::file::LoreFileDirtyCopyArgs {
                            from_path: lore_path(&root, &from),
                            to_path: lore_path(&root, &to),
                        },
                        callback,
                    )
                    .await
                }
            }
        }
    }

    /// The call as a line a new process reads back with [`Self::parse`].
    fn line(&self) -> String {
        let flag = |set: &bool| u8::from(*set).to_string();
        match self {
            SweptCall::Status {
                scan,
                check_dirty,
                reset,
            } => format!(
                "status {} {} {}",
                flag(scan),
                flag(check_dirty),
                flag(reset)
            ),
            SweptCall::Stage { scan, paths } => format!("stage {} {}", flag(scan), paths.join(",")),
            SweptCall::StageMove { from, to } => format!("stage-move {from} {to}"),
            SweptCall::Unstage { paths } => format!("unstage {}", paths.join(",")),
            SweptCall::Dirty { check_dirty, paths } => {
                format!("dirty {} {}", flag(check_dirty), paths.join(","))
            }
            SweptCall::DirtyMove { from, to } => format!("dirty-move {from} {to}"),
            SweptCall::DirtyCopy { from, to } => format!("dirty-copy {from} {to}"),
        }
    }

    fn parse(line: &str) -> Self {
        let parts: Vec<&str> = line.split(' ').collect();
        let set = |index: usize| parts[index] == "1";
        let listed = |index: usize| parts[index].split(',').map(str::to_string).collect();
        match parts[0] {
            "status" => SweptCall::Status {
                scan: set(1),
                check_dirty: set(2),
                reset: set(3),
            },
            "stage" => SweptCall::Stage {
                scan: set(1),
                paths: listed(2),
            },
            "stage-move" => SweptCall::StageMove {
                from: parts[1].to_string(),
                to: parts[2].to_string(),
            },
            "unstage" => SweptCall::Unstage { paths: listed(1) },
            "dirty" => SweptCall::Dirty {
                check_dirty: set(1),
                paths: listed(2),
            },
            "dirty-move" => SweptCall::DirtyMove {
                from: parts[1].to_string(),
                to: parts[2].to_string(),
            },
            _ => SweptCall::DirtyCopy {
                from: parts[1].to_string(),
                to: parts[2].to_string(),
            },
        }
    }
}

/// The arguments of a status of the whole instance that reports its staged changes and dirty
/// marks, scanning, checking dirty marks and dropping the staged changes first as asked.
fn status_args(
    scan: bool,
    check_dirty: bool,
    reset: bool,
) -> lore::repository::LoreRepositoryStatusArgs {
    lore::repository::LoreRepositoryStatusArgs {
        staged: 1,
        scan: scan.into(),
        check_dirty: check_dirty.into(),
        reset: reset.into(),
        sync_point: 0,
        revision_only: 0,
        count: 0,
        paths: LoreArray::default(),
    }
}

/// A file a status reports: its path, its action, and whether its change is staged and whether it
/// is marked dirty.
type Reported = (String, u32, bool, bool);

/// The files the status of `args` of the instance at `root` reports, and the staged revision.
async fn reported(
    root: &Path,
    args: lore::repository::LoreRepositoryStatusArgs,
) -> (Hash, BTreeSet<Reported>) {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(globals_at(root), args, callback).await;
    assert_eq!(status, 0, "the status");
    let events = events.lock().unwrap();
    let staged = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::RepositoryStatusRevision(data) => Some(data.revision_staged),
            _ => None,
        })
        .expect("the status reports the revision");
    let files = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RepositoryStatusFile(data)
                if data.r#type == lore::interface::LoreNodeType::File =>
            {
                Some((
                    data.path.to_string(),
                    data.action as u32,
                    data.flag_staged != 0,
                    data.flag_dirty != 0,
                ))
            }
            _ => None,
        })
        .collect();
    (staged, files)
}

/// What the instance at `root` records of its staged changes: the staged revision, and each file
/// a status of the staged changes reports, staged or marked dirty.
#[derive(Clone, Debug, PartialEq)]
struct Records {
    staged: Hash,
    files: BTreeSet<Reported>,
}

impl Records {
    /// Whether these record nothing staged and nothing marked dirty.
    fn hold_nothing(&self) -> bool {
        self.staged.is_zero() && self.files.is_empty()
    }

    /// Whether these record what `other` records, the staged revision's signature aside.
    fn match_apart_from_signature(&self, other: &Records) -> bool {
        self.staged.is_zero() == other.staged.is_zero() && self.files == other.files
    }
}

async fn records(root: &Path) -> Records {
    let (staged, files) = reported(root, status_args(false, false, false)).await;
    Records { staged, files }
}

/// The files a status with scan of the instance at `root` reports.
async fn scanned(root: &Path) -> BTreeSet<Reported> {
    reported(root, status_args(true, false, false)).await.1
}

/// The records and the working tree of the instance at `root`.
async fn instance_state(root: &Path) -> (Records, BTreeMap<String, Vec<u8>>) {
    (records(root).await, working_tree(root))
}

/// Makes `call` with no token on the instance at `root`, which succeeds.
async fn made_with_no_token(root: &Path, call: SweptCall) {
    let (_events, callback) = recording_callback();
    assert_eq!(
        call.run(root, globals_at(root), callback).await,
        0,
        "{call:?} succeeds"
    );
}

/// Puts the instance at `root` on `revision`, with nothing staged and its working tree holding what
/// `revision` holds.
async fn synced_back_to(root: &Path, revision: Hash) {
    made_with_no_token(
        root,
        SweptCall::Status {
            scan: false,
            check_dirty: false,
            reset: true,
        },
    )
    .await;
    let (_events, callback) = recording_callback();
    let synced = lore::revision::sync(
        globals_at(root),
        lore::revision::LoreRevisionSyncArgs {
            revision: revision.to_string().into(),
            reset: 1,
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(synced, 0, "the sync back to the revision");
}

/// Puts the instance at `root` at `base`, with nothing staged, its latest there, and its working
/// tree holding what `base` holds changed as the module describes.
async fn at_base_with_changes(root: &Path, base: Hash) {
    synced_back_to(root, base).await;
    let reset = lore::branch::reset(
        globals_at(root),
        lore::branch::LoreBranchResetArgs {
            revision: base.to_string().into(),
            branch: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(reset, 0, "the reset of the branch's latest");
    for path in REWRITTEN {
        write(root, path, format!("rewritten {path}").as_bytes());
    }
    for path in ADDED {
        write(root, path, format!("added {path}").as_bytes());
    }
    std::fs::remove_file(root.join(DELETED)).expect("delete a file");
    flushed(root).await;
}

/// What the fixed set of later calls reports: the files a status with scan reports, the status of
/// the swept call made with no token, what the staged changes then record apart from the staged
/// revision's signature, and the number of the revision a stage and commit of a new file commits.
#[derive(Debug, PartialEq)]
struct LaterCalls {
    scanned: BTreeSet<Reported>,
    call: i32,
    staged: bool,
    files: BTreeSet<Reported>,
    committed: u64,
}

/// Makes the fixed set of later calls on the instance at `root`.
async fn later_calls(root: &Path, call: &SweptCall) -> LaterCalls {
    let scanned = scanned(root).await;
    let (_events, callback) = recording_callback();
    let status = call.run(root, globals_at(root), callback).await;
    let after = records(root).await;
    write(root, "later.txt", b"a later call");
    let staged = lore::file::stage(
        globals_at(root),
        lore::file::LoreFileStageArgs {
            paths: lore_paths(root, &owned(&["later.txt"])),
            case_change: 0,
            scan: 0,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "the stage of a new file");
    let committed = lore::revision::commit(
        globals_at(root),
        lore::revision::LoreRevisionCommitArgs {
            message: "later".into(),
            link: LoreString::default(),
            link_paths: LoreArray::default(),
            link_messages: LoreArray::default(),
            layer: LoreString::default(),
            layer_paths: LoreArray::default(),
            layer_messages: LoreArray::default(),
            metadata_keys: LoreArray::default(),
            metadata_values: LoreArray::default(),
            metadata_formats: LoreArray::default(),
        },
        None,
    )
    .await;
    assert_eq!(committed, 0, "the commit");
    let (events, callback) = recording_callback();
    let info = lore::revision::info(globals_at(root), revision_info_of("latest"), callback).await;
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
        scanned,
        call: status,
        staged: !after.staged.is_zero(),
        files: after.files,
        committed,
    }
}

/// What the fixed set of later calls reports in a new process of this binary, made on a copy of
/// the instance at `root` as it stands.
fn reported_by_a_new_process(root: &Path, call: &SweptCall) -> String {
    let copies = TempDir::new("lore-check-sweep-staging-copy-");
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
#[ignore = "the new process of the staging sweeps, which starts it"]
async fn later_calls_in_a_new_process() {
    let (Ok(root), Ok(call), Ok(report)) = (
        std::env::var(NEW_PROCESS_INSTANCE),
        std::env::var(NEW_PROCESS_CALL),
        std::env::var(NEW_PROCESS_REPORT),
    ) else {
        return;
    };
    let reported = later_calls(Path::new(&root), &SweptCall::parse(&call)).await;
    std::fs::write(report, format!("{reported:?}")).expect("write the report");
}

/// What a call stopped before it stored anything leaves of the records.
#[derive(Clone, Copy)]
enum Stopped {
    /// The records as they were before the call.
    AsBefore,
    /// The records as they were, or nothing staged and nothing marked, as a reset of the staged
    /// changes leaves them once it dropped them.
    AsBeforeOrNothing,
}

/// A sweep of one call: what the instance holds where it starts, the call, what a stop leaves of
/// the records, and where the call checks.
struct SweptStaging<Setup> {
    /// Puts the instance where the call starts from, with no token, once it is at the base with
    /// its changes.
    setup: Setup,
    call: SweptCall,
    stopped: Stopped,
    /// Each file the call checks or waits in, with how many times it does so there run to its end.
    checks: &'static [(&'static str, usize)],
}

/// Puts the instance at `root` where `swept` starts from, then waits for the library's work on it
/// to end, so the call that follows waits for none of it.
async fn set_up(root: &Path, base: Hash, setup: &impl AsyncFn()) {
    at_base_with_changes(root, base).await;
    setup().await;
    flushed(root).await;
}

/// Sweeps `swept` on the instance at `root`, made by [`instance_with_changes`], whose latest
/// revision is the base each run starts from.
async fn sweep_staging(root: &Path, swept: SweptStaging<impl AsyncFn()>) {
    let base = latest_revision(root).await;
    set_up(root, base, &swept.setup).await;
    let (events, callback) = recording_callback();
    assert_eq!(
        swept.call.run(root, globals_at(root), callback).await,
        0,
        "the call succeeds"
    );
    assert_completed_once(&events, 0);
    let (done, done_tree) = instance_state(root).await;

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    set_up(root, base, &swept.setup).await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let counted_status = swept
        .call
        .run(root, globals_with_token(root, token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted_status, 0, "the call succeeds with a token");
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        swept
            .checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to"
    );
    let sites = distinct_sites(&counted);

    let mut stopped = BTreeSet::new();
    for _ in 0..PASSES {
        for (site, &location) in &sites {
            if stopped.contains(site) {
                continue;
            }
            set_up(root, base, &swept.setup).await;
            let (before, before_tree) = instance_state(root).await;
            let sweep = start_sweep_at(&within, location);
            let (events, callback) = recording_callback();
            let status = swept
                .call
                .run(root, globals_with_token(root, token), callback)
                .await;
            end_sweep(&sweep);
            assert_completed_once(&events, status);
            let (after, tree) = instance_state(root).await;
            flushed(root).await;
            assert_eq!(
                instance_state(root).await,
                (after.clone(), tree.clone()),
                "nothing of the call runs once it completed, stopped at {site}"
            );
            if sweep.stopped_at().is_none() {
                assert_eq!(status, 0, "a call not stopped reports its own status");
                continue;
            }
            stopped.insert(site.clone());
            if status == 0 {
                assert!(
                    after.match_apart_from_signature(&done) && tree == done_tree,
                    "a call stopped at {site} where it takes no cancel goes on"
                );
            } else {
                assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
                assert_eq!(tree, before_tree, "the working tree at a stop at {site}");
                let left = match swept.stopped {
                    Stopped::AsBefore => after == before,
                    Stopped::AsBeforeOrNothing => after == before || after.hold_nothing(),
                };
                assert!(
                    left,
                    "the records at a stop at {site}: {after:?}, before the call {before:?}"
                );
            }
            let in_a_new_process = reported_by_a_new_process(root, &swept.call);
            let in_this_process = later_calls(root, &swept.call).await;
            assert_eq!(
                format!("{in_this_process:?}"),
                in_a_new_process,
                "the later calls after a stop at {site} report as in a new process"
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
}

/// The instance of [`instance_with_changes`] at `prefix`.
async fn instance(prefix: &str) -> TempDir {
    let root = TempDir::new(prefix);
    instance_with_changes(root.path()).await;
    root
}

/// Marks the changed files of the working tree at `root` dirty, and one file that is unchanged.
async fn marked_dirty(root: &Path) {
    let mut paths = owned(&REWRITTEN);
    paths.extend(owned(&ADDED));
    paths.push(DELETED.to_string());
    paths.push("dir2/file2.txt".to_string());
    made_with_no_token(
        root,
        SweptCall::Dirty {
            check_dirty: false,
            paths,
        },
    )
    .await;
}

/// Stages the changes below `dir0` and `dir1` of the working tree at `root`.
async fn staged(root: &Path) {
    made_with_no_token(
        root,
        SweptCall::Stage {
            scan: true,
            paths: owned(&["dir0", "dir1"]),
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_status_with_scan_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-status-scan-").await;
    let swept = SweptStaging {
        setup: async || {},
        call: SweptCall::Status {
            scan: true,
            check_dirty: false,
            reset: false,
        },
        stopped: Stopped::AsBefore,
        checks: &[
            ("lore-revision/src/repository/status.rs", 2),
            ("lore-revision/src/state/os_diff.rs", 6),
        ],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_status_checking_dirty_marks_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-status-check-dirty-").await;
    let swept = SweptStaging {
        setup: async || marked_dirty(root.path()).await,
        call: SweptCall::Status {
            scan: false,
            check_dirty: true,
            reset: false,
        },
        stopped: Stopped::AsBefore,
        checks: &[
            ("lore-revision/src/repository/status.rs", 1),
            ("lore-revision/src/state/diff.rs", 10),
        ],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_status_resetting_the_staged_changes_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-status-reset-").await;
    let swept = SweptStaging {
        setup: async || staged(root.path()).await,
        call: SweptCall::Status {
            scan: true,
            check_dirty: false,
            reset: true,
        },
        stopped: Stopped::AsBeforeOrNothing,
        checks: &[
            ("lore-revision/src/repository/status.rs", 3),
            ("lore-revision/src/state/os_diff.rs", 6),
        ],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_stage_of_files_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-stage-files-").await;
    let swept = SweptStaging {
        setup: async || {},
        call: SweptCall::Stage {
            scan: false,
            paths: owned(&[REWRITTEN[0], ADDED[0], DELETED]),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/stage.rs", 7)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_stage_of_directories_with_scan_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-stage-scan-").await;
    let swept = SweptStaging {
        setup: async || {},
        call: SweptCall::Stage {
            scan: true,
            paths: owned(&["dir1", "dir2", "dir3"]),
        },
        stopped: Stopped::AsBefore,
        checks: &[
            ("lore-revision/src/file/stage.rs", 7),
            ("lore-revision/src/stage.rs", 4),
        ],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_stage_of_the_marked_files_of_the_tree_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-stage-marked-").await;
    let swept = SweptStaging {
        setup: async || marked_dirty(root.path()).await,
        call: SweptCall::Stage {
            scan: false,
            paths: owned(&["."]),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/stage.rs", 8)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_stage_of_a_move_at_its_check() {
    let root = instance("lore-check-sweep-stage-move-").await;
    let swept = SweptStaging {
        setup: async || {
            std::fs::rename(
                root.path().join("dir2/file2.txt"),
                root.path().join("dir2/moved.txt"),
            )
            .expect("move a file");
        },
        call: SweptCall::StageMove {
            from: "dir2/file2.txt".to_string(),
            to: "dir2/moved.txt".to_string(),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/stage.rs", 1)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_unstage_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-unstage-").await;
    let swept = SweptStaging {
        setup: async || staged(root.path()).await,
        call: SweptCall::Unstage {
            paths: owned(&["dir0", REWRITTEN[1], ADDED[0]]),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/unstage.rs", 5)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_marking_of_files_dirty_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-dirty-").await;
    let swept = SweptStaging {
        setup: async || {},
        call: SweptCall::Dirty {
            check_dirty: false,
            paths: owned(&[REWRITTEN[0], "dir1", "dir2", DELETED]),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/dirty.rs", 8)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_check_of_dirty_marks_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-dirty-check-").await;
    let swept = SweptStaging {
        setup: async || marked_dirty(root.path()).await,
        call: SweptCall::Dirty {
            check_dirty: true,
            paths: owned(&["dir0", "dir1", "dir2/file2.txt"]),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/dirty.rs", 6)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_dirty_move_at_its_check() {
    let root = instance("lore-check-sweep-dirty-move-").await;
    let swept = SweptStaging {
        setup: async || {
            std::fs::rename(
                root.path().join("dir2/file2.txt"),
                root.path().join("dir2/moved.txt"),
            )
            .expect("move a file");
        },
        call: SweptCall::DirtyMove {
            from: "dir2/file2.txt".to_string(),
            to: "dir2/moved.txt".to_string(),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/dirty.rs", 1)],
    };
    sweep_staging(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_dirty_copy_at_its_check() {
    let root = instance("lore-check-sweep-dirty-copy-").await;
    let swept = SweptStaging {
        setup: async || {
            std::fs::copy(
                root.path().join("dir2/file2.txt"),
                root.path().join("dir2/copy.txt"),
            )
            .expect("copy a file");
        },
        call: SweptCall::DirtyCopy {
            from: "dir2/file2.txt".to_string(),
            to: "dir2/copy.txt".to_string(),
        },
        stopped: Stopped::AsBefore,
        checks: &[("lore-revision/src/file/dirty.rs", 1)],
    };
    sweep_staging(root.path(), swept).await;
}

/// Names a remote of the instance at `root` whose revision service answers as `server` is
/// scripted to.
async fn name_a_scripted_remote(root: &Path) -> Arc<ScriptedRevisionServer> {
    let server = ScriptedRevisionServer::new(Default::default());
    let revision = server.revision().await;
    let protocol = HeldProtocol::holding_environment().serving_revision(move || revision.clone());
    protocol.release();
    name_the_remote(root, Arc::new(protocol));
    server
}

/// A status with scan whose query of the branch's remote latest is answered with a request to slow
/// down stops in the wait before it asks again, reports cancelled without reporting the revision,
/// and stores nothing. A status with scan made after it finds the changes of the working tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_stopped_in_its_remote_branch_query_reports_cancelled_and_stores_nothing() {
    let root = instance("lore-check-sweep-status-remote-").await;
    let root = root.path();
    let base = latest_revision(root).await;
    let server = name_a_scripted_remote(root).await;
    at_base_with_changes(root, base).await;
    let (before, before_tree) = instance_state(root).await;
    let call = SweptCall::Status {
        scan: true,
        check_dirty: false,
        reset: false,
    };

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    server.script_gets([Reply::Throttled, Reply::Answered]);
    let counting = start_sweep(&within, 0);
    let (_events, callback) = recording_callback();
    let counted = call
        .run(root, online_globals_with_token(root, token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted, 0, "the status succeeds");
    let site = counting
        .sites()
        .into_iter()
        .find(|site| {
            site.file()
                .replace('\\', "/")
                .ends_with("lore-transport/src/grpc/mod.rs")
        })
        .expect("the query waits after the request to slow down");

    at_base_with_changes(root, base).await;
    server.script_gets([Reply::Throttled, Reply::Answered]);
    let sweep = start_sweep_at(&within, site);
    let (events, callback) = recording_callback();
    let status = call
        .run(root, online_globals_with_token(root, token), callback)
        .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(sweep.stopped_at(), Some(site));
    assert_eq!(status, Cancelled.ffi_code());
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, LoreEvent::RepositoryStatusRevision(_))),
        "the stopped status reports no revision"
    );
    assert_eq!(instance_state(root).await, (before, before_tree));
    let found: BTreeSet<String> = scanned(root).await.into_iter().map(|file| file.0).collect();
    let changed: BTreeSet<String> = REWRITTEN
        .iter()
        .chain(ADDED.iter())
        .chain([DELETED].iter())
        .map(|path| path.to_string())
        .collect();
    assert_eq!(found, changed, "a later status with scan finds the changes");
}

/// Makes a branch from the latest revision of the instance at `root`, switches the instance to it
/// and commits a file on it.
async fn on_a_branch_with_a_revision_of_its_own(root: &Path) {
    let created = lore::branch::create(
        globals_at(root),
        lore::branch::LoreBranchCreateArgs {
            branch: "feature".into(),
            category: LoreString::default(),
            id: LoreString::default(),
            scope: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "create the branch");
    let switched = lore::branch::switch(
        globals_at(root),
        lore::branch::LoreBranchSwitchArgs {
            branch: "feature".into(),
            revision: LoreString::default(),
            reset: 0,
            bare: 0,
        },
        None,
    )
    .await;
    assert_eq!(switched, 0, "switch to the branch");
    write(root, "dir0/feature.txt", b"feature");
    stage_and_commit_with(globals_at(root), "feature").await;
}

/// A status with scan that reports the revision alone and searches for the revision last merged in
/// from the parent branch, on a branch with a revision of its own, reports cancelled at each of its
/// checks, the checks of the search's walk included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_reporting_the_revision_alone_reports_cancelled_at_each_of_its_checks() {
    let root = instance("lore-check-sweep-status-revision-only-").await;
    let root = root.path();
    on_a_branch_with_a_revision_of_its_own(root).await;
    let args = || lore::repository::LoreRepositoryStatusArgs {
        sync_point: 1,
        revision_only: 1,
        ..status_args(true, false, false)
    };

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    flushed(root).await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let counted = lore::repository::status(globals_with_token(root, token), args(), callback).await;
    end_sweep(&counting);
    assert_eq!(counted, 0, "the status succeeds with a token");
    assert_completed_once(&events, 0);
    let counted = counting.sites();

    stop_once_at_each(&distinct_sites(&counted), async |location| {
        flushed(root).await;
        let sweep = start_sweep_at(&within, location);
        let (events, callback) = recording_callback();
        let status =
            lore::repository::status(globals_with_token(root, token), args(), callback).await;
        end_sweep(&sweep);
        assert_completed_once(&events, status);
        let stopped = sweep.stopped_at()?;
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {stopped}");
        Some(stopped.to_string())
    })
    .await;
    lore::cancel::destroy(token);
    assert_eq!(
        by_file(&counted).get("lore-revision/src/repository/status.rs"),
        Some(&3),
        "the status checks at each revision of the search's walk and before it returns"
    );
}

/// A status resetting the staged changes, stopped in its scan once it dropped them, leaves nothing
/// staged and no file marked dirty, and the files changed on disk unmarked. A status with scan
/// then marks them, a sync to the branch's latest keeps them marked, a stage of the tree stages
/// them, and a commit commits them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_reset_stopped_past_the_drop_leaves_what_later_calls_take_up() {
    let root = instance("lore-check-sweep-status-reset-later-").await;
    let root = root.path();
    let base = latest_revision(root).await;
    write(root, "dir4/later.txt", b"on the latest");
    stage_and_commit_with(globals_at(root), "the latest").await;
    let latest = latest_revision(root).await;
    let behind = async || {
        synced_back_to(root, base).await;
        for path in REWRITTEN {
            write(root, path, format!("rewritten {path}").as_bytes());
        }
        made_with_no_token(
            root,
            SweptCall::Stage {
                scan: false,
                paths: owned(&[REWRITTEN[0]]),
            },
        )
        .await;
        made_with_no_token(
            root,
            SweptCall::Dirty {
                check_dirty: false,
                paths: owned(&[REWRITTEN[1]]),
            },
        )
        .await;
        flushed(root).await;
    };
    let call = SweptCall::Status {
        scan: true,
        check_dirty: false,
        reset: true,
    };

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    behind().await;
    let counting = start_sweep(&within, 0);
    let (_events, callback) = recording_callback();
    assert_eq!(
        call.run(root, globals_with_token(root, token), callback)
            .await,
        0,
        "the status succeeds"
    );
    end_sweep(&counting);
    let sites = counting.sites();
    assert!(
        sites.len() > 1,
        "the status checks past the drop: {sites:?}"
    );

    behind().await;
    let tree = working_tree(root);
    let sweep = start_sweep(&within, 2);
    let (events, callback) = recording_callback();
    let status = call
        .run(root, globals_with_token(root, token), callback)
        .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(
        status,
        Cancelled.ffi_code(),
        "stopped at {:?}",
        sweep.stopped_at()
    );
    assert!(
        records(root).await.hold_nothing(),
        "nothing staged or marked"
    );
    assert_eq!(working_tree(root), tree, "the working tree");

    let rewritten: BTreeSet<String> = REWRITTEN.iter().map(|path| path.to_string()).collect();
    let found: BTreeSet<String> = scanned(root).await.into_iter().map(|file| file.0).collect();
    assert_eq!(
        found, rewritten,
        "a status with scan marks the changed files"
    );

    let (_events, callback) = recording_callback();
    let synced = lore::revision::sync(
        globals_at(root),
        lore::revision::LoreRevisionSyncArgs {
            revision: latest.to_string().into(),
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(synced, 0, "the sync to the latest");
    assert!(
        root.join("dir4/later.txt").exists(),
        "the sync carries the tree"
    );
    let marked: BTreeSet<String> = records(root)
        .await
        .files
        .iter()
        .filter(|file| file.3 && !file.2)
        .map(|file| file.0.clone())
        .collect();
    assert_eq!(marked, rewritten, "the sync keeps them marked");

    made_with_no_token(
        root,
        SweptCall::Stage {
            scan: false,
            paths: owned(&["."]),
        },
    )
    .await;
    let staged_files: BTreeSet<String> = records(root)
        .await
        .files
        .iter()
        .filter(|file| file.2)
        .map(|file| file.0.clone())
        .collect();
    assert_eq!(staged_files, rewritten, "the stage of the tree stages them");

    stage_and_commit_with(globals_at(root), "after a stopped reset").await;
    assert!(records(root).await.hold_nothing(), "the commit takes them");
    let committed = latest_revision(root).await;
    assert_ne!(committed, latest, "the commit adds a revision");
    assert!(scanned(root).await.is_empty(), "nothing is left to find");
}

/// A status resetting the staged changes, stopped at its first check, keeps them: it checks before
/// it drops them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_reset_stopped_before_the_drop_keeps_the_staged_changes() {
    let root = instance("lore-check-sweep-status-reset-first-").await;
    let root = root.path();
    let base = latest_revision(root).await;
    at_base_with_changes(root, base).await;
    staged(root).await;
    flushed(root).await;
    let before = records(root).await;
    assert!(!before.staged.is_zero(), "the setup stages changes");

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = SweptCall::Status {
        scan: true,
        check_dirty: false,
        reset: true,
    }
    .run(root, globals_with_token(root, token), callback)
    .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, Cancelled.ffi_code());
    assert_eq!(records(root).await, before, "the staged changes are kept");
}

/// The token [`cancel_at_the_end_of_the_stage`] cancels.
static CANCELLED_AT_THE_END_OF_THE_STAGE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

unsafe extern "C" fn cancel_at_the_end_of_the_stage(event: &LoreEvent, _user_context: u64) {
    if matches!(event, LoreEvent::FileStageEnd(_)) {
        lore::interface::lore_cancel(
            CANCELLED_AT_THE_END_OF_THE_STAGE.load(std::sync::atomic::Ordering::Acquire),
        );
    }
}

/// A stage reports the end of its walks once it has taken its last check, so a cancel from the
/// callback that receives that event arrives while it stores the staged changes, which it does to
/// the end, reporting its own status.
#[test]
fn a_cancel_while_a_stage_stores_its_result_leaves_its_own_status() {
    let root = TempDir::new("lore-check-sweep-stage-stored-");
    let root = root.path();
    lore::runtime().block_on(async {
        instance_with_changes(root).await;
        let base = latest_revision(root).await;
        at_base_with_changes(root, base).await;
    });
    let token = lore::interface::lore_cancel_token_create();
    CANCELLED_AT_THE_END_OF_THE_STAGE.store(token, std::sync::atomic::Ordering::Release);
    let status = lore::interface::lore_file_stage(
        &globals_with_token(root, token),
        &lore::file::LoreFileStageArgs {
            paths: lore_paths(root, &owned(&[REWRITTEN[0], ADDED[0]])),
            case_change: 0,
            scan: 0,
        },
        lore_revision::interface::LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_at_the_end_of_the_stage),
        },
    );
    assert!(
        lore::cancel::find(token).is_some_and(|cancellation| cancellation.is_cancelled()),
        "the token is cancelled"
    );
    lore::interface::lore_cancel_token_destroy(token);
    assert_eq!(status, 0);
    let staged: BTreeSet<String> = lore::runtime()
        .block_on(records(root))
        .files
        .into_iter()
        .filter(|file| file.2)
        .map(|file| file.0)
        .collect();
    let named: BTreeSet<String> = owned(&[REWRITTEN[0], ADDED[0]]).into_iter().collect();
    assert_eq!(staged, named, "the stage stores what it staged");
}
