// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of the clone call, over a remote that serves the repositories of instances of this
//! process.
//!
//! Each run clones into a path of its own, or over a copy of an instance where it forces. After
//! each stop, what the call left holds as its reference states: no Lore directory, or a registered
//! instance with no current revision and its working tree as it was, or an instance whose anchor
//! names the cloned branch and revision, whose working tree holds each file whole, as it was, or
//! absent, apart from files of several fragments at full size, and whose modified-time records
//! name whole files only. A status with scan reports exactly the files that differ from the
//! revision, apart from those below a link's mount the working tree lacks, and finds the working
//! tree as the call left it. The process carries on: a status with scan of a copy of the instance
//! at a path no call of this process opened reports the same, cloning again with no token on the
//! same path succeeds and writes every file, and a stage and commit and a flush on the instance
//! succeed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use lore::interface::LoreArray;
use lore::interface::LoreString;
use lore::repository::LoreRepositoryCloneArgs;
use lore::repository::LoreRepositoryCreateArgs;
use lore::repository::LoreVfsType;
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
use lore_revision::instance::InstanceId;
use lore_revision::instance::instance_key;
use lore_revision::interface::LoreFileAction;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreNodeType;
use lore_revision::repository;
use lore_revision::repository::LoreSharedStoreMode;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::SALT_LORE;
use lore_revision::runtime::Cancellation;
use lore_revision::util::path::RelativePath;

use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::distinct_sites;
use super::globals_at;
use super::instance_file;
use super::served_remote::ServedRecords;
use super::served_remote::ServedRemote;
use super::served_remote::serve;
use super::stage_and_commit;
use super::stage_and_commit_with;
use super::stop_once_at_each;
use crate::call::test_support::recording_callback;

/// Bytes of the file of the source stored as several fragments.
const LARGE_FILE_BYTES: usize = 768 * 1024;

/// The path of the file of the source stored as several fragments.
const LARGE_FILE: &str = "large/large.bin";

/// The file the root file depends on, beside the large file, when a call clones by dependency.
const DEPENDENCY: &str = "dir1/file1.txt";

/// The root file a call names to clone by dependency.
const ROOT_FILE: &str = "dir0/file0.txt";

/// The file the source's second revision adds, which records the root file's dependencies.
const MARKER: &str = "dependencies.txt";

/// A working tree: each file below its root, by its path with `/` between its parts, with its
/// content. The Lore directory is left out.
type Tree = BTreeMap<String, Vec<u8>>;

/// The files of the source's revision, by path: three small files in each of four directories,
/// one file stored as several fragments, and the file of the revision that records the
/// dependencies ([`MARKER`]).
fn source_files() -> Tree {
    let mut files = Tree::new();
    files.insert(MARKER.to_owned(), b"dependencies".to_vec());
    for directory in 0..4 {
        for file in 0..3 {
            files.insert(
                format!("dir{directory}/file{file}.txt"),
                format!("file {file} of directory {directory}").into_bytes(),
            );
        }
    }
    files.insert(
        LARGE_FILE.to_owned(),
        noise(LARGE_FILE_BYTES, 0x2545_f491_4f6c_dd1d),
    );
    files
}

/// `bytes` bytes of a pseudo-random sequence that starts from `seed`, which the store keeps as
/// several fragments where they exceed its fragment threshold.
fn noise(bytes: usize, mut seed: u64) -> Vec<u8> {
    (0..bytes)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

/// Arguments of a create of a repository named `name`, with no shared store and no VFS.
pub(super) fn create_args(name: &str) -> LoreRepositoryCreateArgs {
    LoreRepositoryCreateArgs {
        repository_url: name.into(),
        description: LoreString::default(),
        id: LoreString::default(),
        vfs: LoreVfsType::None,
        use_shared_store: LoreSharedStoreMode::Disabled,
        shared_store_path: LoreString::default(),
    }
}

/// An instance at `root` of a repository named `name`, created offline, whose latest revision
/// holds [`source_files`], and whose root file ([`ROOT_FILE`]) depends on [`DEPENDENCY`] and the
/// large file.
async fn source_instance(root: &Path, name: &str) {
    let created = lore::repository::create(globals_at(root), create_args(name), None).await;
    assert_eq!(created, 0, "create the source");
    let mut files = source_files();
    let marker = files.remove(MARKER).expect("the marker");
    write_tree(root, &files);
    stage_and_commit(root, "the source's files").await;
    let added = lore::dependency::dependency_add(
        globals_at(root),
        lore::dependency::LoreFileDependencyAddArgs {
            paths: LoreArray::from_vec(vec![in_tree(root, ROOT_FILE)]),
            dependencies: LoreArray::from_vec(vec![
                in_tree(root, DEPENDENCY),
                in_tree(root, LARGE_FILE),
            ]),
            tags: LoreArray::default(),
            dep_counts: LoreArray::from_vec(vec![2]),
            tag_counts: LoreArray::from_vec(vec![0, 0]),
            force: 0,
        },
        None,
    )
    .await;
    assert_eq!(added, 0, "add the root file's dependencies");
    std::fs::write(root.join(MARKER), marker).expect("write the marker");
    stage_and_commit(root, "the root file's dependencies").await;
}

/// Writes each file of `files` at its path below `root`, making the directories it lies in.
fn write_tree(root: &Path, files: &Tree) {
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("make a directory");
        std::fs::write(path, content).expect("write a file");
    }
}

/// The absolute path of the file at `path` in the working tree at `root`.
fn in_tree(root: &Path, path: &str) -> LoreString {
    LoreString::from(root.join(path).display().to_string().as_str())
}

/// A remote serving a source instance made under `root` ([`source_instance`]).
async fn served_source(root: &Path) -> ServedRemote {
    let source = root.join("source");
    source_instance(&source, "source").await;
    serve(&[(&source, "source")]).await
}

