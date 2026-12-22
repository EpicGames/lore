// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps that stop a file reset, a file reset to the last merge from a branch, and a file
//! write at each place they can stop, and what each stop leaves, and the refusal of a reset to the
//! last merge over a staged link change.
//!
//! The instance holds three revisions: the second rewrites a file, deletes a directory whole,
//! adds one, and rewrites a file of several fragments, and the third rewrites a file and adds
//! another. Each sweep puts the instance where its call starts from, with no token, then makes the
//! call and stops it once at each site where it checks or waits. A reset stopped there completes
//! as cancelled and leaves the anchor, the staged changes and the dirty marks as they were, a
//! working tree each of whose files holds whole what it held before the call or what the call
//! puts there, and no temporary file. A write stopped there completes as cancelled and leaves no
//! file at its destination and no temporary file. A call the sweep does not stop completes with
//! its own status. A call stopped where it takes no cancel goes on: where a check that takes a
//! cancel follows, it completes as cancelled there, and where none does, it completes with its own
//! status and leaves what the call run to its end leaves. Nothing of the call changes the instance
//! once it has completed.
//!
//! One sweep runs on an instance whose fourth revision links a repository the served remote
//! serves, with a change of the link's pin staged and local work beside it. The reset puts the pin
//! change back before it walks, and takes no cancel from its first check there to the storing of
//! the staged tree that drops the change. A reset stopped at any of its checks completes as
//! cancelled: one stopped inside the put-back runs the put-back to its end and stops at the next
//! check after it. A reset stopped before the put-back leaves the instance as it was
//! before the call. One stopped from there on leaves the staged changes and the dirty marks as the
//! instance holds them without the pin change, the mount holding the content of the committed pin,
//! and each other file of the working tree whole, as above. On a branch created at the fourth
//! revision, a reset of a path at or above the mount to the last merge from the default branch
//! refuses the staged pin change before it changes anything, unless the view leaves out the mount.
//!
//! After each run the process carries on with a fixed set of calls: a status with scan, the read of
//! a committed file, the swept call with no token, the listing of the working tree, a status with
//! scan, and a stage and commit of a new file. A new process makes the same calls on a copy of the
//! instance taken where the run left it, and each call reports there what it reports in this
//! process.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::Hash as _;
use std::hash::Hasher as _;
use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;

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

use super::PASSES;
use super::add_and_commit_link;
use super::assert_completed_once;
use super::by_file;
use super::clone::linked_instance;
use super::create_branch;
use super::distinct_sites;
use super::globals_at;
use super::globals_with_token;
use super::merge::LinkRow;
use super::merge::links;
use super::move_link_pin;
use super::name_the_remote_at;
use super::served_remote::ServedRemote;
use super::served_remote::serve;
use super::stage_and_commit;
use super::stage_and_commit_with;
use crate::call::test_support::recording_callback;

/// The file of several fragments the revisions rewrite, and its size: past the size from which a
/// file is stored as a list of fragments.
const LISTED: &str = "listed.bin";
const LISTED_SIZE: usize = 640 * 1024;
/// The file local work modifies and marks dirty, the file it deletes, and the file no revision
/// holds.
const LOCALLY_MODIFIED: &str = "dir0/file0.txt";
const LOCALLY_DELETED: &str = "dir1/file1.txt";
const UNTRACKED: &str = "local.txt";
/// The file a dirty move moves, and where it moves it to.
const MOVED_FROM: &str = "dir2/file2.txt";
const MOVED_TO: &str = "dir2/moved.txt";
/// The branch a test creates from the default branch and puts the instance on.
const FEATURE_BRANCH: &str = "feature";
/// Where a write puts the file it writes in the working tree, and beside the instance.
const WRITTEN: &str = "written.bin";
/// The mount path of the link of an instance with a link ([`instance_with_a_link`]), where a test
/// names no other.
const LINK: &str = "lib";
/// The variables naming, to a new process of this binary, the instance it carries on in, the call
/// it makes, and the file it writes what its calls report to.
const NEW_PROCESS_INSTANCE: &str = "LORE_SWEEP_RESET_NEW_PROCESS_INSTANCE";
const NEW_PROCESS_CALL: &str = "LORE_SWEEP_RESET_NEW_PROCESS_CALL";
const NEW_PROCESS_REPORT: &str = "LORE_SWEEP_RESET_NEW_PROCESS_REPORT";
/// The test a new process of this binary runs.
const NEW_PROCESS_TEST: &str = "check_sweep::reset::later_calls_in_a_new_process";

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

/// The instance below `scratch` the sweeps run on, which leaves room beside it for a write's
/// destination outside the working tree.
fn instance_root(scratch: &TempDir) -> PathBuf {
    scratch.path().join("instance")
}

/// The three revisions [`instance_with_three_revisions`] commits, oldest first.
struct Revisions([Hash; 3]);

/// Commits the first revision of [`instance_with_three_revisions`] in a new instance at `root`.
async fn first_revision(root: &Path) -> Hash {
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
    super::latest_revision(root).await
}

