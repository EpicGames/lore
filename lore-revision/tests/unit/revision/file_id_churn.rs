// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The pass of a 3-way diff that drops a change of a file's ID alone where a merge kept the ID,
//! run for a cancelled call.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;
use lore_revision::runtime::Cancellation;

/// The context of a call that has been cancelled.
fn cancelled_call() -> Arc<ExecutionContext> {
    let cancellation = Cancellation::new();
    cancellation.cancel();
    Arc::new(
        ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
            .with_cancellation(cancellation),
    )
}

mod kept_file_ids {
    use lore_revision::revision::kept_file_ids;

    use super::super::held_before_replacement::ADDED_AGAIN;
    use super::super::held_before_replacement::TREE;
    use super::super::held_before_replacement::churn;
    use super::super::held_before_replacement::delete_and_add_again;
    use super::super::instance::Edit;
    use super::super::instance::commit_edits;
    use super::super::instance::run;
    use super::*;

    /// The pass returns a cancellation error before resolving a change, even when the file's
    /// history is enough to resolve it without traversing the base's history.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_pass_returns_cancelled() {
        run(
            "kept_file_ids_a_cancelled_pass_returns_cancelled",
            &TREE,
            |instance| async move {
                let edited =
                    commit_edits(&instance, &[Edit::Write(ADDED_AGAIN, "edited")], "Edit").await;
                let base = delete_and_add_again(&instance, "edited", false).await;
                let change = churn(&instance, base, edited).await;

                let err = LORE_CONTEXT
                    .scope(cancelled_call(), async move {
                        kept_file_ids(1, |_| &change).await
                    })
                    .await
                    .expect_err("a cancelled pass answers nothing");
                assert!(err.is_cancelled(), "{err:?}");
            },
        )
        .await;
    }
}

mod holds {
    use lore_revision::revision::BaseHistory;
    use lore_revision::runtime::CancellationCheck;

    use super::super::instance::Edit;
    use super::super::instance::commit_edits;
    use super::super::instance::revision_state;
    use super::super::instance::run;
    use super::*;

    /// Traversing the base's history for a cancelled call returns a cancellation error before
    /// reading through the history.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_walk_returns_cancelled() {
        run(
            "base_history_a_cancelled_walk_returns_cancelled",
            &["a.txt"],
            |instance| async move {
                let first = commit_edits(&instance, &[Edit::Write("a.txt", "one")], "One").await;
                commit_edits(&instance, &[Edit::Write("a.txt", "two")], "Two").await;
                let base = commit_edits(&instance, &[Edit::Write("a.txt", "three")], "Three").await;
                let base_state = revision_state(&instance, base).await;

                let repository = instance.repository.clone();
                let err = LORE_CONTEXT
                    .scope(cancelled_call(), async move {
                        BaseHistory::new(repository, &base_state, CancellationCheck::current())
                            .holds(first)
                            .await
                    })
                    .await
                    .expect_err("a cancelled walk answers nothing");
                assert!(err.is_cancelled(), "{err:?}");
            },
        )
        .await;
    }
}
