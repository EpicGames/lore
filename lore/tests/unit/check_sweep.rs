// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops a call that takes a cancel at each place it can stop, and the tests of the
//! calls it covers.
//!
//! A call is swept by naming it as a [`Swept`]: how to run it with a token, the events it delivers
//! run to its end, and where it checks. The sweep stops the call once at each site, a place in the
//! code where it checks or waits, however often a run reaches it: each run cancels the call's own
//! cancellation at the first hit of a site the sweep has not stopped it at, so every task of the
//! call sees the cancel as in production. After each run the call has delivered the events it
//! delivers run to its end up to where it stopped, then `COMPLETE` and `END` once each and nothing
//! after `END`, and the cancelled status exactly where the sweep stopped it. The process carries
//! on after each stop: a status with scan, the same call made again with no token, which reports
//! what it reported before, a stage and commit of a changed file, a flush, and a close and an open
//! of a storage handle on the instance each succeed. Only a swept call whose globals are online
//! reaches the remote; the other calls run offline.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::Hash as _;
use std::hash::Hasher as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::cancellation::test_util::start_sweep_with;
use lore_base::error::Cancelled;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::instance::InstanceId;
use lore_revision::instance::instance_key;
use lore_revision::interface::LoreEventCallbackConfig;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::SALT_LORE;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::held_protocol::register_scheme;
use lore_transport::test_util::revision_server::Reply;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;

use crate::call::test_support::recording_callback;
use crate::call::test_support::without_log_lines;

mod clone;
mod commit;
mod create;
mod flush_and_gc;
mod instances;
mod merge;
mod repository_delete;
mod reset;
mod revision_tree;
mod served_remote;
mod staged_changes;
mod storage;
mod storage_open;
mod sync;

/// How many times the sweep tries to stop the call at a site it has not stopped it at before it
/// gives up: a wait counts only where it is pending, so a run can pass a site without waiting
/// there.
const PASSES: usize = 3;

/// The events a call delivered, as they came.
type Recorded = Arc<Mutex<Vec<LoreEvent>>>;

/// Whether an event is of a kind a call delivers.
type EventKind = fn(&LoreEvent) -> bool;

/// A call the sweep stops.
struct Swept<Call> {
    /// Runs the call on the swept instance, carrying the token it is given.
    call: Call,
    /// The kinds of the events the call delivers run to its end, log lines aside, in order, up to
    /// `COMPLETE`.
    events: &'static [EventKind],
    /// Each file the call checks or waits in, with how many times it does so there run to its end.
    checks: &'static [(&'static str, usize)],
}

fn globals_at(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        offline: 1,
        ..LoreGlobalArgs::default()
    }
}

/// [`globals_at`] for a call that carries `token`.
fn globals_with_token(root: &std::path::Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        cancel_token: token,
        ..globals_at(root)
    }
}

/// [`globals_at`] for a call that reaches the instance's remote.
fn online_at(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 0,
        ..globals_at(root)
    }
}

/// An instance at `root` with three revisions, each of which adds or changes a few files.
async fn instance_with_changes(root: &std::path::Path) {
    crate::call::new_local_repository(root).await;
    for round in 0..3 {
        for index in 0..4 {
            std::fs::create_dir_all(root.join(format!("dir{index}"))).expect("make a directory");
            std::fs::write(
                root.join(format!("dir{index}/file{index}.txt")),
                format!("round {round} of file {index}"),
            )
            .expect("write a file");
        }
        stage_and_commit(root, &format!("round {round}")).await;
    }
}

/// Stages every change under `root` and commits it with `message`.
async fn stage_and_commit(root: &std::path::Path, message: &str) {
    stage_and_commit_with(globals_at(root), message).await;
}

