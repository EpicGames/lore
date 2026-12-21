// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Listing the registered shared stores beside the Lore service and beside other processes that
//! hold a store.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;

use lore::interface::LoreEvent;
use lore::interface::LoreEventCallback;
use lore::shared_store::LoreSharedStoreListArgs;
use lore_base::env::CallEnvironment;
use lore_base::log::LoreLogLevel;
use lore_base::test_util::TempDir;
use lore_revision::global::external_dir::access::try_exclusive_for_move;
use lore_revision::global::external_dir::external_dir_for_instance;
use lore_revision::global::external_dir::locks::Joining;
use lore_revision::global::external_dir::locks::Taken;
use lore_revision::global::external_dir::locks::try_lock_stores;
use lore_revision::global::external_dir::moving::move_root;
use lore_revision::global::external_dir::resolve::resolve_in;
use lore_revision::instance::InstanceId;
use lore_revision::instance::LoreRepositoryInstanceMountState;
use lore_revision::instance::LoreRepositoryInstanceVfs;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::RepositoryError;
use lore_revision::shared_store::LoreSharedStoreListItem;
use lore_revision::shared_store::SHARED_STORE_DIR;
use lore_revision::shared_store::registry::SharedStoreRegistryEntry;
use lore_revision::shared_store::shared_store_subdir_for_remote;
use lore_revision::test_util::ArmedPause;
use lore_storage::FlushOptions;

use crate::test_util::hold_store;
use crate::test_util::listed_path;
use crate::test_util::register;

/// The time a listing that must not wait for a held store is given before the test fails.
const PATIENCE: Duration = Duration::from_secs(30);

/// How long another process holds a store for a moment, well within
/// [`lore::shared_store::HELD_STORE_WAIT`].
const MOMENT: Duration = Duration::from_millis(500);

/// The status the service socket answers a relayed listing with, which no listing here returns.
const RELAYED_STATUS: i32 = 17;

/// What a listing delivered: each store's path with its count of instances, each store's item,
/// and the warnings.
#[derive(Default)]
struct Listed {
    stores: Vec<(String, usize)>,
    items: Vec<LoreSharedStoreListItem>,
    warnings: Vec<String>,
}

/// The environment of a caller whose `LORE_GLOBAL_PATH` is `global`.
fn environment(global: &Path) -> CallEnvironment {
    CallEnvironment {
        values: [Some(global.display().to_string()), None, None],
    }
}

/// Lists the shared stores, with their instances where `include_instances` is set, for a caller
/// whose `LORE_GLOBAL_PATH` is `global`, and returns the call's exit code and what it delivered.
async fn list_in(global: &Path, include_instances: bool) -> (i32, Listed) {
    let listed = Arc::new(Mutex::new(Listed::default()));
    let recorder = Arc::clone(&listed);
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        let mut listed = recorder.lock().expect("the collector lock is not poisoned");
        match event {
            LoreEvent::SharedStoreList(data) => {
                listed.stores.extend(
                    data.stores
                        .as_slice()
                        .iter()
                        .map(|store| (store.store_path.to_string(), store.instance_ids.len())),
                );
                listed.items.extend_from_slice(data.stores.as_slice());
            }
            LoreEvent::Log(data) if data.level == LoreLogLevel::Warn => {
                listed.warnings.push(data.message.to_string());
            }
            _ => {}
        }
    }));
    let code = lore::call::with_relayed_environment(
        environment(global),
        lore::shared_store::list(
            LoreGlobalArgs::default(),
            LoreSharedStoreListArgs {
                include_instances: u8::from(include_instances),
            },
            callback,
        ),
    )
    .await;
    let listed = std::mem::take(&mut *listed.lock().expect("the collector lock is not poisoned"));
    (code, listed)
}

/// Registers an instance at `instance` in the shared store in `store`, a directory that holds or
/// is to hold a `shared_store` directory, for a caller whose `LORE_GLOBAL_PATH` is `global`, and
/// flushes the store, as Lore does once it registers an instance. Returns the instance's ID.
async fn register_instance(global: &Path, store: &Path, instance: &Path) -> InstanceId {
    let entry = SharedStoreRegistryEntry::in_directory(store.display().to_string());
    let instance = instance.display().to_string();
    let instance_id = InstanceId::generate();
    let code = lore::call::with_relayed_environment(
        environment(global),
        lore::call::no_repository_call(
            LoreGlobalArgs::default(),
            None,
            (),
            "register_instance",
            |()| async move {
                let repository = entry.create_null_repository_context().await?;
                lore_revision::instance::register_instance(&repository, instance_id, &instance)
                    .await
                    .expect("register the instance");
                repository.flush(FlushOptions::default()).await
            },
        ),
    )
    .await;
    assert_eq!(code, 0, "the instance is registered");
    instance_id
}