/// Commits the second and third revisions of [`instance_with_three_revisions`] at `root`.
async fn second_and_third_revisions(root: &Path) -> [Hash; 2] {
    write(root, "dir0/file0.txt", b"second 0");
    std::fs::remove_dir_all(root.join("dir3")).expect("remove a directory");
    write(root, "dir4/file4.txt", b"second 4");
    write(root, LISTED, &content_of_fragments(2, LISTED_SIZE));
    stage_and_commit(root, "second").await;
    let second = super::latest_revision(root).await;

    write(root, "dir2/file2.txt", b"third 2");
    write(root, "dir4/sub/file5.txt", b"third 5");
    stage_and_commit(root, "third").await;
    [second, super::latest_revision(root).await]
}

/// An instance at `root` with the three revisions this module's sweeps reset to and write from.
async fn instance_with_three_revisions(root: &Path) -> Revisions {
    let first = first_revision(root).await;
    let [second, third] = second_and_third_revisions(root).await;
    Revisions([first, second, third])
}

/// An instance at `root` whose first revision is on the default branch and whose second and third
/// are on [`FEATURE_BRANCH`], created from it at the first, which the instance is on.
async fn instance_on_a_branch(root: &Path) -> Revisions {
    let first = first_revision(root).await;
    create_branch(globals_at(root), FEATURE_BRANCH, None).await;
    let [second, third] = second_and_third_revisions(root).await;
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

/// A file a status reports: its path, its action, and whether it is marked dirty and staged.
type ReportedFile = (String, u32, bool, bool);

/// The records of the instance at `root` a status without scan reports: the anchor's revision,
/// the staged revision, and the files the staged changes and the dirty marks name; and its links,
/// staged or current, as a link listing reports them.
#[derive(Clone, Debug, PartialEq)]
struct Records {
    revision: Hash,
    staged: Hash,
    files: BTreeSet<ReportedFile>,
    links: Vec<LinkRow>,
}

/// What a status of the instance at `root`, with `scan` as given, reports: the anchor's revision
/// and the staged revision, and its files.
async fn status(root: &Path, scan: bool) -> ([Hash; 2], BTreeSet<ReportedFile>) {
    let (events, callback) = recording_callback();
    let reported = lore::repository::status(
        globals_at(root),
        lore::repository::LoreRepositoryStatusArgs {
            staged: 1,
            scan: scan.into(),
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
    assert_eq!(reported, 0, "the status");
    let events = events.lock().unwrap();
    let revisions = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::RepositoryStatusRevision(data) => {
                Some([data.revision, data.revision_staged])
            }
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
                    data.flag_dirty != 0,
                    data.flag_staged != 0,
                ))
            }
            _ => None,
        })
        .collect();
    (revisions, files)
}

/// The records of the instance at `root`: what a status without scan reports, and the links a
/// link listing reports.
async fn records(root: &Path) -> Records {
    let ([revision, staged], files) = status(root, false).await;
    Records {
        revision,
        staged,
        files,
        links: links(root).await,
    }
}

/// The files a status with scan of the instance at `root` reports.
async fn scanned(root: &Path) -> BTreeSet<ReportedFile> {
    status(root, true).await.1
}

/// A call the sweeps make, on the paths `.` names where it names paths.
#[derive(Clone, Debug)]
enum SweptCall {
    /// A file reset to `revision`, to the current revision where `None`, purging what the revision
    /// does not hold where `purge` says so.
    Reset { revision: Option<Hash>, purge: bool },
    /// A file reset to the last merge from `branch`.
    ResetToLastMerged { branch: &'static str },
    /// A write of [`LISTED`] at `revision` to [`WRITTEN`] in the working tree where `inside`, and
    /// beside the instance otherwise.
    Write { revision: Hash, inside: bool },
    /// A write of the content `address` names beside the instance.
    WriteAddress { address: String },
}

impl SweptCall {
    /// Where the call writes on the instance at `root`, where it is a write.
    fn written(&self, root: &Path) -> Option<PathBuf> {
        match self {
            SweptCall::Write { inside: true, .. } => Some(root.join(WRITTEN)),
            SweptCall::Write { inside: false, .. } | SweptCall::WriteAddress { .. } => {
                Some(root.with_extension(WRITTEN))
            }
            _ => None,
        }
    }

