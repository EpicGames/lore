// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Whether a merge reads the pin of a link as holding another revision of its repository.

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::merge::holds;
use lore_revision::runtime::Cancellation;

use crate::helper::cancellable_test_execution;
use crate::helper::in_memory;
use crate::helper::in_memory::child;
use crate::helper::test_store_create;

/// A cancel of the call that stops the walk of a pin's first-parent history fails the check with
/// `Cancelled`, which starts no search for the common ancestor of the two revisions: the check
/// makes no check past those of the walk.
#[tokio::test]
async fn a_cancel_of_the_walk_of_a_pins_history_fails_as_cancelled() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    let (repository, first, unrelated) = LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let first = child(&repository, Hash::default(), "a.bin").await;
            let unrelated = child(&repository, Hash::default(), "u.bin").await;
            (repository, first, unrelated)
        })
        .await;
    let call = Cancellation::new();
    let walking = test_util::start_sweep(&call, 1);
    let on_history = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call.clone()),
            branch::is_on_history_of(&repository, first, unrelated),
        )
        .await;
    test_util::end_sweep(&walking);
    assert!(!on_history);
    assert!(walking.stopped_at().is_some(), "the walk checks");

    let call = Cancellation::new();
    let stopping = test_util::start_sweep(&call, 1);
    let held = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call.clone()),
            holds(&repository, unrelated, first),
        )
        .await;
    test_util::end_sweep(&stopping);

    assert!(held.is_err_and(|err| err.is_cancelled()));
    assert_eq!(stopping.sites(), walking.sites());
}