/// Makes `instance_id` a FUSE instance for a caller whose `LORE_GLOBAL_PATH` is `global`: its
/// external `.lore` directory, with a config that names FUSE.
fn make_fuse_instance(global: &Path, instance_id: InstanceId) {
    make_virtual_instance(global, instance_id, FUSE_CONFIG);
}

/// The config of a FUSE instance.
const FUSE_CONFIG: &str = "[vfs]\nvfs_type = \"Fuse\"\n";

/// Sets up virtual instance `instance_id` for a caller whose `LORE_GLOBAL_PATH` is `global`,
/// with `config` in its external `.lore` directory.
fn make_virtual_instance(global: &Path, instance_id: InstanceId, config: &str) {
    let dot_lore = external_dir_for_instance(&resolve_in(global.join("data")), instance_id)
        .expect("the external directory")
        .join(lore_revision::repository::DOT_LORE);
    std::fs::create_dir_all(&dot_lore).expect("make the external directory");
    std::fs::write(dot_lore.join(lore_revision::repository::CONFIG), config)
        .expect("write the config");
}

/// In tests that move the external root, the FUSE instance's config names this remote.
const REMOTE: &str = "lore://example.invalid/repository";

/// Tests that move the external root create their global directories and roots here. A move by
/// rename needs them on one volume, in a directory this process trusts as local and as the
/// user's own ([`lore_io::test_util::trust_scratch`]).
static VERIFIED_SCRATCH: LazyLock<PathBuf> = LazyLock::new(|| {
    lore_io::test_util::verified_scratch_base(Path::new(env!("CARGO_TARGET_TMPDIR")))
});

/// Moves the external root of a caller whose `LORE_GLOBAL_PATH` is `global` to `target`.
/// `lore service set-external-directory` does the same once no service runs. The final switch
/// takes the locks of each shared store that a virtual instance's config names.
async fn move_root_to(global: &Path, target: &Path) {
    let data = global.join("data");
    let target = target.to_path_buf();
    let code = lore::call::with_relayed_environment(
        environment(global),
        lore::call::no_repository_call(
            LoreGlobalArgs::default(),
            None,
            (),
            "move_root",
            |()| async move {
                let access = try_exclusive_for_move(&data)
                    .expect("try exclusive access")
                    .expect("no other holder");
                move_root(
                    &data,
                    &target,
                    &access,
                    std::future::pending(),
                    |_store| {},
                    |_name| {},
                )
                .await
                .expect("move the external root");
                Ok::<(), RepositoryError>(())
            },
        ),
    )
    .await;
    assert_eq!(code, 0, "the external root moves");
}

/// Returns the VFS and mount state that a listing with instances reports for the two instances of
/// one shared store: first a FUSE instance, then an ordinary instance. While `pause` stops the
/// listing, this function moves the external root between two configured roots and removes the
/// ordinary instance's directory. The FUSE instance's config names the shared store, so the move's
/// final switch takes that store's locks, as it does for any virtual instance. The pauses apply to
/// the whole process. The caller holds [`crate::service_socket::SERVICE_SOCKET_TESTS`]. Every test
/// that runs a listing in this process holds it, so no other listing reaches the pauses.
async fn listed_across_a_move(
    pause: &ArmedPause,
) -> [(LoreRepositoryInstanceVfs, LoreRepositoryInstanceMountState); 2] {
    let global = TempDir::new_in(&VERIFIED_SCRATCH, "lore-shared-store-list-move-global-");
    let roots = TempDir::new_in(&VERIFIED_SCRATCH, "lore-shared-store-list-move-roots-");
    let stores = global.child("stores");
    let store = stores.join(shared_store_subdir_for_remote(REMOTE));
    let mount_point = global.child("fuse");
    std::fs::create_dir(&mount_point).expect("make the FUSE instance's mount point");
    let fuse = register_instance(global.path(), &store, &mount_point).await;
    make_virtual_instance(
        global.path(),
        fuse,
        &format!(
            "remote_url = \"{REMOTE}\"\n[shared_store_to_use]\nuse_shared_store = true\n\
             shared_store_path = {stores:?}\n{FUSE_CONFIG}"
        ),
    );
    let ordinary_path = global.child("ordinary");
    std::fs::create_dir(&ordinary_path).expect("make the ordinary instance's directory");
    let ordinary = register_instance(global.path(), &store, &ordinary_path).await;
    register(global.path(), &[&store]);
    move_root_to(global.path(), &roots.child("first")).await;

    let _armed = pause.arm_while_held();
    let mut listing = std::pin::pin!(list_in(global.path(), true));
    tokio::select! {
        () = pause.reached() => {}
        _ = listing.as_mut() => panic!("the listing ends without stopping at the pause"),
    }
    move_root_to(global.path(), &roots.child("second")).await;
    std::fs::remove_dir(&ordinary_path).expect("remove the ordinary instance's directory");
    pause.resume();
    let (code, listed) = listing.await;

    assert_eq!(code, 0);
    let [item] = listed.items.as_slice() else {
        panic!("one store is listed: {:?}", listed.items);
    };
    let report = |instance| {
        let index = item
            .instance_ids
            .as_slice()
            .iter()
            .position(|&id| id == instance)
            .unwrap_or_else(|| panic!("{instance:?} is listed: {item:?}"));
        (
            item.instance_vfs_types.as_slice()[index],
            item.instance_mount_states.as_slice()[index],
        )
    };
    [report(fuse), report(ordinary)]
}

