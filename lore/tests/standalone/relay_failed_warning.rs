// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A call whose relay fails after the service's `Complete` logs the failure as a warning.
//!
//! In a process of its own: it installs the process-wide log callback.

use std::sync::Mutex;

use lore::remote::message::MessageToClient;
use lore_base::log::LoreLogLevel;
use lore_revision::event::LoreCompleteEventData;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use test_util::FakeService;
use test_util::Replier;
use test_util::framed;
use test_util::relay_call;

use crate::test_util;

/// The messages of the warnings logged from the module that relays a call.
static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Records a warning from the module that relays a call.
fn capture(level: LoreLogLevel, location: &str, message: &str) {
    if level == LoreLogLevel::Warn && location == "lore::remote::call" {
        WARNINGS
            .lock()
            .expect("the warnings lock is not poisoned")
            .push(message.to_string());
    }
}

/// Relays a call to a fake service, on a socket named for `case`, that answers it with
/// `messages`. Returns the call's status. The service stops, and its socket's claim lock is
/// removed, whether the call returns or panics.
async fn relay(case: &str, messages: &[MessageToClient<&LoreEvent>]) -> i32 {
    let reply = framed(messages);
    let service = FakeService::start(&format!("relay-warning-{case}"), |socket| {
        Replier::service(socket, vec![reply])
    });
    relay_call(service.socket(), None).await
}

/// **A call whose relay fails after the service's `Complete` logs one warning, which carries the
/// status of that `Complete`.** The test covers a service that closes the connection after its
/// `Complete`, and one that sends the move reply there.
#[tokio::test]
async fn a_relay_that_fails_after_the_complete_logs_one_warning_with_its_status() {
    lore_base::own_process!();
    lore_base::log::set_log_level(LoreLogLevel::Warn);
    lore_base::log::set_log_callback(Some(capture));

    // Chosen so that no other number in the warning, such as a line number in its trace, is
    // likely to equal it.
    let status = 7919;
    let complete = LoreEvent::Complete(LoreCompleteEventData {
        status,
        error: LoreErrorDetail {
            error_code: status,
            ..LoreErrorDetail::default()
        },
    });
    let completed = MessageToClient::Event(&complete);
    for (case, messages) in [
        ("closes", vec![completed.clone()]),
        (
            "moves",
            vec![completed.clone(), MessageToClient::ExternalRootMove],
        ),
    ] {
        let relayed = relay(case, &messages).await;

        assert_eq!(
            relayed, status,
            "{case}: the status of the service's Complete"
        );
        let warnings =
            std::mem::take(&mut *WARNINGS.lock().expect("the warnings lock is not poisoned"));
        assert_eq!(warnings.len(), 1, "{case}: {warnings:?}");
        assert!(
            warnings[0].contains(&status.to_string()),
            "{case}: the warning carries the status: {warnings:?}"
        );
    }
}