/// Arguments of a call that clones `url`, over the shared store at `shared_store` where given, and
/// with a store of the instance's own otherwise.
fn clone_args(url: &str, shared_store: Option<&Path>) -> LoreRepositoryCloneArgs {
    LoreRepositoryCloneArgs {
        repository_url: url.into(),
        use_shared_store: match shared_store {
            Some(_) => LoreSharedStoreMode::Enabled,
            None => LoreSharedStoreMode::Disabled,
        },
        shared_store_path: shared_store
            .map_or_default(|path| path.display().to_string())
            .into(),
        ..LoreRepositoryCloneArgs::default()
    }
}

/// Clones with `args` into `target`, forcing where `force`, carrying `token`, and answers the
/// status with the events the call delivered.
async fn clone_with(
    target: &Path,
    token: u32,
    force: bool,
    args: &LoreRepositoryCloneArgs,
) -> (i32, Recorded) {
    let (events, callback) = recording_callback();
    let status = lore::repository::clone(
        LoreGlobalArgs {
            repository_path: target.display().to_string().into(),
            cancel_token: token,
            force: u8::from(force),
            ..LoreGlobalArgs::default()
        },
        args.clone(),
        callback,
    )
    .await;
    (status, events)
}

/// The working tree at `root`.
fn tree_of(root: &Path) -> Tree {
    let mut tree = Tree::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let entry = entry.expect("list a directory");
            let path = entry.path();
            if directory == root && entry.file_name() == ".lore" {
                continue;
            }
            if entry.file_type().expect("an entry's type").is_dir() {
                directories.push(path);
            } else {
                let relative = path.strip_prefix(root).expect("below the root");
                let relative = relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                tree.insert(relative, std::fs::read(&path).expect("read a file"));
            }
        }
    }
    tree
}

/// Copies the directory `from` to `to`, files and directories alike.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("make the copy");
    for entry in std::fs::read_dir(from).expect("list the directory") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("an entry's type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy a file");
        }
    }
}

/// What a status with scan reports of an instance: its branch, revision and local latest, and the
/// files it reports as differing from the revision, those below a directory it reports deleted
/// included.
#[derive(Debug, PartialEq, Eq)]
struct Scanned {
    branch: BranchId,
    revision: Hash,
    local_latest: Hash,
    changed: BTreeSet<String>,
}

/// The globals of a call on the instance at `root` that reaches the remote, as calls on an instance
/// a clone call did not prepare for working offline do.
fn online_at(root: &Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        ..LoreGlobalArgs::default()
    }
}

/// What a status with scan reports of the instance at `root`, whose revision holds the files of
/// `revision`.
async fn scanned(root: &Path, revision: &Tree) -> Scanned {
    let (events, callback) = recording_callback();
    let status = lore::repository::status(
        online_at(root),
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
    assert_eq!(status, 0, "the status with scan of {}", root.display());
    let mut scanned = Scanned {
        branch: BranchId::default(),
        revision: Hash::default(),
        local_latest: Hash::default(),
        changed: BTreeSet::new(),
    };
    for event in events.lock().unwrap().iter() {
        match event {
            LoreEvent::RepositoryStatusRevision(data) => {
                scanned.branch = data.branch;
                scanned.revision = data.revision;
                scanned.local_latest = data.revision_local;
            }
            LoreEvent::RepositoryStatusFile(data) => {
                let path = data.path.to_string();
                match data.r#type {
                    LoreNodeType::Directory if data.action == LoreFileAction::Delete => {
                        let below = format!("{path}/");
                        scanned.changed.extend(
                            revision
                                .keys()
                                .filter(|file| file.starts_with(&below))
                                .cloned(),
                        );
                    }
                    LoreNodeType::Directory => {}
                    _ => {
                        scanned.changed.insert(path);
                    }
                }
            }
            _ => {}
        }
    }
    scanned
}

/// The times the instance at `root` records for each of `paths`, zero for a path with none.
async fn recorded_times(root: &Path, paths: &BTreeSet<String>) -> BTreeMap<String, u64> {
    let execution = lore::call::setup_execution(globals_at(root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let instance = repository::load_and_connect(root, RepositoryAccess::ReadOnly)
                .await
                .expect("open the instance");
            let mut times = BTreeMap::new();
            for path in paths {
                let relative = RelativePath::new_from_initial_path(path).expect("a relative path");
                times.insert(
                    path.clone(),
                    lore_revision::state::file_modified_time(instance.clone(), &relative).await,
                );
            }
            times
        })
        .await
}

/// What a sweep of the clone call clones, where, and what it finds.
struct CloneSweep<'a> {
    remote: &'a ServedRemote,
    args: LoreRepositoryCloneArgs,
    /// The files of the cloned revision, by path.
    revision: Tree,
    /// The paths at which the cloned revision mounts a linked tree.
    mounts: &'static [&'static str],
    /// An instance each run copies to its target and clones over with force; `None` to clone into a
    /// path that does not exist.
    over: Option<&'a Path>,
    /// The files the call writes when it runs to its end, by path.
    expected: Tree,
    /// Each file the call checks or waits in, with how many times it does so there run to its end.
    checks: &'static [(&'static str, usize)],
    /// Registrations of instances whose data the shared store lacks, stored before each run.
    lost: Option<&'a LostRegistrations>,
}

/// Registrations of instances whose data a shared store lacks, which a call that clones over that
/// store removes: each instance's key, with the value it holds until removed.
struct LostRegistrations {
    /// An instance over the store, through which the registrations are stored and read.
    instance: PathBuf,
    keys: Vec<(Hash, Hash)>,
}

impl LostRegistrations {
    /// `count` registrations, stored through the instance at `instance`.
    async fn new(instance: &Path, count: usize) -> Self {
        let keys = (0..count)
            .map(|index| {
                let (key, _) = instance_key(SALT_LORE, InstanceId::generate());
                (key, Hash::hash_buffer(format!("lost {index}").as_bytes()))
            })
            .collect();
        let lost = Self {
            instance: instance.to_path_buf(),
            keys,
        };
        lost.store().await;
        lost
    }