/// A listing with instances lists each store another process holds without its instances, with a
/// warning naming it, rather than waiting for it, and waits for every held store together for no
/// longer than it waits for one. It lists a store no process holds, after that wait, with its
/// instances and without a warning.
#[tokio::test]
async fn a_listing_reports_the_stores_another_process_holds_rather_than_waiting() {
    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let global = TempDir::new("lore-shared-store-list-held-");
    let stores = [
        global.child("first"),
        global.child("second"),
        global.child("free"),
    ];
    let _holds = [hold_store(&stores[0]).await, hold_store(&stores[1]).await];
    register_instance(global.path(), &stores[2], &global.child("instance")).await;
    register(global.path(), &[&stores[0], &stores[1], &stores[2]]);

    let started = tokio::time::Instant::now();
    let (code, listed) = tokio::time::timeout(PATIENCE, list_in(global.path(), true))
        .await
        .expect("the listing doesn't wait for the stores held");
    let waited = started.elapsed();

    assert_eq!(code, 0);
    let paths: Vec<String> = stores.iter().map(|store| listed_path(store)).collect();
    assert_eq!(
        listed.stores,
        vec![
            (paths[0].clone(), 0),
            (paths[1].clone(), 0),
            (paths[2].clone(), 1),
        ],
        "each store is listed, the free one with its instance"
    );
    for path in &paths[..2] {
        assert!(
            listed.warnings.iter().any(|warning| warning.contains(path)),
            "a warning names the store {path} held: {:?}",
            listed.warnings
        );
    }
    assert!(
        !listed
            .warnings
            .iter()
            .any(|warning| warning.contains(&paths[2])),
        "no warning names the store no process holds: {:?}",
        listed.warnings
    );
    assert!(
        waited < 2 * lore::shared_store::HELD_STORE_WAIT,
        "the listing waited {waited:?} for two stores held, as long as for each in turn"
    );
}

/// A listing with instances waits for a store another process holds for a moment, and lists it with
/// its instances once that process lets it go, without a warning.
#[tokio::test]
async fn a_listing_waits_for_a_store_held_for_a_moment() {
    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let global = TempDir::new("lore-shared-store-list-moment-");
    let store = global.child("store");
    register_instance(global.path(), &store, &global.child("instance")).await;
    register(global.path(), &[&store]);
    let hold = hold_store(&store).await;
    let release = async move {
        tokio::time::sleep(MOMENT).await;
        drop(hold);
    };

    let ((code, listed), ()) = tokio::time::timeout(PATIENCE, async {
        tokio::join!(list_in(global.path(), true), release)
    })
    .await
    .expect("the listing completes");

    assert_eq!(code, 0);
    let path = listed_path(&store);
    assert_eq!(
        listed.stores,
        vec![(path.clone(), 1)],
        "the store is listed with its instance"
    );
    assert!(
        !listed
            .warnings
            .iter()
            .any(|warning| warning.contains(&path)),
        "no warning names the store: {:?}",
        listed.warnings
    );
}

/// Locking a store no other process holds takes nothing off a listing's wait, which counts only
/// the time spent on a store held elsewhere.
#[tokio::test]
async fn locking_a_store_no_process_holds_takes_nothing_off_the_wait() {
    let directory = TempDir::new("lore-shared-store-lock-free-");
    let store = directory.child("store");
    drop(hold_store(&store).await);
    let entry = SharedStoreRegistryEntry::in_directory(store.display().to_string());
    let mut wait = lore::shared_store::HELD_STORE_WAIT;

    let taken = lore::shared_store::lock_shared_store(&entry, &mut wait)
        .await
        .expect("lock the store");

    assert!(matches!(taken, Taken::Locked(_)), "the store is locked");
    assert_eq!(
        wait,
        lore::shared_store::HELD_STORE_WAIT,
        "the wait is left whole"
    );
}

