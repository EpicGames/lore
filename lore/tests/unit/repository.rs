// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore::interface::LoreString;
use lore::repository::LoreRepositoryDeleteArgs;
use lore::repository::LoreRepositoryInfoArgs;
use lore::repository::LoreRepositoryRenameArgs;
use lore_base::error::NoRemote;
use lore_base::error::RepositoryNotFound;
use lore_error_set::FfiError;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository::VfsType;

#[cfg(any(target_os = "linux", target_family = "windows"))]
#[test]
fn lore_vfs_type_default_maps_to_fuse_on_linux_and_swfs_on_windows() {
    let config = lore::repository::LoreVfsType::Default.to_config();
    #[cfg(target_os = "linux")]
    assert!(
        config.vfs_type == VfsType::Fuse,
        "Default should map to Fuse on Linux"
    );
    #[cfg(target_family = "windows")]
    assert!(
        config.vfs_type == VfsType::Swfs,
        "Default should map to Swfs on Windows"
    );
}

#[test]
fn lore_vfs_type_fuse_maps_to_config_fuse() {
    let config = lore::repository::LoreVfsType::Fuse.to_config();
    assert_eq!(config.vfs_type, VfsType::Fuse);
}

/// The C API refuses a repository delete or rename under `--offline` with `NoRemote`, before
/// it reaches the remote. The remote is unreachable, so an attempt to connect would report
/// another code.
#[tokio::test(flavor = "multi_thread")]
async fn offline_delete_and_rename_are_no_remote() {
    const UNREACHABLE: &str = "lore://127.0.0.1:1/project";
    let dir = lore_base::test_util::TempDir::new("lore-offline-delete-and-rename-");
    let globals = || LoreGlobalArgs {
        repository_path: dir.path().into(),
        offline: 1,
        ..Default::default()
    };

    let deleted = lore::repository::delete(
        globals(),
        LoreRepositoryDeleteArgs {
            repository_url: LoreString::from(UNREACHABLE),
        },
        None,
    )
    .await;
    let renamed = lore::repository::rename(
        globals(),
        LoreRepositoryRenameArgs {
            repository_url: LoreString::from(UNREACHABLE),
            name: LoreString::from("renamed"),
        },
        None,
    )
    .await;

    assert_eq!(deleted, NoRemote.ffi_code(), "delete");
    assert_eq!(renamed, NoRemote.ffi_code(), "rename");
}

#[tokio::test(flavor = "multi_thread")]
async fn info_outside_a_repository_is_repository_not_found() {
    let dir = lore_base::test_util::TempDir::new("lore-info-outside-a-repository-");
    let expected = RepositoryNotFound {
        repository: String::new(),
    }
    .ffi_code();

    for (local, url) in [(0, ""), (1, ""), (1, "lores://host/repo")] {
        let status = lore::repository::info(
            LoreGlobalArgs {
                repository_path: dir.path().into(),
                local,
                ..Default::default()
            },
            LoreRepositoryInfoArgs {
                repository_url: url.into(),
            },
            None,
        )
        .await;

        assert_eq!(status, expected, "local {local}, url {url:?}");
    }
}
