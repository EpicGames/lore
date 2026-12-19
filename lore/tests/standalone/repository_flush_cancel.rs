// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A repository flush that a cancel stops while it waits for the library's guarded tasks. In a
//! process of its own because the guarded set is process-wide: a flush another test makes would
//! take the task this test parks in it.
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore::interface::LoreEventCallback;
use lore_base::cancellation::Cancellation;
use lore_base::cancellation::test_util::Sweep;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep_with;
use lore_base::error::Cancelled;
use lore_base::test_util::TempDir;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;

/// The events a call delivered, as they came.
type Recorded = Arc<Mutex<Vec<LoreEvent>>>;

/// A repository flush of `token` on `root`, spawned, and the events it delivers.
fn start_repository_flush(
    root: &std::path::Path,
    token: u32,
) -> (tokio::task::JoinHandle<i32>, Recorded) {
    let events: Recorded = Arc::default();
    let sink = events.clone();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        sink.lock().unwrap().push(event.clone());
    }));
    let globals = LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        offline: 1,
        cancel_token: token,
        ..LoreGlobalArgs::default()
    };
    let call = lore_base::lore_spawn!(lore::repository::flush(
        globals,
        lore::repository::LoreRepositoryFlushArgs {},
        callback,
    ));
    (call, events)
}

/// A sweep over the calls of `token` that records the call's cancellation at its first wait,
/// without cancelling it, and the notification it sends then.
fn waits(
    token: u32,
) -> (
    Arc<Sweep>,
    Arc<Mutex<Option<Cancellation>>>,
    Arc<tokio::sync::Notify>,
) {
    let within = lore::cancel::find(token).expect("the token exists");
    let call = Arc::new(Mutex::new(None));
    let reached = Arc::new(tokio::sync::Notify::new());
    let (at, notify) = (call.clone(), reached.clone());
    let sweep = start_sweep_with(&within, 1, move |cancellation| {
        *at.lock().unwrap() = Some(cancellation.clone());
        notify.notify_one();
    });
    (sweep, call, reached)
}

/// The status `call` completes with, which it does within ten seconds.
async fn within_ten_seconds(call: tokio::task::JoinHandle<i32>) -> i32 {
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call completes")
        .expect("joins")
}

/// Asserts that `events` hold one `COMPLETE`, carrying `status`, and one `END`, the last.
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
    assert!(
        matches!(events.last(), Some(LoreEvent::End(_))),
        "END comes last"
    );
}

/// A repository flush cancelled while it waits for a guarded task stops waiting, and leaves the
/// task to run to its end: a later flush waits for it, and returns once it has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repository_flush_cancelled_while_it_waits_leaves_the_guarded_task_to_a_later_flush() {
    lore_base::own_process!();
    let root = TempDir::new("lore-cancel-repository-flush-");
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let ended = Arc::new(AtomicBool::new(false));
    let task_ended = ended.clone();
    lore_base::runtime::runtime_spawn_guarded(async move {
        let _ = released.await;
        task_ended.store(true, Ordering::Release);
    });

    let token = lore::cancel::create();
    let (sweep, call, reached) = waits(token);
    let (cancelled, cancelled_events) = start_repository_flush(root.path(), token);
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the flush waits");
    call.lock()
        .unwrap()
        .take()
        .expect("the sweep found the call")
        .cancel();
    end_sweep(&sweep);
    assert!(
        sweep
            .stopped_at()
            .expect("the flush waits")
            .file()
            .replace('\\', "/")
            .ends_with("lore-base/src/runtime.rs")
    );
    assert_eq!(within_ten_seconds(cancelled).await, Cancelled.ffi_code());
    assert_completed_once(&cancelled_events, Cancelled.ffi_code());
    assert!(!ended.load(Ordering::Acquire), "the task goes on");

    let later_token = lore::cancel::create();
    let (later_sweep, _, later_reached) = waits(later_token);
    let (later, later_events) = start_repository_flush(root.path(), later_token);
    tokio::time::timeout(Duration::from_secs(10), later_reached.notified())
        .await
        .expect("the later flush waits");
    end_sweep(&later_sweep);
    assert!(!later.is_finished(), "the later flush waits for the task");
    release.send(()).expect("the task waits");
    assert_eq!(within_ten_seconds(later).await, 0, "the later flush");
    assert_completed_once(&later_events, 0);
    assert!(ended.load(Ordering::Acquire), "the task ran to its end");
    lore::cancel::destroy(token);
    lore::cancel::destroy(later_token);
}
