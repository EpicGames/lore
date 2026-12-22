// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Unit tests of the crate that can share a process: `unit_check_sweep`, one of the 2 binaries the
//! crate's `tests/unit/` is split into, so that they compile in parallel and an edit of a test
//! rebuilds one of them. Each module's tests are in exactly one binary, and a binary also declares
//! the modules without tests of their own that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a second time in test
//! mode. A test that needs a process of its own goes in the `tests/standalone/` binary instead.
//!
//! `cargo test` and `cargo unit` build and run this binary only when `--test unit_check_sweep`
//! names it.
//!
//! Written by `scripts/unit-test-roots/generate.py` from `scripts/unit-test-roots/lore.json`.

#[allow(dead_code, unused_imports)]
mod call {
    mod fixture;
    pub(crate) use fixture::*;
    pub(crate) mod test_support;
}
mod check_sweep;
#[allow(dead_code, unused_imports)]
mod revision_graph {
    pub(crate) mod support;
}
#[allow(dead_code, unused_imports)]
mod revision_tree {
    pub(crate) mod support;
}
#[allow(dead_code, unused_imports)]
mod storage {
    mod fixture;
    pub(crate) use fixture::*;
    pub(crate) mod get_file {
        mod fixture;
        pub(crate) use fixture::*;
    }
}

/// The process-wide setup every unit test binary of the crate runs before its tests.
mod sandbox;