/// [`stage_and_commit`] on the instance `globals` names, with `globals`.
async fn stage_and_commit_with(globals: LoreGlobalArgs, message: &str) {
    let staged = lore::file::stage(
        globals.clone(),
        lore::file::LoreFileStageArgs {
            paths: LoreArray::from(vec![LoreString::from_str(".")].into_boxed_slice()),
            case_change: 0,
            scan: 1,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "stage the files");
    let committed = lore::revision::commit(
        globals,
        lore::revision::LoreRevisionCommitArgs {
            message: message.into(),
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
    assert_eq!(committed, 0, "commit the files");
}

/// Whether `events`, log lines aside, are of `kinds`, in order.
fn of_kinds(events: &[&LoreEvent], kinds: &[EventKind]) -> bool {
    events.len() == kinds.len() && events.iter().zip(kinds).all(|(event, kind)| kind(event))
}

/// Whether `events` hold, log lines aside, the events of `kinds` up to some point, then
/// `COMPLETE` and `END`.
fn reports_up_to_a_stop(events: &[LoreEvent], kinds: &[EventKind]) -> bool {
    let events = without_log_lines(events);
    let reported = &events[..events.len().saturating_sub(2)];
    reported.len() <= kinds.len() && of_kinds(reported, &kinds[..reported.len()])
}

/// Whether `events` hold, log lines aside, the events of `kinds`, then `COMPLETE` and `END`.
fn reports_to_the_end(events: &[LoreEvent], kinds: &[EventKind]) -> bool {
    let events = without_log_lines(events);
    events.len() == kinds.len() + 2 && of_kinds(&events[..kinds.len()], kinds)
}

/// How many of `sites` lie in each file, by its path with `/` between its parts.
fn by_file(sites: &[&'static std::panic::Location<'static>]) -> BTreeMap<String, usize> {
    let mut files = BTreeMap::new();
    for site in sites {
        *files.entry(site.file().replace('\\', "/")).or_default() += 1;
    }
    files
}

/// Each site of `sites`, by its place in the code.
fn distinct_sites(
    sites: &[&'static std::panic::Location<'static>],
) -> BTreeMap<String, &'static std::panic::Location<'static>> {
    sites.iter().map(|&site| (site.to_string(), site)).collect()
}

/// Stops a call once at each of `sites` it reaches: in up to [`PASSES`] passes, runs `stop_at` with
/// each site the call has not stopped at yet, which runs the call with the sweep set to stop it
/// there and answers the site the sweep stopped it at, if any. Answers the sites it stopped at.
async fn stop_at_each(
    sites: &BTreeMap<String, &'static std::panic::Location<'static>>,
    mut stop_at: impl AsyncFnMut(&'static std::panic::Location<'static>) -> Option<String>,
) -> BTreeSet<String> {
    let mut stopped = BTreeSet::new();
    for _ in 0..PASSES {
        for (site, &location) in sites {
            if stopped.contains(site) {
                continue;
            }
            if let Some(stop) = stop_at(location).await {
                stopped.insert(stop);
            }
        }
        if stopped.len() == sites.len() {
            break;
        }
    }
    stopped
}

/// [`stop_at_each`], failing for a site no pass stopped the call at.
async fn stop_once_at_each(
    sites: &BTreeMap<String, &'static std::panic::Location<'static>>,
    stop_at: impl AsyncFnMut(&'static std::panic::Location<'static>) -> Option<String>,
) {
    let stopped = stop_at_each(sites, stop_at).await;
    let never: Vec<_> = sites
        .keys()
        .filter(|site| !stopped.contains(*site))
        .collect();
    assert!(never.is_empty(), "never stopped at {never:#?}");
}

/// The bytes of the instance file of the instance at `root`, `None` where it has none.
fn instance_file(root: &std::path::Path) -> Option<Vec<u8>> {
    std::fs::read(root.join(".lore").join("instance")).ok()
}

/// Opens a storage handle on the instance at `root`.
async fn open_handle(root: &std::path::Path) -> LoreStore {
    let (events, callback) = recording_callback();
    let status = lore::storage::open::open(
        globals_at(root),
        lore::storage::open::LoreStorageOpenArgs {
            repository_path: root.display().to_string().into(),
            ..Default::default()
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "open a storage handle");
    LoreStore {
        handle_id: crate::call::test_support::opened_handle_id(&events.lock().unwrap())
            .expect("the open reports its handle"),
    }
}

/// The calls the process makes after a stop, each of which succeeds: the swept call with no token,
/// which reports what it reports run to its end, then the calls of [`carry_on_with`], committing
/// with the globals of [`globals_at`]. `round` gives the changed file its content.
async fn carry_on<Call, Fut>(
    root: &std::path::Path,
    swept: &Swept<Call>,
    handle: LoreStore,
    round: usize,
) -> LoreStore
where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let (events, callback) = recording_callback();
    assert_eq!((swept.call)(0, callback).await, 0, "the call with no token");
    assert!(
        reports_to_the_end(&events.lock().unwrap(), swept.events),
        "the call after a stop reports what it reported before"
    );
    carry_on_with(
        root,
        globals_at(root),
        handle,
        &format!("after stop {round}"),
    )
    .await
}

/// Calls that succeed after a stop: a status with scan, a change of a file to `change` and its
/// stage and commit with `commit`, a flush, and a close of `handle` and an open of another, which
/// is returned.
async fn carry_on_with(
    root: &std::path::Path,
    commit: LoreGlobalArgs,
    handle: LoreStore,
    change: &str,
) -> LoreStore {
    let scanned = lore::repository::status(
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
        None,
    )
    .await;
    assert_eq!(scanned, 0, "the status with scan");
    std::fs::write(root.join("dir0/file0.txt"), change).expect("change a file");
    stage_and_commit_with(commit, change).await;
    let flushed = lore::repository::flush(
        globals_at(root),
        lore::repository::LoreRepositoryFlushArgs {},
        None,
    )
    .await;
    assert_eq!(flushed, 0, "the flush");
    crate::revision_graph::support::close_handle(handle).await;
    open_handle(root).await
}

/// Asserts that `events` hold one `COMPLETE` carrying `status` and one `END` after it, the last.
/// A call returns once its `END` is delivered and the channel behind it closed, so no event can
/// follow.
fn assert_completed_once(events: &Recorded, status: i32) {
    let events = events.lock().unwrap();
    let completes: Vec<i32> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::Complete(data) => Some(data.status),
            _ => None,
        })
        .collect();
    assert_eq!(completes, [status], "one COMPLETE with the call's status");
    let ends = events
        .iter()
        .filter(|event| matches!(event, LoreEvent::End(_)))
        .count();
    assert_eq!(ends, 1, "one END");
    assert!(
        matches!(events.last(), Some(LoreEvent::End(_))),
        "END comes last"
    );
}

/// Sweeps `swept`, a successful call on the instance at `root`: counts its checks and waits run to
/// its end, with each open connected to the remote before it goes on, so the count holds no wait
/// for the connect, then stops it once at each site they lie at, and after each stop carries on as
/// [`carry_on`] does.
async fn sweep<Call, Fut>(root: &std::path::Path, swept: Swept<Call>)
where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let (events, callback) = recording_callback();
    assert_eq!((swept.call)(0, callback).await, 0, "the call succeeds");
    assert!(
        reports_to_the_end(&events.lock().unwrap(), swept.events),
        "the call reports its events"
    );

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    assert_eq!(
        lore_revision::test_util::open_connected((swept.call)(token, callback)).await,
        0
    );
    end_sweep(&counting);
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

    let mut handle = open_handle(root).await;
    let mut round = 0;
    stop_once_at_each(&sites, async |location| {
        let sweep = start_sweep_at(&within, location);
        let (events, callback) = recording_callback();
        let status = (swept.call)(token, callback).await;
        end_sweep(&sweep);
        assert_completed_once(&events, status);
        let stop = sweep.stopped_at();
        if let Some(site) = stop {
            assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
            assert!(
                reports_up_to_a_stop(&events.lock().unwrap(), swept.events),
                "a stopped call delivers the events it produced"
            );
        } else {
            assert_eq!(status, 0, "a call not stopped reports its own status");
            assert!(
                reports_to_the_end(&events.lock().unwrap(), swept.events),
                "a call not stopped delivers its events"
            );
        }
        handle = carry_on(root, &swept, handle, round).await;
        round += 1;
        stop.map(ToString::to_string)
    })
    .await;
    crate::revision_graph::support::close_handle(handle).await;
    lore::cancel::destroy(token);
}