    /// Stores each registration with its value.
    async fn store(&self) {
        let execution = lore::call::setup_execution(globals_at(&self.instance), None);
        LORE_CONTEXT
            .scope(execution, async {
                let instance =
                    repository::load_and_connect(&self.instance, RepositoryAccess::ReadWrite)
                        .await
                        .expect("open the instance over the store");
                for &(key, value) in &self.keys {
                    instance
                        .mutable_store
                        .clone()
                        .store(instance.id, key, value, lore_base::types::KeyType::Instance)
                        .await
                        .expect("store a registration");
                }
                instance
                    .flush(lore_storage::FlushOptions::default())
                    .await
                    .expect("flush the registrations");
            })
            .await;
    }

    /// How many of the registrations are removed. Each is removed or holds its value.
    async fn removed(&self) -> usize {
        let execution = lore::call::setup_execution(globals_at(&self.instance), None);
        LORE_CONTEXT
            .scope(execution, async {
                let instance =
                    repository::load_and_connect(&self.instance, RepositoryAccess::ReadOnly)
                        .await
                        .expect("open the instance over the store");
                let mut removed = 0;
                for &(key, value) in &self.keys {
                    let held = instance
                        .mutable_store
                        .clone()
                        .load(instance.id, key, lore_base::types::KeyType::Instance)
                        .await
                        .unwrap_or_default();
                    assert!(
                        held == value || held.is_zero(),
                        "a registration is removed or holds its value"
                    );
                    removed += usize::from(held.is_zero());
                }
                removed
            })
            .await
    }
}

/// The registrations of instances a clone call reports removing.
fn removals_reported(events: &Recorded) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, LoreEvent::RepositoryInstance(_)))
        .count()
}

/// Whether `path` names a file of `tree` stored as more than one fragment.
fn spans_fragments(tree: &Tree, path: &str) -> bool {
    tree.get(path)
        .is_some_and(|content| content.len() > lore_base::types::FRAGMENT_SIZE_THRESHOLD)
}

/// Whether `path` lies below one of `mounts` that the working tree at `root` does not hold as a
/// directory. A status with scan reports nothing below such a mount: it keeps the link, as it does
/// where the linked repository cannot be read.
fn below_an_absent_mount(root: &Path, mounts: &[&str], path: &str) -> bool {
    mounts.iter().any(|mount| {
        path.strip_prefix(mount)
            .is_some_and(|below| below.starts_with('/'))
            && !root.join(mount).is_dir()
    })
}

/// Asserts that what the clone call into `target` left holds as its reference states, for a call
/// that started from the working tree `before` and that the sweep `stopped` or not, and answers the
/// status with scan it made of the instance, `None` where the call left no Lore directory.
async fn assert_clone_left(
    target: &Path,
    swept: &CloneSweep<'_>,
    records: ServedRecords,
    before: &Tree,
    stopped: bool,
) -> Option<Scanned> {
    let left = tree_of(target);
    if !target.join(".lore").exists() {
        assert!(stopped, "a clone call run to its end leaves an instance");
        assert_eq!(
            &left, before,
            "a clone call stopped before it creates the instance writes no file"
        );
        return None;
    }
    let source = &swept.revision;
    let scan = scanned(target, source).await;
    assert_eq!(
        tree_of(target),
        left,
        "nothing of the call changes a file after it completes"
    );
    if let Some(over) = swept.over
        && instance_file(target) == instance_file(over)
    {
        assert!(stopped, "a clone call run to its end replaces the instance");
        assert_eq!(
            &left, before,
            "a clone call stopped before it removes the instance writes no file"
        );
        return Some(scan);
    }
    assert_eq!(scan.branch, records.branch, "the instance is on the branch");
    if scan.revision.is_zero() {
        assert!(stopped, "a clone call run to its end records its revision");
        assert_eq!(
            &left, before,
            "a clone call stopped before its files writes none"
        );
        return Some(scan);
    }
    assert_eq!(
        scan.revision, records.latest,
        "the anchor names the revision"
    );
    assert_eq!(
        scan.local_latest, records.latest,
        "the branch's local latest is the revision"
    );
    for (path, content) in &left {
        if swept.expected.get(path) == Some(content) || before.get(path) == Some(content) {
            continue;
        }
        assert!(
            stopped
                && spans_fragments(&swept.expected, path)
                && swept.expected.get(path).map(Vec::len) == Some(content.len()),
            "{path} is whole, kept or a file of several fragments a stop leaves at full size"
        );
    }
    for path in swept.expected.keys() {
        assert!(
            stopped || left.contains_key(path),
            "a clone call run to its end writes {path}"
        );
    }
    let differing: BTreeSet<String> = source
        .keys()
        .filter(|path| left.get(*path) != source.get(*path))
        .chain(left.keys().filter(|path| !source.contains_key(*path)))
        .filter(|path| !below_an_absent_mount(target, swept.mounts, path))
        .cloned()
        .collect();
    assert_eq!(
        scan.changed, differing,
        "the scan reports the files that differ from the revision"
    );
    let times = recorded_times(target, &source.keys().cloned().collect()).await;
    for (path, time) in times {
        assert!(
            time == 0 || left.get(&path) == source.get(&path),
            "{path} has a modified-time record only where it is whole"
        );
    }
    Some(scan)
}

