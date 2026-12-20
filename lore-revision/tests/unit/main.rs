// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Unit tests of the crate that can share a process: `unit`, one of the 8 binaries the crate's
//! `tests/unit/` is split into, so that they compile in parallel and an edit of a test rebuilds one
//! of them. Each module's tests are in exactly one binary, and a binary also declares the modules
//! without tests of their own that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a second time in test
//! mode. A test that needs a process of its own goes in the `tests/standalone/` binary instead.
//!
//! Written by `scripts/unit-test-roots/generate.py` from
//! `scripts/unit-test-roots/lore-revision.json`.

mod auth;
mod auth_exchange;
#[allow(dead_code, unused_imports)]
mod branch {
    mod fixture;
    pub(crate) use fixture::*;
}
mod branch_latest;
#[allow(dead_code, unused_imports)]
mod case_folding;
mod change;
mod clone;
mod cluster;
#[allow(dead_code, unused_imports)]
mod commit {
    pub(crate) mod cancel_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
mod commit_in_memory;
mod dependency;
mod diff3_streaming;
mod diff_views;
#[allow(dead_code, unused_imports)]
mod dirty_move_fixture;
mod errors;
mod event;
mod filesystem;
mod filesystem_diff_stream;
mod filter;
mod filter_gitignore;
mod filter_walk;
mod fragment;
#[allow(dead_code, unused_imports)]
mod fs {
    pub(crate) mod filesystem_provider {
        mod fixture;
        pub(crate) use fixture::*;
    }
    pub(crate) mod prefetch {
        mod fixture;
        pub(crate) use fixture::*;
    }
    pub(crate) mod swfs {
        pub(crate) mod fake_frozen;
        pub(crate) mod listing_fixture;
    }
}
mod hash;
/// The fixtures the crate's process-isolated tests include, shared with these.
#[allow(dead_code, unused_imports)]
#[path = "../support/helper.rs"]
mod helper;
mod immutable;
mod immutablestore;
mod in_memory_store;
mod infer;
mod inflight;
#[allow(dead_code, unused_imports)]
mod instance {
    pub(crate) mod registry_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
mod instance_delete;
mod instance_in_use_retry;
mod instance_move_rollback;
mod interface;
mod lock;
mod lore;
mod merge;
mod merge_metadata_inherit;
mod metadata;
mod mutablestore;
mod nested_repository;
mod node_add;
mod node_add_parallel;
mod node_delete;
mod node_modify;
mod notification;
mod packstore;
#[allow(dead_code, unused_imports)]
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
#[allow(dead_code, unused_imports)]
mod refusal {
    mod fixture;
    pub(crate) use fixture::*;
}
mod relay;
#[allow(dead_code, unused_imports)]
mod repository {
    pub(crate) mod test_helpers;
}
mod repository_format;
mod repository_prefetch;
mod reverted_directory;
#[allow(dead_code, unused_imports)]
mod revision {
    pub(crate) mod fast_forward_merge {
        mod fixture;
        pub(in crate::revision) use fixture::*;
    }
    pub(crate) mod instance;
    pub(crate) mod merge_deletions {
        mod fixture;
        pub(in crate::revision) use fixture::*;
    }
    pub(crate) mod stale_directory {
        mod fixture;
        pub(in crate::revision) use fixture::*;
    }
}
mod runtime;
mod service_state;
mod shared_store;
#[allow(dead_code, unused_imports)]
mod stage {
    pub(crate) mod sweep_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
mod stage_intent;
mod staging_stops;
#[allow(dead_code, unused_imports)]
mod state {
    mod fixture;
    pub(crate) use fixture::*;
}
mod store;
mod store_error;
mod swfs_record_diff;
mod task_queue;
mod types_serde;
mod unstage;
#[allow(dead_code, unused_imports)]
mod util {
    mod fixture;
    pub(crate) use fixture::*;
}
mod verify;
mod view_change_exactness;
/// The seeded xorshift these tests share with the tests that need a process of their own.
#[path = "../support/xorshift.rs"]
mod xorshift;

/// The process-wide setup every unit test binary of the crate runs before its tests.
mod sandbox;
