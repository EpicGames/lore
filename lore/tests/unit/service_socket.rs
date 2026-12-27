// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The lock that the tests which listen on or connect to the process's service socket take in
//! turn, and the FFI code of `ServiceUnavailable`.

use std::time::Duration;

/// The code of `ServiceUnavailable`.
pub(crate) fn service_unavailable() -> i32 {
    use lore_error_set::FfiError;
    lore_base::error::ServiceUnavailable {
        reason: String::new(),
    }
    .ffi_code()
}

/// Held by each test that listens on or connects to this process's service socket. The name is
/// per process, so a connect made while another test listens there reaches that test's listener,
/// and each then waits on the other. Taken through [`hold_service_socket`].
static SERVICE_SOCKET_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long a test waits for [`SERVICE_SOCKET_TESTS`]: far longer than the tests that take it run
/// together, so a test that fails to take it in time reports a holder that is stuck rather than
/// waiting with it.
const HELD_WITHIN: Duration = Duration::from_secs(300);

/// Takes [`SERVICE_SOCKET_TESTS`], failing the test where it isn't free within [`HELD_WITHIN`].
pub(crate) async fn hold_service_socket() -> tokio::sync::MutexGuard<'static, ()> {
    tokio::time::timeout(HELD_WITHIN, SERVICE_SOCKET_TESTS.lock())
        .await
        .expect("the test holding the service socket ends")
}