    /// Makes the call on the instance at `root`, with `globals`.
    fn run(
        &self,
        root: &Path,
        globals: LoreGlobalArgs,
        callback: LoreEventCallback,
    ) -> impl Future<Output = i32> {
        let call = self.clone();
        let root = root.to_path_buf();
        let paths = || LoreArray::from(vec![LoreString::from_str(".")].into_boxed_slice());
        async move {
            match call {
                SweptCall::Reset { revision, purge } => {
                    lore::file::reset(
                        globals,
                        lore::file::LoreFileResetArgs {
                            paths: paths(),
                            revision: revision.map_or_else(LoreString::default, |revision| {
                                revision.to_string().into()
                            }),
                            purge: purge.into(),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::ResetToLastMerged { branch } => {
                    lore::file::reset_to_last_merged(
                        globals,
                        lore::file::LoreFileResetToLastMergedArgs {
                            paths: paths(),
                            branch: branch.into(),
                            purge: 0,
                            merge_side: 0,
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::WriteAddress { ref address } => {
                    let output = call.written(&root).expect("a write writes");
                    lore::file::write(
                        globals,
                        lore::file::LoreFileWriteArgs {
                            address: address.as_str().into(),
                            path: LoreString::default(),
                            revision: LoreString::default(),
                            output: output.display().to_string().as_str().into(),
                        },
                        callback,
                    )
                    .await
                }
                SweptCall::Write { revision, .. } => {
                    let output = call.written(&root).expect("a write writes");
                    lore::file::write(
                        globals,
                        lore::file::LoreFileWriteArgs {
                            address: LoreString::default(),
                            path: root.join(LISTED).display().to_string().as_str().into(),
                            revision: revision.to_string().into(),
                            output: output.display().to_string().as_str().into(),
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
            SweptCall::Reset { revision, purge } => format!(
                "reset {} {}",
                revision.map_or(String::from("-"), |revision| revision.to_string()),
                u8::from(*purge)
            ),
            SweptCall::ResetToLastMerged { branch } => format!("last-merged {branch}"),
            SweptCall::Write { revision, inside } => {
                format!("write {revision} {}", u8::from(*inside))
            }
            SweptCall::WriteAddress { address } => format!("address {address}"),
        }
    }

    fn parse(line: &str) -> Self {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts[0] {
            "reset" => SweptCall::Reset {
                revision: (parts[1] != "-").then(|| parts[1].parse().expect("a revision")),
                purge: parts[2] == "1",
            },
            "last-merged" => SweptCall::ResetToLastMerged {
                branch: lore_revision::branch::DEFAULT_DEFAULT_NAME,
            },
            "address" => SweptCall::WriteAddress {
                address: parts[1].to_string(),
            },
            _ => SweptCall::Write {
                revision: parts[1].parse().expect("a revision"),
                inside: parts[2] == "1",
            },
        }
    }
}

/// A sweep of one call: where it starts from, the call, and where it checks.
struct SweptChange<Setup> {
    /// Puts the instance where the call starts from, with no token.
    setup: Setup,
    call: SweptCall,
    /// Each file the call checks or waits in, with how many times it does so there run to its end.
    checks: &'static [(&'static str, usize)],
    /// What a reset leaves from where it puts back the staged link change the setup stages, where
    /// the setup stages one. Such a reset completes as cancelled wherever it is stopped.
    put_back: Option<PutBack>,
}

/// What a reset leaves from where it puts back a staged link change: the records the instance
/// holds without the change.
struct PutBack {
    records: Records,
}

/// The files of `tree` below [`LINK`].
fn in_mount(tree: &BTreeMap<String, Vec<u8>>) -> BTreeMap<&str, &[u8]> {
    let below = format!("{LINK}/");
    tree.iter()
        .filter(|(path, _)| path.starts_with(&below))
        .map(|(path, content)| (path.as_str(), content.as_slice()))
        .collect()
}

impl PutBack {
    /// Asserts what a reset stopped at `site` leaves where it has `begun` putting back the link
    /// change: the records as the instance holds them without the change, each file of `tree`
    /// whole as [`assert_stopped_reset`] says, and the files below [`LINK`] as in `to`, the working
    /// tree the call run to its end leaves. Where it has not begun: the records as `before`, and
    /// the working tree as `from`, the one the call started from.
    fn assert_stopped(
        &self,
        (site, begun): (&str, bool),
        (before, after): (&Records, &Records),
        tree: &BTreeMap<String, Vec<u8>>,
        [from, to]: [&BTreeMap<String, Vec<u8>>; 2],
    ) {
        if !begun {
            assert_eq!(
                (after, tree),
                (before, from),
                "the instance at a stop at {site}, before the link change is put back"
            );
            return;
        }
        assert_stopped_reset(site, (&self.records, after), tree, [from, to]);
        assert_eq!(
            in_mount(tree),
            in_mount(to),
            "the mount holds the content of the committed pin at a stop at {site}"
        );
    }
}

/// Whether a reset stopped at the first check at `site` has begun putting back a staged link
/// change: whether `counted`, the checks of the reset in the order counted, holds that check no
/// earlier than the first check of the unstage that puts the change back, the first check the
/// reset makes where it takes no cancel.
fn has_begun_putting_back(
    counted: &[&'static Location<'static>],
    site: &'static Location<'static>,
) -> bool {
    let stopped = counted
        .iter()
        .position(|place| *place == site)
        .expect("the site is counted");
    let put_back = counted
        .iter()
        .position(|place| place.file().replace('\\', "/") == "lore-revision/src/file/unstage.rs")
        .expect("the reset unstages the link change it puts back");
    stopped >= put_back
}

/// What the fixed set of later calls reports: the files a status with scan reports, the content of
/// a committed file read at the current revision, the status of the swept call made with no token,
/// the working tree it leaves, the files a status with scan then reports, and the number of the
/// revision a stage and commit of a new file commits.
#[derive(Debug, PartialEq)]
struct LaterCalls {
    scanned_before: BTreeSet<ReportedFile>,
    read: u64,
    call: i32,
    tree: BTreeMap<String, u64>,
    scanned_after: BTreeSet<ReportedFile>,
    committed: u64,
}

/// Reads [`LISTED`] as the current revision holds it on the instance at `root`, through a write to
/// a file beside the instance, and answers a digest of its content.
async fn read_committed(root: &Path) -> u64 {
    let read = root.with_extension("read");
    let _ = std::fs::remove_file(&read);
    let written = lore::file::write(
        globals_at(root),
        lore::file::LoreFileWriteArgs {
            address: LoreString::default(),
            path: root.join(LISTED).display().to_string().as_str().into(),
            revision: LoreString::default(),
            output: read.display().to_string().as_str().into(),
        },
        None,
    )
    .await;
    assert_eq!(written, 0, "the read of a committed file");
    let content = std::fs::read(&read).expect("the file read");
    std::fs::remove_file(&read).expect("remove the file read");
    let mut hasher = std::hash::DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

/// Makes the fixed set of later calls on the instance at `root`.
async fn later_calls(root: &Path, call: &SweptCall) -> LaterCalls {
    let scanned_before = scanned(root).await;
    let read = read_committed(root).await;
    if let Some(written) = call.written(root) {
        let _ = std::fs::remove_file(written);
    }
    let (_events, callback) = recording_callback();
    let status = call.run(root, globals_at(root), callback).await;
    let tree = digests(&working_tree(root));
    let scanned_after = scanned(root).await;
    write(root, "later.txt", b"a later call");
    stage_and_commit_with(globals_at(root), "later").await;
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
        read,
        call: status,
        tree,
        scanned_after,
        committed,
    }
}

/// Copies the directory `from` to `to`, which does not exist yet.
fn copy_directory(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("make the copy's directory");
    for entry in std::fs::read_dir(from).expect("list a directory") {
        let entry = entry.expect("read an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("the entry's type").is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a file");
        }
    }
}

/// What the fixed set of later calls reports in a new process of this binary, made on a copy of
/// the instance at `root` as it stands.
fn reported_by_a_new_process(root: &Path, call: &SweptCall) -> String {
    let copies = TempDir::new("lore-check-sweep-reset-copy-");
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
#[ignore = "the new process of the reset sweeps, which starts it"]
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

/// Whether a path names a temporary file a write leaves while it writes.
fn is_temporary(path: &str) -> bool {
    path.ends_with(".~loretemp")
}

/// Asserts what a reset stopped at `site` leaves: the records as `before`, each file of `tree`
/// whole, as the working tree `from` the call started from or `to` the call run to its end leaves
/// it holds it, and no temporary file.
fn assert_stopped_reset(
    site: &str,
    (before, after): (&Records, &Records),
    tree: &BTreeMap<String, Vec<u8>>,
    [from, to]: [&BTreeMap<String, Vec<u8>>; 2],
) {
    assert_eq!(after, before, "the records at a stop at {site}");
    for (path, content) in tree {
        assert!(!is_temporary(path), "{path} is left at a stop at {site}");
        assert!(
            [from, to]
                .iter()
                .any(|whole| whole.get(path).is_some_and(|held| held == content)),
            "{path} is whole at a stop at {site}"
        );
    }
}

/// Asserts what a write stopped at `site` leaves: nothing at `written` and no temporary file
/// beside it, and the working tree as `from`.
fn assert_stopped_write(
    site: &str,
    written: &Path,
    tree: &BTreeMap<String, Vec<u8>>,
    from: &BTreeMap<String, Vec<u8>>,
) {
    assert!(!written.exists(), "a write stopped at {site} wrote");
    let temporary = PathBuf::from(format!("{}.~loretemp", written.display()));
    assert!(
        !temporary.exists(),
        "a write stopped at {site} left its temporary file"
    );
    assert_eq!(tree, from, "the working tree at a stop at {site}");
}

/// The working tree and the records of the instance at `root`.
async fn instance_state(root: &Path) -> (Records, BTreeMap<String, Vec<u8>>) {
    (records(root).await, working_tree(root))
}

/// Runs `setup`, then waits for the library's work on the instance at `root` to end, the flush
/// that follows each call and the release of the last call's write access included, so the call
/// that follows waits for none of it.
async fn set_up(root: &Path, call: &SweptCall, setup: &impl AsyncFn()) {
    if let Some(written) = call.written(root) {
        let _ = std::fs::remove_file(written);
    }
    setup().await;
    flushed(root).await;
    lore_base::runtime::runtime_flush_guarded().await;
    drop(lore_revision::repository::RepositoryWriteToken::acquire(root).await);
}

/// Flushes, waiting for the library's work on the instance at `root` to end.
async fn flushed(root: &Path) {
    let flushed = lore::repository::flush(
        globals_at(root),
        lore::repository::LoreRepositoryFlushArgs {},
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush");
}

/// Sweeps `swept` on the instance at `root`: the working tree the setup leaves is where each run
/// starts from, and the one the call leaves run to its end with no token where it goes.
async fn sweep_change(root: &Path, swept: SweptChange<impl AsyncFn()>) {
    set_up(root, &swept.call, &swept.setup).await;
    let from = working_tree(root);
    let (events, callback) = recording_callback();
    assert_eq!(
        swept.call.run(root, globals_at(root), callback).await,
        0,
        "the call succeeds"
    );
    assert_completed_once(&events, 0);
    let (done, to) = instance_state(root).await;

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    set_up(root, &swept.call, &swept.setup).await;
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
            set_up(root, &swept.call, &swept.setup).await;
            let before = records(root).await;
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
            if status == 0 && swept.put_back.is_none() {
                assert_eq!(
                    (&after, &tree),
                    (&done, &to),
                    "a call stopped at {site} goes on"
                );
            } else {
                assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
                match (swept.call.written(root), &swept.put_back) {
                    (Some(written), _) => assert_stopped_write(site, &written, &tree, &from),
                    (None, None) => {
                        assert_stopped_reset(site, (&before, &after), &tree, [&from, &to]);
                    }
                    (None, Some(put_back)) => put_back.assert_stopped(
                        (site, has_begun_putting_back(&counted, location)),
                        (&before, &after),
                        &tree,
                        [&from, &to],
                    ),
                }
            }
            let in_a_new_process = reported_by_a_new_process(root, &swept.call);
            let in_this_process = later_calls(root, &swept.call).await;
            assert_eq!(
                in_this_process.call, 0,
                "the call made again after a stop at {site} succeeds"
            );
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

/// Moves the local latest of the current branch of the instance at `root` to `revision`, carrying
/// the working tree there.
async fn reset_branch(root: &Path, revision: Hash) {
    let reset = lore::branch::reset(
        globals_at(root),
        lore::branch::LoreBranchResetArgs {
            revision: revision.to_string().into(),
            branch: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(reset, 0, "the reset of the branch's latest");
}

/// Moves the current branch of the instance at `root` back to `latest`, and resets the working
/// tree there with no token, purging what it does not hold, which clears every staged change and
/// dirty mark: what a later call committed included.
async fn clean(root: &Path, latest: Hash) {
    reset_branch(root, latest).await;
    let (_events, callback) = recording_callback();
    let reset = SweptCall::Reset {
        revision: None,
        purge: true,
    }
    .run(root, globals_at(root), callback)
    .await;
    assert_eq!(reset, 0, "the clean reset");
}

/// `paths` of the instance at `root`, as a call takes them.
fn in_tree(root: &Path, paths: &[&str]) -> LoreArray<LoreString> {
    LoreArray::from_vec(
        paths
            .iter()
            .map(|path| LoreString::from(root.join(path).display().to_string().as_str()))
            .collect(),
    )
}

/// Marks the files at `paths` of the instance at `root` dirty.
async fn mark_dirty(root: &Path, paths: &[&str]) {
    let marked = lore::file::dirty(
        globals_at(root),
        lore::file::LoreFileDirtyArgs {
            paths: in_tree(root, paths),
            check_dirty: 0,
        },
        None,
    )
    .await;
    assert_eq!(marked, 0, "mark files dirty");
}

/// Puts the instance at `root` at `latest` with local work: a file modified and marked
/// dirty, a file deleted, the file of several fragments rewritten, and a file no revision holds.
async fn with_local_work(root: &Path, latest: Hash) {
    clean(root, latest).await;
    write(root, LOCALLY_MODIFIED, b"local work");
    std::fs::remove_file(root.join(LOCALLY_DELETED)).expect("delete a file");
    write(root, LISTED, &content_of_fragments(9, LISTED_SIZE));
    write(root, UNTRACKED, b"untracked");
    mark_dirty(root, &[LOCALLY_MODIFIED, LISTED]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_reset_of_local_work_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-reset-local-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || with_local_work(&root, third).await,
        call: SweptCall::Reset {
            revision: None,
            purge: true,
        },
        checks: &[
            ("lore-revision/src/file/reset.rs", 32),
            ("lore-revision/src/state.rs", 1),
            ("lore-revision/src/state/diff.rs", 4),
            ("lore-storage/src/defragment.rs", 16),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_reset_to_an_earlier_revision_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-reset-earlier-");
    let root = instance_root(&scratch);
    let Revisions([first, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || clean(&root, third).await,
        call: SweptCall::Reset {
            revision: Some(first),
            purge: false,
        },
        checks: &[
            ("lore-revision/src/file/reset.rs", 25),
            ("lore-storage/src/defragment.rs", 20),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

/// Puts the instance at `root` at `latest` with a file moved and the move marked dirty.
async fn with_a_dirty_move(root: &Path, latest: Hash) {
    clean(root, latest).await;
    std::fs::rename(root.join(MOVED_FROM), root.join(MOVED_TO)).expect("move a file");
    let moved = lore::file::dirty_move(
        globals_at(root),
        lore::file::LoreFileDirtyMoveArgs {
            from_path: root.join(MOVED_FROM).display().to_string().as_str().into(),
            to_path: root.join(MOVED_TO).display().to_string().as_str().into(),
        },
        None,
    )
    .await;
    assert_eq!(moved, 0, "mark the move");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_reset_undoing_a_dirty_move_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-reset-move-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || with_a_dirty_move(&root, third).await,
        call: SweptCall::Reset {
            revision: None,
            purge: false,
        },
        checks: &[
            ("lore-revision/src/file/reset.rs", 31),
            ("lore-revision/src/state.rs", 1),
            ("lore-revision/src/state/diff.rs", 4),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_reset_to_the_last_merge_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-reset-last-merged-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_on_a_branch(&root).await;
    let swept = SweptChange {
        setup: async || clean(&root, third).await,
        call: SweptCall::ResetToLastMerged {
            branch: lore_revision::branch::DEFAULT_DEFAULT_NAME,
        },
        checks: &[
            ("lore-revision/src/file/reset.rs", 29),
            ("lore-revision/src/state.rs", 1),
            ("lore-storage/src/defragment.rs", 20),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

/// An instance below `scratch` with the three revisions of [`instance_with_three_revisions`] and a
/// fourth that mounts at `mount` the first revision of a linked repository ([`linked_instance`])
/// beside it, added through a remote that serves that repository alone. The instance keeps the
/// payloads it fetches in its store, so that an offline call reads the linked content there.
/// Answers the remote and the fourth revision.
async fn instance_with_a_link(scratch: &TempDir, mount: &str) -> (ServedRemote, Hash) {
    let root = instance_root(scratch);
    let linked = scratch.path().join("linked");
    instance_with_three_revisions(&root).await;
    linked_instance(&linked, "linked").await;
    let remote = serve(&[(&linked, "linked")]).await;
    name_the_remote_at(&root, &remote.server);
    enable_in_config(&root, "store", "cache_payloads");
    add_and_commit_link(&root, mount, true).await;
    (remote, super::latest_revision(&root).await)
}

/// Puts the instance of [`instance_with_a_link`] at `root`, mounting the link at `mount`, at
/// `latest` with local work ([`with_local_work`]) and the change of the link's pin to the second
/// revision of the linked repository staged, which puts the content of that revision at the mount.
async fn with_a_staged_pin_change(root: &Path, latest: Hash, mount: &str) {
    with_local_work(root, latest).await;
    move_link_pin(root, mount).await;
}

/// Where a reset of local work that puts back a staged change of a link's pin checks: as it reads
/// the staged content below the path, inside the link too, as it lists the rows of the link
/// registries of the staged and current trees, and once before it puts the change back; where it
/// takes no cancel, in the unstage that puts the change back, in the diff of the link it makes
/// there and in the realize at the mount; in the diff of the staged tree it finds the moves in, at
/// the checks of the walk and its consumer, the files of the mount included, between the fragments
/// of the file of several fragments it writes, and once the walk has drained.
const RESET_PUTTING_BACK_A_PIN_CHANGE_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/file/reset.rs", 50),
    ("lore-revision/src/file/unstage.rs", 4),
    ("lore-revision/src/fs/realize.rs", 2),
    ("lore-revision/src/link.rs", 3),
    ("lore-revision/src/state.rs", 2),
    ("lore-revision/src/state/diff.rs", 8),
    ("lore-storage/src/defragment.rs", 16),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_reset_putting_back_a_staged_pin_change_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-reset-pin-change-");
    let root = instance_root(&scratch);
    let (_remote, latest) = instance_with_a_link(&scratch, LINK).await;
    with_local_work(&root, latest).await;
    let put_back = PutBack {
        records: records(&root).await,
    };
    let swept = SweptChange {
        setup: async || with_a_staged_pin_change(&root, latest, LINK).await,
        call: SweptCall::Reset {
            revision: None,
            purge: false,
        },
        checks: RESET_PUTTING_BACK_A_PIN_CHANGE_CHECKS,
        put_back: Some(put_back),
    };
    sweep_change(&root, swept).await;
}

/// The status of a reset to the last merge from the default branch of `paths` of the instance at
/// `root`, made with `globals`, which completes once.
async fn reset_to_the_last_merge(root: &Path, globals: LoreGlobalArgs, paths: &[&str]) -> i32 {
    let (events, callback) = recording_callback();
    let status = lore::file::reset_to_last_merged(
        globals,
        lore::file::LoreFileResetToLastMergedArgs {
            paths: in_tree(root, paths),
            branch: lore_revision::branch::DEFAULT_DEFAULT_NAME.into(),
            purge: 0,
            merge_side: 0,
        },
        callback,
    )
    .await;
    assert_completed_once(&events, status);
    status
}

/// A reset to the last merge from the default branch, on [`FEATURE_BRANCH`] created from it at the
/// revision of [`instance_with_a_link`], with the change of the link's pin staged beside local work
/// ([`with_a_staged_pin_change`]), refuses the staged change as invalid arguments before it changes
/// anything, whether it resets the root, with the link mounted there, a directory of the local work
/// and then the directory holding the mount, or a directory of the local work and then the mount,
/// and so does a dry run of the reset of the root: the working tree, the staged changes and the
/// dirty marks stay as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_to_the_last_merge_refuses_a_staged_pin_change_before_it_changes_anything() {
    for (mount, paths, dry_run) in [
        (LINK, &["."][..], 0),
        ("dir0/lib", &["dir1", "dir0"], 0),
        (LINK, &["dir1", LINK], 0),
        (LINK, &["."], 1),
    ] {
        let scratch = TempDir::new("lore-check-sweep-reset-last-merged-pin-change-");
        let root = instance_root(&scratch);
        let (_remote, latest) = instance_with_a_link(&scratch, mount).await;
        create_branch(globals_at(&root), FEATURE_BRANCH, None).await;
        with_a_staged_pin_change(&root, latest, mount).await;
        let before = instance_state(&root).await;
        assert!(
            before.0.files.iter().any(|&(_, _, dirty, _)| dirty),
            "local work is marked"
        );

        let globals = LoreGlobalArgs {
            dry_run,
            ..globals_at(&root)
        };
        let status = reset_to_the_last_merge(&root, globals, paths).await;

        assert_eq!(
            status,
            lore_base::error::LoreErrorCode::InvalidArguments as i32,
            "a reset of {paths:?}, dry run {dry_run}, refuses the change staged at {mount}"
        );
        assert_eq!(
            instance_state(&root).await,
            before,
            "the refused reset of {paths:?}, dry run {dry_run}, changes nothing"
        );
    }
}

/// A reset to the last merge as in
/// [`a_reset_to_the_last_merge_refuses_a_staged_pin_change_before_it_changes_anything`] succeeds
/// where it resets the mount and the link's pin change is not staged, or is staged and the view
/// leaves out the mount, which the reset then passes over, and where it resets a directory beside
/// the mount that holds no local work, the pin change staged: the working tree, the staged changes
/// and the dirty marks stay as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_to_the_last_merge_passes_a_link_not_staged_or_left_out_by_the_view_or_beside_it() {
    for (path, staged, left_out) in [
        (LINK, false, false),
        (LINK, true, true),
        ("dir2", true, false),
    ] {
        let scratch = TempDir::new("lore-check-sweep-reset-last-merged-mount-");
        let root = instance_root(&scratch);
        let (_remote, latest) = instance_with_a_link(&scratch, LINK).await;
        create_branch(globals_at(&root), FEATURE_BRANCH, None).await;
        if staged {
            with_a_staged_pin_change(&root, latest, LINK).await;
        } else {
            with_local_work(&root, latest).await;
        }
        if left_out {
            std::fs::write(root.join(".lore").join("view"), format!("/{LINK}\n"))
                .expect("write the view");
        }
        let before = instance_state(&root).await;

        let status = reset_to_the_last_merge(&root, globals_at(&root), &[path]).await;

        let case = format!("a reset of {path}, staged {staged}, left out {left_out}");
        assert_eq!(status, 0, "{case}");
        assert_eq!(
            instance_state(&root).await,
            before,
            "{case} changes nothing"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_write_beside_the_instance_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-write-beside-");
    let root = instance_root(&scratch);
    let Revisions([first, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || clean(&root, third).await,
        call: SweptCall::Write {
            revision: first,
            inside: false,
        },
        checks: &[
            ("lore-revision/src/file/write.rs", 1),
            ("lore-storage/src/defragment.rs", 20),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_write_into_the_working_tree_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-write-inside-");
    let root = instance_root(&scratch);
    let Revisions([first, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || clean(&root, third).await,
        call: SweptCall::Write {
            revision: first,
            inside: true,
        },
        checks: &[
            ("lore-revision/src/file/write.rs", 1),
            ("lore-storage/src/defragment.rs", 20),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}

/// A reset cancelled from its callback as it reports the end of its walk, which it does once it
/// has stored the staged changes it cleared and before it stores the modified-time records,
/// reports its own status. Nothing it does from its check once the walk has drained reads the
/// cancellation, so this holds as well without the stretch that takes no cancel there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_cancelled_once_it_has_walked_the_paths_reports_its_own_status() {
    let scratch = TempDir::new("lore-check-sweep-reset-tail-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_with_three_revisions(&root).await;
    with_local_work(&root, third).await;
    assert!(
        !records(&root).await.files.is_empty(),
        "local work is marked"
    );

    let token = lore::cancel::create();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if matches!(event, LoreEvent::FileResetEnd(_)) {
            lore::cancel::cancel(token);
        }
    }));
    let status = SweptCall::Reset {
        revision: None,
        purge: true,
    }
    .run(&root, globals_with_token(&root, token), callback)
    .await;
    let cancelled = lore::cancel::find(token).is_some_and(|within| within.is_cancelled());
    lore::cancel::destroy(token);

    assert!(cancelled, "the callback cancels the token");
    assert_eq!(status, 0, "the reset reports its own status");
    assert_eq!(
        records(&root).await.files,
        BTreeSet::new(),
        "the reset stores the staged changes it cleared"
    );
}

/// Sets `key` of the table `table` of the config of the instance at `root` to true.
fn enable_in_config(root: &Path, table: &str, key: &str) {
    let config = root.join(".lore").join("config.toml");
    let text = std::fs::read_to_string(&config).expect("read the config");
    let mut held: toml::Table = text.parse().expect("parse the config");
    held.entry(table)
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("a table of the config")
        .insert(key.to_string(), toml::Value::Boolean(true));
    std::fs::write(&config, held.to_string()).expect("write the config");
}

/// Makes each file write of the instance at `root` write the file in place.
fn write_in_place(root: &Path) {
    enable_in_config(root, "file", "direct_write");
}

/// The status `call` completes with on the instance at `root`, put where it starts from by `setup`,
/// where it is stopped at the first check in the write of the file of several fragments.
async fn stopped_in_a_listed_write(root: &Path, call: &SweptCall, setup: impl AsyncFn()) -> i32 {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    set_up(root, call, &setup).await;
    let counting = start_sweep(&within, 0);
    let (_events, callback) = recording_callback();
    let counted = call
        .run(root, globals_with_token(root, token), callback)
        .await;
    end_sweep(&counting);
    assert_eq!(counted, 0, "the call succeeds");
    let site = counting
        .sites()
        .into_iter()
        .find(|site| {
            site.file()
                .replace('\\', "/")
                .ends_with("lore-storage/src/defragment.rs")
        })
        .expect("the write of the file of several fragments checks");

    set_up(root, call, &setup).await;
    let sweep = start_sweep_at(&within, site);
    let (events, callback) = recording_callback();
    let status = call
        .run(root, globals_with_token(root, token), callback)
        .await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    status
}

/// A reset of local work stopped in the write of the file of several fragments leaves the file
/// holding the local work it held, its temporary file removed, and the records as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_stopped_in_a_listed_write_leaves_the_file_as_it_was() {
    let scratch = TempDir::new("lore-check-sweep-reset-listed-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_with_three_revisions(&root).await;
    let call = SweptCall::Reset {
        revision: None,
        purge: false,
    };
    with_local_work(&root, third).await;
    let before = records(&root).await;

    let status =
        stopped_in_a_listed_write(&root, &call, async || with_local_work(&root, third).await).await;

    assert_eq!(status, Cancelled.ffi_code());
    let tree = working_tree(&root);
    assert_eq!(
        tree.get(LISTED),
        Some(&content_of_fragments(9, LISTED_SIZE)),
        "the file keeps the local work"
    );
    assert!(
        !tree.keys().any(|path| is_temporary(path)),
        "no temporary file is left: {:?}",
        tree.keys().collect::<Vec<_>>()
    );
    assert_eq!(records(&root).await, before, "the records as they were");
}

/// With direct write, a reset of local work stopped in the write of the file of several fragments
/// leaves the file at its full size holding neither the local work nor the revision's content,
/// the records as they were, and a scan that finds it modified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_writing_in_place_stopped_in_a_listed_write_leaves_the_file_part_written() {
    let scratch = TempDir::new("lore-check-sweep-reset-listed-direct-");
    let root = instance_root(&scratch);
    let Revisions([_, _, third]) = instance_with_three_revisions(&root).await;
    write_in_place(&root);
    let call = SweptCall::Reset {
        revision: None,
        purge: false,
    };
    with_local_work(&root, third).await;
    let before = records(&root).await;

    let status =
        stopped_in_a_listed_write(&root, &call, async || with_local_work(&root, third).await).await;

    assert_eq!(status, Cancelled.ffi_code());
    let written = std::fs::read(root.join(LISTED)).expect("the file stands");
    assert_eq!(written.len(), LISTED_SIZE, "the file has its full size");
    assert!(
        written != content_of_fragments(9, LISTED_SIZE)
            && written != content_of_fragments(2, LISTED_SIZE),
        "the file holds neither the local work nor the revision's content"
    );
    assert_eq!(records(&root).await, before, "the records as they were");
    assert!(
        scanned(&root)
            .await
            .iter()
            .any(|(path, _, dirty, _)| path == LISTED && *dirty),
        "a scan finds the file modified"
    );
}

/// With direct write, a write of the file of several fragments beside the instance stopped between
/// two of its fragments leaves the file at its full size, part written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_writing_in_place_stopped_between_fragments_leaves_the_file_part_written() {
    let scratch = TempDir::new("lore-check-sweep-write-listed-direct-");
    let root = instance_root(&scratch);
    let Revisions([first, _, third]) = instance_with_three_revisions(&root).await;
    write_in_place(&root);
    let call = SweptCall::Write {
        revision: first,
        inside: false,
    };

    let status = stopped_in_a_listed_write(&root, &call, async || clean(&root, third).await).await;

    assert_eq!(status, Cancelled.ffi_code());
    let written = std::fs::read(call.written(&root).expect("a write writes"))
        .expect("the file stands part written");
    assert_eq!(written.len(), LISTED_SIZE, "the file has its full size");
    assert_ne!(
        written,
        content_of_fragments(1, LISTED_SIZE),
        "the file is part written"
    );
}

/// The address of the content of [`LISTED`] at `revision` on the instance at `root`, as a write
/// takes it.
async fn listed_address(root: &Path, revision: Hash) -> String {
    let (events, callback) = recording_callback();
    let info = lore::file::info(
        globals_at(root),
        lore::file::LoreFileInfoArgs {
            paths: LoreArray::from(
                vec![LoreString::from(
                    root.join(LISTED).display().to_string().as_str(),
                )]
                .into_boxed_slice(),
            ),
            revision: revision.to_string().into(),
            local: 0,
            filtered: 0,
        },
        callback,
    )
    .await;
    assert_eq!(info, 0, "the information of the file");
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::FileInfo(data) => Some(format!("{}-{}", data.hash, data.context)),
            _ => None,
        })
        .expect("the call reports the file")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_write_of_an_address_at_each_of_its_checks() {
    let scratch = TempDir::new("lore-check-sweep-write-address-");
    let root = instance_root(&scratch);
    let Revisions([first, _, third]) = instance_with_three_revisions(&root).await;
    let swept = SweptChange {
        setup: async || clean(&root, third).await,
        call: SweptCall::WriteAddress {
            address: listed_address(&root, first).await,
        },
        checks: &[
            ("lore-revision/src/file/write.rs", 1),
            ("lore-storage/src/defragment.rs", 20),
        ],
        put_back: None,
    };
    sweep_change(&root, swept).await;
}
