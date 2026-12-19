// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A flush of the guarded tasks that a cancel stops. In a process of its own because the guarded set is
//! process-wide: a flush another test makes would take the task this test parks in it.
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lore_base::cancellation::test_util::cancelled_at_its_first_wait;
use lore_base::runtime::runtime_flush_guarded;
use lore_base::runtime::runtime_flush_guarded_unless_cancelled;
use lore_base::runtime::runtime_spawn_guarded;

/// A flush cancelled while it waits for a guarded task gives the task back to the guarded set: the
/// task runs to its end, and a later flush waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_guarded_flush_leaves_the_task_it_waited_for_to_a_later_flush() {
    lore_base::own_process!();
    let completed = Arc::new(AtomicBool::new(false));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let task_completed = completed.clone();
    runtime_spawn_guarded(async move {
        let _ = released.await;
        task_completed.store(true, Ordering::Release);
    });

    let (flushed, sites) =
        cancelled_at_its_first_wait(runtime_flush_guarded_unless_cancelled()).await;
    assert!(flushed.is_err(), "the flush stops at the cancel");
    assert_eq!(sites.len(), 1, "the flush waits once");
    assert!(!completed.load(Ordering::Acquire));

    release.send(()).expect("the task waits");
    runtime_flush_guarded().await;
    assert!(
        completed.load(Ordering::Acquire),
        "the later flush waits for the task"
    );
}
