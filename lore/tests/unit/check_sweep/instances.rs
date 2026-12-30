// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of the instance calls: update path, prune, delete, move and cloning an instance.
//!
//! Each call changes what it runs on, so each run of a sweep prepares an instance of its own. After
//! each stop, what the call left holds as its reference states, the instance's registrations as
//! the process lists them equal those a copy of the instance's store that no call of this process
//! opened lists, and the process carries on: an instance list, a status with scan and the call made
//! again with no token succeed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::Location;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore::repository::LoreRepositoryCreateArgs;
use lore::repository::LoreRepositoryInstanceCloneArgs;
use lore::repository::LoreRepositoryInstanceDeleteArgs;
use lore::repository::LoreRepositoryInstanceListArgs;
use lore::repository::LoreRepositoryInstanceMoveArgs;
use lore::repository::LoreRepositoryInstancePruneArgs;
use lore::repository::LoreRepositoryUpdatePathArgs;
use lore::repository::LoreVfsType;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::cancellation::test_util::start_sweep_at_hit;
use lore_base::error::Cancelled;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::instance::InstanceId;
use lore_revision::instance::LoreRepositoryInstanceDeletePhase;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository;
use lore_revision::repository::LoreSharedStoreMode;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::SALT_LORE;

use super::LostRegistrations;
use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::distinct_sites;
use super::flushed;
use super::globals_at;
use super::globals_with_token;
use super::instance_with_changes;
use super::stage_and_commit;
use super::stop_at_each;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;

/// What a run of a swept call delivered.
struct Ran {
    status: i32,
    events: Recorded,
}

/// Where a call waits for the lock of a store as it opens the instance, which is pending only while
/// another task holds the lock, such as the library's flush after an earlier call, so a run can
/// pass it without waiting.
const STORE_LOCK_WAITS: &str = "lore-storage/src/local/store_lock.rs";

/// Whether `site` is one of [`STORE_LOCK_WAITS`].
fn waits_for_a_store_lock(site: &Location<'_>) -> bool {
    site.file().replace('\\', "/") == STORE_LOCK_WAITS
}

/// Sweeps a call that changes what it runs on: `run(n, token)` prepares the instance of run `n`,
/// makes the call carrying `token`, and answers what it delivered, and `after(n, stopped, ran)`
/// asserts what the run left, `stopped` naming the site the sweep stopped it at, and carries on.
/// Run 0 counts the call's checks and waits with no stop, which `checks` lists by file; each site
/// then stops a run of its own. `tail` lists by file how many of the sites lie where the call
/// takes no cancel, so that a run stopped there reports success; every other stop reports
/// `Cancelled`. A wait for a store's lock ([`STORE_LOCK_WAITS`]) is stopped at where a run reaches
/// it, and is left out of `checks` and of the sites every run must have stopped at.
async fn sweep_runs(
    checks: &[(&str, usize)],
    tail: &[(&str, usize)],
    run: impl AsyncFn(usize, u32) -> Ran,
    after: impl AsyncFn(usize, Option<&'static Location<'static>>, &Ran),
) {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let ran = run(0, token).await;
    end_sweep(&counting);
    assert_completed_once(&ran.events, ran.status);
    assert_eq!(ran.status, 0, "the counted run succeeds");
    after(0, None, &ran).await;
    let counted = counting.sites();
    let required: Vec<_> = counted
        .iter()
        .copied()
        .filter(|site| !waits_for_a_store_lock(site))
        .collect();
    assert_eq!(
        by_file(&required),
        checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the call checks where it is documented to: {:#?}",
        distinct_sites(&counted).keys()
    );
    let sites = distinct_sites(&counted);

    let mut succeeded = Vec::new();
    let mut runs = 0;
    let stopped = stop_at_each(&sites, async |location| {
        runs += 1;
        let sweep = start_sweep_at(&within, location);
        let ran = run(runs, token).await;
        end_sweep(&sweep);
        assert_completed_once(&ran.events, ran.status);
        let stop = sweep.stopped_at();
        if let Some(at) = stop {
            if ran.status == 0 {
                succeeded.push(at);
            } else {
                assert_eq!(ran.status, Cancelled.ffi_code(), "stopped at {at}");
            }
        } else {
            assert_eq!(ran.status, 0, "a run not stopped reports its own status");
        }
        after(runs, stop, &ran).await;
        stop.map(ToString::to_string)
    })
    .await;
    lore::cancel::destroy(token);
    let never: Vec<_> = sites
        .iter()
        .filter(|(site, location)| !stopped.contains(*site) && !waits_for_a_store_lock(location))
        .map(|(site, _)| site)
        .collect();
    assert!(never.is_empty(), "never stopped at {never:#?}");
    assert_eq!(
        by_file(&succeeded),
        tail.iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the sites where the call takes no cancel"
    );
}

/// Writes a few files under `root`, each holding `round`.
pub(super) fn write_files(root: &Path, round: &str) {
    for index in 0..3 {
        let directory = root.join(format!("dir{index}"));
        std::fs::create_dir_all(&directory).expect("make a directory");
        std::fs::write(directory.join(format!("file{index}.txt")), round).expect("write a file");
    }
}

/// An instance at `root` over the shared store at `store`, created offline, with two revisions.
pub(super) async fn shared_store_instance(root: &Path, store: &Path) {
    let created = lore::repository::create(
        globals_at(root),
        LoreRepositoryCreateArgs {
            repository_url: LoreString::default(),
            description: LoreString::default(),
            id: LoreString::default(),
            vfs: LoreVfsType::None,
            use_shared_store: LoreSharedStoreMode::Enabled,
            shared_store_path: store.display().to_string().into(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "create the instance over the shared store");
    write_files(root, "first");
    stage_and_commit(root, "first").await;
    write_files(root, "second");
    stage_and_commit(root, "second").await;
}

/// The registrations the instance at `root` lists: each instance ID with its path.
async fn listed(root: &Path) -> BTreeMap<InstanceId, String> {
    let (events, callback) = recording_callback();
    let status = lore::repository::instance_list(
        globals_at(root),
        LoreRepositoryInstanceListArgs {},
        callback,
    )
    .await;
    assert_eq!(status, 0, "the instance list of {}", root.display());
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RepositoryInstance(data) => Some((data.instance_id, data.path.to_string())),
            _ => None,
        })
        .collect()
}

/// Copies the directory `from` to `to`.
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

/// Asserts that the registrations the instance at `root`, whose store is its own, lists in this
/// process equal those a copy of it at `fresh`, which no call of this process opened, lists.
async fn assert_fresh_copy_lists_the_same(root: &Path, fresh: &Path) {
    flushed(root).await;
    let here = listed(root).await;
    copy_tree(root, fresh);
    assert_eq!(
        listed(fresh).await,
        here,
        "a copy no call of this process opened lists the same registrations"
    );
}

/// A status with scan of the instance at `root`, which succeeds.
async fn scanned(root: &Path) {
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
        None,
    )
    .await;
    assert_eq!(status, 0, "the status with scan of {}", root.display());
}