/// The calls the process makes after a clone call into `target` stopped: a status with scan of a
/// copy of the instance, at `copy`, which no call of this process opened, that reports what `left`
/// reports; a call that clones into `target` again with no token, with force, which writes every
/// file; and a stage and commit of a changed file, online, as a clone call that did not prepare for
/// working offline leaves the revision's file metadata on the remote, and a flush, which succeed.
async fn carry_on_after_clone(
    target: &Path,
    copy: &Path,
    swept: &CloneSweep<'_>,
    left: Option<Scanned>,
) {
    if let Some(left) = left {
        at_rest(target).await;
        copy_tree(target, copy);
        assert_eq!(
            scanned(copy, &swept.revision).await,
            left,
            "a copy no call of this process opened reports what the instance reports"
        );
    }
    let (status, _events) = clone_with(target, 0, true, &swept.args).await;
    assert_eq!(status, 0, "cloning again on the same path");
    let written = tree_of(target);
    for (path, content) in &swept.expected {
        assert_eq!(
            written.get(path),
            Some(content),
            "cloning again writes {path}"
        );
    }
    std::fs::create_dir_all(target.join("dir0")).expect("make a directory");
    std::fs::write(target.join(ROOT_FILE), "changed after a stop").expect("change a file");
    stage_and_commit_with(online_at(target), "after a stop").await;
    settled(target).await;
}

/// Makes the flush call at `root`, which waits for the work the library runs after calls, such as
/// the flush after a status, unless a flush call another test makes at the same time has taken
/// that work over.
async fn settled(root: &Path) {
    let flushed = lore::repository::flush(
        globals_at(root),
        lore::repository::LoreRepositoryFlushArgs {},
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush of the library's work");
}

/// Waits until no command of this process holds the instance at `root`, the flush the library runs
/// after a status on it included, by opening the instance alone, so that a copy of the instance
/// reads it as it rests.
async fn at_rest(root: &Path) {
    let execution = lore::call::setup_execution(globals_at(root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let token = repository::RepositoryWriteToken::acquire(root).await;
            repository::load_and_connect_exclusive(root, token)
                .await
                .expect("open the instance alone");
        })
        .await;
}

/// The target of run `run` of a sweep under `root`: a copy of the instance `over` where given, which
/// the call forces over, and nothing otherwise.
pub(super) fn run_target(root: &Path, over: Option<&Path>, run: usize) -> PathBuf {
    let target = root.join(format!("run-{run}"));
    if let Some(over) = over {
        copy_tree(over, &target);
    }
    target
}

/// Prepares the target of run `run` under `root` ([`run_target`]), and answers its path with the
/// working tree it holds.
fn prepare_target(root: &Path, swept: &CloneSweep<'_>, run: usize) -> (PathBuf, Tree) {
    let target = run_target(root, swept.over, run);
    let before = tree_of(&target);
    (target, before)
}

/// Clones once with no token, so the connection to the remote is established and the count holds
/// no wait for it, and waits for the library's work after that call, then counts the checks and
/// waits of the clone call `swept` describes, run to its end carrying `token` into a target of its
/// own under `root`, asserts what it left ([`assert_clone_left`]), and answers where each was
/// made, in the order counted.
async fn count_clone(
    root: &Path,
    swept: &CloneSweep<'_>,
    token: u32,
) -> Vec<&'static Location<'static>> {
    let records = swept.remote.served.records().await;
    let (status, _events) = clone_with(&root.join("connected"), 0, false, &swept.args).await;
    assert_eq!(status, 0, "the clone call that connects to the remote");
    settled(root).await;
    let within = lore::cancel::find(token).expect("the token exists");
    let (target, before) = prepare_target(root, swept, 0);
    if let Some(lost) = swept.lost {
        lost.store().await;
    }
    let counting = start_sweep(&within, 0);
    let (status, events) = clone_with(&target, token, swept.over.is_some(), &swept.args).await;
    end_sweep(&counting);
    assert_completed_once(&events, status);
    assert_eq!(status, 0, "the counted clone call succeeds");
    let left = assert_clone_left(&target, swept, records, &before, false).await;
    assert!(left.is_some(), "the counted clone call leaves an instance");
    if let Some(lost) = swept.lost {
        assert_eq!(
            lost.removed().await,
            lost.keys.len(),
            "every lost registration"
        );
        assert_eq!(removals_reported(&events), lost.keys.len());
    }
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        swept
            .checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the clone call checks where it is documented to"
    );
    counted
}

/// Runs the clone call `swept` describes carrying `token` into the target of run `run` under
/// `root`, under the sweep `start` starts over the token's cancellation, asserts what it left
/// ([`assert_clone_left`]) and carries on ([`carry_on_after_clone`]), and answers the site the
/// sweep stopped it at, `None` where it did not stop it.
async fn stop_clone(
    root: &Path,
    swept: &CloneSweep<'_>,
    token: u32,
    run: usize,
    start: impl FnOnce(&Cancellation) -> Arc<Sweep>,
) -> Option<String> {
    let records = swept.remote.served.records().await;
    let within = lore::cancel::find(token).expect("the token exists");
    let (target, before) = prepare_target(root, swept, run);
    if let Some(lost) = swept.lost {
        lost.store().await;
    }
    let sweep = start(&within);
    let (status, events) = clone_with(&target, token, swept.over.is_some(), &swept.args).await;
    end_sweep(&sweep);
    assert_completed_once(&events, status);
    let stop = sweep.stopped_at();
    if let Some(site) = stop {
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
    } else {
        assert_eq!(status, 0, "a clone call not stopped reports its own status");
    }
    if let Some(lost) = swept.lost {
        assert_eq!(
            lost.removed().await,
            removals_reported(&events),
            "each removal the clone call made is reported, stopped at {stop:?}"
        );
    }
    let left = assert_clone_left(&target, swept, records, &before, stop.is_some()).await;
    carry_on_after_clone(&target, &root.join(format!("copy-{run}")), swept, left).await;
    stop.map(ToString::to_string)
}

/// Stops the clone call `swept` describes, carrying `token`, once at each of `sites`
/// ([`stop_clone`]), in runs numbered on from `run`.
async fn stop_clone_at_each_site(
    root: &Path,
    swept: &CloneSweep<'_>,
    token: u32,
    sites: &BTreeMap<String, &'static Location<'static>>,
    mut run: usize,
) {
    stop_once_at_each(sites, async |location| {
        run += 1;
        stop_clone(root, swept, token, run, |within| {
            start_sweep_at(within, location)
        })
        .await
    })
    .await;
}

