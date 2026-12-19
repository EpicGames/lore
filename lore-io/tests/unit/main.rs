// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod clone;
mod conformance;
mod driver;
mod file;
#[cfg(target_family = "windows")]
mod find;
#[cfg(any(
    target_os = "linux",
    target_vendor = "apple",
    target_family = "windows"
))]
mod holes;
#[cfg(target_family = "windows")]
mod iocp;
#[cfg(target_family = "windows")]
mod junction;
mod pool;
#[cfg(any(target_os = "macos", target_os = "linux", target_family = "windows"))]
mod priority;
mod psync;
mod rename;
mod send_probe;
#[cfg(target_family = "windows")]
mod stat;
mod unbuffered;
