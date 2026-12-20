// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The process-wide setup that both unit test binaries run before their tests.

/// Sets the store policies the server sets in production, before the harness starts.
#[ctor::ctor]
fn init_test_policies() {
    lore_storage::assume_server_policies();
}