/// Writes `content` at `path` below `root`, creating its directory.
fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a file below the root"))
        .expect("make a directory");
    std::fs::write(path, content).expect("write a file");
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

/// Copies the instance at `from` to `to`, which does not exist yet, while nothing in this process
/// holds the instance open ([`served_remote::while_at_rest`]).
async fn copy_instance(from: &Path, to: &Path) {
    served_remote::while_at_rest(&[from], || copy_directory(from, to)).await;
}

/// A copy of the instance at `template` ([`copy_instance`]), in a directory of its own whose name
/// starts with `prefix`.
async fn copy_of(template: &Path, prefix: &str) -> (TempDir, std::path::PathBuf) {
    let directory = TempDir::new(prefix);
    let root = directory.path().join("instance");
    copy_instance(template, &root).await;
    (directory, root)
}

/// Creates the branch `name` on the instance `globals` name, from its current branch, with the
/// branch ID `id`, or a new one where `id` is `None`.
async fn create_branch(globals: LoreGlobalArgs, name: &str, id: Option<BranchId>) {
    let created = lore::branch::create(
        globals,
        lore::branch::LoreBranchCreateArgs {
            branch: name.into(),
            category: LoreString::default(),
            id: id.map_or_default(|id| id.to_string().as_str().into()),
            scope: LoreString::default(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "create the branch {name}");
}

/// Switches the instance `globals` name to `branch` at its latest revision.
async fn switch(globals: LoreGlobalArgs, branch: &str) {
    let switched = lore::branch::switch(
        globals,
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

/// Makes the flush call ([`settled`]) and waits for the library's work on the instance at `root` to
/// end ([`at_rest`]), so a call made next waits for nothing and a copy of the instance reads it as
/// it rests. Not for an instance a served remote holds open, which [`at_rest`] waits for forever.
async fn flushed(root: &Path) {
    settled(root).await;
    at_rest(root).await;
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

/// Waits until nothing in this process holds the instance at `root` open, the flush the library
/// runs after a call on it included, by opening the instance alone, so that a copy of the instance
/// reads it as it rests.
async fn at_rest(root: &Path) {
    let execution = lore::call::setup_execution(globals_at(root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let token = lore_revision::repository::RepositoryWriteToken::acquire(root).await;
            lore_revision::repository::load_and_connect_exclusive(root, token)
                .await
                .expect("open the instance alone");
        })
        .await;
}

/// Registrations of instances whose data a shared store lacks, which a prune and a call that clones
/// over that store remove: each registration's key, with the value it holds until removed.
struct LostRegistrations {
    keys: Vec<(Hash, Hash)>,
}

impl LostRegistrations {
    /// A lost registration for each of `instances`.
    fn of(instances: impl Iterator<Item = InstanceId>) -> Self {
        let keys = instances
            .enumerate()
            .map(|(index, id)| {
                let (key, _) = instance_key(SALT_LORE, id);
                (key, Hash::hash_buffer(format!("lost {index}").as_bytes()))
            })
            .collect();
        Self { keys }
    }

    /// `count` lost registrations, of instances that don't exist.
    fn generate(count: usize) -> Self {
        Self::of((0..count).map(|_| InstanceId::generate()))
    }

    /// Stores each registration with its value through the instance at `root`, and flushes them.
    async fn store(&self, root: &Path) {
        let execution = lore::call::setup_execution(globals_at(root), None);
        LORE_CONTEXT
            .scope(execution, async {
                let instance = repository::load_and_connect(root, RepositoryAccess::ReadWrite)
                    .await
                    .expect("open the instance over the store");
                for &(key, value) in &self.keys {
                    instance
                        .mutable_store
                        .clone()
                        .store(instance.id, key, value, KeyType::Instance)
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

    /// What the key of each registration holds in the instance at `root`, zero where it holds
    /// nothing.
    async fn held(&self, root: &Path) -> Vec<Hash> {
        let execution = lore::call::setup_execution(globals_at(root), None);
        LORE_CONTEXT
            .scope(execution, async {
                let instance = repository::load_and_connect(root, RepositoryAccess::ReadOnly)
                    .await
                    .expect("open the instance over the store");
                let mut held = Vec::with_capacity(self.keys.len());
                for &(key, _) in &self.keys {
                    held.push(
                        instance
                            .mutable_store
                            .clone()
                            .load(instance.id, key, KeyType::Instance)
                            .await
                            .unwrap_or_default(),
                    );
                }
                held
            })
            .await
    }

    /// How many of the registrations are removed in the instance at `root`. Each is removed or
    /// holds its value.
    async fn removed(&self, root: &Path) -> usize {
        let held = self.held(root).await;
        for (held, &(_, value)) in held.iter().zip(&self.keys) {
            assert!(
                *held == value || held.is_zero(),
                "a registration is removed or holds its value"
            );
        }
        held.iter().filter(|held| held.is_zero()).count()
    }

    /// How many of the registrations still hold their value in the instance at `root`.
    async fn left(&self, root: &Path) -> usize {
        self.held(root)
            .await
            .iter()
            .zip(&self.keys)
            .filter(|&(held, &(_, value))| *held == value)
            .count()
    }
}

fn revision_info_event(event: &LoreEvent) -> bool {
    matches!(event, LoreEvent::RevisionInfo(_))
}

fn metadata_event(event: &LoreEvent) -> bool {
    matches!(event, LoreEvent::Metadata(_))
}

fn delta_event(event: &LoreEvent) -> bool {
    matches!(event, LoreEvent::RevisionInfoDelta(_))
}

/// The arguments of the revision info call the tests make: the revision before `latest`, a
/// revision signature, with its changes, which resolves the revision by walking back from `latest`.
fn revision_info_args(latest: Hash) -> lore::revision::LoreRevisionInfoArgs {
    lore::revision::LoreRevisionInfoArgs {
        revision: format!("{latest}~1").into(),
        delta: 1,
        metadata: 1,
        repository: Default::default(),
    }
}

/// The events of the revision info call of [`revision_info_args`] on the instance of
/// [`instance_with_changes`]: the revision, its three metadata entries, and its eight changes, the
/// four files and their directories.
const REVISION_INFO_EVENTS: &[EventKind] = &[
    revision_info_event,
    metadata_event,
    metadata_event,
    metadata_event,
    delta_event,
    delta_event,
    delta_event,
    delta_event,
    delta_event,
    delta_event,
    delta_event,
    delta_event,
];

/// The changes [`REVISION_INFO_EVENTS`] holds.
const REVISION_INFO_CHANGES: usize = 8;

/// Where the revision info call of [`REVISION_INFO_EVENTS`] checks: once in the walk back from
/// `latest`, and once before each change.
const REVISION_INFO_CHECKS: &[(&str, usize)] = &[
    ("lore-revision/src/revision.rs", 1),
    ("lore-revision/src/revision/info.rs", REVISION_INFO_CHANGES),
];

/// The signature of the latest revision of the instance at `root`.
async fn latest_revision(root: &std::path::Path) -> Hash {
    resolved_revision(root, "latest").await
}

/// The arguments of a revision info call of `revision` on the instance's repository, without its
/// changes.
fn revision_info_of(revision: &str) -> lore::revision::LoreRevisionInfoArgs {
    lore::revision::LoreRevisionInfoArgs {
        revision: LoreString::from_str(revision),
        delta: 0,
        metadata: 0,
        repository: Default::default(),
    }
}

/// The signature of the revision `specifier` names on the instance at `root`, offline.
async fn resolved_revision(root: &std::path::Path, specifier: &str) -> Hash {
    let (events, callback) = recording_callback();
    let status =
        lore::revision::info(globals_at(root), revision_info_of(specifier), callback).await;
    assert_eq!(status, 0, "the revision's information");
    events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            LoreEvent::RevisionInfo(data) => Some(data.revision),
            _ => None,
        })
        .expect("the call reports the revision")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_revision_info_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-revision-info-");
    instance_with_changes(root.path()).await;
    let latest = latest_revision(root.path()).await;
    let swept = Swept {
        call: |token, callback| {
            lore::revision::info(
                globals_with_token(root.path(), token),
                revision_info_args(latest),
                callback,
            )
        },
        events: REVISION_INFO_EVENTS,
        checks: REVISION_INFO_CHECKS,
    };
    sweep(root.path(), swept).await;
}

/// An instance of [`instance_with_changes`], made on the library's runtime for a test that calls
/// the C API, with its latest revision.
fn instance_for_the_c_api(prefix: &str) -> (TempDir, Hash) {
    let root = TempDir::new(prefix);
    let latest = lore::runtime().block_on(async {
        instance_with_changes(root.path()).await;
        latest_revision(root.path()).await
    });
    (root, latest)
}

/// The call parks at its first check, where the test cancels its token from its own thread. The
/// call's thread reports its status on the channel the check reports on, so a call that never
/// reaches a check fails the test rather than leaving it waiting.
#[test]
fn revision_info_cancelled_from_another_thread_while_it_runs_completes_as_cancelled() {
    let (root, latest) = instance_for_the_c_api("lore-check-sweep-revision-info-c-");
    let token = lore::interface::lore_cancel_token_create();
    let within = lore::cancel::find(token).expect("the token exists");
    let (reports, reported) = std::sync::mpsc::channel::<Option<i32>>();
    let (resume, resumed) = std::sync::mpsc::channel::<()>();
    let resumed = Mutex::new(resumed);
    let at_check = reports.clone();
    let parked = start_sweep_with(&within, 1, move |_| {
        at_check.send(None).expect("the test waits");
        resumed.lock().unwrap().recv().expect("the test resumes");
    });
    let globals = globals_with_token(root.path(), token);
    let call = std::thread::spawn(move || {
        let status = lore::interface::lore_revision_info(
            &globals,
            &revision_info_args(latest),
            LoreEventCallbackConfig {
                user_context: 0,
                func: None,
            },
        );
        reports.send(Some(status)).expect("the test waits");
    });
    let first = reported.recv().expect("the call reports");
    end_sweep(&parked);
    assert_eq!(first, None, "the call reaches a check");
    lore::interface::lore_cancel(token);
    resume.send(()).expect("the call waits");
    let status = reported.recv().expect("the call returns");
    call.join().expect("the call's thread ends");
    lore::interface::lore_cancel_token_destroy(token);
    assert_eq!(status, Some(Cancelled.ffi_code()));
}

/// The token [`cancel_at_the_last_change`] cancels.
static CANCELLED_AFTER_REPORTING: AtomicU32 = AtomicU32::new(0);
/// The changes the call is still to report, of which [`cancel_at_the_last_change`] cancels at
/// the last.
static CHANGES_TO_REPORT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn cancel_at_the_last_change(event: &LoreEvent, _user_context: u64) {
    if delta_event(event) && CHANGES_TO_REPORT.fetch_sub(1, Ordering::AcqRel) == 1 {
        lore::interface::lore_cancel(CANCELLED_AFTER_REPORTING.load(Ordering::Acquire));
    }
}

/// The call sends its last change after its last check, so a cancel from the callback that
/// receives it arrives once the work is done.
#[test]
fn a_cancel_after_revision_info_reported_its_changes_leaves_its_own_status() {
    let (root, latest) = instance_for_the_c_api("lore-check-sweep-revision-info-done-");
    let token = lore::interface::lore_cancel_token_create();
    CANCELLED_AFTER_REPORTING.store(token, Ordering::Release);
    CHANGES_TO_REPORT.store(REVISION_INFO_CHANGES, Ordering::Release);
    let status = lore::interface::lore_revision_info(
        &globals_with_token(root.path(), token),
        &revision_info_args(latest),
        LoreEventCallbackConfig {
            user_context: 0,
            func: Some(cancel_at_the_last_change),
        },
    );
    assert_eq!(CHANGES_TO_REPORT.load(Ordering::Acquire), 0, "every change");
    assert!(
        lore::cancel::find(token).is_some_and(|cancellation| cancellation.is_cancelled()),
        "the token is cancelled"
    );
    lore::interface::lore_cancel_token_destroy(token);
    assert_eq!(status, 0);
}

/// What `call` answers, which it does within ten seconds.
async fn within_ten_seconds<T>(call: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .expect("the call completes")
        .expect("joins")
}

/// Waits for `condition` for up to ten seconds, answering whether it came to hold.
async fn until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !condition() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    true
}

/// Waits for up to ten seconds until `sweep` counts a check or wait of its call in `file`,
/// answering whether it did. A wait counts once it is pending, so a call held in a wait there has
/// reached it.
async fn reaches(sweep: &lore_base::cancellation::test_util::Sweep, file: &str) -> bool {
    until(|| {
        sweep
            .sites()
            .iter()
            .any(|site| site.file().replace('\\', "/") == file)
    })
    .await
}

/// A gate a test remote passes each connect of its repository service through, which holds the
/// connect while a test holds the gate.
#[derive(Default)]
struct HeldService(Arc<tokio::sync::RwLock<()>>);

impl HeldService {
    /// Holds each connect until the answered guard is dropped.
    fn hold(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.0
            .clone()
            .try_write_owned()
            .expect("no test holds the service")
    }

    /// Waits until no test holds the gate.
    async fn pass(&self) {
        drop(self.0.read().await);
    }
}

/// A call of `token` held where the sweep of its token found it, at the check or wait the sweep
/// stops it at, until the test cancels it.
struct Queued {
    sweep: Arc<lore_base::cancellation::test_util::Sweep>,
    call: Arc<Mutex<Option<lore_revision::runtime::Cancellation>>>,
    reached: Arc<tokio::sync::Notify>,
}

impl Queued {
    /// Starts the sweep over the calls of `token`, before the call starts.
    fn sweep(token: u32) -> Self {
        Self::sweep_from(token, 1)
    }

    /// [`Self::sweep`], finding the call at the `stop_at`th check or wait it counts, from one, in
    /// place of the first.
    fn sweep_from(token: u32, stop_at: usize) -> Self {
        let within = lore::cancel::find(token).expect("the token exists");
        let call = Arc::new(Mutex::new(None));
        let reached = Arc::new(tokio::sync::Notify::new());
        let (at, notify) = (call.clone(), reached.clone());
        let sweep = start_sweep_with(&within, stop_at, move |cancellation| {
            *at.lock().unwrap() = Some(cancellation.clone());
            notify.notify_one();
        });
        Self {
            sweep,
            call,
            reached,
        }
    }

    /// Waits until the call waits, for up to ten seconds.
    async fn waiting(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.reached.notified())
            .await
            .expect("the call waits");
    }

    /// Cancels the call, which waits, and ends the sweep, answering the file it waits in.
    fn cancel(self) -> String {
        self.cancel_at().0
    }

    /// [`Self::cancel`], answering the file and the line of the wait.
    fn cancel_at(self) -> (String, u32) {
        self.call
            .lock()
            .unwrap()
            .take()
            .expect("the sweep found the call")
            .cancel();
        end_sweep(&self.sweep);
        let site = self.sweep.stopped_at().expect("the call waits");
        (site.file().replace('\\', "/"), site.line())
    }
}

/// Asserts what holds for a revision info call of `token`, cancelled while it waits, recorded in
/// `cancelled`, once whatever it waited for is released: `COMPLETE` once, with the cancelled
/// status, and `END` once, and `without_token`, the same call made with no token that waited
/// beside it, then succeeds, as do the call with `token` and a stage and commit.
async fn assert_carries_on_after_a_cancelled_wait(
    root: &std::path::Path,
    latest: Hash,
    token: u32,
    cancelled: &Recorded,
    without_token: (tokio::task::JoinHandle<i32>, Recorded),
) {
    assert_completed_once(cancelled, Cancelled.ffi_code());
    let (waited, events) = without_token;
    assert_eq!(waited.await.expect("joins"), 0, "the call with no token");
    assert!(reports_to_the_end(
        &events.lock().unwrap(),
        REVISION_INFO_EVENTS
    ));
    let (events, callback) = recording_callback();
    let again = lore::revision::info(
        globals_with_token(root, token),
        revision_info_args(latest),
        callback,
    )
    .await;
    assert_eq!(again, 0, "the same call");
    assert!(reports_to_the_end(
        &events.lock().unwrap(),
        REVISION_INFO_EVENTS
    ));
    std::fs::write(root.join("dir0/file0.txt"), "after a cancelled wait").expect("change a file");
    stage_and_commit(root, "after a cancelled wait").await;
}

/// Starts a revision info call on the instance at `root`, carrying `token`, and answers it with
/// the events it delivers.
fn start_revision_info(
    root: &std::path::Path,
    latest: Hash,
    token: u32,
) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let (events, callback) = recording_callback();
    let globals = globals_with_token(root, token);
    let call = lore_base::lore_spawn!(lore::revision::info(
        globals,
        revision_info_args(latest),
        callback
    ));
    (call, events)
}

/// A revision info call queued behind a command that holds the instance alone stops at a cancel,
/// and leaves that command and a call with no token queued beside it to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revision_info_queued_behind_a_command_holding_the_instance_alone_stops_at_a_cancel() {
    let root = TempDir::new("lore-cancel-queued-exclusive-");
    instance_with_changes(root.path()).await;
    let latest = latest_revision(root.path()).await;
    let dot_path = root.path().join(".lore");
    let (started, holding) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let holder = {
        let (globals, release) = (globals_at(root.path()), release.clone());
        lore_base::lore_spawn!(lore::call::repository_call_exclusive_planned(
            globals,
            None,
            (),
            "holder",
            |_repository, ()| async {
                Ok::<_, lore_revision::repository::RepositoryError>(Some(()))
            },
            async move |_repository, _token, _plan: &()| {
                let _ = started.send(());
                release.notified().await;
                Ok::<(), lore_revision::repository::RepositoryError>(())
            },
            |()| async {},
        ))
    };
    holding.await.expect("the command holds the instance alone");

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (cancelled, cancelled_events) = start_revision_info(root.path(), latest, token);
    queued.waiting().await;
    let without_token = start_revision_info(root.path(), latest, 0);
    assert!(until(|| lore_revision::repository::shared_callers_waiting(&dot_path) == 2).await);
    assert!(queued.cancel().ends_with("lore-revision/src/repository.rs"));
    assert_eq!(within_ten_seconds(cancelled).await, Cancelled.ffi_code());

    assert_eq!(
        lore_revision::repository::shared_callers_waiting(&dot_path),
        1
    );
    assert!(!without_token.0.is_finished() && !holder.is_finished());
    release.notify_one();
    assert_eq!(holder.await.expect("joins"), 0, "the holder");
    assert_carries_on_after_a_cancelled_wait(
        root.path(),
        latest,
        token,
        &cancelled_events,
        without_token,
    )
    .await;
    lore::cancel::destroy(token);
}

/// A revision info call queued behind a store lock another process holds stops at a cancel, and
/// leaves that process's hold and a call with no token queued behind it to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revision_info_queued_behind_a_store_another_process_holds_stops_at_a_cancel() {
    let root = TempDir::new("lore-cancel-queued-store-");
    instance_with_changes(root.path()).await;
    let latest = latest_revision(root.path()).await;
    let store_directory = root.path().join(".lore").join("immutable");
    let store = lore_storage::local::store_lock::StoreLock::new(&store_directory, false)
        .expect("the store's lock");
    let elsewhere = crate::call::hold_immutable_store_elsewhere(root.path()).await;

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (cancelled, cancelled_events) = start_revision_info(root.path(), latest, token);
    queued.waiting().await;
    let without_token = start_revision_info(root.path(), latest, 0);
    assert!(
        queued
            .cancel()
            .ends_with("lore-storage/src/local/store_lock.rs")
    );
    assert_eq!(within_ten_seconds(cancelled).await, Cancelled.ffi_code());

    assert!(until(|| store.gate_is_taken()).await);
    assert!(!without_token.0.is_finished());
    assert!(
        lore_base::fs::lock::FSLock::try_acquire_exact_path(&store_directory.join("lock"))
            .await
            .expect("looks at the flock")
            .is_none(),
        "the other process keeps the store"
    );
    drop(elsewhere);
    assert_carries_on_after_a_cancelled_wait(
        root.path(),
        latest,
        token,
        &cancelled_events,
        without_token,
    )
    .await;
    lore::cancel::destroy(token);
}

/// The globals of a call on the instance at `root` carrying `token`, online, acting as an
/// identity of its own, so that it opens the instance without connecting first.
fn online_globals_with_token(root: &std::path::Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 0,
        identity: LoreString::from_str("test-identity"),
        ..globals_with_token(root, token)
    }
}

/// Starts a revision info call of the latest revision on the instance at `root`, online,
/// carrying `token`, and answers it with the events it delivers.
fn start_online_revision_info(
    root: &std::path::Path,
    token: u32,
) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(lore::revision::info(
        online_globals_with_token(root, token),
        revision_info_of("latest"),
        callback
    ));
    (call, events)
}

