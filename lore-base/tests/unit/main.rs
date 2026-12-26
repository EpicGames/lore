// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod allocator;
mod cancellation;
mod env;
mod error;
mod fs;
mod heapbuf;
mod log;
mod node_block_heap;
mod own_process;
mod retry;
mod runtime;
mod stack_future;
mod task_local;
mod test_util;
mod text;
/// Shared with the runtime tests in `tests/standalone/`.
#[path = "../support/timer.rs"]
mod timer;
mod timestamp;
mod types;
mod units;
mod wire_schema;
