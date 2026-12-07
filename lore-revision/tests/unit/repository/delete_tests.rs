// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Coverage for the checks [`delete`] makes before it reaches the remote.
use lore_base::runtime::LORE_CONTEXT;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::delete::delete;

use super::test_helpers::instance;
use super::test_helpers::path;
use crate::helper::test_execution_with;

/// With `--offline` a delete is refused as `NoRemote` before it reaches the remote, for a URL and
/// for a name on the remote of the instance. The remote is unreachable, so an attempt to connect
/// would fail with another error.
#[tokio::test]
async fn an_offline_delete_is_refused_before_the_remote() {
    let dir = instance(
        "an-offline-delete-is-refused-before-the-remote-",
        Some("lore://127.0.0.1:1"),
    );
    let globals = LoreGlobalArgs {
        repository_path: path(&dir).into(),
        offline: 1,
        ..Default::default()
    };

    LORE_CONTEXT
        .scope(test_execution_with(globals), async {
            for repository_url in ["lore://127.0.0.1:1/project", "project"] {
                let error = delete(repository_url, "")
                    .await
                    .expect_err("an offline delete is refused");

                assert!(error.is_no_remote(), "{repository_url:?}: {error:?}");
            }
        })
        .await;
}