/// Whether `events` report a revision.
fn reports_a_revision(events: &Recorded) -> bool {
    events.lock().unwrap().iter().any(revision_info_event)
}

/// A revision info call waiting for the connection to the remote to be established stops at a
/// cancel, and leaves the connect and a call with no token waiting beside it to go on: once the
/// remote answers, failing each service connect so that a call finds no remote latest and reads
/// the local one, that call, the same call made again and a stage and commit succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revision_info_waiting_for_the_connection_to_the_remote_stops_at_a_cancel() {
    let root = TempDir::new("lore-cancel-queued-connect-");
    instance_with_changes(root.path()).await;
    let protocol = Arc::new(HeldProtocol::holding_environment());
    name_the_remote(root.path(), protocol.clone());

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (cancelled, cancelled_events) = start_online_revision_info(root.path(), token);
    queued.waiting().await;
    let (without_token, without_token_events) = start_online_revision_info(root.path(), 0);
    assert!(queued.cancel().ends_with("lore-revision/src/repository.rs"));
    assert_eq!(within_ten_seconds(cancelled).await, Cancelled.ffi_code());
    assert_completed_once(&cancelled_events, Cancelled.ffi_code());
    assert!(!without_token.is_finished());

    protocol.release();
    assert_eq!(
        within_ten_seconds(without_token).await,
        0,
        "the call with no token"
    );
    assert_completed_once(&without_token_events, 0);
    assert!(reports_a_revision(&without_token_events));
    let (again, again_events) = start_online_revision_info(root.path(), token);
    assert_eq!(within_ten_seconds(again).await, 0, "the same call");
    assert!(reports_a_revision(&again_events));
    std::fs::write(
        root.path().join("dir0/file0.txt"),
        "after a cancelled connect",
    )
    .expect("change a file");
    stage_and_commit(root.path(), "after a cancelled connect").await;
    lore::cancel::destroy(token);
}

