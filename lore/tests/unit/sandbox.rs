// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

/// Points the unit tests at a global config, credential store and service socket of
/// their own, rather than the machine's, and keeps them from relaying.
///
/// A test sets its own fixture up in the process running it, and a service knows
/// nothing of that fixture, so relaying a test's calls fails them wholesale. A
/// developer who turns the service on for their own use must still be able to run
/// the tests. Turning relaying off does not stop a test binding a socket, and
/// `remote::network`'s round trip binds whatever name it is given.
/// `.cargo/config.toml` covers both for everything cargo runs, with a fixed socket,
/// which leaves a concurrent run of this crate, and a test binary run directly or
/// from an editor. The directory that holds the config and the credential store is removed
/// when the process exits ([`remove_sandbox`]).
///
/// A constructor because the environment is process-wide: this runs before the
/// harness starts the threads that would make writing to it a data race.
#[ctor::ctor]
fn sandbox_machine_settings() {
    let sandbox = lore_base::test_util::TempDir::new("lore-unit-tests-");

    // Safety: constructors run before `main`, so this is the single-threaded
    // window where writing to the environment has no reader to race.
    unsafe {
        std::env::set_var("LORE_USE_SERVICE", "0");
        // No executable to start a service from, so a call only the service may carry out fails
        // here rather than starting one from a build a developer named for their own use.
        std::env::remove_var("LORE_SERVICE_EXECUTABLE");
        std::env::set_var("LORE_GLOBAL_PATH", sandbox.path());
        std::env::set_var("LORE_AUTH_PATH", sandbox.path());
        std::env::set_var(
            "LORE_SERVICE_SOCKET",
            format!("lore_service-unit-{}", std::process::id()),
        );
    }
    if let Ok(mut held) = SANDBOX.lock() {
        *held = Some(sandbox);
    }
}

/// The directory [`sandbox_machine_settings`] points the tests at. A static is never dropped, so
/// [`remove_sandbox`] takes it out to remove it.
static SANDBOX: std::sync::Mutex<Option<lore_base::test_util::TempDir>> =
    std::sync::Mutex::new(None);

/// Removes the sandbox directory when the process exits.
#[ctor::dtor]
fn remove_sandbox() {
    if let Ok(mut held) = SANDBOX.lock() {
        drop(held.take());
    }
}
