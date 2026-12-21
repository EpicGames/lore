// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests what a relayed call delivers to its caller's callback, for each way the service can end
//! the call. Each test runs a fake service on a socket of its own.

use lore::remote::call::ServiceCallError;
use lore::remote::message::MessageToClient;
use lore_base::log::LoreLogLevel;
use lore_error_set::FfiError;
use lore_revision::event::LoreCompleteEventData;
use lore_revision::event::LoreEndEventData;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::relay::EventDispatcher;

use crate::call::test_support::recording_callback;
use crate::test_util::Classifier;
use crate::test_util::Delivered;
use crate::test_util::FakeService;
use crate::test_util::Replier;
use crate::test_util::failed_with;
use crate::test_util::framed;
use crate::test_util::relay_call;

/// Starts a fake service with `listen` on a socket named for `test`, and relays a call to it.
/// Returns what [`relay`] returns. The service stops, and its socket's claim lock is removed,
/// whether the call returns or panics.
async fn relay_to_service(
    test: &str,
    listen: impl FnOnce(&str) -> Replier,
) -> (i32, Vec<LoreEvent>) {
    let service = FakeService::start(test, listen);
    relay(service.socket()).await
}

/// Relays a call to a fake service of this build, on a socket named for `test`, that answers it
/// with `messages`. Returns what [`relay`] returns.
async fn relay_to_service_sending(
    test: &str,
    messages: &[MessageToClient<&LoreEvent>],
) -> (i32, Vec<LoreEvent>) {
    let reply = framed(messages);
    relay_to_service(test, |socket| Replier::service(socket, vec![reply])).await
}

/// Relays a call over a connection to `socket` with [`relay_call`]. Returns the call's status and
/// the events its callback received, in order. The relayed call returns only after its callback
/// has received its last event.
async fn relay(socket: &str) -> (i32, Vec<LoreEvent>) {
    let (events, callback) = recording_callback();
    let status = relay_call(socket, callback).await;
    let events = std::mem::take(&mut *events.lock().expect("the events lock is not poisoned"));
    (status, events)
}

/// The `Complete` and `End` events in `events`, and every event after the first `End`.
fn delivered(events: &[LoreEvent]) -> Vec<Delivered> {
    let mut classifier = Classifier::default();
    events
        .iter()
        .filter_map(|event| classifier.classify(event))
        .collect()
}

/// An event a relayed call's callback received: a log line before the first `End`, with its level,
/// or what [`Classifier`] keeps of any other event.
#[derive(Debug, PartialEq)]
enum Seen {
    Log(LoreLogLevel),
    Other(Delivered),
}

/// The log lines in `events` before the first `End`, and the events [`delivered`] keeps, in order.
fn sequence(events: &[LoreEvent]) -> Vec<Seen> {
    let mut classifier = Classifier::default();
    events
        .iter()
        .filter_map(|event| match (classifier.classify(event), event) {
            (Some(delivered), _) => Some(Seen::Other(delivered)),
            (None, LoreEvent::Log(log)) => Some(Seen::Log(log.level)),
            (None, _) => None,
        })
        .collect()
}

/// The log lines among `messages`, which the relay passes on, as [`sequence`] gives them. Every
/// log line [`log`] builds is at info level.
fn passed_on_logs<'a>(
    messages: &'a [MessageToClient<&LoreEvent>],
) -> impl Iterator<Item = Seen> + 'a {
    messages
        .iter()
        .filter(|message| matches!(message, MessageToClient::Event(LoreEvent::Log(_))))
        .map(|_| Seen::Log(LoreLogLevel::Info))
}

/// What a call delivers after the service's `Complete` with `status`, as [`sequence`] gives it:
/// that `Complete`, then one `End`.
fn completed_by_service(status: i32) -> [Seen; 2] {
    let complete = Delivered::Complete {
        status,
        error_code: status,
        has_message: false,
        has_trace: false,
    };
    [Seen::Other(complete), Seen::Other(Delivered::End)]
}

