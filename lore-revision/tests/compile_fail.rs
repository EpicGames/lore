// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Runner for compile-fail tests using trybuild.
//!
//! These tests verify that the type system enforces the read/write boundary
//! on the mutable store handles introduced for parallel read access, and that
//! a write operation's future borrows the write token:
//!
//! - `ReadHandle` does not expose `store` / `compare_and_swap` / `flush`.
//! - `write_mutable_store` requires a `&RepositoryWriteToken` in scope, so a
//!   read-only command callback (which has no token bound) cannot reach it.
//! - The future of `with_write_operation` borrows the write token, so the caller cannot drop
//!   the token before the operation is finalized.
//!
//! The tests also check this boundary for the operations a command uses to read and write
//! the working tree:
//!
//! - `InstanceReadOperationImpl` does not implement `InstanceWriteOperation`, so a read
//!   operation cannot write.
//!
//! A target of its own, behind the `compile_fail_tests` feature, so a plain `cargo test` leaves it
//! out: each case runs the compiler.

#[test]
fn compile_fail_tests() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/compile_fail/*.rs");
}
