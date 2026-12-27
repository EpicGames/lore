// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_shutdown` waits for the calls still running: it reports a call that outlasts its wait,
//! refuses new calls meanwhile, refuses to run from inside an event callback, and ends the library
//! once every call has ended.
//!
//! In a process of its own because shutdown is terminal for the process.
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use lore::interface::LoreRepositoryStatusArgs;
use lore_base::error::CallsStillRunning;
use lore_base::error::ShutDown;
use lore_base::error::ShutDownInCallback;
use lore_error_set::FfiError;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallbackConfig;
use lore_revision::interface::LoreGlobalArgs;

/// What the held call's callback reported, and the release it waits for.
struct Held {
    /// The status of the `lore_shutdown` the callback made, sent at its first event.
    shutdown_from_callback: Mutex<Option<mpsc::Sender<i32>>>,
    /// Released by the test once the first shutdown has reported the call still running.
    release: Mutex<Option<mpsc::Receiver<()>>>,
    /// Sent at the call's `End`.
    ended: Mutex<Option<mpsc::Sender<()>>>,
}

static HELD: Mutex<Option<&'static Held>> = Mutex::new(None);

/// Holds the call at its first event: shuts down from inside the callback, then waits for the
/// test's release.
unsafe extern "C" fn hold(event: &LoreEvent, _user_context: u64) {
    let held = HELD.lock().unwrap().expect("the held call is registered");
    if let Some(reported) = held.shutdown_from_callback.lock().unwrap().take() {
        reported
            .send(lore::interface::lore_shutdown())
            .expect("report the shutdown from the callback");
        let release = held.release.lock().unwrap().take().expect("the release");
        release.recv().expect("the test releases the call");
    }
    if matches!(event, LoreEvent::End(_))
        && let Some(ended) = held.ended.lock().unwrap().take()
    {
        ended.send(()).expect("report the end");
    }
}

/// The statuses of the events a refused call delivered.
static REFUSED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Records the refused call's events, and what a shutdown from inside its callback returns.
unsafe extern "C" fn record(event: &LoreEvent, _user_context: u64) {
    match event {
        LoreEvent::Complete(data) => {
            let shutdown = lore::interface::lore_shutdown();
            let mut refused = REFUSED.lock().unwrap();
            refused.push(format!("Complete({})", data.status));
            refused.push(format!("Shutdown({shutdown})"));
        }
        LoreEvent::End(_) => REFUSED.lock().unwrap().push("End".to_string()),
        _ => {}
    }
}

fn status_args() -> LoreRepositoryStatusArgs {
    LoreRepositoryStatusArgs {
        staged: 0,
        scan: 0,
        check_dirty: 0,
        reset: 0,
        sync_point: 0,
        revision_only: 1,
        count: 0,
        paths: LoreArray::default(),
    }
}

/// How long shutdown waits for the calls still running in this test.
const CALLS_WAIT: Duration = Duration::from_millis(200);

#[test]
fn shutdown_reports_a_call_still_running_and_ends_once_it_has_ended() {
    lore_base::own_process!();
    lore::test_util::set_calls_wait(CALLS_WAIT);
    let (reported, shutdown_from_callback) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    let held: &'static Held = Box::leak(Box::new(Held {
        shutdown_from_callback: Mutex::new(Some(reported)),
        release: Mutex::new(Some(released)),
        ended: Mutex::new(Some(ended)),
    }));
    *HELD.lock().unwrap() = Some(held);

    lore::interface::lore_repository_status_async(
        &LoreGlobalArgs::default(),
        &status_args(),
        LoreEventCallbackConfig {
            user_context: 0,
            func: Some(hold),
        },
    );
    assert_eq!(
        shutdown_from_callback
            .recv_timeout(Duration::from_secs(30))
            .expect("the call reaches its callback"),
        ShutDownInCallback.ffi_code(),
        "a shutdown from inside a callback refuses at once"
    );

    let refused = std::thread::spawn(|| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !lore_base::runtime::runtime_shutdown_started() {
            assert!(Instant::now() < deadline, "shutdown begins");
            std::thread::sleep(Duration::from_millis(1));
        }
        lore::interface::lore_repository_status(
            &LoreGlobalArgs::default(),
            &status_args(),
            LoreEventCallbackConfig {
                user_context: 0,
                func: Some(record),
            },
        )
    });
    let started = Instant::now();
    assert_eq!(
        lore::interface::lore_shutdown(),
        CallsStillRunning.ffi_code(),
        "the held call outlasts the wait"
    );
    let waited = started.elapsed();
    assert!(
        (CALLS_WAIT..lore::SHUTDOWN_WAIT).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(
        refused.join().expect("the refused call returns"),
        ShutDown.ffi_code(),
        "a call made during the wait is refused"
    );
    assert_eq!(
        *REFUSED.lock().unwrap(),
        [
            format!("Complete({})", ShutDown.ffi_code()),
            format!("Shutdown({})", ShutDownInCallback.ffi_code()),
            "End".to_string()
        ]
    );

    release.send(()).expect("release the held call");
    end.recv_timeout(Duration::from_secs(30))
        .expect("the held call delivers its end");
    let deadline = Instant::now() + Duration::from_secs(30);
    while lore_base::runtime::running_calls().count() != 0 {
        assert!(Instant::now() < deadline, "the held call ends");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        lore::interface::lore_shutdown(),
        0,
        "the second shutdown ends the library"
    );
    assert_eq!(lore::interface::lore_shutdown(), ShutDown.ffi_code());
    assert_eq!(lore::interface::lore_cancel_token_create(), 0);
}
