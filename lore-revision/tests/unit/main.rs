// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod auth;
mod auth_exchange;
mod branch;
mod branch_latest;
/// The operations, model and racers of the branch races, shared with the exhaustive races of
/// `tests/race_orders`.
#[path = "../support/branch_races.rs"]
mod branch_races;
mod case_folding;
mod change;
mod clone;
mod cluster;
mod commit;
mod commit_dirty_moves;
mod commit_in_memory;
mod composite_store;
mod dependency;
mod diff3_streaming;
mod diff_views;
mod dirty;
mod dirty_move_fixture;
mod errors;
mod event;
mod file;
mod filesystem;
mod filesystem_diff_stream;
mod filter;
mod filter_gitignore;
mod filter_walk;
mod find;
mod fragment;
mod fs;
mod global;
mod hash;
/// The fixtures the crate's process-isolated tests include, shared with these.
#[path = "../support/helper.rs"]
mod helper;
mod history;
mod immutable;
mod immutablestore;
mod in_memory_store;
mod infer;
mod inflight;
mod instance;
mod instance_delete;
mod instance_in_use_retry;
mod instance_move_rollback;
mod interface;
mod layer;
mod link;
mod lock;
mod lore;
mod merge;
mod merge_metadata_inherit;
mod metadata;
mod mutablestore;
mod nested_repository;
mod node;
mod node_add;
mod node_add_parallel;
mod node_delete;
mod node_modify;
mod notification;
mod packstore;
mod paged_remote;
mod parallel_reads;
mod path;
mod progress;
mod protocol;
mod quic;
/// The repositories and ids of the races, shared with the exhaustive races of `tests/race_orders`.
#[path = "../support/race_fixture.rs"]
mod race_fixture;
mod realize_views;
mod records;
mod refusal;
mod relay;
mod remote_wait;
mod repository;
mod repository_format;
mod repository_prefetch;
mod reset;
mod reverted_directory;
mod revision;
mod runtime;
mod scope;
/// The operations, model and racers of the scope races, shared with the exhaustive races of
/// `tests/race_orders`.
#[path = "../support/scope_races.rs"]
mod scope_races;
mod service_state;
mod shared_store;
mod stage;
mod stage_intent;
mod state;
mod store;
mod store_error;
mod swfs_record_diff;
mod sync;
mod sync_layer_views;
mod sync_views;
mod task_queue;
mod types_serde;
mod unmergeable;
mod unstage;
mod util;
mod verify;
mod view_change_exactness;
mod view_difference;
/// The seeded xorshift these tests share with the FUSE tests' own binaries.
#[path = "../support/xorshift.rs"]
mod xorshift;

/// Points the unit tests at a global data and config directory of their own, rather than the
/// machine's, so a test's external `.lore` lookups and shared store registry stay inside it
/// instead of touching the real user's Lore directories. It is removed when the process exits
/// ([`remove_sandbox_global_dir`]).
///
/// A constructor because the environment is process-wide: this runs before the harness starts
/// the threads that would make writing to it a data race.
#[ctor::ctor]
fn sandbox_global_dir() {
    let sandbox = lore_base::test_util::TempDir::new("lore-revision-unit-tests-");

    // Safety: constructors run before `main`, so this is the single-threaded window where
    // writing to the environment has no reader to race.
    unsafe {
        std::env::set_var("LORE_GLOBAL_PATH", sandbox.path());
    }
    if let Ok(mut held) = SANDBOX.lock() {
        *held = Some(sandbox);
    }
}

/// The directory [`sandbox_global_dir`] points the tests at. A static is never dropped, so
/// [`remove_sandbox_global_dir`] takes it out to remove it.
static SANDBOX: std::sync::Mutex<Option<lore_base::test_util::TempDir>> =
    std::sync::Mutex::new(None);

/// Removes the sandbox directory when the process exits.
#[ctor::dtor]
fn remove_sandbox_global_dir() {
    if let Ok(mut held) = SANDBOX.lock() {
        drop(held.take());
    }
}
