// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a notification of released locks keeps between calls.

use lore_base::types::Hash;
use lore_revision::state::State;
use lore_server::grpc::causal_lock::unlocked::KEPT_STATES;
use lore_server::grpc::causal_lock::unlocked::KeptStates;

/// The states a notification keeps allocate their list once, at the first state kept, however
/// many are kept past the list's size.
#[test]
fn kept_states_allocate_their_list_once() {
    let mut kept = KeptStates::new();
    let state = State::new();
    let revisions: Vec<Hash> = (0..2 * KEPT_STATES)
        .map(|revision| Hash::from([revision as u8; 32]))
        .collect();
    let counting = lore_base::allocator::count_allocations();
    let before = lore_base::allocator::thread_allocation_count();
    for revision in &revisions {
        kept.keep(*revision, state.clone());
    }
    let allocations = lore_base::allocator::thread_allocation_count() - before;
    drop(counting);
    assert_eq!(allocations, 1);
}
