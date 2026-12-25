// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-FileCopyrightText: 2026 Nils DEYBACH
// SPDX-License-Identifier: MIT
//! The crate's tests that set process environment variables, each in a process of its own.
//!
//! The environment is process-wide and `#[serial]` orders only the tests that carry it, so in a
//! shared binary a test reading a variable could see another test's value. `own_process!` isolates
//! each test's environment from the other tests.

mod client;
mod creds;
mod http;
mod imds;
mod sts;
mod telemetry;
