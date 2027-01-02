// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Garbage collection the cancel of the call it runs for stops. Stopped at each of its checks, a
//! pass reports `Cancelled`, leaves the store usable and consistent on disk, and a later pass
//! finishes as a pass that was never stopped does. A pass that ends as the cancel arrives reports
//! its own outcome, and a pass the library starts by itself is not stopped.

use std::collections::BTreeMap;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::cancellation::Cancellation;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::on_call;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::test_util::TempDir;
use lore_storage::Address;
use lore_storage::Context;
use lore_storage::FlushOptions;
use lore_storage::Partition;
use lore_storage::gc_event::GcEventSink;
use lore_storage::immutable_store::ImmutableStore;
use lore_storage::immutable_store::StoreError;
use lore_storage::local::immutable_store::GROUP_COUNT;
use lore_storage::local::immutable_store::ImmutableStoreSettings;
use lore_storage::local::immutable_store::LocalImmutableStore;
use lore_storage::local::immutable_store::format_bucket_path;
use lore_storage::maintenance::compact_resume_at;
use lore_storage::maintenance::gc_waiting_for_store;
use lore_storage::test_util::PausePoint;
use lore_storage::test_util::pause_at;

use super::client_settings;
use super::store_in_packfiles;
use crate::store_fixture::assert_payloads_read_back;
use crate::store_fixture::group_entries;
use crate::store_fixture::payload_in_groups;
use crate::store_fixture::payloads_in_one_group;
use crate::store_fixture::payloads_in_two_groups;
use crate::store_fixture::put_payload;
use crate::store_fixture::wait_for;

/// The packfiles of the group the fixture's store holds its payloads in.
const PACKFILES: usize = 4;

/// The partition the fixture's payloads are stored in.
fn partition() -> Partition {
    Partition::from([0x31; 16])
}

/// A store of [`store_in_packfiles`] over its own directory, whose one group with payloads holds
/// [`PACKFILES`] packfiles, each with a durable payload eviction takes and a local one compaction
/// moves, and the address and bytes of each local payload.
struct Fixture {
    dir: TempDir,
    store: Arc<LocalImmutableStore>,
    group_index: usize,
    local: Vec<(Address, Vec<u8>)>,
}

impl Fixture {
    async fn new(prefix: &str) -> Self {
        let dir = TempDir::new(prefix);
        let (group_index, payloads) = payloads_in_one_group(2 * PACKFILES);
        let layout: Vec<_> = payloads
            .chunks(2)
            .map(|pair| vec![(&pair[0], true), (&pair[1], false)])
            .collect();
        let (store, addresses) = store_in_packfiles(dir.as_ref(), partition(), &layout).await;
        let local = addresses
            .iter()
            .zip(&payloads)
            .skip(1)
            .step_by(2)
            .map(|(address, payload)| (*address, payload.clone()))
            .collect();
        Self {
            dir,
            store,
            group_index,
            local,
        }
    }

    /// The store, as the trait object a pass collects.
    fn collected(&self) -> Arc<dyn ImmutableStore> {
        self.store.clone()
    }

    /// The bytes the group's packfiles hold.
    async fn group_size(&self) -> usize {
        self.store.group[self.group_index]
            .packstore
            .total_size()
            .await
            .expect("the group's size")
    }
}

/// A pass over `store` with caps that collect everything they may: eviction to no entries where
/// `evicts`, then compaction to no bytes.
fn collect(
    store: Arc<dyn ImmutableStore>,
    evicts: bool,
) -> impl Future<Output = Result<(), StoreError>> {
    gc_waiting_for_store(store, 1, usize::from(evicts), false, None)
}

/// Each site of `sites`, by its place in the code.
fn distinct_sites(
    sites: &[&'static Location<'static>],
) -> BTreeMap<String, &'static Location<'static>> {
    sites.iter().map(|&site| (site.to_string(), site)).collect()
}