/// Sweeps the clone call `swept` describes under `root`: counts its checks and waits
/// ([`count_clone`]), then stops it once at each site they lie at ([`stop_clone_at_each_site`]).
async fn sweep_clone(root: &Path, swept: CloneSweep<'_>) {
    let token = lore::cancel::create();
    let counted = count_clone(root, &swept, token).await;
    stop_clone_at_each_site(root, &swept, token, &distinct_sites(&counted), 0).await;
    lore::cancel::destroy(token);
}

/// Sweeps the clone call `swept` describes under `root` at each of its checks and waits, however
/// many lie at one site: counts them ([`count_clone`]), stops it once at each place in the order
/// they were counted ([`stop_clone`]), and then once at each site none of those stops reached
/// ([`stop_clone_at_each_site`]), as the order can differ from run to run.
async fn sweep_clone_at_each_check(root: &Path, swept: CloneSweep<'_>) {
    let token = lore::cancel::create();
    let counted = count_clone(root, &swept, token).await;
    let mut stopped = BTreeSet::new();
    for position in 1..=counted.len() {
        let stop = stop_clone(root, &swept, token, position, |within| {
            start_sweep(within, position)
        })
        .await;
        stopped.extend(stop);
    }
    let mut unreached = distinct_sites(&counted);
    unreached.retain(|site, _| !stopped.contains(site));
    stop_clone_at_each_site(root, &swept, token, &unreached, counted.len()).await;
    lore::cancel::destroy(token);
}

/// Where a call that clones [`source_files`] into a new path checks, with a store of its own:
/// before it resolves the repository, before it loads its metadata, before it creates the instance,
/// before it resolves the revision, before it loads the revision's state, before it opens a session
/// with the remote and once its files are written; before each of the six directories it walks and
/// each of the fourteen files it hands out; and between the fragments of the large file.
const CLONE_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/repository/clone.rs", 7),
    ("lore-revision/src/repository/clone/walkers.rs", 20),
    ("lore-storage/src/defragment.rs", 18),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_clone_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-clone-");
    let remote = served_source(root.path()).await;
    sweep_clone(
        root.path(),
        CloneSweep {
            remote: &remote,
            args: clone_args(&remote.url, None),
            revision: source_files(),
            mounts: &[],
            over: None,
            expected: source_files(),
            checks: CLONE_CHECKS,
            lost: None,
        },
    )
    .await;
}

/// Where a call that clones [`source_files`] over a shared store holding [`LOST`] lost
/// registrations checks: as [`CLONE_CHECKS`] says, and before each of those registrations it
/// removes.
const CLONE_OVER_A_SHARED_STORE_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/instance.rs", LOST),
    ("lore-revision/src/repository/clone.rs", 7),
    ("lore-revision/src/repository/clone/walkers.rs", 20),
    ("lore-storage/src/defragment.rs", 18),
];

/// The lost registrations a sweep over a shared store stores before each run.
const LOST: usize = 3;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_clone_over_a_shared_store_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-clone-shared-");
    let remote = served_source(root.path()).await;
    let store = root.path().join("store");
    let args = clone_args(&remote.url, Some(&store));
    let first = root.path().join("first");
    let (status, _events) = clone_with(&first, 0, false, &args).await;
    assert_eq!(status, 0, "the clone call that makes the shared store");
    let lost = LostRegistrations::new(&first, LOST).await;
    sweep_clone(
        root.path(),
        CloneSweep {
            remote: &remote,
            args,
            revision: source_files(),
            mounts: &[],
            over: None,
            expected: source_files(),
            checks: CLONE_OVER_A_SHARED_STORE_CHECKS,
            lost: Some(&lost),
        },
    )
    .await;
}

/// An instance cloned from `remote` at `path`, whose working tree then differs from the revision:
/// one file holds other content of its size, one is shorter, one is gone, and one file the
/// revision lacks is added.
async fn changed_instance(remote: &ServedRemote, path: &Path) {
    let (status, _events) = clone_with(path, 0, false, &clone_args(&remote.url, None)).await;
    assert_eq!(status, 0, "cloning the instance the sweep forces over");
    let same_size = source_files()["dir3/file1.txt"]
        .iter()
        .map(|byte| byte ^ 1)
        .collect::<Vec<_>>();
    std::fs::write(path.join("dir3/file1.txt"), same_size).expect("change a file");
    std::fs::write(path.join("dir2/file0.txt"), "short").expect("change a file");
    std::fs::remove_file(path.join("dir1/file2.txt")).expect("remove a file");
    std::fs::create_dir_all(path.join("extra")).expect("make a directory");
    std::fs::write(path.join("extra/untracked.txt"), "not in the revision").expect("add a file");
}

/// Where a call that clones [`source_files`] over [`changed_instance`] with force checks: before it
/// removes the instance's Lore directory, and as [`CLONE_CHECKS`] says, apart from the fragments of
/// the large file, which it keeps. Its compares of the files at their paths with the revision,
/// which hash the files over the ranges of the fragments the store records, check nowhere.
const FORCED_CLONE_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/repository/clone.rs", 8),
    ("lore-revision/src/repository/clone/walkers.rs", 20),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_clone_forced_over_an_instance_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-clone-forced-");
    let remote = served_source(root.path()).await;
    let over = root.path().join("over");
    changed_instance(&remote, &over).await;
    let mut expected = source_files();
    expected.insert(
        "extra/untracked.txt".to_owned(),
        b"not in the revision".to_vec(),
    );
    sweep_clone(
        root.path(),
        CloneSweep {
            remote: &remote,
            args: clone_args(&remote.url, None),
            revision: source_files(),
            mounts: &[],
            over: Some(&over),
            expected,
            checks: FORCED_CLONE_CHECKS,
            lost: None,
        },
    )
    .await;
}

