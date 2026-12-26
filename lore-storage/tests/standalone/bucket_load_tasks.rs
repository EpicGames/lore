// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The tasks a store's bucket load spawns.
//!
//! A process of its own: the task lifecycle observer that counts the spawns is installed once per
//! process and cannot be replaced, and it would count the tasks of every other test in the process.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::runtime::LoreTaskLifecycleEvent;
use lore_base::runtime::LoreTaskSpawn;
use lore_base::runtime::TaskLifecycleObserver;
use lore_base::runtime::runtime;
use lore_base::runtime::set_task_lifecycle_observer;
use lore_storage::ImmutableStoreSettings;
use lore_storage::LocalImmutableStore;
use lore_storage::local::fan_out::FAN_OUT_LEVEL_MAX;
use lore_storage::local::immutable_store::GROUP_COUNT;

static COUNTING: AtomicBool = AtomicBool::new(false);
static STORE_SPAWNS: AtomicUsize = AtomicUsize::new(0);

/// Counts the tasks spawned from the local immutable store's module while [`COUNTING`] is set.
struct StoreSpawnCounter;

impl TaskLifecycleObserver for StoreSpawnCounter {
    fn context_label(&self) -> &'static str {
        ""
    }

    fn on_event(&self, event: LoreTaskLifecycleEvent, spawn: &LoreTaskSpawn) {
        if event == LoreTaskLifecycleEvent::Started
            && COUNTING.load(Ordering::Relaxed)
            && spawn.file.ends_with("immutable_store.rs")
        {
            STORE_SPAWNS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Loading every bucket of a store spawns at most as many tasks as the runtime has workers and the
/// syscall pool has threads together, however many buckets the store has: here [`GROUP_COUNT`]
/// groups of [`FAN_OUT_LEVEL_MAX`] buckets each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loading_every_bucket_spawns_a_task_per_thread_at_most() {
    lore_base::own_process!();
    assert!(
        set_task_lifecycle_observer(Box::new(StoreSpawnCounter)),
        "this test installs the only observer of its process"
    );
    let dir = lore_base::test_util::TempDir::new("lore-bucket-load-tasks-");
    let store = LocalImmutableStore::new(
        Some(dir.path().to_path_buf()),
        ImmutableStoreSettings {
            initial_fan_out_level: FAN_OUT_LEVEL_MAX,
            ..ImmutableStoreSettings::default()
        },
    )
    .await
    .expect("store opens");

    COUNTING.store(true, Ordering::Relaxed);
    store.deserialize_all_buckets().await.expect("buckets load");
    COUNTING.store(false, Ordering::Relaxed);

    let threads = runtime()
        .metrics()
        .num_workers()
        .saturating_add(lore_io::pool_stats().max_threads);
    let spawns = STORE_SPAWNS.load(Ordering::Relaxed);
    assert!(
        (1..=threads).contains(&spawns),
        "loading {} buckets spawned {spawns} tasks for {threads} threads",
        GROUP_COUNT * FAN_OUT_LEVEL_MAX
    );
}