/// The instance ID the instance at `root` names.
fn instance_id_at(root: &Path) -> InstanceId {
    InstanceId::read_from_file(root.join(".lore").join("instance")).expect("read the instance file")
}

fn update_path_args() -> LoreRepositoryUpdatePathArgs {
    LoreRepositoryUpdatePathArgs {}
}

/// An update of the path stops before it writes the registration: a stopped run leaves the
/// registration naming the path the instance was made at, one run to its end names the path it is
/// at, and the process carries on.
#[tokio::test(flavor = "multi_thread")]
async fn update_path_stops_before_it_registers() {
    let dir = TempDir::new("lore-sweep-update-path-");
    let made = |n: usize| dir.path().join(format!("made-{n}"));
    let at = |n: usize| dir.path().join(format!("run-{n}"));
    sweep_runs(
        &[("lore-revision/src/instance.rs", 1)],
        &[],
        async |n, token| {
            instance_with_changes(&made(n)).await;
            flushed(&made(n)).await;
            std::fs::rename(made(n), at(n)).expect("move the instance by hand");
            let (events, callback) = recording_callback();
            let status = lore::repository::repository_update_path(
                globals_with_token(&at(n), token),
                update_path_args(),
                callback,
            )
            .await;
            Ran { status, events }
        },
        async |n, _stopped, ran| {
            let id = instance_id_at(&at(n));
            let registered = listed(&at(n))
                .await
                .remove(&id)
                .expect("the instance is listed");
            let expected = if ran.status == 0 { at(n) } else { made(n) };
            assert_eq!(
                Path::new(&registered),
                expected,
                "the registration names the path the call leaves"
            );
            assert_fresh_copy_lists_the_same(&at(n), &dir.path().join(format!("fresh-{n}"))).await;
            scanned(&at(n)).await;
            let again = lore::repository::repository_update_path(
                globals_at(&at(n)),
                update_path_args(),
                None,
            )
            .await;
            assert_eq!(again, 0, "the update made again");
            assert_eq!(
                listed(&at(n)).await.get(&id).map(PathBuf::from),
                Some(at(n)),
                "the update made again registers the path"
            );
        },
    )
    .await;
}

/// Registrations a prune removes, stored through the instance at `root`: stale ones, at paths that
/// don't exist, and lost ones, whose data the store lacks.
struct Leftovers {
    stale: Vec<InstanceId>,
    lost: LostRegistrations,
}

