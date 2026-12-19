// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod chunker;
mod compress;
mod concurrency;
mod content;
mod deduplicated_gc;
mod defragment;
mod error;
mod fragment_engine;
mod hash;
mod holes;
mod hooked_immutable_store;
mod immutable_store;
mod key_value_stream;
mod local;
mod maintenance;
mod mutable_conformance;
mod mutable_store;
mod packstore;
mod queued_at;
mod read;
mod read_flight;
mod store_fixture;
mod store_retry;
mod write;
mod write_stats;
mod write_tracker;
