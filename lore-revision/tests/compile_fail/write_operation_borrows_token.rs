// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_revision::fs::filesystem_provider::FsError;
use lore_revision::fs::filesystem_provider::with_write_operation;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;

// `with_write_operation` returns a future that borrows the write token for as long as the future
// exists. Dropping the token before awaiting the future must fail to compile. Otherwise,
// dropping the token would release its per-path lock while the operation writes and finalizes.
async fn token_dropped_before_the_operation_runs(
    repository: &RepositoryContext,
    token: RepositoryWriteToken,
) {
    let run = with_write_operation(repository, &token, async |_operation| Ok::<_, FsError>(()));
    drop(token);
    let _ = run.await;
}

fn main() {}
