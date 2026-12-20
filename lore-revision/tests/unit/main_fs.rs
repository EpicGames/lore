// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Unit tests of the crate that can share a process: `unit_fs`, one of the 8 binaries the crate's
//! `tests/unit/` is split into, so that they compile in parallel and an edit of a test rebuilds one
//! of them. Each module's tests are in exactly one binary, and a binary also declares the modules
//! without tests of their own that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a second time in test
//! mode. A test that needs a process of its own goes in the `tests/standalone/` binary instead.
//!
//! Written by `scripts/unit-test-roots/generate.py` from
//! `scripts/unit-test-roots/lore-revision.json`.

mod branch;
/// The operations, model and racers of the branch races, shared with the exhaustive races of
/// `tests/race_orders`.
#[path = "../support/branch_races.rs"]
mod branch_races;
#[allow(dead_code, unused_imports)]
mod case_folding;
#[allow(dead_code, unused_imports)]
mod commit {
    pub(crate) mod cancel_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
#[allow(dead_code, unused_imports)]
mod dirty_move_fixture;
mod find;
mod fs;
/// The fixtures the crate's process-isolated tests include, shared with these.
#[allow(dead_code, unused_imports)]
#[path = "../support/helper.rs"]
mod helper;
mod history;
#[allow(dead_code, unused_imports)]
mod immutable {
    pub(crate) mod serving;
    pub(crate) mod session_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
#[allow(dead_code, unused_imports)]
mod instance {
    pub(crate) mod registry_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
mod layer;
mod link;
#[allow(dead_code, unused_imports)]
mod paged_remote;
/// The repositories and ids of the races, shared with the exhaustive races of `tests/race_orders`.
#[path = "../support/race_fixture.rs"]
mod race_fixture;
mod refusal;
mod remote_wait;
mod repository;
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
mod scope;
/// The operations, model and racers of the scope races, shared with the exhaustive races of
/// `tests/race_orders`.
#[path = "../support/scope_races.rs"]
mod scope_races;
#[allow(dead_code, unused_imports)]
mod stage {
    pub(crate) mod sweep_tests {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
#[allow(dead_code, unused_imports)]
mod state {
    mod fixture;
    pub(crate) use fixture::*;
}
mod util;
/// The seeded xorshift these tests share with the tests that need a process of their own.
#[path = "../support/xorshift.rs"]
mod xorshift;

/// The process-wide setup every unit test binary of the crate runs before its tests.
mod sandbox;
