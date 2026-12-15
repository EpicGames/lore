// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::error::Cancelled;
use lore_base::types::Address;
use lore_storage::error::protocol_error_to_storage;
use lore_transport::ProtocolError;

/// A cancel of the call reaches the storage error as a cancel, not as a failed connection.
#[test]
fn a_cancelled_request_maps_to_a_cancelled_storage_error() {
    let mapped = protocol_error_to_storage(ProtocolError::from(Cancelled), Address::default());
    assert!(mapped.is_cancelled(), "got {mapped}");
}