/// Where a call that clones [`ROOT_FILE`] and the files it depends on checks: before it resolves
/// the repository, loads its metadata, creates the instance, resolves the revision, loads the
/// revision's state, opens a session with the remote and once its files are written; before the
/// root file and each of its two dependencies it walks, and before each dependency it follows;
/// before each of the three files it writes; and between the fragments of the large file.
const DEPENDENCY_CLONE_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/repository/clone.rs", 15),
    ("lore-storage/src/defragment.rs", 18),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_clone_of_a_file_and_its_dependencies_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-clone-dependencies-");
    let remote = served_source(root.path()).await;
    let source = source_files();
    let expected = [ROOT_FILE, DEPENDENCY, LARGE_FILE]
        .into_iter()
        .map(|path| (path.to_owned(), source[path].clone()))
        .collect();
    sweep_clone(
        root.path(),
        CloneSweep {
            remote: &remote,
            args: LoreRepositoryCloneArgs {
                root_files: LoreArray::from_vec(vec![LoreString::from_str(ROOT_FILE)]),
                ..clone_args(&remote.url, None)
            },
            revision: source_files(),
            mounts: &[],
            over: None,
            expected,
            checks: DEPENDENCY_CLONE_CHECKS,
            lost: None,
        },
    )
    .await;
}

/// The path at which the source of [`served_source_with_link`] mounts the linked repository.
const LINK: &str = "lib";

/// Bytes of the file of the linked repository stored as several fragments.
const LINKED_LARGE_FILE_BYTES: usize = 320 * 1024;

/// The files of the first revision of a linked repository ([`linked_instance`]), by path: two
/// small files in each of two directories, and one file stored as several fragments.
fn linked_files() -> Tree {
    let mut files = Tree::new();
    for directory in ["docs", "src"] {
        for file in 0..2 {
            files.insert(
                format!("{directory}/linked{file}.txt"),
                format!("linked file {file} of {directory}").into_bytes(),
            );
        }
    }
    files.insert(
        "data/linked.bin".to_owned(),
        noise(LINKED_LARGE_FILE_BYTES, 0x9e37_79b9_7f4a_7c15),
    );
    files
}

/// An instance at `root` of a repository named `name`, created offline, whose first revision holds
/// [`linked_files`], and whose second, its latest, changes one of them.
async fn linked_instance(root: &Path, name: &str) {
    let created = lore::repository::create(globals_at(root), create_args(name), None).await;
    assert_eq!(created, 0, "create the linked repository");
    write_tree(root, &linked_files());
    stage_and_commit(root, "the linked files").await;
    std::fs::write(
        root.join("src/linked0.txt"),
        "changed after the first revision",
    )
    .expect("change a file");
    stage_and_commit(root, "a change after the first revision").await;
}

/// The files of the revision of the source of [`served_source_with_link`]: [`source_files`], and
/// below [`LINK`] those of [`linked_files`].
fn files_with_link() -> Tree {
    let mut files = source_files();
    files.extend(
        linked_files()
            .into_iter()
            .map(|(path, content)| (format!("{LINK}/{path}"), content)),
    );
    files
}

/// A remote serving a source instance ([`source_instance`]) and a linked instance
/// ([`linked_instance`]) made under `root`, whose source's latest revision mounts the first
/// revision of the linked repository at [`LINK`]. The source adds the link through the remote,
/// pinned at that revision's number, which the remote's listing of the linked repository's
/// revisions resolves, and commits it.
async fn served_source_with_link(root: &Path) -> ServedRemote {
    let source = root.join("source");
    let linked = root.join("linked");
    source_instance(&source, "source").await;
    linked_instance(&linked, "linked").await;
    let remote = serve(&[(&source, "source"), (&linked, "linked")]).await;
    super::name_the_remote_at(&source, &remote.server);
    let added = lore::link::add(
        online_at(&source),
        lore::link::LoreLinkAddArgs {
            link: "linked".into(),
            link_path: in_tree(&source, LINK),
            source_path: "/".into(),
            pin: format!("{}@1", lore_revision::branch::DEFAULT_DEFAULT_NAME).into(),
            disable_branching: 1,
        },
        None,
    )
    .await;
    assert_eq!(added, 0, "add the link");
    stage_and_commit(&source, "the link").await;
    remote
}

/// Where the call that clones [`files_with_link`] into a new path checks: as [`CLONE_CHECKS`] says,
/// and before the linked tree it enters, each of the four directories of that tree it walks and
/// each of its five files it hands out, and between the fragments of the linked repository's large
/// file.
const CLONE_WITH_LINK_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/repository/clone.rs", 7),
    ("lore-revision/src/repository/clone/walkers.rs", 30),
    ("lore-storage/src/defragment.rs", 26),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_clone_of_a_tree_holding_a_link_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-clone-link-");
    let remote = served_source_with_link(root.path()).await;
    sweep_clone_at_each_check(
        root.path(),
        CloneSweep {
            remote: &remote,
            args: clone_args(&remote.url, None),
            revision: files_with_link(),
            mounts: &[LINK],
            over: None,
            expected: files_with_link(),
            checks: CLONE_WITH_LINK_CHECKS,
            lost: None,
        },
    )
    .await;
}