/// A pass run to its end on a fixture, as a call that is never cancelled runs it: the bytes it
/// leaves in the group, and the places it checks for a cancel.
async fn run_to_the_end(evicts: bool) -> (usize, BTreeMap<String, &'static Location<'static>>) {
    let fixture = Fixture::new("lore-storage-collection-to-the-end-").await;
    let cancellation = Cancellation::new();
    let counting = start_sweep(&cancellation, 0);
    on_call(&cancellation, collect(fixture.collected(), evicts))
        .await
        .expect("the pass");
    end_sweep(&counting);
    (
        fixture.group_size().await,
        distinct_sites(&counting.sites()),
    )
}

/// Stops a pass once at each place it checks, each time on a fixture of its own, all at once:
/// sweeps over calls of different cancellations run side by side. Each stopped pass is checked as
/// [`stopped_at`] describes.
async fn sweep_collection(evicts: bool, checks: usize) {
    let (finished_size, sites) = run_to_the_end(evicts).await;
    assert_eq!(sites.len(), checks, "the pass checks at {sites:#?}");
    let mut stops = tokio::task::JoinSet::new();
    for (site, location) in sites {
        lore_base::lore_spawn!(stops, stopped_at(evicts, finished_size, site, location));
    }
    while let Some(stopped) = stops.join_next().await {
        stopped.expect("the pass stopped at a check");
    }
}

/// Stops a pass at `location`, the check at `site`, on a fixture of its own. The stopped pass
/// reports `Cancelled` and leaves the resume point of compaction no later than the group it had
/// work left in. The store then takes a put, reads back every local payload and flushes, and a
/// store opened again over the same directory, as the next process opens it, reads them back and
/// verifies the group. A later pass finishes, leaving the group of `finished_size` bytes, as a
/// pass that was never stopped leaves it.
async fn stopped_at(
    evicts: bool,
    finished_size: usize,
    site: String,
    location: &'static Location<'static>,
) {
    let fixture = Fixture::new("lore-storage-collection-stopped-").await;
    let cancellation = Cancellation::new();
    let sweep = start_sweep_at(&cancellation, location);
    let collected = on_call(&cancellation, collect(fixture.collected(), evicts)).await;
    end_sweep(&sweep);
    assert_eq!(
        sweep.stopped_at().map(ToString::to_string).as_ref(),
        Some(&site)
    );
    assert!(
        collected.as_ref().is_err_and(StoreError::is_cancelled),
        "stopped at {site}: {collected:?}"
    );
    assert!(
        compact_resume_at(fixture.collected().as_ref())
            .await
            .is_none_or(|at| at <= fixture.group_index),
        "stopped at {site}, compaction resumes no later than the group with work left"
    );

    let other_group = if fixture.group_index == 0 {
        1..256
    } else {
        0..fixture.group_index
    };
    let added = payload_in_groups(other_group);
    let added_address = put_payload(
        &fixture.store,
        partition(),
        Context::default(),
        &added,
        false,
    )
    .await;
    let mut stored = fixture.local.clone();
    stored.push((added_address, added));
    assert_payloads_read_back(&fixture.store, partition(), stored.clone()).await;
    fixture
        .collected()
        .flush(FlushOptions::SYNC_DATA)
        .await
        .expect("the flush after a stop");

    let Fixture {
        dir, group_index, ..
    } = fixture;
    let reopened = LocalImmutableStore::new(Some(dir.to_path_buf()), client_settings())
        .await
        .expect("the store opens again");
    reopened
        .deserialize_all_buckets()
        .await
        .expect("the store loads");
    assert_payloads_read_back(&reopened, partition(), stored.clone()).await;
    reopened
        .group_verify_store(group_index, None)
        .await
        .expect("the group verifies");

    let reopened = Fixture {
        dir,
        store: reopened,
        group_index,
        local: stored,
    };
    collect(reopened.collected(), evicts)
        .await
        .expect("a later pass finishes");
    assert_eq!(
        reopened.group_size().await,
        finished_size,
        "stopped at {site}, the later pass finishes the work"
    );
    assert_payloads_read_back(&reopened.store, partition(), reopened.local.clone()).await;
}

