// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that can share a process, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in the
//! `tests/standalone/` binary instead.

mod compile_fail;
mod ergonomics;
mod error_sets;
mod features;
mod ffi;
mod filter;
mod forward;
mod forward_any;
mod forward_strict;
mod internal;
mod interop;
mod location;
mod map_matched_err;
mod mapping;
mod matched;
mod set;
mod traced;
mod traced_internal;
mod tracing;
mod wrap_internal;