/// Names `remote` as the remote of the instance at `root`, under a scheme of its own.
fn name_the_remote(root: &std::path::Path, remote: Arc<HeldProtocol>) {
    let scheme = register_scheme(remote);
    name_the_remote_at(root, &format!("{scheme}://remote.invalid"));
}

/// Names the remote at `url` as the remote of the instance at `root`, in place of any it names.
fn name_the_remote_at(root: &std::path::Path, url: &str) {
    let config = root.join(".lore").join("config.toml");
    let held = std::fs::read_to_string(&config).expect("read the config");
    let rest: String = held
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(key, _)| key.trim() != "remote_url")
        })
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&config, format!("remote_url = \"{url}\"\n{rest}")).expect("name the remote");
}

/// Adds a link at `link_path` below the instance at `root` to the root of the repository its remote
/// serves as `linked`, pinned at the first revision of that repository's default branch, through
/// the remote, with branching disabled where `disable_branching`, and commits it.
async fn add_and_commit_link(root: &std::path::Path, link_path: &str, disable_branching: bool) {
    let added = lore::link::add(
        online_at(root),
        lore::link::LoreLinkAddArgs {
            link: "linked".into(),
            link_path: root.join(link_path).display().to_string().as_str().into(),
            source_path: "/".into(),
            pin: format!("{}@1", lore_revision::branch::DEFAULT_DEFAULT_NAME).into(),
            disable_branching: disable_branching.into(),
        },
        None,
    )
    .await;
    assert_eq!(added, 0, "add the link");
    stage_and_commit(root, "the link").await;
}