impl Leftovers {
    /// Stores three stale and three lost registrations through the instance at `root`, and flushes
    /// them.
    async fn store(root: &Path) -> Self {
        let leftovers = Self {
            stale: (0..3).map(|_| InstanceId::generate()).collect(),
            lost: LostRegistrations::generate(3),
        };
        let gone = root.join("gone");
        let execution = lore::call::setup_execution(globals_at(root), None);
        LORE_CONTEXT
            .scope(execution, async {
                let instance = repository::load_and_connect(root, RepositoryAccess::ReadWrite)
                    .await
                    .expect("open the instance");
                for (index, &id) in leftovers.stale.iter().enumerate() {
                    lore_revision::instance::store_instance_registration(
                        &instance,
                        id,
                        &gone.join(index.to_string()).display().to_string(),
                    )
                    .await
                    .expect("store a stale registration");
                }
                instance
                    .flush(lore_storage::FlushOptions::default())
                    .await
                    .expect("flush the registrations");
            })
            .await;
        leftovers.lost.store(root).await;
        leftovers
    }

    /// How many of the registrations are removed, the stale ones listed by ID. Each holds its
    /// value or is removed.
    async fn removed(&self, root: &Path) -> (BTreeSet<InstanceId>, usize) {
        let listed = listed(root).await;
        let stale = self
            .stale
            .iter()
            .filter(|id| !listed.contains_key(id))
            .copied()
            .collect();
        (stale, self.lost.removed(root).await)
    }
}

/// Makes every registration in the store of the instance at `root` lost: its own, first, and two
/// more stored through it.
async fn lost_alone(root: &Path) -> LostRegistrations {
    let lost = LostRegistrations::of(
        [instance_id_at(root)]
            .into_iter()
            .chain((0..2).map(|_| InstanceId::generate())),
    );
    lost.store(root).await;
    lost
}

/// A prune of the instance at `root`, carrying `token`.
async fn pruned(root: &Path, token: u32) -> Ran {
    let (events, callback) = recording_callback();
    let status = lore::repository::instance_prune(
        globals_with_token(root, token),
        LoreRepositoryInstancePruneArgs {},
        callback,
    )
    .await;
    Ran { status, events }
}

/// The registrations a prune reports removing.
fn removals_reported(events: &Recorded) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, LoreEvent::RepositoryInstance(_)))
        .count()
}

/// A prune stops before each removal of a lost registration, before it classifies each
/// registration and before each removal of a stale one: each registration is removed whole or kept, the removed
/// ones are reported, the process lists what a copy of the store no call opened lists, and a prune
/// made again removes the rest.
#[tokio::test(flavor = "multi_thread")]
async fn prune_stops_between_two_registrations() {
    let dir = TempDir::new("lore-sweep-prune-");
    let at = |n: usize| dir.path().join(format!("run-{n}"));
    let leftovers: Arc<Mutex<BTreeMap<usize, Arc<Leftovers>>>> = Arc::default();
    sweep_runs(
        &[("lore-revision/src/instance.rs", 10)],
        &[],
        async |n, token| {
            instance_with_changes(&at(n)).await;
            let stored = Arc::new(Leftovers::store(&at(n)).await);
            flushed(&at(n)).await;
            leftovers.lock().unwrap().insert(n, stored);
            pruned(&at(n), token).await
        },
        async |n, _stopped, ran| {
            let stored = leftovers.lock().unwrap()[&n].clone();
            let (stale, lost) = stored.removed(&at(n)).await;
            assert_eq!(
                removals_reported(&ran.events),
                stale.len() + lost,
                "the prune reports each registration it removed"
            );
            if ran.status == 0 {
                assert_eq!(
                    (stale.len(), lost),
                    (3, 3),
                    "a prune run to its end removes all"
                );
            }
            assert_fresh_copy_lists_the_same(&at(n), &dir.path().join(format!("fresh-{n}"))).await;
            scanned(&at(n)).await;
            let again = lore::repository::instance_prune(
                globals_at(&at(n)),
                LoreRepositoryInstancePruneArgs {},
                None,
            )
            .await;
            assert_eq!(again, 0, "the prune made again");
            assert_eq!(
                stored.removed(&at(n)).await.0.len(),
                3,
                "it removes the rest"
            );
        },
    )
    .await;
}

