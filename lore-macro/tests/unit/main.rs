// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests, as one integration-test binary.
//!
//! A procedural macro crate exports only its macros, and a macro that refuses its input fails the
//! build that uses it. So the binary compiles each expansion's module in itself, from the crate's
//! source, and calls it on token streams. The macros' expansions are run in the tests of the crates
//! that use them, in the version their build selects.

#[path = "../../src/async_trait_impl.rs"]
mod async_trait_impl_expansion;
#[path = "../../src/erased_in_debug.rs"]
mod erased_in_debug_expansion;

mod async_trait_impl;
mod erased_in_debug;
