// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Unit tests of the crate that can share a process: `unit`, one of the 2 binaries the crate's
//! `tests/unit/` is split into, so that they compile in parallel and an edit of a test rebuilds one
//! of them. Each module's tests are in exactly one binary, and a binary also declares the modules
//! without tests of their own that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a second time in test
//! mode. A test that needs a process of its own goes in the `tests/standalone/` binary instead.
//!
//! Written by `scripts/unit-test-roots/generate.py` from `scripts/unit-test-roots/lore.json`.

mod auth;
mod branch;
mod call;
mod call_delegation;
mod cancel;
#[allow(dead_code, unused_imports)]
mod check_sweep {
    mod fixture;
    pub(crate) use fixture::*;
}
mod close_race;
mod file;
mod file_write;
mod in_memory;
mod lock;
mod log;
mod metadata;
mod remote;
mod remote_message;
mod repository;
mod revision;
mod revision_graph;
mod revision_tree;
mod sandbox_tests;
mod service;
mod service_socket;
mod shared_store;
mod spawn_inventory;
mod storage;
/// The helpers these tests share with the tests that need a process of their own.
#[path = "../support/test_util.rs"]
mod test_util;

/// The process-wide setup every unit test binary of the crate runs before its tests.
mod sandbox;
