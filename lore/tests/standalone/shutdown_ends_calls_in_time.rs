// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_shutdown` waits for a call that ends inside its wait, then ends the library.
//!
//! In a process of its own because shutdown is terminal for the process.
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use lore::interface::LoreRepositoryStatusArgs;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallbackConfig;
use lore_revision::interface::LoreGlobalArgs;

static STARTED: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);
static ENDED: AtomicBool = AtomicBool::new(false);

/// Holds the call at its first event until shutdown has begun, then lets it end.
unsafe extern "C" fn slow(event: &LoreEvent, _user_context: u64) {
    if let Some(started) = STARTED.lock().unwrap().take() {
        started.send(()).expect("report the start");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !lore_base::runtime::runtime_shutdown_started() {
            assert!(Instant::now() < deadline, "shutdown begins");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    if matches!(event, LoreEvent::End(_)) {
        ENDED.store(true, Ordering::Release);
    }
}

#[test]
fn shutdown_waits_for_a_call_that_ends_in_time() {
    lore_base::own_process!();
    let (started, start) = mpsc::channel();
    *STARTED.lock().unwrap() = Some(started);
    lore::interface::lore_repository_status_async(
        &LoreGlobalArgs::default(),
        &LoreRepositoryStatusArgs {
            staged: 0,
            scan: 0,
            check_dirty: 0,
            reset: 0,
            sync_point: 0,
            revision_only: 1,
            count: 0,
            paths: LoreArray::default(),
        },
        LoreEventCallbackConfig {
            user_context: 0,
            func: Some(slow),
        },
    );
    start
        .recv_timeout(Duration::from_secs(30))
        .expect("the call reaches its callback");
    assert_eq!(lore::interface::lore_shutdown(), 0);
    assert!(
        ENDED.load(Ordering::Acquire),
        "shutdown returns once the call has delivered its end"
    );
}
