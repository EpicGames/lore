// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests what a relayed call delivers to its caller's callback, for each way the service can end
//! the call. Each test runs a fake service on a socket of its own.

use lore::remote::call::Relayed;
use lore::remote::call::ServiceCallError;
use lore::remote::call::run_service_call;
use lore::remote::message::MessageToClient;
use lore::remote::message::encode_message;
use lore::remote::message::write_payload;
use lore::remote::network::UdsStream;
use lore_base::log::LoreLogLevel;
use lore_error_set::FfiError;
use lore_revision::event::LoreCompleteEventData;
use lore_revision::event::LoreEndEventData;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;

use super::network::remove_claim_lock;
use super::network::socket_name;
use crate::call::test_support::recording_callback;
use crate::test_util::Classifier;
use crate::test_util::Delivered;
use crate::test_util::Replier;
use crate::test_util::failed_with;

/// A fake service on a socket of its own. Dropping it stops the service, then removes the
/// socket's claim lock.
struct FakeService {
    socket: String,
    replier: Option<Replier>,
}

impl Drop for FakeService {
    fn drop(&mut self) {
        drop(self.replier.take());
        remove_claim_lock(&self.socket);
    }
}

/// Starts a fake service with `start` on a socket named for `test`, and relays a call to it.
/// Returns what [`relay`] returns. The service stops, and its socket's claim lock is removed,
/// whether the call returns or panics.
async fn relay_to_service(
    test: &str,
    start: impl FnOnce(&str) -> Replier,
) -> (i32, Vec<Delivered>) {
    let socket = socket_name(test);
    let service = FakeService {
        replier: Some(start(&socket)),
        socket,
    };
    relay(&service.socket).await
}

/// Relays a call to a fake service of this build, on a socket named for `test`, that answers it
/// with `messages`. Returns what [`relay`] returns.
async fn relay_to_service_sending(
    test: &str,
    messages: &[MessageToClient<&LoreEvent>],
) -> (i32, Vec<Delivered>) {
    let reply = framed(messages);
    relay_to_service(test, |socket| Replier::service(socket, vec![reply])).await
}

/// Relays a call over a connection to `socket`. Returns the call's status and the result of
/// [`delivered`] on the events its callback received. The relayed call returns only after its
/// callback has received its last event.
async fn relay(socket: &str) -> (i32, Vec<Delivered>) {
    let (events, callback) = recording_callback();
    let connection = UdsStream::connect(socket).expect("the fake service listens");
    let relayed = run_service_call(
        Some(connection),
        LoreGlobalArgs::default(),
        lore::shared_store::LoreSharedStoreListArgs::default().into(),
        callback,
    )
    .await;
    let Relayed::Ran(status) = relayed else {
        panic!("the fake service runs the call");
    };
    let delivered = delivered(&events.lock().expect("the events lock is not poisoned"));
    (status, delivered)
}

/// The `Complete` and `End` events in `events`, and every event after the first `End`.
fn delivered(events: &[LoreEvent]) -> Vec<Delivered> {
    let mut classifier = Classifier::default();
    events
        .iter()
        .filter_map(|event| classifier.classify(event))
        .collect()
}

/// The bytes a service writes for `messages`, one frame each.
fn framed(messages: &[MessageToClient<&LoreEvent>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for message in messages {
        write_payload(&mut bytes, &encode_message(message)).expect("frame the message");
    }
    bytes
}

fn log() -> LoreEvent {
    LoreEvent::Log(EventDispatcher::make_log(
        LoreLogLevel::Info,
        "working".to_string(),
    ))
}

fn complete(status: i32) -> LoreEvent {
    LoreEvent::Complete(LoreCompleteEventData {
        status,
        error: LoreErrorDetail {
            error_code: status,
            ..LoreErrorDetail::default()
        },
    })
}

fn end() -> LoreEvent {
    LoreEvent::End(LoreEndEventData::default())
}

/// The status a relayed call fails with where the service closed the connection without the
/// call's result.
fn closed_without_result() -> i32 {
    ServiceCallError::internal("closed").ffi_code()
}

/// A call the service runs delivers the service's `Complete`, then one `End`. The service's own
/// `End` doesn't reach the callback.
#[tokio::test]
async fn a_call_the_service_runs_ends_once() {
    let (log, complete, end) = (log(), complete(3), end());
    let (status, delivered) = relay_to_service_sending(
        "relay-runs",
        &[
            MessageToClient::Event(&log),
            MessageToClient::Event(&complete),
            MessageToClient::Event(&end),
            MessageToClient::ApiResult(3),
        ],
    )
    .await;

    assert_eq!(status, 3, "the service's status");
    let complete = Delivered::Complete {
        status: 3,
        error_code: 3,
        has_message: false,
        has_trace: false,
    };
    assert_eq!(delivered, [complete, Delivered::End]);
}

/// A call whose service closes the connection part way delivers one `Complete` with the failure's
/// code, then one `End`.
#[tokio::test]
async fn a_call_whose_service_closes_part_way_ends_once() {
    let log = log();
    let (status, delivered) =
        relay_to_service_sending("relay-closes", &[MessageToClient::Event(&log)]).await;

    assert_eq!(status, closed_without_result());
    assert_eq!(delivered, failed_with(closed_without_result()));
}

/// A call whose relay fails after the service's `End`, before the call's result, delivers one
/// `End`, as its last event. The test covers a service that closes the connection there, and one
/// that sends the move reply there.
#[tokio::test]
async fn a_call_whose_relay_fails_before_the_result_ends_once() {
    let (complete, end) = (complete(3), end());
    let move_reply = MessageToClient::ExternalRootMove;
    for (test, last) in [
        ("relay-closes-after", None),
        ("relay-moves-after", Some(move_reply)),
    ] {
        let mut messages = vec![
            MessageToClient::Event(&complete),
            MessageToClient::Event(&end),
        ];
        messages.extend(last);
        let (_, delivered) = relay_to_service_sending(test, &messages).await;

        let ends = delivered
            .iter()
            .filter(|event| **event == Delivered::End)
            .count();
        assert_eq!(ends, 1, "{test}: one End in {delivered:?}");
        assert_eq!(delivered.last(), Some(&Delivered::End), "{test}");
    }
}

/// Starts a fake service on the socket it names.
type StartFakeService = fn(&str) -> Replier;

/// A call the service refuses delivers one `Complete` with `ServiceUnavailable`, then one `End`.
/// The test covers a service of another build, which refuses the hello, and a service of an older
/// protocol, which closes the connection on the hello.
#[tokio::test]
async fn a_call_the_service_refuses_ends_once() {
    let services: [(&str, StartFakeService); 2] = [
        ("relay-other-build", Replier::other_build),
        ("relay-older-protocol", Replier::older_protocol),
    ];
    for (test, start) in services {
        let (status, delivered) = relay_to_service(test, start).await;

        let unavailable = crate::service_unavailable();
        assert_eq!(status, unavailable, "{test}");
        assert_eq!(delivered, failed_with(unavailable), "{test}");
    }
}
