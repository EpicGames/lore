// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A new local repository, and the lock of its immutable store taken as another process takes it.

use lore::call::setup_execution;
use lore_revision::interface::LoreGlobalArgs;

/// A new local repository at `root`, as `lore repository create` leaves it.
pub(crate) async fn new_local_repository(root: &std::path::Path) {
    new_local_repository_of(
        root,
        lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
    )
    .await;
}

/// [`new_local_repository`] of the repository `id`.
pub(crate) async fn new_local_repository_of(
    root: &std::path::Path,
    id: lore_revision::lore::RepositoryId,
) {
    lore_base::runtime::LORE_CONTEXT
        .scope(setup_execution(LoreGlobalArgs::default(), None), async {
            let token = lore_revision::repository::RepositoryWriteToken::acquire(root).await;
            lore_revision::repository::create_local(
                root,
                &token,
                id,
                lore_base::types::Context::from(uuid::Uuid::now_v7()),
                lore_revision::branch::DEFAULT_DEFAULT_NAME.to_string(),
                lore_revision::repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("create a repository");
        })
        .await;
}

/// Takes the lock of the immutable store in the Lore directory of the instance at `root` through a
/// lock file of the test's own, as another process takes it, once whatever holds it lets go.
pub(crate) async fn hold_immutable_store_elsewhere(
    root: &std::path::Path,
) -> lore_base::fs::lock::FSLock {
    hold_immutable_store_in_elsewhere(&root.join(".lore")).await
}

/// [`hold_immutable_store_elsewhere`] for the immutable store `directory` holds, the Lore
/// directory of an instance or a shared store's directory.
pub(crate) async fn hold_immutable_store_in_elsewhere(
    directory: &std::path::Path,
) -> lore_base::fs::lock::FSLock {
    let lock = directory.join("immutable").join("lock");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        lore_base::fs::lock::FSLock::acquire_exact_path(&lock),
    )
    .await
    .expect("the instance's creation lets the store go")
    .expect("takes the store's lock")
}