/// A listing with instances asks a service that answers on the service socket once, and lists
/// here when the socket hands it back during a move of the external root. A listing without
/// instances lists here, without asking the socket.
#[tokio::test]
async fn a_listing_with_instances_asks_a_running_service_once_and_lists_here_when_handed_back() {
    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let replier = crate::test_util::Replier::move_reply(lore::remote::service_socket_name());
    let global = TempDir::new("lore-shared-store-list-handed-back-");
    let store = global.child("store");
    register(global.path(), &[&store]);

    let (code, listed) = list_in(global.path(), false).await;
    assert_eq!(code, 0);
    assert_eq!(listed.stores.len(), 1, "the store is listed");
    assert_eq!(replier.answered(), 0, "the listing doesn't ask the socket");

    let (code, listed) = tokio::time::timeout(PATIENCE, list_in(global.path(), true))
        .await
        .expect("the listing handed back completes");
    assert_eq!(code, 0);
    assert_eq!(
        listed.stores,
        vec![(listed_path(&store), 0)],
        "the listing handed back lists here"
    );
    assert_eq!(replier.answered(), 1, "the listing asks the socket once");
}

/// A listing with instances that a service runs, answering on the service socket, returns the
/// service's status and lists nothing here.
#[tokio::test]
async fn a_listing_with_instances_returns_the_status_of_the_service_that_ran_it() {
    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let mut reply = Vec::new();
    lore::remote::message::write_payload(
        &mut reply,
        &lore::remote::message::encode_message(&lore::remote::message::MessageToClient::<
            lore_revision::event::LoreEvent,
        >::ApiResult(RELAYED_STATUS)),
    )
    .expect("frame the reply");
    let replier =
        crate::test_util::Replier::service(lore::remote::service_socket_name(), vec![reply]);
    let global = TempDir::new("lore-shared-store-list-relayed-");
    register(global.path(), &[&global.child("store")]);

    let (code, listed) = tokio::time::timeout(PATIENCE, list_in(global.path(), true))
        .await
        .expect("the relayed listing completes");
    assert_eq!(code, RELAYED_STATUS, "the service's status");
    assert!(listed.stores.is_empty(), "nothing is listed here");
    assert_eq!(replier.answered(), 1, "the listing asks the socket once");
}

/// A listing with instances carries, beside the ID and the path of each instance of a store, its
/// VFS and its mount state at the same position: none and not mounted for an ordinary instance
/// and, in a process with no mount manager, FUSE and an unknown mount state for a FUSE instance.
/// A listing without instances carries none of the four.
#[tokio::test]
async fn a_listing_with_instances_reports_the_vfs_and_the_mount_state_of_each() {
    use LoreRepositoryInstanceMountState as Mount;
    use LoreRepositoryInstanceVfs as Vfs;

    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let global = TempDir::new("lore-shared-store-list-vfs-");
    let store = global.child("store");
    let ordinary_path = global.child("ordinary");
    std::fs::create_dir(&ordinary_path).expect("make the ordinary instance's directory");
    let ordinary = register_instance(global.path(), &store, &ordinary_path).await;
    let fuse = register_instance(global.path(), &store, &global.child("fuse")).await;
    make_fuse_instance(global.path(), fuse);
    register(global.path(), &[&store]);

    let (code, listed) = list_in(global.path(), true).await;
    assert_eq!(code, 0);
    let [item] = listed.items.as_slice() else {
        panic!("one store is listed: {:?}", listed.items);
    };
    let ids = item.instance_ids.as_slice();
    let vfs_types = item.instance_vfs_types.as_slice();
    let mount_states = item.instance_mount_states.as_slice();
    assert_eq!(
        [
            item.instance_paths.len(),
            vfs_types.len(),
            mount_states.len()
        ],
        [ids.len(); 3],
        "one entry in each list for each instance"
    );
    let mut reported: Vec<_> = ids
        .iter()
        .zip(vfs_types)
        .zip(mount_states)
        .map(|((id, vfs), mount_state)| (*id, *vfs, *mount_state))
        .collect();
    reported.sort_by_key(|&(id, ..)| id);
    let mut expected = [
        (ordinary, Vfs::None, Mount::NotMounted),
        (fuse, Vfs::Fuse, Mount::Unknown),
    ];
    expected.sort_by_key(|&(id, ..)| id);
    assert_eq!(reported, expected);

    let (code, listed) = list_in(global.path(), false).await;
    assert_eq!(code, 0);
    let [item] = listed.items.as_slice() else {
        panic!("one store is listed: {:?}", listed.items);
    };
    assert_eq!(
        [
            item.instance_ids.len(),
            item.instance_paths.len(),
            item.instance_vfs_types.len(),
            item.instance_mount_states.len()
        ],
        [0; 4],
        "a listing without instances"
    );
}

