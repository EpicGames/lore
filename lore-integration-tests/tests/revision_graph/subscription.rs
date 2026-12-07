// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A notification subscription made through `lore::notification::subscribe`, on an instance
//! cloned from the fixture's server, and ended by a cancel of its call's token, and one made
//! through `lore_notification_subscribe_async` and ended by `lore_shutdown`.

use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use lore::notification::LoreNotificationSubscribeArgs;
use lore::repository::LoreRepositoryCloneArgs;
use lore_base::test_util::TempDir;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreEventCallbackConfig;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::LoreSharedStoreMode;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;

use super::support::*;

/// How long a test waits for an event the subscription owes.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// A callback that sends each event it is given to the receiver it is returned with.
fn forwarding_callback() -> (LoreEventCallback, UnboundedReceiver<LoreEvent>) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        let _ = sender.send(event.clone());
    }));
    (callback, receiver)
}

/// Receives events from `events` until `wanted` accepts one, and returns the events received
/// before it. Panics where none arrives within [`EVENT_TIMEOUT`].
async fn receive_until(
    events: &mut UnboundedReceiver<LoreEvent>,
    mut wanted: impl FnMut(&LoreEvent) -> bool,
) -> Vec<LoreEvent> {
    let mut before = Vec::new();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            let event = events.recv().await.expect("the call sends the event");
            if wanted(&event) {
                return;
            }
            before.push(event);
        }
    })
    .await
    .expect("the event arrives in time");
    before
}

/// Receives the events of a subscribing call from `events` until it has subscribed and completed,
/// and returns the status its `COMPLETE` carried. Panics where the subscription ended before
/// then.
async fn subscribed_and_completed(events: &mut UnboundedReceiver<LoreEvent>) -> i32 {
    let (mut subscribed, mut completed) = (false, None);
    let before = receive_until(events, |event| {
        subscribed |= matches!(event, LoreEvent::NotificationSubscribed(_));
        if let LoreEvent::Complete(data) = event {
            completed = Some(data.status);
        }
        subscribed && completed.is_some()
    })
    .await;
    assert!(
        !before
            .iter()
            .any(|event| matches!(event, LoreEvent::NotificationUnsubscribed(_))),
        "the subscription is live at its completion"
    );
    completed.expect("the call completed")
}

/// A subscription completes once subscribed, and a cancel of its call's token after `COMPLETE`
/// ends it: the delivery sends its unsubscribed event, then `END`, and the call returns the status
/// `COMPLETE` carried.
#[tokio::test]
async fn a_cancel_after_complete_ends_a_subscription() {
    let f = fixture().await;
    seed_main(&f).await;
    let dir = TempDir::new("subscription-cancel-");
    clone_into(
        &f,
        dir.path(),
        LoreRepositoryCloneArgs {
            use_shared_store: LoreSharedStoreMode::Disabled,
            ..Default::default()
        },
    )
    .await;

    let token = lore::cancel::create();
    assert_ne!(token, 0, "the library hands out a token");
    let (callback, mut events) = forwarding_callback();
    let subscription = lore::notification::subscribe(
        LoreGlobalArgs {
            repository_path: dir.path().into(),
            cancel_token: token,
            ..graph_globals()
        },
        LoreNotificationSubscribeArgs {},
        callback,
    );
    let ended = async {
        let completed = subscribed_and_completed(&mut events).await;
        lore::cancel::cancel(token);
        let after = receive_until(&mut events, |event| {
            matches!(event, LoreEvent::NotificationUnsubscribed(_))
        })
        .await;
        assert!(
            !after.iter().any(|event| matches!(event, LoreEvent::End(_))),
            "the call ends after its subscription"
        );
        receive_until(&mut events, |event| matches!(event, LoreEvent::End(_))).await;
        completed
    };
    let (status, completed) = tokio::join!(subscription, ended);

    assert_eq!(status, 0, "the subscription completed as subscribed");
    assert_eq!(
        completed, status,
        "the call returns the status its COMPLETE carried"
    );
    lore::cancel::destroy(token);
    f.close().await;
}

/// Names the file a copy of this binary creates once it has run the shutdown scenario. Set only in
/// such a copy.
const SHUTDOWN_COPY_DONE: &str = "LORE_TEST_SUBSCRIPTION_SHUTDOWN_DONE";

/// How long the copy that runs the shutdown scenario may take before it is killed.
const COPY_TIMEOUT: Duration = Duration::from_secs(120);

