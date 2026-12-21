// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps that stop a sync and a branch switch at each place they can stop, and what each
//! stop leaves.
//!
//! The instance holds three revisions: the second rewrites a file, deletes a directory whole,
//! adds one, and rewrites a file of several fragments, and the third rewrites a file and adds
//! another. Each sweep puts the instance at one revision with no token, then makes the swept call,
//! which carries it to another, and stops it once at each site where it checks or waits. A stopped
//! call completes as cancelled, and leaves the instance's records as they were before it, a
//! working tree each of whose files holds whole what one of the two revisions holds there, or the
//! local work the call keeps, and no temporary file. A status with scan then reports each file
//! whose content is not the content of the revision the records name, and no other. A call the
//! sweep does not stop, one stopped where it takes no cancel included, completes with its own
//! status and leaves the instance at the revision it carries it to. Nothing of the call changes
//! the instance once it has completed.
//!
//! After each run the process carries on with a fixed set of calls: a status with scan, the swept
//! call with no token, the listing of the working tree, a status with scan, and a stage and commit
//! of a new file. A new process makes the same calls on a copy of the instance taken where the
//! run left it, and each call reports there what it reports in this process. The sweeps of a sync
//! and a branch switch that add or move a link, over the served remote, are in [`link`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::Hash as _;
use std::hash::Hasher as _;
use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore_base::cancellation::test_util::Sweep;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::runtime::Cancellation;

use super::assert_completed_once;
use super::by_file;
use super::copy_of;
use super::create_branch;
use super::distinct_sites;
use super::globals_at;
use super::globals_with_token;
use super::online_at;
use super::served_remote::ServedRemote;
use super::served_remote::Unreachable;
use super::served_remote::described;
use super::served_remote::serve_copies;
use super::served_remote::while_at_rest;
use super::stage_and_commit;
use super::stage_and_commit_with;
use super::stop_once_at_each;
use crate::call::test_support::recording_callback;

mod link;

/// The file of several fragments the revisions rewrite, and its size: past the size from which a
/// file is stored as a list of fragments.
const LISTED: &str = "listed.bin";
const LISTED_SIZE: usize = 640 * 1024;
/// The view that takes a directory the third revision changes out of the working tree, and the
/// view that holds the whole repository.
const NARROW_VIEW: &[u8] = b"/dir2\n";
const WIDE_VIEW: &[u8] = b"";
/// The file a sync over local work finds modified, which the third revision changes too, and
/// the file no revision holds.
const LOCALLY_MODIFIED: &str = "dir0/file0.txt";
const LOCAL_CONTENT: &[u8] = b"local work";
const UNTRACKED: &str = "local.txt";
/// The branch a switch lands on.
const OTHER_BRANCH: &str = "other";
/// The variables naming, to a new process of this binary, the instance it carries on in, the call
/// it makes, and the file it writes what its calls report to.
const NEW_PROCESS_INSTANCE: &str = "LORE_SWEEP_NEW_PROCESS_INSTANCE";
const NEW_PROCESS_CALL: &str = "LORE_SWEEP_NEW_PROCESS_CALL";
const NEW_PROCESS_REPORT: &str = "LORE_SWEEP_NEW_PROCESS_REPORT";
/// The variables naming, to a new process of this binary, the repositories the remote of the
/// sweep's calls serves, as [`described`] writes them, empty where the calls run offline, and the
/// queries of a branch that remote answers as unreachable, a line each ([`Unreachable::line`]).
const NEW_PROCESS_SERVED: &str = "LORE_SWEEP_NEW_PROCESS_SERVED";
const NEW_PROCESS_UNREACHABLE: &str = "LORE_SWEEP_NEW_PROCESS_UNREACHABLE";
/// The test a new process of this binary runs.
const NEW_PROCESS_TEST: &str = "check_sweep::sync::later_calls_in_a_new_process";

/// `size` bytes no two of which runs repeat, from `seed`, so that the file is stored as a list of
/// fragments with no hole and shares no fragment with one of another seed.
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

/// Writes `content` at `path` below `root`, creating its directory.
fn write(root: &Path, path: &str, content: &[u8]) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a file below the root"))
        .expect("make a directory");
    std::fs::write(path, content).expect("write a file");
}

/// The three revisions [`instance_with_three_revisions`] commits, oldest first.
struct Revisions([Hash; 3]);

/// An instance at `root` with the three revisions this module's sweeps carry it between.
async fn instance_with_three_revisions(root: &Path) -> Revisions {
    crate::call::new_local_repository(root).await;
    for index in 0..4 {
        write(
            root,
            &format!("dir{index}/file{index}.txt"),
            format!("first {index}").as_bytes(),
        );
    }
    write(root, "dir3/sub/deep.txt", b"first deep");
    write(root, LISTED, &content_of_fragments(1, LISTED_SIZE));
    stage_and_commit(root, "first").await;
    let first = super::latest_revision(root).await;

    write(root, "dir0/file0.txt", b"second 0");
    std::fs::remove_dir_all(root.join("dir3")).expect("remove a directory");
    write(root, "dir4/file4.txt", b"second 4");
    write(root, LISTED, &content_of_fragments(2, LISTED_SIZE));
    stage_and_commit(root, "second").await;
    let second = super::latest_revision(root).await;

    write(root, "dir2/file2.txt", b"third 2");
    write(root, "dir4/sub/file5.txt", b"third 5");
    stage_and_commit(root, "third").await;
    let third = super::latest_revision(root).await;
    Revisions([first, second, third])
}