/// A cancel that arrives once a prune reports its removals ends in success.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_prune_reports_ends_in_success() {
    let dir = TempDir::new("lore-prune-tail-");
    let root = dir.path().join("instance");
    instance_with_changes(&root).await;
    let stored = Leftovers::store(&root).await;
    let token = lore::cancel::create();
    let (events, callback) = cancelling_callback(token, |event| {
        matches!(event, LoreEvent::RepositoryInstance(_))
    });
    let status = lore::repository::instance_prune(
        globals_with_token(&root, token),
        LoreRepositoryInstancePruneArgs {},
        callback,
    )
    .await;
    lore::cancel::destroy(token);
    assert_eq!(status, 0, "the prune reports success");
    assert_eq!(removals_reported(&events), 6);
    assert_eq!(stored.removed(&root).await.0.len(), 3);
}

/// A prune that finds no registration it can read, the instance's own being lost, stopped between
/// two removals of a lost registration: it answers cancelled, the removal it made is written and
/// reported, the others stay, the instance is registered again where its own was the one removed,
/// and a prune made again removes the rest and leaves the instance registered at its path.
#[tokio::test(flavor = "multi_thread")]
async fn a_prune_of_lost_registrations_alone_stopped_between_two_removals_answers_cancelled() {
    let dir = TempDir::new("lore-prune-lost-alone-");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let counted_root = dir.path().join("counted");
    instance_with_changes(&counted_root).await;
    let counted_lost = lost_alone(&counted_root).await;
    flushed(&counted_root).await;
    let counting = start_sweep(&within, 0);
    let counted = pruned(&counted_root, token).await;
    end_sweep(&counting);
    assert_eq!(counted.status, 0, "the counted run succeeds");
    assert_eq!(removals_reported(&counted.events), 3);
    assert_eq!(counted_lost.left(&counted_root).await, 0);
    let removals: Vec<_> = counting
        .sites()
        .into_iter()
        .filter(|site| !waits_for_a_store_lock(site))
        .collect();
    assert_eq!(
        by_file(&removals),
        BTreeMap::from([("lore-revision/src/instance.rs".to_string(), 3)]),
        "the prune checks before each removal alone"
    );

    let root = dir.path().join("stopped");
    instance_with_changes(&root).await;
    let lost = lost_alone(&root).await;
    flushed(&root).await;
    let stopping = start_sweep_at_hit(&within, removals[0], 2);
    let ran = pruned(&root, token).await;
    end_sweep(&stopping);
    lore::cancel::destroy(token);
    assert_completed_once(&ran.events, ran.status);
    assert_eq!(stopping.stopped_at(), Some(removals[0]));
    assert_eq!(ran.status, Cancelled.ffi_code(), "the stopped prune");
    assert_eq!(removals_reported(&ran.events), 1, "the removal it made");
    assert_eq!(lost.left(&root).await, 2);
    let own_removed = lost.held(&root).await[0] != lost.keys[0].1;
    assert_eq!(
        listed(&root).await.contains_key(&instance_id_at(&root)),
        own_removed,
        "the instance is registered again where its own registration was removed"
    );
    let fresh = dir.path().join("fresh");
    assert_fresh_copy_lists_the_same(&root, &fresh).await;
    assert_eq!(lost.left(&fresh).await, 2, "a copy no call opened");
    scanned(&root).await;
    let again = lore::repository::instance_prune(
        globals_at(&root),
        LoreRepositoryInstancePruneArgs {},
        None,
    )
    .await;
    assert_eq!(again, 0, "the prune made again");
    assert_eq!(lost.left(&root).await, 0, "it removes the rest");
    assert_eq!(
        listed(&root)
            .await
            .get(&instance_id_at(&root))
            .map(PathBuf::from),
        Some(root),
        "the instance is registered at its path"
    );
}

/// A callback that records each event and cancels `token` at the first that `at` matches.
fn cancelling_callback(
    token: u32,
    at: impl Fn(&LoreEvent) -> bool + Send + Sync + 'static,
) -> (Recorded, LoreEventCallback) {
    let events: Recorded = Arc::default();
    let recorder = Arc::clone(&events);
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if at(event) {
            lore::cancel::cancel(token);
        }
        recorder.lock().unwrap().push(event.clone());
    }));
    (events, callback)
}