/// Where [`forward`] sends the events of the subscription the shutdown scenario makes.
static FORWARDED: Mutex<Option<UnboundedSender<LoreEvent>>> = Mutex::new(None);

/// Sends `event` to the receiver of [`FORWARDED`].
unsafe extern "C" fn forward(event: &LoreEvent, _user_context: u64) {
    if let Some(sender) = FORWARDED.lock().unwrap().as_ref() {
        let _ = sender.send(event.clone());
    }
}

/// Runs the test of this binary named `test` in a copy of the binary, with [`SHUTDOWN_COPY_DONE`]
/// naming a file for the copy to create, and fails unless the copy passes and creates the file.
/// Kills a copy that runs longer than [`COPY_TIMEOUT`].
async fn passes_in_a_copy_of_this_binary(test: &str) {
    let sandbox = TempDir::new("subscription-shutdown-copy-");
    let done = sandbox.path().join("done");
    let mut copy = Command::new(std::env::current_exe().expect("locate this binary"))
        .args([test, "--exact"])
        .env(SHUTDOWN_COPY_DONE, &done)
        .spawn()
        .expect("spawn a copy of this binary");
    let killed_at = Instant::now() + COPY_TIMEOUT;
    let status = loop {
        if let Some(status) = copy.try_wait().expect("poll the copy") {
            break status;
        }
        if Instant::now() >= killed_at {
            let _ = copy.kill();
            break copy.wait().expect("reap the copy");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(status.success(), "the copy running {test} failed: {status}");
    assert!(done.exists(), "the copy ran the scenario of {test}");
}

/// Subscribes through the C API on an instance of the fixture's repository, shuts the library down
/// once the subscription is in place, and asserts that shutdown returned zero and that by then
/// the delivery had sent its unsubscribed event and the call its `END`.
async fn shutdown_scenario() {
    let f = fixture().await;
    seed_main(&f).await;
    let dir = TempDir::new("subscription-shutdown-");
    clone_into(
        &f,
        dir.path(),
        LoreRepositoryCloneArgs {
            use_shared_store: LoreSharedStoreMode::Disabled,
            ..Default::default()
        },
    )
    .await;

    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    *FORWARDED.lock().unwrap() = Some(sender);
    lore::interface::lore_notification_subscribe_async(
        &LoreGlobalArgs {
            repository_path: dir.path().into(),
            ..graph_globals()
        },
        &LoreNotificationSubscribeArgs {},
        LoreEventCallbackConfig {
            user_context: 0,
            func: Some(forward),
        },
    );
    let completed = subscribed_and_completed(&mut events).await;
    assert_eq!(completed, 0, "the subscription completed as subscribed");

    let (returned, has_returned) = tokio::sync::oneshot::channel();
    let shutdown = std::thread::spawn(move || {
        let outcome = lore::interface::lore_shutdown();
        let _ = returned.send(());
        outcome
    });
    let _ = has_returned.await;
    let outcome = shutdown.join().expect("shutdown returns");
    assert_eq!(outcome, 0, "shutdown ended the library");

    let mut after = Vec::new();
    while let Ok(event) = events.try_recv() {
        after.push(event);
    }
    let unsubscribed = after
        .iter()
        .position(|event| matches!(event, LoreEvent::NotificationUnsubscribed(_)));
    let ended = after
        .iter()
        .position(|event| matches!(event, LoreEvent::End(_)));
    assert!(
        unsubscribed.is_some(),
        "the delivery sent its unsubscribed event before shutdown returned"
    );
    assert!(
        ended.is_some(),
        "the call sent END before shutdown returned"
    );
    assert!(unsubscribed < ended, "the call ends after its subscription");

    // Shutdown closed the fixture's storage handle, so the fixture is dropped rather than closed.
    drop(f);
}

/// `lore_shutdown` ends a live subscription: it returns zero, and by then the delivery has sent
/// its unsubscribed event and the call its `END`.
///
/// Shutdown ends the library for the process, so the scenario runs in a copy of this binary.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_ends_a_subscription() {
    match std::env::var_os(SHUTDOWN_COPY_DONE) {
        Some(done) => {
            shutdown_scenario().await;
            std::fs::write(done, b"").expect("marks the scenario passed");
        }
        None => {
            passes_in_a_copy_of_this_binary(
                "revision_graph::subscription::shutdown_ends_a_subscription",
            )
            .await;
        }
    }
}
