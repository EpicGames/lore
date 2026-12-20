// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The tests of `grpc`, which can share a process: the `unit_grpc` binary, one of the two
//! binaries built from `tests/unit/` so that they compile in parallel (`unit`, in `main.rs`, holds the
//! others). Each module's tests are in one binary, and a binary also declares the helper modules
//! of the other's tree that its tests use.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

#[allow(dead_code, unused_imports)]
mod authnz {
    pub(crate) mod repository_authorizer {
        mod fixture;
        pub(crate) use fixture::*;
    }
    pub(crate) mod repository_registry {
        mod fixture;
        pub(crate) use fixture::*;
    }
}
mod grpc;
#[allow(dead_code, unused_imports)]
mod http {
    pub(crate) mod test_utils;
}
#[allow(dead_code, unused_imports)]
mod log_capture;
#[allow(dead_code, unused_imports)]
mod notification {
    pub(crate) mod testing;
}
#[allow(dead_code, unused_imports)]
mod store {
    pub(crate) mod test_support;
}
#[allow(dead_code, unused_imports)]
mod util {
    pub(crate) mod hook_recorder;
    pub(crate) mod shared_read {
        mod fixture;
        pub(crate) use fixture::*;
    }
    pub(crate) mod test_support;
}

mod server_policies;
