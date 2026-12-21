// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The lock that the tests which listen on or connect to the process's service socket take in
//! turn, and the FFI code of `ServiceUnavailable`.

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
/// and each then waits on the other.
pub(crate) static SERVICE_SOCKET_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
