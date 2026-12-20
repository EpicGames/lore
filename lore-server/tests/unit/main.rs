// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, but for those of `grpc`: the `unit` binary, one of
//! the two binaries built from `tests/unit/` so that they compile in parallel (`unit_grpc`, in
//! `main_grpc.rs`, holds `grpc`'s). Each module's tests are in one binary, and a binary also declares
//! the helper modules of the other's tree that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod auth;
mod authnz;
mod cache;
mod correlation;
mod execution_state;
mod hooks;
mod http;
mod lock;
mod log_capture;
mod notification;
mod plugins;
mod protocol;
mod quic;
mod root;
mod server;
mod settings;
mod store;
mod telemetry;
mod topology;
mod uds;
mod uds_server;
mod util;

mod server_policies;