/// A delete stops before it changes anything, while it waits to open the instance to deregister
/// it, and once it is open, before it removes the registration: a stopped run leaves the instance
/// whole and registered; from the removal of its registration it runs to its end, and leaves the
/// instance gone and deregistered, as another instance of its repository over the same store
/// lists.
#[tokio::test(flavor = "multi_thread")]
async fn delete_stops_before_it_changes_anything() {
    let dir = TempDir::new("lore-sweep-delete-");
    let store = dir.path().join("store");
    let at = |n: usize| dir.path().join(format!("run-{n}"));
    let keeper = |n: usize| dir.path().join(format!("keeper-{n}"));
    sweep_runs(
        &[("lore-revision/src/instance.rs", 2)],
        &[],
        async |n, token| {
            shared_store_instance(&at(n), &store).await;
            let cloned =
                lore::repository::instance_clone(globals_at(&at(n)), clone_args(&keeper(n)), None)
                    .await;
            assert_eq!(cloned, 0, "clone a second instance of the repository");
            flushed(&at(n)).await;
            let (events, callback) = recording_callback();
            let status = lore::repository::instance_delete(
                globals_with_token(&at(n), token),
                LoreRepositoryInstanceDeleteArgs {},
                callback,
            )
            .await;
            Ran { status, events }
        },
        async |n, _stopped, ran| {
            let registered = listed(&keeper(n)).await;
            if ran.status == 0 {
                assert!(
                    !at(n).exists(),
                    "a delete run to its end removes the instance"
                );
                assert!(
                    !registered.values().any(|path| Path::new(path) == at(n)),
                    "and its registration"
                );
                return;
            }
            let id = instance_id_at(&at(n));
            assert_eq!(
                registered.get(&id).map(PathBuf::from),
                Some(at(n)),
                "a stopped delete leaves the instance registered"
            );
            scanned(&at(n)).await;
            write_files(&at(n), &format!("after stop {n}"));
            stage_and_commit(&at(n), "after a stop").await;
            let again = lore::repository::instance_delete(
                globals_at(&at(n)),
                LoreRepositoryInstanceDeleteArgs {},
                None,
            )
            .await;
            assert_eq!(again, 0, "the delete made again");
            assert!(!at(n).exists());
            assert!(
                !listed(&keeper(n))
                    .await
                    .values()
                    .any(|path| Path::new(path) == at(n)),
                "the delete made again deregisters the instance"
            );
        },
    )
    .await;
}

/// A delete of an instance whose store is its own stops before it changes anything: a stopped run
/// leaves the instance whole and listing its registration; from the deletion of its files it runs
/// to its end, and leaves the instance gone.
#[tokio::test(flavor = "multi_thread")]
async fn delete_of_an_instance_with_its_own_store_stops_before_it_changes_anything() {
    let dir = TempDir::new("lore-sweep-delete-own-store-");
    let at = |n: usize| dir.path().join(format!("run-{n}"));
    sweep_runs(
        &[("lore-revision/src/instance.rs", 1)],
        &[],
        async |n, token| {
            instance_with_changes(&at(n)).await;
            flushed(&at(n)).await;
            let (events, callback) = recording_callback();
            let status = lore::repository::instance_delete(
                globals_with_token(&at(n), token),
                LoreRepositoryInstanceDeleteArgs {},
                callback,
            )
            .await;
            Ran { status, events }
        },
        async |n, _stopped, ran| {
            if ran.status == 0 {
                assert!(
                    !at(n).exists(),
                    "a delete run to its end removes the instance"
                );
                return;
            }
            let id = instance_id_at(&at(n));
            assert_eq!(
                listed(&at(n)).await.get(&id).map(PathBuf::from),
                Some(at(n)),
                "a stopped delete leaves the instance registered"
            );
            assert_fresh_copy_lists_the_same(&at(n), &dir.path().join(format!("fresh-{n}"))).await;
            scanned(&at(n)).await;
            let again = lore::repository::instance_delete(
                globals_at(&at(n)),
                LoreRepositoryInstanceDeleteArgs {},
                None,
            )
            .await;
            assert_eq!(again, 0, "the delete made again");
            assert!(!at(n).exists());
        },
    )
    .await;
}

/// A cancel that arrives once a delete deletes the instance's files ends in success, with the
/// instance gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_delete_removes_the_files_ends_in_success() {
    let dir = TempDir::new("lore-delete-tail-");
    let store = dir.path().join("store");
    let root = dir.path().join("instance");
    shared_store_instance(&root, &store).await;
    let token = lore::cancel::create();
    let (_events, callback) = cancelling_callback(token, |event| {
        matches!(
            event,
            LoreEvent::RepositoryInstanceDeleteProgress(data)
                if data.phase == LoreRepositoryInstanceDeletePhase::DeletingFiles
        )
    });
    let status = lore::repository::instance_delete(
        globals_with_token(&root, token),
        LoreRepositoryInstanceDeleteArgs {},
        callback,
    )
    .await;
    lore::cancel::destroy(token);
    assert_eq!(status, 0, "the delete reports success");
    assert!(!root.exists(), "the instance is gone");
}