/// A clone call cancelled between the fragments of the large file leaves that file at full size
/// with content of its own where the rest is not yet written, records no modified time for it, and
/// a status with scan reports it as differing from the revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_cancelled_between_the_fragments_of_a_file_leaves_it_full_size_and_unrecorded() {
    let root = TempDir::new("lore-check-sweep-clone-fragments-");
    let remote = served_source(root.path()).await;
    let args = clone_args(&remote.url, None);
    let (status, _events) = clone_with(&root.path().join("connected"), 0, false, &args).await;
    assert_eq!(status, 0, "the clone call that connects to the remote");
    settled(root.path()).await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (status, _events) = clone_with(&root.path().join("counted"), token, false, &args).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the counted clone call succeeds");
    let between_fragments = counting
        .sites()
        .into_iter()
        .find(|site| site.file().replace('\\', "/") == "lore-storage/src/defragment.rs")
        .expect("the clone call checks between the fragments of the large file");

    let target = root.path().join("cancelled");
    let sweep = start_sweep_at(&within, between_fragments);
    let (status, _events) = clone_with(&target, token, false, &args).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);

    assert_eq!(status, Cancelled.ffi_code());
    let large = std::fs::read(target.join(LARGE_FILE)).expect("the large file");
    assert_eq!(
        large.len(),
        LARGE_FILE_BYTES,
        "the large file is at full size"
    );
    assert_ne!(
        large,
        source_files()[LARGE_FILE],
        "the large file is part written"
    );
    let times = recorded_times(&target, &BTreeSet::from([LARGE_FILE.to_owned()])).await;
    assert_eq!(times[LARGE_FILE], 0, "no modified time is recorded for it");
    let scan = scanned(&target, &source_files()).await;
    assert!(
        scan.changed.contains(LARGE_FILE),
        "the scan reports it as differing from the revision"
    );
}

/// Stores zero for each record of the local latest of the cloned branch in the instance at `root`:
/// its latest, the latest's status and history, and its last sync, as a clone call whose task that
/// stores the branch's records is cancelled at its read of the branch's latest on the remote leaves
/// them.
async fn without_the_local_latest(root: &Path, records: ServedRecords) {
    let execution = lore::call::setup_execution(globals_at(root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let instance = repository::load_and_connect(root, RepositoryAccess::ReadWrite)
                .await
                .expect("open the instance");
            for function in [
                lore_revision::branch::LATEST,
                lore_revision::branch::LATEST_STATUS,
                lore_revision::branch::LATEST_HISTORY,
                lore_revision::branch::LAST_SYNC,
            ] {
                let (key, key_type) = lore_revision::branch::mutable_key(
                    instance.salt(),
                    function,
                    instance.id,
                    records.branch,
                );
                instance
                    .mutable_store
                    .clone()
                    .store(instance.id, key, Hash::default(), key_type)
                    .await
                    .expect("clear a record of the local latest");
            }
            instance
                .flush(lore_storage::FlushOptions::default())
                .await
                .expect("flush the instance");
        })
        .await;
}

/// An instance whose anchor names the cloned branch and revision and which holds no local latest
/// for that branch, as a clone call whose task that stores the branch's records is cancelled at its
/// read of the branch's latest on the remote leaves it, syncs and then commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_instance_left_without_the_local_latest_of_the_cloned_branch_syncs_and_commits() {
    let root = TempDir::new("lore-check-sweep-clone-no-latest-");
    let remote = served_source(root.path()).await;
    let records = remote.served.records().await;
    let target = root.path().join("cloned");
    let (status, _events) = clone_with(&target, 0, false, &clone_args(&remote.url, None)).await;
    assert_eq!(status, 0, "the clone call");
    without_the_local_latest(&target, records).await;
    let left = scanned(&target, &source_files()).await;
    assert_eq!(
        (left.branch, left.revision, left.local_latest),
        (records.branch, records.latest, Hash::default()),
        "the anchor names the branch and revision, and no local latest is recorded"
    );

    let synced = lore::revision::sync(
        online_at(&target),
        lore::revision::LoreRevisionSyncArgs::default(),
        None,
    )
    .await;
    assert_eq!(synced, 0, "the sync");
    std::fs::write(target.join(ROOT_FILE), "changed after the sync").expect("change a file");
    stage_and_commit_with(online_at(&target), "after the sync").await;
}

/// A clone call waiting for the connection to the remote, at its second check or wait after the
/// check before it resolves the repository, stops at a cancel and leaves nothing at its path; a
/// call that clones from a remote that answers then succeeds on that path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_waiting_for_the_connection_to_the_remote_stops_at_a_cancel() {
    let root = TempDir::new("lore-check-sweep-clone-connect-");
    let remote = served_source(root.path()).await;
    let held = std::sync::Arc::new(
        lore_transport::test_util::held_protocol::HeldProtocol::holding_environment(),
    );
    let scheme = lore_transport::test_util::held_protocol::register_scheme(held.clone());
    let target = root.path().join("cloned");
    let token = lore::cancel::create();
    let queued = super::Queued::sweep_from(token, 2);
    let (events, callback) = recording_callback();
    let globals = LoreGlobalArgs {
        repository_path: target.display().to_string().into(),
        cancel_token: token,
        ..LoreGlobalArgs::default()
    };
    let cancelled = lore_base::lore_spawn!(lore::repository::clone(
        globals,
        clone_args(&format!("{scheme}://remote.invalid/source"), None),
        callback,
    ));
    queued.waiting().await;
    assert!(queued.cancel().ends_with("lore-revision/src/protocol.rs"));
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    assert_completed_once(&events, Cancelled.ffi_code());
    held.release();
    lore::cancel::destroy(token);
    assert!(
        !target.join(".lore").exists(),
        "the stopped clone call leaves no instance"
    );

    let (status, _events) = clone_with(&target, 0, false, &clone_args(&remote.url, None)).await;
    assert_eq!(status, 0, "cloning from a remote that answers");
    assert_eq!(tree_of(&target), source_files());
}

