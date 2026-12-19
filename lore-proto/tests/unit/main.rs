// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests, as one integration-test binary.
//!
//! They link the library as an ordinary dependency instead of compiling it a
//! second time in test mode. A test that needs a process of its own goes in a
//! `tests/standalone/` binary instead.

mod v1_lint;
mod v1_model;
mod v1_repository;
mod v1_revision;
mod v1_thin_client;
mod v1_user;