/// A move stops only before its first change: a stopped run leaves the instance where it was and
/// registered there; one stopped where it takes no cancel, at the check of the registration it
/// records, ends in success at the target.
#[tokio::test(flavor = "multi_thread")]
async fn move_stops_before_its_first_change() {
    let dir = TempDir::new("lore-sweep-move-");
    let from = |n: usize| dir.path().join(format!("from-{n}"));
    let to = |n: usize| dir.path().join(format!("parent-{n}")).join("to");
    sweep_runs(
        &[("lore-revision/src/instance.rs", 2)],
        &[("lore-revision/src/instance.rs", 1)],
        async |n, token| {
            instance_with_changes(&from(n)).await;
            flushed(&from(n)).await;
            let (events, callback) = recording_callback();
            let status = lore::repository::instance_move(
                globals_with_token(&from(n), token),
                LoreRepositoryInstanceMoveArgs {
                    target_path: to(n).display().to_string().into(),
                },
                callback,
            )
            .await;
            Ran { status, events }
        },
        async |n, _stopped, ran| {
            let (at, away) = if ran.status == 0 {
                (to(n), from(n))
            } else {
                (from(n), to(n))
            };
            assert!(!away.exists(), "the instance is at one path");
            assert!(
                ran.status == 0 || !to(n).parent().expect("a parent").exists(),
                "a stopped move creates no directory"
            );
            let id = instance_id_at(&at);
            assert_eq!(
                listed(&at).await.get(&id).map(PathBuf::from),
                Some(at.clone()),
                "the registration names the path the instance is at"
            );
            assert_fresh_copy_lists_the_same(&at, &dir.path().join(format!("fresh-{n}"))).await;
            scanned(&at).await;
            if ran.status != 0 {
                let again = lore::repository::instance_move(
                    globals_at(&from(n)),
                    LoreRepositoryInstanceMoveArgs {
                        target_path: to(n).display().to_string().into(),
                    },
                    None,
                )
                .await;
                assert_eq!(again, 0, "the move made again");
                assert!(to(n).join(".lore").exists());
            }
        },
    )
    .await;
}

/// The arguments of cloning an instance to `target`, copying where it can't share blocks.
pub(super) fn clone_args(target: &Path) -> LoreRepositoryInstanceCloneArgs {
    LoreRepositoryInstanceCloneArgs {
        target_path: target.display().to_string().into(),
        allow_copy: 1,
    }
}

/// The files of the working tree at `root`, by path, the Lore directory left out.
fn files_of(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory).expect("list a directory") {
            let entry = entry.expect("an entry");
            if directory == root && entry.file_name() == ".lore" {
                continue;
            }
            if entry.file_type().expect("an entry's type").is_dir() {
                directories.push(entry.path());
            } else {
                files.insert(
                    entry
                        .path()
                        .strip_prefix(root)
                        .expect("below the root")
                        .to_path_buf(),
                    std::fs::read(entry.path()).expect("read a file"),
                );
            }
        }
    }
    files
}

/// Leaves beside `target` the directory an interrupted call cloning to it leaves, which the next
/// call cloning to it removes.
fn leave_cloning_in_progress(target: &Path) {
    let name = target
        .file_name()
        .expect("a name")
        .to_string_lossy()
        .into_owned();
    let left = target.with_file_name(format!("{name}.cloning-{}", InstanceId::generate()));
    std::fs::create_dir_all(left.join(".lore")).expect("make the leftover");
    std::fs::write(left.join(".lore").join("clone-in-progress"), "").expect("mark the leftover");
}

/// What cloning to `target` left beside it: the names in its parent that start with its name.
fn beside(target: &Path) -> BTreeSet<String> {
    let name = target
        .file_name()
        .expect("a name")
        .to_string_lossy()
        .into_owned();
    std::fs::read_dir(target.parent().expect("a parent"))
        .expect("list the parent")
        .filter_map(|entry| {
            let entry = entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned();
            entry.starts_with(&name).then_some(entry)
        })
        .collect()
}