/// A clone call waiting for the remote's repository service stops at a cancel and leaves nothing at
/// its path; once the remote serves the service, cloning again on that path succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_waiting_for_the_remote_s_repository_service_stops_at_a_cancel() {
    let root = TempDir::new("lore-check-sweep-clone-repository-service-");
    let remote = served_source(root.path()).await;
    let held = remote.served.repository_service.hold();
    let target = root.path().join("cloned");
    let token = lore::cancel::create();
    let counting = start_sweep(&lore::cancel::find(token).expect("the token exists"), 0);
    let (events, callback) = recording_callback();
    let cancelled = lore_base::lore_spawn!(lore::repository::clone(
        LoreGlobalArgs {
            repository_path: target.display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        clone_args(&remote.url, None),
        callback,
    ));
    assert!(
        super::reaches(&counting, "lore-revision/src/repository.rs").await,
        "the clone call waits for the repository service"
    );
    lore::interface::lore_cancel(token);
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    end_sweep(&counting);
    assert_completed_once(&events, Cancelled.ffi_code());
    lore::cancel::destroy(token);
    assert!(
        !target.join(".lore").exists(),
        "the stopped clone call leaves no instance"
    );

    drop(held);
    let (status, _events) = clone_with(&target, 0, false, &clone_args(&remote.url, None)).await;
    assert_eq!(
        status, 0,
        "cloning once the remote serves its repository service"
    );
    assert_eq!(tree_of(&target), source_files());
}

/// A call that clones over a shared store another process holds while the call creates its
/// instance, cancelled at its fourth check or wait, its wait for that store, takes the cancel only
/// once the instance is created: it waits for the store past the cancel, creates the instance
/// whole, and stops at its next check, leaving a registered instance on the repository's default
/// branch with no current revision and no files. Cloning again with force then succeeds on that
/// path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_cancelled_while_it_creates_its_instance_creates_it_whole_first() {
    let root = TempDir::new("lore-check-sweep-clone-creating-");
    let remote = served_source(root.path()).await;
    let records = remote.served.records().await;
    let store = root.path().join("store");
    let args = clone_args(&remote.url, Some(&store));
    let (status, _events) = clone_with(&root.path().join("first"), 0, false, &args).await;
    assert_eq!(status, 0, "the clone call that makes the shared store");
    let elsewhere = crate::call::hold_immutable_store_in_elsewhere(
        &store.join("remote.invalid").join("shared_store"),
    )
    .await;
    let target = root.path().join("cloned");
    let token = lore::cancel::create();
    let sweep = start_sweep(&lore::cancel::find(token).expect("the token exists"), 4);
    let (events, callback) = recording_callback();
    let cancelled = lore_base::lore_spawn!(lore::repository::clone(
        LoreGlobalArgs {
            repository_path: target.display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        args.clone(),
        callback,
    ));
    assert!(
        super::reaches(&sweep, STORE_LOCK).await,
        "the clone call waits for the shared store as it creates its instance"
    );
    drop(elsewhere);
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    end_sweep(&sweep);
    assert_completed_once(&events, Cancelled.ffi_code());
    lore::cancel::destroy(token);
    assert!(
        sweep
            .stopped_at()
            .is_some_and(|site| site.file().replace('\\', "/") == STORE_LOCK),
        "the sweep cancels the call at its wait for the store"
    );
    assert!(
        instance_file(&target).is_some(),
        "the stopped clone call creates its instance"
    );
    let left = scanned(&target, &source_files()).await;
    assert_eq!(
        (left.branch, left.revision),
        (records.branch, Hash::default()),
        "the instance is on the default branch with no current revision"
    );
    assert!(
        tree_of(&target).is_empty(),
        "the stopped clone call writes no file"
    );

    let (status, _events) = clone_with(&target, 0, true, &args).await;
    assert_eq!(status, 0, "cloning again with force");
    assert_eq!(tree_of(&target), source_files());
}

/// The file in which a call waits for the lock of a store another process holds.
const STORE_LOCK: &str = "lore-storage/src/local/store_lock.rs";

/// A clone call waiting for another call on its path to let go of the path's write access, at its
/// third check or wait once the connection to the remote is established, stops at a cancel and
/// leaves nothing at its path; cloning there again succeeds once the other call lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_waiting_for_another_call_on_its_path_stops_at_a_cancel() {
    let root = TempDir::new("lore-check-sweep-clone-queued-");
    let remote = served_source(root.path()).await;
    let args = clone_args(&remote.url, None);
    let (status, _events) = clone_with(&root.path().join("connected"), 0, false, &args).await;
    assert_eq!(status, 0, "the clone call that connects to the remote");
    let target = root.path().join("cloned");
    let held = lore_revision::repository::RepositoryWriteToken::acquire(&target).await;
    let token = lore::cancel::create();
    let queued = super::Queued::sweep_from(token, 3);
    let (events, callback) = recording_callback();
    let cancelled = lore_base::lore_spawn!(lore::repository::clone(
        LoreGlobalArgs {
            repository_path: target.display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        args.clone(),
        callback,
    ));
    queued.waiting().await;
    assert!(
        queued
            .cancel()
            .ends_with("lore-revision/src/repository/clone.rs")
    );
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    assert_completed_once(&events, Cancelled.ffi_code());
    lore::cancel::destroy(token);
    assert!(
        !target.join(".lore").exists(),
        "the stopped clone call leaves no instance"
    );

    drop(held);
    let (status, _events) = clone_with(&target, 0, false, &args).await;
    assert_eq!(status, 0, "cloning once the other call lets go");
    assert_eq!(tree_of(&target), source_files());
}

/// A clone call that makes a virtual instance takes no cancel: run in this process, where no mount
/// is served, it fails as it sets the instance up, before which no check or wait of the call is
/// counted, and reports its own failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clone_that_makes_a_virtual_instance_takes_no_cancel() {
    let root = TempDir::new("lore-check-sweep-clone-virtual-");
    let remote = served_source(root.path()).await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = lore::repository::clone_local(
        LoreGlobalArgs {
            repository_path: root.path().join("virtual").display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRepositoryCloneArgs {
            vfs: LoreVfsType::Fuse,
            ..clone_args(&remote.url, Some(&root.path().join("store")))
        },
        callback,
    )
    .await;
    end_sweep(&counting);
    lore::cancel::destroy(token);

    assert_completed_once(&events, status);
    assert_ne!(status, 0, "no mount is served");
    assert_ne!(status, Cancelled.ffi_code());
    assert!(counting.sites().is_empty(), "{:?}", counting.sites());
}