/// What a call whose relay failed with `code` delivers, as [`sequence`] gives it: the failure as a
/// log line at error level, then what [`failed_with`] gives.
fn failed_in_relay(code: i32) -> [Seen; 3] {
    let [complete, end] = failed_with(code);
    [
        Seen::Log(LoreLogLevel::Error),
        Seen::Other(complete),
        Seen::Other(end),
    ]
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

/// The status of a relayed call that failed with an internal error, such as a service that closed
/// the connection without the call's result.
fn internal() -> i32 {
    ServiceCallError::internal("closed").ffi_code()
}

/// A call the service runs delivers the service's `Complete`, then one `End`. The service's own
/// `End` doesn't reach the callback.
#[tokio::test]
async fn a_call_the_service_runs_ends_once() {
    let (log, complete, end) = (log(), complete(3), end());
    let (status, events) = relay_to_service_sending(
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
    let [complete, end] = completed_by_service(3);
    assert_eq!(
        sequence(&events),
        [Seen::Log(LoreLogLevel::Info), complete, end]
    );
}

/// A call whose relay fails after the service's `Complete` ends with that `Complete`'s status. The
/// callback receives the events the service sent before its `Complete`, that `Complete`, then one
/// `End`, and no log line from the relay. The test covers a service that closes the connection
/// after its `Complete` or after its `End`, and one that sends the move reply there, with the
/// `Complete` as the first message or after a log line, and with a status of success and one of
/// failure.
#[tokio::test]
async fn a_call_whose_relay_fails_after_its_complete_ends_with_its_status() {
    let (log, end) = (log(), end());
    let (logged, ended) = (MessageToClient::Event(&log), MessageToClient::Event(&end));
    let moved = MessageToClient::ExternalRootMove;
    for status in [0, 3] {
        let complete = complete(status);
        let completed = MessageToClient::Event(&complete);
        for (case, messages) in [
            ("closes-after-complete", vec![completed.clone()]),
            ("closes-after-end", vec![completed.clone(), ended.clone()]),
            (
                "moves-after-complete",
                vec![completed.clone(), moved.clone()],
            ),
            (
                "moves-after-end",
                vec![completed.clone(), ended.clone(), moved.clone()],
            ),
            (
                "closes-after-log-and-complete",
                vec![logged.clone(), completed.clone()],
            ),
            (
                "moves-after-log-and-end",
                vec![
                    logged.clone(),
                    completed.clone(),
                    ended.clone(),
                    moved.clone(),
                ],
            ),
        ] {
            let test = format!("relay-{case}-{status}");
            let (relayed, events) = relay_to_service_sending(&test, &messages).await;

            assert_eq!(
                relayed, status,
                "{test}: the status of the service's Complete"
            );
            let expected: Vec<Seen> = passed_on_logs(&messages)
                .chain(completed_by_service(status))
                .collect();
            assert_eq!(sequence(&events), expected, "{test}");
        }
    }
}

/// A call whose relay fails before any `Complete` from the service delivers the events the service
/// sent, then the failure as a log line at error level, one `Complete` with the failure's code, and
/// one `End`. The test covers a service that closes the connection before any message or after a
/// log line, and one that sends the move reply after a log line.
#[tokio::test]
async fn a_call_whose_relay_fails_before_its_complete_completes_with_the_failure() {
    let log = log();
    let logged = MessageToClient::Event(&log);
    for (test, messages) in [
        ("relay-closes-at-once", vec![]),
        ("relay-closes-after-log", vec![logged.clone()]),
        (
            "relay-moves-after-log",
            vec![logged.clone(), MessageToClient::ExternalRootMove],
        ),
    ] {
        let (status, events) = relay_to_service_sending(test, &messages).await;

        assert_eq!(status, internal(), "{test}");
        let expected: Vec<Seen> = passed_on_logs(&messages)
            .chain(failed_in_relay(internal()))
            .collect();
        assert_eq!(sequence(&events), expected, "{test}");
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
        let (status, events) = relay_to_service(test, start).await;

        let unavailable = crate::service_socket::service_unavailable();
        assert_eq!(status, unavailable, "{test}");
        assert_eq!(delivered(&events), failed_with(unavailable), "{test}");
    }
}
