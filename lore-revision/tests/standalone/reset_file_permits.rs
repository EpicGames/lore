// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A reset cancelled while its consumer waits for a permit to reset a file starts no task for the
//! file. A process of its own, because the hold the test arms acts on every reset in the process.
#![allow(clippy::disallowed_methods)] // Test fixtures write to the filesystem outside the repo write-token discipline.
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::file::reset;
    use lore_revision::file::reset::RESET_FILE_PERMITS;
    use lore_revision::file::reset::ResetError;
    use lore_revision::file::reset::ResetOptions;
    use lore_revision::interface::LoreArray;
    use lore_revision::interface::LoreString;
    use lore_revision::runtime::Cancellation;

    use crate::helper::*;

    /// A reset of a file edited since its commit, cancelled while its consumer waits for the permit
    /// to reset it with every free permit held, fails as cancelled once the permits are given back
    /// and leaves the file as edited.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_cancelled_while_it_waits_for_a_permit_starts_no_task_for_the_file() {
        lore_base::own_process!();
        with_fixture(async |fixture| {
            let file = fixture.path.join("file.txt");
            test_file_write(&file, b"committed");
            test_commit_tree(&fixture, "Initial").await;
            test_file_write(&file, b"edited");

            RESET_FILE_PERMITS.arm();
            let call = Cancellation::new();
            let cancel = call.clone();
            let cancel_while_waiting = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(60), RESET_FILE_PERMITS.wait_taken())
                    .await
                    .expect("the consumer waits for a permit");
                cancel.cancel();
                RESET_FILE_PERMITS.release();
            });
            let reset = LORE_CONTEXT
                .scope(
                    cancellable_test_execution(call),
                    reset::reset(
                        fixture.repository.clone(),
                        &fixture.write_token,
                        LoreArray::from_vec(vec![LoreString::from(&file)]),
                        LoreString::default(),
                        ResetOptions::default(),
                    ),
                )
                .await;
            cancel_while_waiting.await.expect("the cancel is made");

            assert!(matches!(reset, Err(ResetError::Cancelled(_))), "{reset:?}");
            assert_eq!(std::fs::read(&file).expect("read the file"), b"edited");
        })
        .await;
    }
}
