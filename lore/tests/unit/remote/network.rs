// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The service's socket, at the path in the user's own directory where each system puts it.
#![cfg(any(target_os = "windows", target_family = "unix"))]

use std::io::Read;
use std::io::Write;
use std::sync::mpsc::Sender;
use std::time::Duration;
use std::time::Instant;

#[cfg(target_family = "unix")]
use lore::remote::network::unix::uds_sock_path;
use lore::remote::network::*;

use crate::test_util::remove_claim_lock;
use crate::test_util::socket_name;

const TEST_STRING: &str = "ABC";

fn run_service(name: &str, ready_signal: Sender<()>) -> String {
    let listener = UdsListener::new(name).unwrap();

    ready_signal.send(()).unwrap();

    let mut stream = listener.accept().unwrap();

    let mut buf = Vec::new();
    stream.reader().read_to_end(&mut buf).unwrap();
    let result = str::from_utf8(&buf).unwrap();
    println!("RECEIVED: {result}");

    result.to_string()
}

fn run_client(name: &str) {
    let mut conn = UdsStream::connect(name).unwrap();
    conn.writer().write_all(TEST_STRING.as_bytes()).unwrap();
}

/// How long [`run_both`] waits for the service to end after the client failed, before it fails
/// the test with the client's panic and leaves the service waiting in `accept`.
const SERVICE_ENDS_AFTER_A_FAILED_CLIENT_WITHIN: Duration = Duration::from_secs(5);

/// Runs the service and a client on `name` and answers what the service received. The client is
/// joined first. Where it failed before reaching the service, one more connect ends the service's
/// wait in `accept`; the test then fails with the client's panic, whether or not the service has
/// ended within [`SERVICE_ENDS_AFTER_A_FAILED_CLIENT_WITHIN`], so a connect that can't reach the
/// service either leaves the test failing rather than hanging.
fn run_both(name: &str) -> String {
    let (sender, receiver) = std::sync::mpsc::channel::<()>();
    let service = std::thread::spawn({
        let name = name.to_string();
        move || run_service(&name, sender)
    });
    receiver.recv().unwrap();
    let client = std::thread::scope(|scope| scope.spawn(move || run_client(name)).join());
    if let Err(panic) = client {
        let _ = UdsStream::connect(name);
        let deadline = Instant::now() + SERVICE_ENDS_AFTER_A_FAILED_CLIENT_WITHIN;
        while !service.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::panic::resume_unwind(panic);
    }
    service.join().unwrap()
}

#[test]
fn test_both() {
    let name = socket_name("uds-both");
    let result = run_both(&name);
    remove_claim_lock(&name);
    assert_eq!(result, TEST_STRING.to_string());
}

/// A second service must learn that it would lose the socket before it initializes, since
/// initializing mounts every instance.
#[test]
fn a_claimed_socket_name_refuses_a_second_claim_until_its_listener_drops() {
    let name = socket_name("uds-claim");
    let claim = UdsListener::claim(&name)
        .expect("the first claim is made")
        .expect("the first claim succeeds");
    let while_claimed = UdsListener::claim(&name).expect("a second claim is made");

    let listener = claim.listen().expect("the claim binds");
    let while_listening = UdsListener::claim(&name).expect("a claim is made");

    drop(listener);
    let after = UdsListener::claim(&name).expect("a claim is made");
    let freed = after.is_some();
    drop(after);
    remove_claim_lock(&name);
    assert!(
        while_claimed.is_none(),
        "a claimed name refuses a second claim"
    );
    assert!(
        while_listening.is_none(),
        "a listening name refuses a claim"
    );
    assert!(freed, "the name is claimable once its listener drops");
}

/// A service from a build that takes no claim listens without one, and a new service must
/// not start next to it.
#[cfg(target_family = "unix")]
#[test]
fn a_socket_served_without_a_claim_refuses_a_claim() {
    let name = socket_name("uds-unclaimed");
    let socket = uds_sock_path(&name).expect("the socket path is known");
    std::fs::create_dir_all(socket.parent().expect("the socket has a directory"))
        .expect("the socket directory exists");
    let served = std::os::unix::net::UnixListener::bind(&socket).expect("binds");
    let refused = UdsListener::claim(&name).expect("a claim is made");
    let refused = refused.is_none();
    drop(served);
    let _ = std::fs::remove_file(&socket);
    remove_claim_lock(&name);
    assert!(refused, "a served socket refuses a claim");
}

/// A connect with nothing listening reports it rather than waiting.
///
/// The start and stop waits give up after ten seconds and retry around this
/// call. A connect that waits for a service itself would use one of those
/// whole waits on a single attempt.
#[test]
fn connecting_with_nothing_listening_reports_it_rather_than_waiting() {
    let name = socket_name("uds-unlistened");
    let started = Instant::now();

    let result = UdsStream::connect(&name);

    assert!(result.is_err(), "nothing is listening on {name}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the connect took {:?}, so it waited rather than reporting",
        started.elapsed()
    );
}
