// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A notification subscription made through `lore::notification::subscribe`, on an instance
//! cloned from the fixture's server, and ended by a cancel of its call's token.

use std::time::Duration;

use lore::notification::LoreNotificationSubscribeArgs;
use lore::repository::LoreRepositoryCloneArgs;
use lore_base::test_util::TempDir;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::LoreSharedStoreMode;
use tokio::sync::mpsc::UnboundedReceiver;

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
        let (mut subscribed, mut completed) = (false, None);
        let before = receive_until(&mut events, |event| {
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
        completed,
        Some(status),
        "the call returns the status its COMPLETE carried"
    );
    lore::cancel::destroy(token);
    f.close().await;
}