/// When a move switches the external root before a listing with instances takes a virtual
/// instance's shared store, the listing reports that instance's VFS from the new root. With no
/// mount manager in the process, it reports FUSE and an unknown mount state for the FUSE instance.
/// It reports an unknown VFS and mount state for an ordinary instance whose directory was removed
/// meanwhile.
#[tokio::test]
async fn a_listing_reads_the_vfs_in_the_root_a_move_switched_to_before_it_took_the_store() {
    use LoreRepositoryInstanceMountState as Mount;
    use LoreRepositoryInstanceVfs as Vfs;

    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let listed = tokio::time::timeout(PATIENCE, listed_across_a_move(&lore::shared_store::LOCKING))
        .await
        .expect("the listing completes");
    assert_eq!(
        listed,
        [(Vfs::Fuse, Mount::Unknown), (Vfs::Unknown, Mount::Unknown)]
    );
}

/// A listing with instances holds a shared store's locks until it has read the VFS of every
/// instance in that store. Until then, a holder in the same process that doesn't join holds,
/// such as a move's final switch, can't acquire the locks. While the listing pauses with the
/// locks held, the FUSE instance's config changes to name no VFS. The listing still reports
/// FUSE because it read the VFS before the pause.
#[tokio::test]
async fn a_listing_holds_the_store_until_it_has_read_the_vfs() {
    use LoreRepositoryInstanceMountState as Mount;
    use LoreRepositoryInstanceVfs as Vfs;

    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let global = TempDir::new("lore-shared-store-list-held-vfs-");
    let store = global.child("store");
    let fuse = register_instance(global.path(), &store, &global.child("fuse")).await;
    make_fuse_instance(global.path(), fuse);
    register(global.path(), &[&store]);
    let pause = &lore::shared_store::HELD;

    let _armed = pause.arm_while_held();
    let mut listing = std::pin::pin!(list_in(global.path(), true));
    let reached = tokio::time::timeout(PATIENCE, async {
        tokio::select! {
            () = pause.reached() => {}
            _ = listing.as_mut() => panic!("the listing ends without stopping at the pause"),
        }
    });
    reached.await.expect("the listing stops at the pause");
    let stores = [store.join(SHARED_STORE_DIR)];
    let refused = try_lock_stores(&stores, Joining::Never, Duration::ZERO).await;
    assert!(
        matches!(refused, Err(error) if error.is_mounts_busy()),
        "the listing holds the store's locks"
    );
    make_virtual_instance(global.path(), fuse, "");
    pause.resume();
    let (code, listed) = tokio::time::timeout(PATIENCE, listing)
        .await
        .expect("the listing completes");

    assert_eq!(code, 0);
    let [item] = listed.items.as_slice() else {
        panic!("one store is listed: {:?}", listed.items);
    };
    assert_eq!(
        (
            item.instance_vfs_types.as_slice(),
            item.instance_mount_states.as_slice()
        ),
        ([Vfs::Fuse].as_slice(), [Mount::Unknown].as_slice())
    );
}

/// A listing with instances reads a virtual instance's VFS while it holds that instance's
/// shared store. It reports that VFS even if the external root moves after it releases the
/// store. It checks each instance's path only after the release. In a process with no mount
/// manager, it reports FUSE and an unknown mount state for the FUSE instance. It reports an
/// unknown VFS and mount state for an ordinary instance whose directory was removed after the
/// release.
#[tokio::test]
async fn a_listing_reads_the_vfs_before_it_releases_the_store_and_the_path_after() {
    use LoreRepositoryInstanceMountState as Mount;
    use LoreRepositoryInstanceVfs as Vfs;

    let _socket = crate::service_socket::SERVICE_SOCKET_TESTS.lock().await;
    let listed = tokio::time::timeout(
        PATIENCE,
        listed_across_a_move(&lore::shared_store::RELEASED),
    )
    .await
    .expect("the listing completes");
    assert_eq!(
        listed,
        [(Vfs::Fuse, Mount::Unknown), (Vfs::Unknown, Mount::Unknown)]
    );
}