/// The working tree at `root`, each file by its path with `/` between its parts, the Lore
/// directory left out.
fn working_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).expect("list a directory") {
            let entry = entry.expect("read an entry");
            let path = entry.path();
            if path == root.join(".lore") {
                continue;
            }
            if entry.file_type().expect("the entry's type").is_dir() {
                directories.push(path);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("below the root")
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(relative, std::fs::read(&path).expect("read a file"));
            }
        }
    }
    files
}

/// What `tree` holds, each file by a digest of its content.
fn digests(tree: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, u64> {
    tree.iter()
        .map(|(path, content)| {
            let mut hasher = std::hash::DefaultHasher::new();
            content.hash(&mut hasher);
            (path.clone(), hasher.finish())
        })
        .collect()
}

/// The records of the instance at `root` a status without scan reports, and its view file.
#[derive(Clone, Debug, PartialEq)]
struct Records {
    branch: String,
    revision: Hash,
    staged: Hash,
    local_latest: Hash,
    view: Option<Vec<u8>>,
}

async fn records(root: &Path) -> Records {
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
            paths: lore::interface::LoreArray::default(),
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
    Records {
        branch: reported.branch.to_string(),
        revision: reported.revision,
        staged: reported.revision_staged,
        local_latest: reported.revision_local,
        view: std::fs::read(root.join(".lore").join("view")).ok(),
    }
}

/// The files a status with scan of the instance `globals` name reports, each with its action and
/// whether it is reported modified.
async fn scanned(globals: LoreGlobalArgs) -> BTreeSet<(String, u32, bool)> {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(
        globals,
        lore::repository::LoreRepositoryStatusArgs {
            staged: 0,
            scan: 1,
            check_dirty: 0,
            reset: 0,
            sync_point: 0,
            revision_only: 0,
            count: 0,
            paths: lore::interface::LoreArray::default(),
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
                Some((
                    data.path.to_string(),
                    data.action as u32,
                    data.flag_dirty != 0,
                ))
            }
            _ => None,
        })
        .collect()
}

/// A call the sweeps make: a sync to a revision, a switch to a branch at a revision, or a switch to
/// a branch, named by its ID, at its latest revision.
#[derive(Clone, Debug)]
enum SweptCall {
    Sync {
        revision: Hash,
        forward_changes: bool,
        view: Option<PathBuf>,
    },
    Switch {
        branch: &'static str,
        revision: Hash,
    },
    SwitchToLatest {
        branch: BranchId,
        latest: Hash,
    },
}

impl SweptCall {
    /// The revision the call carries the instance to.
    fn target(&self) -> Hash {
        match self {
            SweptCall::Sync { revision, .. } | SweptCall::Switch { revision, .. } => *revision,
            SweptCall::SwitchToLatest { latest, .. } => *latest,
        }
    }