/// Eviction checks before its permit, after it and before each group, and compaction checks
/// before its permit and after it in each step, in each group after the group's eviction and
/// before each packfile it rewrites, and in the group's eviction before it sizes each bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collection_stopped_at_each_of_its_checks_reports_cancelled_and_a_later_pass_finishes() {
    sweep_collection(true, 8).await;
}

/// With no eviction pass first, the group's eviction in compaction has payloads to take, and
/// checks before it takes those of each bucket too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compaction_stopped_in_a_groups_eviction_reports_cancelled_and_a_later_pass_finishes() {
    sweep_collection(false, 6).await;
}

/// Counts the compaction steps that end, and cancels `cancellation` at the end of step
/// `cancel_at`, counted from one; zero cancels at none.
struct StepEnds {
    ended: AtomicUsize,
    cancel_at: usize,
    cancellation: Cancellation,
}

impl GcEventSink for StepEnds {
    fn eviction_begin(&self, _target_fragments: u64) {}

    fn eviction_progress(&self, _evicted: u64) {}

    fn eviction_end(&self, _total_evicted: u64) {}

    fn compaction_begin(&self, _target_bytes: u64) {}

    fn compaction_progress(&self, _compacted_bytes: u64) {}

    fn compaction_end(&self, _total_compacted_bytes: u64) {
        if self.ended.fetch_add(1, Ordering::Relaxed) + 1 == self.cancel_at {
            self.cancellation.cancel();
        }
    }
}

/// A pass whose last compaction step ends as its call is cancelled has passed its last check, so
/// it reports its own outcome.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collection_that_ends_as_its_call_is_cancelled_reports_its_own_outcome() {
    let counted = Arc::new(StepEnds {
        ended: AtomicUsize::new(0),
        cancel_at: 0,
        cancellation: Cancellation::new(),
    });
    let fixture = Fixture::new("lore-storage-collection-steps-").await;
    gc_waiting_for_store(fixture.collected(), 1, 1, false, Some(counted.clone()))
        .await
        .expect("the pass");
    let steps = counted.ended.load(Ordering::Relaxed);

    let cancellation = Cancellation::new();
    let cancelling = Arc::new(StepEnds {
        ended: AtomicUsize::new(0),
        cancel_at: steps,
        cancellation: cancellation.clone(),
    });
    let fixture = Fixture::new("lore-storage-collection-ends-cancelled-").await;
    let collected = on_call(
        &cancellation,
        gc_waiting_for_store(fixture.collected(), 1, 1, false, Some(cancelling.clone())),
    )
    .await;
    assert!(cancellation.is_cancelled(), "the call is cancelled");
    assert_eq!(cancelling.ended.load(Ordering::Relaxed), steps);
    assert!(collected.is_ok(), "{collected:?}");
}

/// A store over `dir` whose two groups each hold a packfile with a durable payload and a local
/// one, which compacts every group in one step and fails to write a bucket file of either group,
/// and the two groups.
async fn store_failing_to_compact(dir: &TempDir) -> (Arc<LocalImmutableStore>, [usize; 2]) {
    let [(first, first_payloads), (second, second_payloads)] = payloads_in_two_groups(2);
    let layout = [vec![
        (&first_payloads[0], true),
        (&first_payloads[1], false),
        (&second_payloads[0], true),
        (&second_payloads[1], false),
    ]];
    drop(store_in_packfiles(dir.as_ref(), partition(), &layout).await);
    let store = LocalImmutableStore::new(
        Some(dir.to_path_buf()),
        ImmutableStoreSettings {
            compaction_parallel_groups: GROUP_COUNT,
            ..client_settings()
        },
    )
    .await
    .expect("the store opens");
    store
        .deserialize_all_buckets()
        .await
        .expect("the store loads");
    for group_index in [first, second] {
        let bucket_path = format_bucket_path(&dir.join("immutable"), group_index, 0);
        std::fs::remove_file(&bucket_path).expect("the bucket file");
        std::fs::create_dir_all(bucket_path.join("blocker")).expect("the blocker");
    }
    (store, [first, second])
}

