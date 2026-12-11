// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::VfsConfig;
use lore_revision::repository::create::CreateError;
use lore_revision::repository::create::CreateOptions;
use lore_revision::repository::create::create_boxed;

use crate::fs::filesystem_provider::test_execution_with;

async fn create_in(
    dir: &TempDir,
    repository_url: &str,
    globals: LoreGlobalArgs,
) -> Result<(), CreateError> {
    let options = CreateOptions {
        id: None,
        description: None,
        shared_store_options: None,
        vfs_options: VfsConfig::default(),
    };
    LORE_CONTEXT
        .scope(
            test_execution_with(globals),
            create_boxed(repository_url, dir.path(), options),
        )
        .await
}

fn assert_invalid_arguments(result: &Result<(), CreateError>, case: &str) {
    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.is_invalid_arguments()),
        "{case}: {result:?}"
    );
}

#[tokio::test]
async fn an_invalid_directory_name_is_invalid_arguments() {
    let dir = TempDir::new("local!x-");
    let result = create_in(&dir, "", LoreGlobalArgs::default().set_offline()).await;
    assert_invalid_arguments(&result, "directory name");
}

#[tokio::test]
async fn an_invalid_offline_name_is_invalid_arguments() {
    for name in ["local?draft", "local!x"] {
        let dir = TempDir::new("an-invalid-offline-name-");
        let result = create_in(&dir, name, LoreGlobalArgs::default().set_offline()).await;
        assert_invalid_arguments(&result, name);
    }
}

#[tokio::test]
async fn a_url_with_an_invalid_name_is_invalid_arguments() {
    let dir = TempDir::new("a-url-with-an-invalid-name-");
    let result = create_in(&dir, "lores://host/.hidden", LoreGlobalArgs::default()).await;
    assert_invalid_arguments(&result, "lores://host/.hidden");
}