/// Moves the link at `link_path` below the instance at `root` to the second revision of the linked
/// repository's default branch, through the remote, which stages the change and puts that
/// revision's content at the mount.
async fn move_link_pin(root: &std::path::Path, link_path: &str) {
    let updated = lore::link::update(
        online_at(root),
        lore::link::LoreLinkUpdateArgs {
            link_path: root.join(link_path).display().to_string().as_str().into(),
            pin: format!("{}@2", lore_revision::branch::DEFAULT_DEFAULT_NAME).into(),
        },
        None,
    )
    .await;
    assert_eq!(updated, 0, "move the link's pin");
}

/// Names a remote of the instance at `root` that answers every branch query with `latest` as the
/// branch's latest and lists no revisions.
fn name_a_remote_with_latest(root: &std::path::Path, latest: Hash) {
    use crate::revision_graph::support::ListAnswer;
    use crate::revision_graph::support::NamingRevision;
    use crate::revision_graph::support::QueryAnswer;
    let answer = lore_transport::BranchQueryResponse {
        latest,
        ..Default::default()
    };
    let protocol = HeldProtocol::holding_environment().serving_revision(move || {
        NamingRevision::listing(QueryAnswer::Answer(answer.clone()), ListAnswer::NotFound)
    });
    protocol.release();
    name_the_remote(root, Arc::new(protocol));
}