/// Wait until packfile 1 of one of `groups` takes writes again, as it does once the group's
/// compaction ends.
async fn wait_for_a_group_to_end(store: &LocalImmutableStore, groups: [usize; 2]) {
    wait_for(
        async || {
            for group_index in groups {
                if store.group[group_index]
                    .packstore
                    .writeable_ids()
                    .await
                    .contains(&1)
                {
                    return true;
                }
            }
            false
        },
        "a group's compaction ends",
    )
    .await;
}

/// A compaction step in which one group fails and the cancel of its call stops another fails
/// with the failure, whichever group ends first.
#[tokio::test]
async fn a_group_failure_outranks_a_cancel_of_another_group_in_the_step() {
    for cancelled_first in [false, true] {
        let dir = TempDir::new("lore-storage-collection-failed-and-cancelled-");
        let (store, groups) = store_failing_to_compact(&dir).await;
        let stopped = [pause_at(PausePoint::Stopped), pause_at(PausePoint::Stopped)];
        let cancellation = Cancellation::new();
        let call = cancellation.clone();
        let compacting = store.clone();
        let step = lore_base::lore_spawn!(async move {
            on_call(&call, compacting.compact_packfiles(1, None, false, None)).await
        });
        for pause in &stopped {
            pause.reached.notified().await;
        }
        if cancelled_first {
            let reserved = pause_at(PausePoint::Reserved);
            stopped[1].resume.notify_one();
            reserved.reached.notified().await;
            cancellation.cancel();
            stopped[0].resume.notify_one();
            wait_for_a_group_to_end(&store, groups).await;
            reserved.resume.notify_one();
        } else {
            stopped[1].resume.notify_one();
            wait_for_a_group_to_end(&store, groups).await;
            cancellation.cancel();
            stopped[0].resume.notify_one();
        }
        let compacted = step.await.expect("the step");
        assert!(
            compacted.as_ref().is_err_and(StoreError::is_internal),
            "cancelled first: {cancelled_first}: {compacted:?}"
        );
    }
}

/// An eviction pass the store's loads fire runs for no call, so a cancelled call whose load fires
/// it does not stop it. The test reads the group's entries without claiming the store: the fired
/// pass, which runs once, defers its eviction when it finds the store being claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_eviction_a_cancelled_calls_load_fires_runs_to_its_end() {
    let fixture = Fixture::new("lore-storage-collection-fired-").await;
    let durable = fixture
        .collected()
        .fragment_count()
        .await
        .expect("the count");
    let counters = fixture
        .collected()
        .gc_counters()
        .expect("the store collects");
    counters.set_caps(0, 1, false);
    let cancellation = Cancellation::new();
    cancellation.cancel();
    on_call(&cancellation, async {
        counters.add_loaded_fragments(durable);
    })
    .await;
    wait_for(
        async || {
            group_entries(&fixture.store, fixture.group_index)
                .await
                .len()
                == fixture.local.len()
        },
        "the fired pass evicts the durable payloads",
    )
    .await;
}

/// A pass that waits for the eviction or compaction permit a pass in flight holds stops at a
/// cancel, the second place it checks after its check before the permit, and a later pass
/// finishes once the pass in flight lets the permit go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collection_waiting_for_a_pass_in_flight_stops_at_a_cancel() {
    for evicts in [true, false] {
        let fixture = Fixture::new("lore-storage-collection-queued-").await;
        let in_flight = if evicts {
            fixture.store.eviction.acquire().await
        } else {
            fixture.store.compaction.acquire().await
        }
        .expect("the permit");
        let cancellation = Cancellation::new();
        let sweep = start_sweep(&cancellation, 2);
        let collected = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            on_call(&cancellation, collect(fixture.collected(), evicts)),
        )
        .await
        .expect("the cancel ends the wait");
        end_sweep(&sweep);
        assert!(
            collected.as_ref().is_err_and(StoreError::is_cancelled),
            "{collected:?}"
        );
        drop(in_flight);
        collect(fixture.collected(), evicts)
            .await
            .expect("a later pass finishes");
        assert_payloads_read_back(&fixture.store, partition(), fixture.local.clone()).await;
    }
}