/// Cloning an instance stops before it examines the instance, while it examines it, before it
/// removes what an interrupted call to its destination left, before it writes the instance's
/// records back, before and during its copy and before it places the copy: a stopped run leaves
/// nothing at or beside the destination but what an interrupted call left, and registers no
/// instance; one run to its end leaves an instance with the source's files. The process carries on,
/// and cloning again succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn cloning_an_instance_stops_before_it_places_the_copy() {
    let dir = TempDir::on_disk("lore-sweep-instance-clone-");
    let store = dir.path().join("store");
    let source = dir.path().join("source");
    shared_store_instance(&source, &store).await;
    let expected = files_of(&source);
    let target = |n: usize| dir.path().join(format!("clones-{n}")).join("clone");
    sweep_runs(
        &[
            ("lore-revision/src/fs/os/clone.rs", 1),
            ("lore-revision/src/instance.rs", 6),
        ],
        &[],
        async |n, token| {
            std::fs::create_dir_all(target(n).parent().expect("a parent")).expect("a parent");
            leave_cloning_in_progress(&target(n));
            flushed(&source).await;
            let (events, callback) = recording_callback();
            let status = lore::repository::instance_clone(
                globals_with_token(&source, token),
                clone_args(&target(n)),
                callback,
            )
            .await;
            Ran { status, events }
        },
        async |n, _stopped, ran| {
            let listed = listed(&source).await;
            if ran.status == 0 {
                assert_eq!(
                    files_of(&target(n)),
                    expected,
                    "the new instance holds the files"
                );
                let id = instance_id_at(&target(n));
                assert_eq!(listed.get(&id).map(PathBuf::from), Some(target(n)));
                scanned(&target(n)).await;
                return;
            }
            assert!(
                beside(&target(n))
                    .iter()
                    .all(|name| name.starts_with("clone.cloning-")),
                "a stopped call leaves nothing at or beside its destination but what an \
                 interrupted call left"
            );
            assert!(
                !listed.values().any(|path| Path::new(path) == target(n)),
                "a stopped call registers nothing"
            );
            scanned(&source).await;
            let again =
                lore::repository::instance_clone(globals_at(&source), clone_args(&target(n)), None)
                    .await;
            assert_eq!(again, 0, "cloning again");
            assert_eq!(files_of(&target(n)), expected);
        },
    )
    .await;
}

/// A cancel that arrives once cloning an instance places its copy ends in success with the new
/// instance.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_cloning_an_instance_places_its_copy_ends_in_success() {
    let dir = TempDir::on_disk("lore-instance-clone-tail-");
    let store = dir.path().join("store");
    let source = dir.path().join("source");
    shared_store_instance(&source, &store).await;
    let target = dir.path().join("clone");
    let token = lore::cancel::create();
    let (_events, callback) = cancelling_callback(token, |event| {
        matches!(
            event,
            LoreEvent::RepositoryInstanceCloneProgress(data)
                if data.phase == lore_revision::instance::LoreRepositoryInstanceClonePhase::Registering
        )
    });
    let status = lore::repository::instance_clone(
        globals_with_token(&source, token),
        clone_args(&target),
        callback,
    )
    .await;
    lore::cancel::destroy(token);
    assert_eq!(status, 0, "cloning reports success");
    assert_eq!(files_of(&target), files_of(&source));
}

