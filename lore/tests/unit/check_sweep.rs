// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops a call at each place it can stop, applied to a function whose shared code
//! already checks, armed only here.
//!
//! Each run cancels the call's own cancellation at its Nth check or wait, so every task of the
//! call sees the cancel as in production. After each run the call has delivered `COMPLETE` then
//! `END` once each, nothing after `END`, and the cancelled status only where the sweep stopped it.
//! The process carries on after each stop, with no request to the remote, as the instance is
//! offline: a status with scan, the same call made again unarmed, which reports what it reported
//! before, a stage and commit of a changed file, a flush, and a close and an open of a storage
//! handle on the instance each succeed.

use std::collections::BTreeSet;
use std::mem::Discriminant;
use std::sync::Arc;
use std::sync::Mutex;

use lore::call::armed;
use lore::interface::LoreArray;
use lore::interface::LoreEventCallback;
use lore::interface::LoreString;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;

/// How many times the sweep stops the call at each place it counted before it gives up on a place
/// it never reached: the tasks of a call run on shared pools, so the order of their checks varies.
const PASSES: usize = 3;

/// The events a call delivered, as they came.
type Recorded = Arc<Mutex<Vec<LoreEvent>>>;

fn recording() -> (Recorded, LoreEventCallback) {
    let events: Recorded = Arc::default();
    let sink = events.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        sink.lock().unwrap().push(event.clone());
    }));
    (events, callback)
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
    let staged = lore::file::stage(
        globals_at(root),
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
        globals_at(root),
        lore::revision::LoreRevisionCommitArgs {
            message: message.into(),
            link: LoreString::default(),
            link_paths: LoreArray::default(),
            link_messages: LoreArray::default(),
            layer: LoreString::default(),
            layer_paths: LoreArray::default(),
            layer_messages: LoreArray::default(),
        },
        None,
    )
    .await;
    assert_eq!(committed, 0, "commit the files");
}

/// The kinds of the events other than log lines, in order.
fn kinds(events: &[LoreEvent]) -> Vec<Discriminant<LoreEvent>> {
    events
        .iter()
        .filter(|event| !matches!(event, LoreEvent::Log(_)))
        .map(std::mem::discriminant)
        .collect()
}

/// The call the sweep stops: the information of the revision before `latest`, a revision
/// signature, with its changes, which resolves the revision by walking back from `latest`. The
/// call carries `token`.
async fn revision_info(
    root: &std::path::Path,
    latest: Hash,
    token: u32,
    callback: LoreEventCallback,
) -> i32 {
    lore::revision::info(
        globals_with_token(root, token),
        lore::revision::LoreRevisionInfoArgs {
            revision: format!("{latest}~1").into(),
            delta: 1,
            metadata: 1,
            repository: Default::default(),
        },
        callback,
    )
    .await
}

/// The signature of the latest revision of the instance at `root`.
async fn latest_revision(root: &std::path::Path) -> Hash {
    let (events, callback) = recording();
    let status = lore::revision::info(
        globals_at(root),
        lore::revision::LoreRevisionInfoArgs {
            revision: LoreString::from_str("latest"),
            delta: 0,
            metadata: 0,
            repository: Default::default(),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "the latest revision's information");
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

/// Opens a storage handle on the instance at `root`.
async fn open_handle(root: &std::path::Path) -> LoreStore {
    let (events, callback) = recording();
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

/// The read the process makes after a stop: the swept call, unarmed and with no token, which
/// reports the kinds of events `expected` holds.
async fn read_as_before(
    root: &std::path::Path,
    latest: Hash,
    expected: &[Discriminant<LoreEvent>],
) {
    let (events, callback) = recording();
    assert_eq!(
        revision_info(root, latest, 0, callback).await,
        0,
        "the read"
    );
    assert_eq!(
        kinds(&events.lock().unwrap()),
        expected,
        "the read after a stop reports what it reported before"
    );
}

/// The calls the process makes after a stop, each of which succeeds: a status with scan, the read
/// of [`read_as_before`], a stage and commit of a changed file, a flush, and a close of `handle`
/// and an open of another, which is returned. `round` gives the changed file its content.
async fn carry_on(
    root: &std::path::Path,
    latest: Hash,
    expected: &[Discriminant<LoreEvent>],
    handle: LoreStore,
    round: usize,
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
    read_as_before(root, latest, expected).await;
    std::fs::write(root.join("dir0/file0.txt"), format!("after stop {round}"))
        .expect("change a file");
    stage_and_commit(root, &format!("after stop {round}")).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_an_armed_call_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-");
    instance_with_changes(root.path()).await;
    let latest = latest_revision(root.path()).await;

    let (events, callback) = recording();
    let baseline = revision_info(root.path(), latest, 0, callback).await;
    assert_eq!(baseline, 0, "the call succeeds");
    let baseline_kinds = kinds(&events.lock().unwrap());

    let token = lore::cancel::create();
    let swept = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&swept, 0);
    let (events, callback) = recording();
    assert_eq!(
        armed(revision_info(root.path(), latest, token, callback)).await,
        baseline
    );
    end_sweep();
    assert_completed_once(&events, baseline);
    let counted = counting.sites().len();
    let sites: BTreeSet<String> = counting.sites().iter().map(ToString::to_string).collect();
    assert!(counted > 0, "the armed call reaches checks in shared code");

    let mut handle = open_handle(root.path()).await;
    let mut stopped = BTreeSet::new();
    let mut round = 0;
    for _ in 0..PASSES {
        for stop_at in 1..=counted {
            let sweep = start_sweep(&swept, stop_at);
            let (events, callback) = recording();
            let status = armed(revision_info(root.path(), latest, token, callback)).await;
            end_sweep();
            match sweep.stopped_at() {
                Some(site) => {
                    stopped.insert(site.to_string());
                    assert!(
                        status == Cancelled.ffi_code() || status == baseline,
                        "stopped at {site}, the call reports {status}"
                    );
                }
                None => assert_eq!(
                    status, baseline,
                    "a call not stopped reports its own status"
                ),
            }
            assert_completed_once(&events, status);
            handle = carry_on(root.path(), latest, &baseline_kinds, handle, round).await;
            round += 1;
        }
        if stopped.is_superset(&sites) {
            break;
        }
    }
    crate::revision_graph::support::close_handle(handle).await;
    lore::cancel::destroy(token);
    let never: Vec<_> = sites.difference(&stopped).collect();
    assert!(never.is_empty(), "never stopped at {never:#?}");
}