fn revision_resolve_event(event: &LoreEvent) -> bool {
    matches!(event, LoreEvent::RevisionResolve(_))
}

/// The events of a revision info call online, without the revision's changes, on the instance of
/// [`instance_with_changes`]: how the revision is resolved, the revision and its three metadata
/// entries.
const RESOLVED_REVISION_INFO_EVENTS: &[EventKind] = &[
    revision_resolve_event,
    revision_info_event,
    metadata_event,
    metadata_event,
    metadata_event,
];

/// The revision info call online, carrying `token`, of `revision`, without its changes.
fn online_revision_info(
    root: &std::path::Path,
    token: u32,
    revision: &str,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    lore::revision::info(
        online_globals_with_token(root, token),
        revision_info_of(revision),
        callback,
    )
}

/// The remote latest is the revision before the instance's latest when the sweep starts, so the
/// call compares it with the local latest, which the follow-up commits move on, in a walk of the
/// local store alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_revision_info_of_the_latest_in_the_walk_to_the_remote_latest() {
    let root = TempDir::new("lore-check-sweep-revision-info-remote-latest-");
    instance_with_changes(root.path()).await;
    let remote_latest = resolved_revision(root.path(), "latest~1").await;
    name_a_remote_with_latest(root.path(), remote_latest);
    let swept = Swept {
        call: |token, callback| online_revision_info(root.path(), token, "latest", callback),
        events: RESOLVED_REVISION_INFO_EVENTS,
        checks: &[("lore-revision/src/history.rs", 1)],
    };
    sweep(root.path(), swept).await;
}