/// A prune cancelled while it reads, from the remote, the branch of a stale instance it is about to
/// remove keeps that registration and reports nothing for it: the read takes the cancel as a
/// missing branch name, and the check that follows it stops the prune before the removal.
#[tokio::test(flavor = "multi_thread")]
async fn a_prune_cancelled_while_it_reads_a_branch_from_the_remote_keeps_that_registration() {
    let dir = TempDir::new("lore-prune-remote-branch-");
    let root = dir.path().join("instance");
    instance_with_changes(&root).await;
    let stale = InstanceId::generate();
    let execution = lore::call::setup_execution(globals_at(&root), None);
    LORE_CONTEXT
        .scope(execution, async {
            let instance = repository::load_and_connect(&root, RepositoryAccess::ReadWrite)
                .await
                .expect("open the instance");
            lore_revision::instance::store_instance_registration(
                &instance,
                stale,
                &dir.path().join("gone").display().to_string(),
            )
            .await
            .expect("store a stale registration");
            let (key, key_type) = lore_revision::instance::anchor_key(
                SALT_LORE,
                lore_revision::instance::ANCHOR_CURRENT_BRANCH,
                stale,
            );
            let unknown = lore_base::types::BranchId::from(uuid::Uuid::now_v7());
            instance
                .mutable_store
                .clone()
                .store(instance.id, key, Hash::from_context(unknown), key_type)
                .await
                .expect("store the stale instance's branch");
            instance
                .flush(lore_storage::FlushOptions::default())
                .await
                .expect("flush the registration");
        })
        .await;
    flushed(&root).await;
    let remote =
        Arc::new(lore_transport::test_util::held_protocol::HeldProtocol::holding_environment());
    super::name_the_remote(&root, remote.clone());

    let token = lore::cancel::create();
    let pruning = {
        let root = root.clone();
        lore_base::lore_spawn!(async move {
            let (events, callback) = recording_callback();
            let status = lore::repository::instance_prune(
                LoreGlobalArgs {
                    offline: 0,
                    ..globals_with_token(&root, token)
                },
                LoreRepositoryInstancePruneArgs {},
                callback,
            )
            .await;
            Ran { status, events }
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while remote.environment_requests() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the prune reads the branch from the remote");
    lore::cancel::cancel(token);
    let ran = within_ten_seconds(pruning).await;
    remote.release();
    lore::cancel::destroy(token);
    assert_completed_once(&ran.events, ran.status);
    assert_eq!(ran.status, Cancelled.ffi_code());
    assert_eq!(removals_reported(&ran.events), 0, "nothing is reported");
    assert!(
        listed(&root).await.contains_key(&stale),
        "the stale registration stays"
    );
}

/// Cloning an instance, cancelled while it waits for another call of the process that writes to the
/// instance, stops there, and its finish removes the lock of its in-progress directory.
#[tokio::test(flavor = "multi_thread")]
async fn cloning_an_instance_cancelled_while_it_waits_for_it_stops() {
    let dir = TempDir::new("lore-instance-clone-token-wait-");
    let store = dir.path().join("store");
    let source = dir.path().join("source");
    shared_store_instance(&source, &store).await;
    flushed(&source).await;
    let target = dir.path().join("clones").join("clone");
    std::fs::create_dir_all(target.parent().expect("a parent")).expect("a parent");
    let held = lore_revision::repository::RepositoryWriteToken::acquire(&source).await;
    let token = lore::cancel::create();
    let (events, callback) = cancelling_callback(token, |event| {
        matches!(event, LoreEvent::RepositoryInstanceCloneBegin(_))
    });
    let status = within_ten_seconds(lore_base::lore_spawn!(lore::repository::instance_clone(
        globals_with_token(&source, token),
        clone_args(&target),
        callback,
    )))
    .await;
    drop(held);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, Cancelled.ffi_code());
    assert!(
        beside(&target).is_empty(),
        "nothing at or beside the destination"
    );
}

/// Cloning an instance whose instance file is missing, cancelled while it waits for another call of
/// the process that writes to the instance to recover the file, stops there with the file still
/// missing, and once that call is done, the call made again with no token clones the instance.
#[tokio::test(flavor = "multi_thread")]
async fn cloning_an_instance_with_no_instance_file_cancelled_while_it_waits_for_it_stops() {
    let dir = TempDir::new("lore-instance-clone-recovery-wait-");
    let store = dir.path().join("store");
    let source = dir.path().join("source");
    shared_store_instance(&source, &store).await;
    flushed(&source).await;
    let instance_file = source.join(".lore").join("instance");
    std::fs::remove_file(&instance_file).expect("remove the instance file");
    let target = dir.path().join("clones").join("clone");
    std::fs::create_dir_all(target.parent().expect("a parent")).expect("a parent");
    let held = lore_revision::repository::RepositoryWriteToken::acquire(&source).await;
    let token = lore::cancel::create();
    let queued = super::Queued::sweep(token);
    let (events, callback) = recording_callback();
    let cloning = lore_base::lore_spawn!(lore::repository::instance_clone(
        globals_with_token(&source, token),
        clone_args(&target),
        callback,
    ));
    queued.waiting().await;
    assert!(queued.cancel().ends_with("lore-revision/src/repository.rs"));
    let status = within_ten_seconds(cloning).await;
    assert_completed_once(&events, status);
    assert_eq!(status, Cancelled.ffi_code());
    assert!(!instance_file.exists(), "the instance file stays missing");
    drop(held);
    lore::cancel::destroy(token);
    assert!(
        beside(&target).is_empty(),
        "nothing at or beside the destination"
    );

    let (_, callback) = recording_callback();
    let again =
        lore::repository::instance_clone(globals_at(&source), clone_args(&target), callback).await;
    assert_eq!(again, 0, "the call made again");
    assert!(instance_file.is_file(), "the instance file is recovered");
    assert!(target.join(".lore").join("instance").is_file());
}

/// A delete cancelled while it waits for another call of the process that writes to the instance,
/// to open it for its deregistration, leaves the instance whole and registered.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_cancelled_while_it_waits_for_the_instance_changes_nothing() {
    let dir = TempDir::new("lore-delete-token-wait-");
    let store = dir.path().join("store");
    let root = dir.path().join("instance");
    shared_store_instance(&root, &store).await;
    flushed(&root).await;
    let held = lore_revision::repository::RepositoryWriteToken::acquire(&root).await;
    let token = lore::cancel::create();
    let (events, callback) = cancelling_callback(token, |event| {
        matches!(
            event,
            LoreEvent::RepositoryInstanceDeleteProgress(data)
                if data.phase == LoreRepositoryInstanceDeletePhase::Deregistering
        )
    });
    let status = within_ten_seconds(lore_base::lore_spawn!(lore::repository::instance_delete(
        globals_with_token(&root, token),
        LoreRepositoryInstanceDeleteArgs {},
        callback,
    )))
    .await;
    drop(held);
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, Cancelled.ffi_code());
    let id = instance_id_at(&root);
    assert_eq!(
        listed(&root).await.get(&id).map(PathBuf::from),
        Some(root.clone()),
        "the instance stays registered"
    );
}