    /// Makes the call on the instance `globals` name.
    fn run(
        &self,
        globals: LoreGlobalArgs,
        callback: LoreEventCallback,
    ) -> impl Future<Output = i32> {
        let call = self.clone();
        async move {
            match call {
                SweptCall::Sync {
                    revision,
                    forward_changes,
                    view,
                } => {
                    lore::revision::sync(
                        globals,
                        lore::revision::LoreRevisionSyncArgs {
                            revision: revision.to_string().into(),
                            forward_changes: forward_changes.into(),
                            view: view.map_or_default(|view| {
                                LoreString::from(view.display().to_string().as_str())
                            }),
                            ..Default::default()
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::Switch { branch, revision } => {
                    lore::branch::switch(
                        globals,
                        lore::branch::LoreBranchSwitchArgs {
                            branch: branch.into(),
                            revision: revision.to_string().into(),
                            reset: 0,
                            bare: 0,
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::SwitchToLatest { branch, .. } => {
                    lore::branch::switch(
                        globals,
                        lore::branch::LoreBranchSwitchArgs {
                            branch: branch.to_string().as_str().into(),
                            revision: LoreString::default(),
                            reset: 0,
                            bare: 0,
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
        match self {
            SweptCall::Sync {
                revision,
                forward_changes,
                view,
            } => format!(
                "sync {revision} {} {}",
                u8::from(*forward_changes),
                view.as_ref()
                    .map_or(String::from("-"), |view| view.display().to_string())
            ),
            SweptCall::Switch { branch, revision } => format!("switch {revision} {branch}"),
            SweptCall::SwitchToLatest { branch, latest } => {
                format!("switch-to-latest {latest} {branch}")
            }
        }
    }

    fn parse(line: &str) -> Self {
        let parts: Vec<&str> = line.splitn(4, ' ').collect();
        let revision: Hash = parts[1].parse().expect("a revision");
        match parts[0] {
            "sync" => SweptCall::Sync {
                revision,
                forward_changes: parts[2] == "1",
                view: (parts[3] != "-").then(|| PathBuf::from(parts[3])),
            },
            "switch-to-latest" => SweptCall::SwitchToLatest {
                branch: parts[2].parse().expect("a branch ID"),
                latest: revision,
            },
            _ => SweptCall::Switch {
                branch: [OTHER_BRANCH, lore_revision::branch::DEFAULT_DEFAULT_NAME]
                    .into_iter()
                    .find(|branch| *branch == parts[2])
                    .expect("a branch the sweeps switch to"),
                revision,
            },
        }
    }
}

/// A sweep of one call on an instance put back where the call starts from before each run: how it
/// is put there, the call, the local work it keeps, and where it checks.
struct SweptChange<Setup> {
    /// Puts the instance where the call starts from, with no token.
    setup: Setup,
    call: SweptCall,
    /// The local work the call keeps, by path, beside what the two revisions hold.
    local: BTreeMap<String, Vec<u8>>,
    /// Each file the call checks or waits in, with how many times it does so there run to its end.
    checks: &'static [(&'static str, usize)],
}

/// The remote the calls of a sweep reach: the remote, the repositories it serves, each by the path
/// of the instance holding it and the name it serves it under, none in the new process, which
/// serves copies of them, and the queries of a branch it answers as unreachable during each swept
/// call, numbered from the call's start.
#[derive(Clone, Copy)]
struct SweptRemote<'a> {
    remote: &'a ServedRemote,
    sources: &'a [(&'a Path, &'a str)],
    unreachable: &'a [Unreachable],
}

/// Makes `call` on the instance at `root`, carrying `token`: online where `remote` names the remote
/// it reaches, which answers as unreachable the queries it names during the call, numbered from its
/// start, with each open of the instance connected before it goes on, so that the call counts no
/// wait for the connect; and offline otherwise.
async fn run_swept(
    call: &SweptCall,
    root: &Path,
    token: u32,
    remote: Option<&SweptRemote<'_>>,
    callback: LoreEventCallback,
) -> i32 {
    match remote {
        Some(remote) => {
            remote.remote.served.answer_unreachable(remote.unreachable);
            let globals = LoreGlobalArgs {
                cancel_token: token,
                ..online_at(root)
            };
            let status =
                lore_revision::test_util::open_connected(call.run(globals, callback)).await;
            remote.remote.served.answer_unreachable(&[]);
            status
        }
        None => call.run(globals_with_token(root, token), callback).await,
    }
}

/// The globals of a later call on the instance at `root` that reads the trees of its links: online
/// where the sweep's calls reach a remote, as the instance reads those trees from there.
fn reading_links(root: &Path, remote: Option<&SweptRemote<'_>>) -> LoreGlobalArgs {
    if remote.is_some() {
        online_at(root)
    } else {
        globals_at(root)
    }
}

/// What the fixed set of later calls reports: the files a status with scan reports, the status of
/// the swept call made with no token, the working tree it leaves, the files a status with scan
/// then reports, and the number of the revision a stage and commit of a new file commits, on the
/// branch's latest moved to the revision the call carried the instance to.
#[derive(Debug, PartialEq)]
struct LaterCalls {
    scanned_before: BTreeSet<(String, u32, bool)>,
    call: i32,
    tree: BTreeMap<String, u64>,
    scanned_after: BTreeSet<(String, u32, bool)>,
    committed: u64,
}

/// Makes the fixed set of later calls on the instance at `root`, the statuses, the swept call and
/// the stage and commit reaching `remote`, where given.
async fn later_calls(
    root: &Path,
    call: &SweptCall,
    remote: Option<&SweptRemote<'_>>,
) -> LaterCalls {
    let scanned_before = scanned(reading_links(root, remote)).await;
    let (_events, callback) = recording_callback();
    let status = run_swept(call, root, 0, remote, callback).await;
    let tree = digests(&working_tree(root));
    let scanned_after = scanned(reading_links(root, remote)).await;
    reset_branch(root, "", call.target()).await;
    write(root, "later.txt", b"a later call");
    stage_and_commit_with(reading_links(root, remote), "later").await;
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
        tree,
        scanned_after,
        committed,
    }
}

/// What the fixed set of later calls reports in a new process of this binary, made on a copy of
/// the instance at `root` as it stands, reaching a remote that serves copies of the repositories
/// `remote` serves and answers as unreachable the queries it names, where given.
async fn reported_by_a_new_process(
    root: &Path,
    call: &SweptCall,
    remote: Option<&SweptRemote<'_>>,
) -> String {
    let (copies, copy) = copy_of(root, "lore-check-sweep-sync-copy-").await;
    let report = copies.path().join("report");
    let sources: Vec<&Path> =
        remote.map_or_default(|remote| remote.sources.iter().map(|&(source, _)| source).collect());
    let output = while_at_rest(&sources, || {
        std::process::Command::new(std::env::current_exe().expect("this test binary"))
            .args([NEW_PROCESS_TEST, "--exact", "--ignored", "--nocapture"])
            .env(NEW_PROCESS_INSTANCE, &copy)
            .env(NEW_PROCESS_CALL, call.line())
            .env(
                NEW_PROCESS_SERVED,
                remote.map_or_default(|remote| described(remote.sources)),
            )
            .env(
                NEW_PROCESS_UNREACHABLE,
                remote.map_or_default(|remote| {
                    remote
                        .unreachable
                        .iter()
                        .map(|queries| format!("{}\n", queries.line()))
                        .collect::<String>()
                }),
            )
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
/// holding the repositories that remote serves, names its own remote as the remote of the
/// instance, and answers as unreachable the queries the sweep names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "the new process of the sync sweeps, which starts it"]
async fn later_calls_in_a_new_process() {
    let (Ok(root), Ok(call), Ok(served), Ok(unreachable), Ok(report)) = (
        std::env::var(NEW_PROCESS_INSTANCE),
        std::env::var(NEW_PROCESS_CALL),
        std::env::var(NEW_PROCESS_SERVED),
        std::env::var(NEW_PROCESS_UNREACHABLE),
        std::env::var(NEW_PROCESS_REPORT),
    ) else {
        return;
    };
    let root = Path::new(&root);
    let sources = TempDir::new("lore-check-sweep-sync-sources-");
    let remote = serve_copies(&served, sources.path(), root).await;
    let unreachable: Vec<Unreachable> = unreachable.lines().map(Unreachable::parse).collect();
    let reached = remote.as_ref().map(|remote| SweptRemote {
        remote,
        sources: &[],
        unreachable: &unreachable,
    });
    let reported = later_calls(root, &SweptCall::parse(&call), reached.as_ref()).await;
    std::fs::write(report, format!("{reported:?}")).expect("write the report");
}

/// Whether `content` at `path` is what `trees`, the working trees of the two revisions, hold
/// there, or the local work `local` names.
fn holds_whole(
    path: &str,
    content: &[u8],
    trees: [&BTreeMap<String, Vec<u8>>; 2],
    local: &BTreeMap<String, Vec<u8>>,
) -> bool {
    trees
        .iter()
        .chain([&local])
        .any(|tree| tree.get(path).is_some_and(|held| held == content))
}

/// Asserts what a call stopped at `site` leaves: the records as `before`, each file of `tree`
/// whole, no temporary file, and a status with scan, `scanned`, that reports exactly the files
/// whose content is not what the working tree `from` the call started from holds, and those of the
/// local work `local` names.
fn assert_stopped_state(
    site: &str,
    (before, after): (&Records, &Records),
    tree: &BTreeMap<String, Vec<u8>>,
    [from, to]: [&BTreeMap<String, Vec<u8>>; 2],
    local: &BTreeMap<String, Vec<u8>>,
    scanned: &BTreeSet<(String, u32, bool)>,
) {
    assert_eq!(after, before, "the records at a stop at {site}");
    for (path, content) in tree {
        assert!(
            holds_whole(path, content, [from, to], local),
            "{path} is whole at a stop at {site}"
        );
    }
    let differing: BTreeSet<&str> = tree
        .iter()
        .filter(|(path, content)| from.get(*path) != Some(*content) || local.contains_key(*path))
        .map(|(path, _)| path.as_str())
        .chain(
            from.keys()
                .filter(|path| !tree.contains_key(*path))
                .map(String::as_str),
        )
        .collect();
    let reported: BTreeSet<&str> = scanned.iter().map(|(path, _, _)| path.as_str()).collect();
    assert_eq!(
        reported, differing,
        "a scan after a stop at {site} reports the files whose content the records do not name"
    );
}

/// The working tree and the records of the instance at `root`.
async fn instance_state(root: &Path) -> (Records, BTreeMap<String, Vec<u8>>) {
    (records(root).await, working_tree(root))
}

/// Runs `setup`, then waits for the library's work on the instance at `root` to end, so the call
/// that follows waits for none of it.
async fn set_up(root: &Path, setup: &impl AsyncFn()) {
    setup().await;
    flushed(root).await;
}

/// Flushes, waiting for the library's work on the instance at `root` to end: the flush the library
/// runs after a call holds the instance's write access until it ends, so a call made next waits
/// for nothing.
async fn flushed(root: &Path) {
    let flushed = lore::repository::flush(
        globals_at(root),
        lore::repository::LoreRepositoryFlushArgs {},
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush");
    let path = lore_revision::util::path::make_absolute_from(root.display().to_string(), None)
        .expect("the instance's path");
    drop(lore_revision::repository::RepositoryWriteToken::acquire(&path).await);
}

/// What each run of a sweep makes and asserts: the call, the local work it keeps beside what the
/// two revisions hold, the remote its calls reach, `None` where they run offline, the branches
/// whose local records each stop reports ([`Stopped::held`]), and what the call starts from and
/// leaves run to its end.
struct Run<'a> {
    call: &'a SweptCall,
    local: &'a BTreeMap<String, Vec<u8>>,
    remote: Option<&'a SweptRemote<'a>>,
    created: &'a [BranchId],
    ends: Ends,
}

/// What a sweep's call starts from and leaves run to its end with no token: the working tree it
/// starts from, and the records and the working tree it leaves.
struct Ends {
    from: BTreeMap<String, Vec<u8>>,
    done: Records,
    to: BTreeMap<String, Vec<u8>>,
}

/// A stop of a sweep: the site it stopped the call at, the call's status, and whether the instance
/// holds each branch of [`Run::created`] locally once the call completed ([`held_locally`]).
struct Stopped {
    site: &'static Location<'static>,
    status: i32,
    held: Vec<bool>,
}

/// The instance a run of a sweep makes its call on, put where the call starts from: the directory
/// the run made to hold it, if any, and its root.
type Prepared = (Option<TempDir>, PathBuf);

/// The latest revision the instance at `root` holds for `branch` in its local store, zero for none,
/// or `None` where the store holds no metadata of the branch.
async fn held_locally(root: &Path, branch: BranchId) -> Option<Hash> {
    let execution = lore::call::setup_execution(globals_at(root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let instance = lore_revision::repository::load_and_connect(
                root,
                lore_revision::repository::RepositoryAccess::ReadOnly,
            )
            .await
            .expect("open the instance");
            if !lore_revision::branch::exist_local(instance.clone(), branch).await {
                return None;
            }
            Some(
                lore_revision::branch::load_latest_local(instance, branch)
                    .await
                    .unwrap_or_default(),
            )
        })
        .await
}

/// Runs `call` to its end with no token on an instance `prepare` puts where the call starts from,
/// then again on one it puts there afresh, carrying `token`, counting its checks and waits, which
/// lie as `checks` says, and answers what the call starts from and leaves run to its end, with
/// where it checked, in the order counted.
async fn count_change(
    call: &SweptCall,
    remote: Option<&SweptRemote<'_>>,
    checks: &[(&str, usize)],
    token: u32,
    prepare: &impl AsyncFn() -> Prepared,
) -> (Ends, Vec<&'static Location<'static>>) {
    let (_done_directory, done_root) = prepare().await;
    let from = working_tree(&done_root);
    let (events, callback) = recording_callback();
    assert_eq!(
        run_swept(call, &done_root, 0, remote, callback).await,
        0,
        "the call succeeds"
    );
    assert_completed_once(&events, 0);
    let (done, to) = instance_state(&done_root).await;

    let within = lore::cancel::find(token).expect("the token exists");
    let (_counting_directory, counting_root) = prepare().await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let counted_status = run_swept(call, &counting_root, token, remote, callback).await;
    end_sweep(&counting);
    assert_eq!(counted_status, 0, "the call succeeds with a token");
    assert_completed_once(&events, 0);
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to"
    );
    (Ends { from, done, to }, counted)
}

/// Runs the call of `run` on the instance at `root`, where the call starts from, carrying `token`,
/// under the sweep `start` starts over the token's cancellation, and answers the stop it made,
/// `None` where it made none. A call not stopped completes with its own status. A call stopped
/// completes as cancelled and leaves what [`assert_stopped_state`] says, or completes with its own
/// status and leaves what the call leaves run to its end. Nothing of the call changes the instance
/// once it completed. The fixed set of later calls then reports here what it reports in a new
/// process, and the swept call made again carries the working tree where the call goes.
async fn stop_change(
    root: &Path,
    run: &Run<'_>,
    token: u32,
    start: impl FnOnce(&Cancellation) -> Arc<Sweep>,
) -> Option<Stopped> {
    let within = lore::cancel::find(token).expect("the token exists");
    let before = records(root).await;
    let sweep = start(&within);
    let (events, callback) = recording_callback();
    let status = run_swept(run.call, root, token, run.remote, callback).await;
    end_sweep(&sweep);
    assert_completed_once(&events, status);
    let (after, tree) = instance_state(root).await;
    flushed(root).await;
    let stop = sweep.stopped_at();
    assert_eq!(
        instance_state(root).await,
        (after.clone(), tree.clone()),
        "nothing of the call runs once it completed, stopped at {stop:?}"
    );
    let Some(site) = stop else {
        assert_eq!(status, 0, "a call not stopped reports its own status");
        return None;
    };
    let mut held = Vec::new();
    for &branch in run.created {
        held.push(held_locally(root, branch).await.is_some());
    }
    let Ends { from, done, to } = &run.ends;
    if status == 0 {
        assert_eq!(
            (&after, &tree),
            (done, to),
            "a call stopped at {site} goes on"
        );
    } else {
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
    }
    let in_a_new_process = reported_by_a_new_process(root, run.call, run.remote).await;
    let in_this_process = later_calls(root, run.call, run.remote).await;
    if status != 0 {
        assert_stopped_state(
            &site.to_string(),
            (&before, &after),
            &tree,
            [from, to],
            run.local,
            &in_this_process.scanned_before,
        );
    }
    assert_eq!(
        (in_this_process.call, &in_this_process.tree),
        (0, &digests(to)),
        "the call made again after a stop at {site} carries the working tree"
    );
    assert_eq!(
        format!("{in_this_process:?}"),
        in_a_new_process,
        "the later calls after a stop at {site} report as in a new process"
    );
    Some(Stopped { site, status, held })
}

/// Sweeps `swept` on the instance at `root`: the working tree the setup leaves is where each run
/// starts from, and the one the call leaves run to its end with no token where it goes. Stops the
/// call once at each site it checks or waits at ([`stop_change`]).
async fn sweep_change(root: &Path, swept: SweptChange<impl AsyncFn()>) {
    let prepare = async || {
        set_up(root, &swept.setup).await;
        (None, root.to_path_buf())
    };
    let token = lore::cancel::create();
    let (ends, counted) = count_change(&swept.call, None, swept.checks, token, &prepare).await;
    let run = Run {
        call: &swept.call,
        local: &swept.local,
        remote: None,
        created: &[],
        ends,
    };
    stop_once_at_each(&distinct_sites(&counted), async |location| {
        let (_directory, root) = prepare().await;
        stop_change(&root, &run, token, |within| {
            start_sweep_at(within, location)
        })
        .await
        .map(|stop| stop.site.to_string())
    })
    .await;
    lore::cancel::destroy(token);
}

/// A sweep of one call each of whose runs starts from a copy of an instance: the instance, where
/// the call starts from, the prefix of the directory of each run's copy, which names the sweep, the
/// call, where it checks, the remote its calls reach, and each branch the call creates locally
/// where only the remote holds it, with the number, from one, of the check, in the order counted,
/// from which on a stop leaves the branch created.
struct CopiedChange<'a> {
    template: &'a Path,
    runs: &'static str,
    call: SweptCall,
    checks: &'static [(&'static str, usize)],
    remote: SweptRemote<'a>,
    created: &'a [(BranchId, usize)],
}

/// Sweeps the call of `swept` at each of its checks and waits, however many lie at one site, as the
/// checks in a link's tree share their sites with those in the tree holding it, each run on a copy
/// of its instance ([`stop_change`]): stops it once at each place in the order counted, then once
/// at each site none of those stops reached, as the order can differ from run to run. Each stop
/// completes as cancelled, and a stop at a place leaves each branch of [`CopiedChange::created`]
/// held locally from its place on and not before.
async fn sweep_change_at_each_check(swept: CopiedChange<'_>) {
    let prepare = async || {
        let (directory, root) = copy_of(swept.template, swept.runs).await;
        (Some(directory), root)
    };
    let token = lore::cancel::create();
    let (ends, counted) = count_change(
        &swept.call,
        Some(&swept.remote),
        swept.checks,
        token,
        &prepare,
    )
    .await;
    let created: Vec<BranchId> = swept.created.iter().map(|&(branch, _)| branch).collect();
    let run = Run {
        call: &swept.call,
        local: &BTreeMap::new(),
        remote: Some(&swept.remote),
        created: &created,
        ends,
    };
    let mut stopped = BTreeSet::new();
    for position in 1..=counted.len() {
        let (_directory, root) = prepare().await;
        let stop = stop_change(&root, &run, token, |within| start_sweep(within, position))
            .await
            .expect("each run checks as often as the counted one");
        assert_eq!(
            stop.status,
            Cancelled.ffi_code(),
            "the call stopped at its check {position}, at {}, takes the cancel",
            stop.site
        );
        for (&(branch, from), held) in swept.created.iter().zip(&stop.held) {
            assert_eq!(
                *held,
                position >= from,
                "branch {branch} is held locally after a stop at check {position}, at {}",
                stop.site
            );
        }
        stopped.insert(stop.site.to_string());
    }
    let mut unreached = distinct_sites(&counted);
    unreached.retain(|site, _| !stopped.contains(site));
    stop_once_at_each(&unreached, async |location| {
        let (_directory, root) = prepare().await;
        let stop = stop_change(&root, &run, token, |within| {
            start_sweep_at(within, location)
        })
        .await?;
        assert_eq!(
            stop.status,
            Cancelled.ffi_code(),
            "the call stopped at {} takes the cancel",
            stop.site
        );
        Some(stop.site.to_string())
    })
    .await;
    lore::cancel::destroy(token);
}

/// Moves the local latest of `branch`, the current branch where empty, of the instance at `root` to
/// `revision`, carrying the working tree there where it is the current branch and the latest
/// moves.
async fn reset_branch(root: &Path, branch: &str, revision: Hash) {
    let reset = lore::branch::reset(
        globals_at(root),
        lore::branch::LoreBranchResetArgs {
            revision: revision.to_string().into(),
            branch: branch.into(),
        },
        None,
    )
    .await;
    assert_eq!(reset, 0, "the reset of the branch's latest");
}

/// Makes `call` with no token on the instance at `root`, which succeeds.
async fn made_with_no_token(root: &Path, call: SweptCall) {
    let (_events, callback) = recording_callback();
    assert_eq!(
        call.run(globals_at(root), callback).await,
        0,
        "{call:?} succeeds"
    );
}

/// A sync to `revision` with no view and no local work kept.
fn sync_to(revision: Hash) -> SweptCall {
    SweptCall::Sync {
        revision,
        forward_changes: false,
        view: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_forward_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-forward-");
    let Revisions([first, _, third]) = instance_with_three_revisions(root.path()).await;
    let swept = SweptChange {
        setup: async || {
            reset_branch(root.path(), "", third).await;
            made_with_no_token(root.path(), sync_to(first)).await;
        },
        call: sync_to(third),
        local: BTreeMap::new(),
        checks: &[
            ("lore-revision/src/fs/realize.rs", 30),
            ("lore-revision/src/revision/sync.rs", 2),
            ("lore-revision/src/state/diff.rs", 6),
            ("lore-revision/src/state/os_diff.rs", 2),
            ("lore-storage/src/defragment.rs", 16),
        ],
    };
    sweep_change(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_back_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-back-");
    let Revisions([first, _, third]) = instance_with_three_revisions(root.path()).await;
    let swept = SweptChange {
        setup: async || {
            reset_branch(root.path(), "", third).await;
            made_with_no_token(root.path(), sync_to(third)).await;
        },
        call: sync_to(first),
        local: BTreeMap::new(),
        checks: &[
            ("lore-revision/src/fs/realize.rs", 30),
            ("lore-revision/src/revision/sync.rs", 2),
            ("lore-revision/src/state/diff.rs", 6),
            ("lore-revision/src/state/os_diff.rs", 2),
            ("lore-storage/src/defragment.rs", 20),
        ],
    };
    sweep_change(root.path(), swept).await;
}

/// Puts the instance at `root` at `first`, its local work reset, then modifies a file the sync
/// changes and writes a file no revision holds.
async fn at_first_with_local_work(root: &Path, first: Hash) {
    let (_events, callback) = recording_callback();
    let reset = lore::revision::sync(
        globals_at(root),
        lore::revision::LoreRevisionSyncArgs {
            revision: first.to_string().into(),
            reset: 1,
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(reset, 0, "the reset to the first revision");
    write(root, LOCALLY_MODIFIED, LOCAL_CONTENT);
    write(root, UNTRACKED, LOCAL_CONTENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_keeping_local_work_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-local-");
    let Revisions([first, _, third]) = instance_with_three_revisions(root.path()).await;
    let swept = SweptChange {
        setup: async || {
            reset_branch(root.path(), "", third).await;
            at_first_with_local_work(root.path(), first).await;
        },
        call: SweptCall::Sync {
            revision: third,
            forward_changes: true,
            view: None,
        },
        local: BTreeMap::from([
            (LOCALLY_MODIFIED.to_string(), LOCAL_CONTENT.to_vec()),
            (UNTRACKED.to_string(), LOCAL_CONTENT.to_vec()),
        ]),
        checks: &[
            ("lore-revision/src/fs/realize.rs", 25),
            ("lore-revision/src/revision/sync.rs", 2),
            ("lore-revision/src/state/diff.rs", 6),
            ("lore-storage/src/defragment.rs", 16),
        ],
    };
    sweep_change(root.path(), swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_sync_changing_the_view_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-sync-view-");
    let Revisions([first, _, third]) = instance_with_three_revisions(root.path()).await;
    let views = TempDir::new("lore-check-sweep-sync-views-");
    let (wide, narrow) = (views.path().join("wide"), views.path().join("narrow"));
    std::fs::write(&wide, WIDE_VIEW).expect("write the wide view");
    std::fs::write(&narrow, NARROW_VIEW).expect("write the narrow view");
    let swept = SweptChange {
        setup: async || {
            reset_branch(root.path(), "", third).await;
            made_with_no_token(
                root.path(),
                SweptCall::Sync {
                    revision: first,
                    forward_changes: false,
                    view: Some(wide.clone()),
                },
            )
            .await;
        },
        call: SweptCall::Sync {
            revision: third,
            forward_changes: false,
            view: Some(narrow.clone()),
        },
        local: BTreeMap::new(),
        checks: &[
            ("lore-revision/src/fs/realize.rs", 33),
            ("lore-revision/src/revision/sync.rs", 2),
            ("lore-revision/src/state/diff.rs", 4),
            ("lore-revision/src/state/os_diff.rs", 3),
            ("lore-storage/src/defragment.rs", 16),
        ],
    };
    sweep_change(root.path(), swept).await;
}

/// The instance of [`instance_with_three_revisions`] with a second branch, [`OTHER_BRANCH`],
/// whose revision rewrites a file and deletes a directory, back on its first branch. Answers the
/// latest revision of each branch.
async fn instance_with_two_branches(root: &Path) -> (Hash, Hash) {
    let Revisions([_, _, third]) = instance_with_three_revisions(root).await;
    create_branch(globals_at(root), OTHER_BRANCH, None).await;
    made_with_no_token(
        root,
        SweptCall::Switch {
            branch: OTHER_BRANCH,
            revision: third,
        },
    )
    .await;
    write(root, "dir1/file1.txt", b"other 1");
    std::fs::remove_dir_all(root.join("dir4/sub")).expect("remove a directory");
    stage_and_commit(root, "other").await;
    let other = super::latest_revision(root).await;
    made_with_no_token(
        root,
        SweptCall::Switch {
            branch: lore_revision::branch::DEFAULT_DEFAULT_NAME,
            revision: third,
        },
    )
    .await;
    (third, other)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_branch_switch_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-switch-");
    let (main, other) = instance_with_two_branches(root.path()).await;
    let swept = SweptChange {
        setup: async || {
            made_with_no_token(
                root.path(),
                SweptCall::Switch {
                    branch: lore_revision::branch::DEFAULT_DEFAULT_NAME,
                    revision: main,
                },
            )
            .await;
            reset_branch(root.path(), OTHER_BRANCH, other).await;
        },
        call: SweptCall::Switch {
            branch: OTHER_BRANCH,
            revision: other,
        },
        local: BTreeMap::new(),
        checks: &[
            ("lore-revision/src/fs/realize.rs", 9),
            ("lore-revision/src/revision/sync.rs", 2),
            ("lore-revision/src/state/diff.rs", 6),
            ("lore-revision/src/state/os_diff.rs", 1),
        ],
    };
    sweep_change(root.path(), swept).await;
}

/// A bare switch to `branch` at `revision` on the instance at `root`, carrying `token`.
async fn bare_switch(root: &Path, token: u32, branch: &str, revision: Hash) -> i32 {
    lore::branch::switch(
        globals_with_token(root, token),
        lore::branch::LoreBranchSwitchArgs {
            branch: branch.into(),
            revision: revision.to_string().into(),
            reset: 0,
            bare: 1,
        },
        None,
    )
    .await
}

/// A bare switch stopped at its check once it has chosen its revision completes as cancelled and
/// leaves the records as they were. Run to its end, it records the other branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bare_switch_stopped_once_it_has_chosen_its_revision_records_nothing() {
    let root = TempDir::new("lore-check-sweep-switch-bare-");
    let (main, other) = instance_with_two_branches(root.path()).await;
    let main_branch = lore_revision::branch::DEFAULT_DEFAULT_NAME;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    flushed(root.path()).await;
    let before = records(root.path()).await;

    let counting = start_sweep(&within, 0);
    let switched = bare_switch(root.path(), token, OTHER_BRANCH, other).await;
    end_sweep(&counting);
    let switched_to = records(root.path()).await;
    let site = counting.sites().into_iter().find(|site| {
        site.file()
            .replace('\\', "/")
            .ends_with("lore-revision/src/repository.rs")
    });
    assert_eq!(bare_switch(root.path(), 0, main_branch, main).await, 0);
    flushed(root.path()).await;
    let site = site.unwrap_or_else(|| panic!("no check of the switch: {:?}", counting.sites()));
    let stopping = start_sweep_at(&within, site);
    let stopped = bare_switch(root.path(), token, OTHER_BRANCH, other).await;
    end_sweep(&stopping);
    lore::cancel::destroy(token);
    let after = records(root.path()).await;

    assert_eq!(
        (
            switched,
            switched_to.branch != before.branch,
            stopped,
            &after
        ),
        (0, true, Cancelled.ffi_code(), &before)
    );
}

/// What a sync to the third revision of [`instance_with_three_revisions`], from the first, leaves
/// where it is stopped at the first check in the write of the file of several fragments: its
/// status, the working tree, what a status with scan then reports, and the working tree at the
/// first revision. With `direct_write`, the instance writes each file in place.
async fn stopped_in_a_listed_write(
    prefix: &str,
    direct_write: bool,
) -> (
    i32,
    BTreeMap<String, Vec<u8>>,
    BTreeSet<(String, u32, bool)>,
    BTreeMap<String, Vec<u8>>,
) {
    let root = TempDir::new(prefix);
    let Revisions([first, _, third]) = instance_with_three_revisions(root.path()).await;
    if direct_write {
        let config = root.path().join(".lore").join("config.toml");
        let held = std::fs::read_to_string(&config).expect("read the config");
        let direct = if held.contains("direct_write = false") {
            held.replace("direct_write = false", "direct_write = true")
        } else {
            format!("{held}\n[file]\ndirect_write = true\n")
        };
        std::fs::write(&config, direct).expect("write each file in place");
    }
    made_with_no_token(root.path(), sync_to(first)).await;
    let first_tree = working_tree(root.path());

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (_events, callback) = recording_callback();
    let counted = sync_to(third)
        .run(globals_with_token(root.path(), token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted, 0, "the sync succeeds");
    let site = counting
        .sites()
        .into_iter()
        .find(|site| {
            site.file()
                .replace('\\', "/")
                .ends_with("lore-storage/src/defragment.rs")
        })
        .expect("the write of the file of several fragments checks");

    made_with_no_token(root.path(), sync_to(first)).await;
    let sweep = start_sweep_at(&within, site);
    let (events, callback) = recording_callback();
    let status = sync_to(third)
        .run(globals_with_token(root.path(), token), callback)
        .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    let tree = working_tree(root.path());
    (
        status,
        tree,
        scanned(globals_at(root.path())).await,
        first_tree,
    )
}

/// A sync stopped in the write of a file of several fragments leaves the file holding the content
/// it held, its temporary file removed, and a scan that finds it unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_stopped_in_a_listed_write_leaves_the_file_as_it_was() {
    let (status, tree, scanned, first) =
        stopped_in_a_listed_write("lore-check-sweep-sync-listed-", false).await;
    assert_eq!(status, Cancelled.ffi_code());
    assert_eq!(
        tree.get(LISTED),
        first.get(LISTED),
        "the file keeps its content"
    );
    assert!(
        !tree
            .keys()
            .any(|path| path.ends_with(lore_revision::repository::TEMP_FILE_EXTENSION)),
        "no temporary file is left: {:?}",
        tree.keys().collect::<Vec<_>>()
    );
    assert!(
        !scanned.iter().any(|(path, _, _)| path == LISTED),
        "a scan finds the file unchanged: {scanned:?}"
    );
}

/// With direct write, a sync stopped in the write of a file of several fragments leaves the file
/// at its full size holding neither revision's content, and a scan that measures it by its content
/// and finds it modified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sync_writing_in_place_stopped_in_a_listed_write_leaves_the_file_part_written() {
    let (status, tree, scanned, first) =
        stopped_in_a_listed_write("lore-check-sweep-sync-listed-direct-", true).await;
    assert_eq!(status, Cancelled.ffi_code());
    let written = tree.get(LISTED).expect("the file stands");
    assert_eq!(written.len(), LISTED_SIZE, "the file has its full size");
    assert!(
        Some(written) != first.get(LISTED) && *written != content_of_fragments(2, LISTED_SIZE),
        "the file holds neither revision's content"
    );
    assert!(
        scanned.contains(&(
            LISTED.to_string(),
            lore::interface::LoreFileAction::Keep as u32,
            true
        )),
        "a scan finds the file modified: {scanned:?}"
    );
}