/// The remote lists no revisions, so the call searches from the remote latest, the second
/// revision, and reads it and the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_revision_info_of_a_number_in_the_search_from_the_remote_latest() {
    let root = TempDir::new("lore-check-sweep-revision-info-remote-number-");
    instance_with_changes(root.path()).await;
    let remote_latest = resolved_revision(root.path(), "latest~1").await;
    name_a_remote_with_latest(root.path(), remote_latest);
    let swept = Swept {
        call: |token, callback| online_revision_info(root.path(), token, "1", callback),
        events: RESOLVED_REVISION_INFO_EVENTS,
        checks: &[("lore-revision/src/find.rs", 2)],
    };
    sweep(root.path(), swept).await;
}

/// Writes to the store of the instance at `root` a repository of its own whose second revision
/// moves its link `lib` from a revision of a linked repository holding `a.txt` to one holding
/// `a.txt` and `b.txt`, and returns that repository and its second revision.
async fn revision_moving_a_link(root: &std::path::Path) -> (lore_base::types::Partition, Hash) {
    use lore_revision::node::NodeFlags;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::state::LinkPin;
    use lore_revision::state::Mark;
    use lore_revision::test_util::in_memory;
    let handle = open_handle(root).await;
    let linking = lore_base::types::Partition::from(uuid::Uuid::now_v7());
    let repository = in_memory::repository_in(
        lore::storage::handle::immutable_for_test(handle).expect("the store's immutable store"),
        lore::storage::handle::mutable_for_test(handle).expect("the store's mutable store"),
        linking,
    );
    let moved = crate::storage::under_globals(LoreGlobalArgs::default(), async {
        let linked = lore_base::types::Partition::from(uuid::Uuid::now_v7());
        let from = in_memory::linked_revision_holding(&repository, linked, &["a.txt"]).await;
        let to = in_memory::linked_revision_holding(&repository, linked, &["a.txt", "b.txt"]).await;
        let state = lore_revision::state::State::new();
        let link = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::link_node("lib", linked, from),
            "lib",
        )
        .await;
        state
            .link_add(
                repository.clone(),
                linked,
                lore_base::types::BranchId::default(),
                from,
                link,
                lore_revision::link::LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
        let branch = in_memory::branch_id();
        let linking_first = in_memory::commit(&repository, &state, Hash::default(), branch).await;
        let state = in_memory::revision_state(&repository, linking_first).await;
        state
            .node_set_link_target(&repository, link, LinkPin::Revision(to))
            .await
            .expect("moving the link");
        state
            .node_mark(
                &repository,
                link,
                Mark::staged_and_dirty(NodeFlags::StagedModify, NodeFlags::DirtyModify),
            )
            .await
            .expect("staging the move");
        state
            .link_update(
                repository.clone(),
                linked,
                lore_base::types::BranchId::default(),
                to,
                link,
            )
            .await
            .expect("moving the link's row");
        in_memory::commit(&repository, &state, linking_first, branch).await
    })
    .await;
    crate::revision_graph::support::close_handle(handle).await;
    (linking, moved)
}

/// The events of the revision info call of the revision of [`revision_moving_a_link`] with its
/// changes: the revision, its two metadata entries, the link, and the two files inside it.
const MOVED_LINK_REVISION_INFO_EVENTS: &[EventKind] = &[
    revision_info_event,
    metadata_event,
    metadata_event,
    delta_event,
    delta_event,
    delta_event,
];

/// The call checks before the link's change and before each of the two changes inside the link,
/// and the walk of the moved link checks before it takes each directory it compares and once it
/// finds none left, four times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_revision_info_in_the_walk_of_a_moved_link() {
    let root = TempDir::new("lore-check-sweep-revision-info-moved-link-");
    instance_with_changes(root.path()).await;
    let (linking, moved) = revision_moving_a_link(root.path()).await;
    let swept = Swept {
        call: |token, callback| {
            lore::revision::info(
                globals_with_token(root.path(), token),
                lore::revision::LoreRevisionInfoArgs {
                    revision: moved.to_string().into(),
                    delta: 1,
                    metadata: 0,
                    repository: linking,
                },
                callback,
            )
        },
        events: MOVED_LINK_REVISION_INFO_EVENTS,
        checks: &[
            ("lore-revision/src/revision/info.rs", 3),
            ("lore-revision/src/state/diff.rs", 4),
        ],
    };
    sweep(root.path(), swept).await;
}

/// The sweep stops revision info of the latest in the wait after a throttled answer to its query of
/// the branch's remote latest, and the process carries on after each stop. The reconnect after the
/// disconnected answer that follows, to a remote that answers, connects at once and is not a wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_revision_info_in_its_wait_after_a_throttled_answer() {
    let root = TempDir::new("lore-check-sweep-revision-info-resend-");
    instance_with_changes(root.path()).await;
    let server = ScriptedRevisionServer::new(Default::default());
    let revision = server.revision().await;
    let protocol = HeldProtocol::holding_environment().serving_revision(move || revision.clone());
    protocol.release();
    name_the_remote(root.path(), Arc::new(protocol));
    let swept = Swept {
        call: |token, callback| {
            server.script_gets([Reply::Throttled, Reply::Disconnected, Reply::Answered]);
            online_revision_info(root.path(), token, "latest", callback)
        },
        events: RESOLVED_REVISION_INFO_EVENTS,
        checks: &[("lore-transport/src/grpc/mod.rs", 1)],
    };
    sweep(root.path(), swept).await;
}
