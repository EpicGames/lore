// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::num::NonZeroU64;

use clap::Parser;
use lore::interface::LoreSharedStoreMode;
use lore::repository::LoreVfsType;
use lore_client::cli::LoreCli;
use lore_client::cli::LoreCommands;
use lore_client::commands::repository::RepositoryCloneArgs;
use lore_client::commands::repository::RepositoryCommands;
use lore_client::commands::repository::RepositoryRenameArgs;
use lore_client::commands::repository::VfsType;
use lore_client::commands::repository::shared_store_mode;

/// The clone arguments `args` parse to.
fn clone_args_of(args: &[&str]) -> RepositoryCloneArgs {
    match crate::client_main::command_of(args) {
        LoreCommands::Clone(clone) => clone,
        _ => panic!("{} is a clone", args.join(" ")),
    }
}

/// A prefetch takes a prefetch file or `--all`, and neither both nor none. `--shared-store-path`
/// names a store for `--url` alone, and `--branch` and `--revision` exclude each other.
#[test]
fn prefetch_takes_a_file_or_everything() {
    let prefetch = |args: &[&str]| {
        LoreCli::try_parse_from(["lore", "repository", "prefetch"].iter().chain(args))
    };
    assert!(prefetch(&["recording.txt"]).is_ok());
    assert!(prefetch(&["--all"]).is_ok());
    assert!(prefetch(&["--all", "--url", "lores://host/repo"]).is_ok());
    assert!(prefetch(&["recording.txt", "--branch", "main"]).is_ok());

    assert!(prefetch(&[]).is_err(), "neither a file nor --all");
    assert!(prefetch(&["recording.txt", "--all"]).is_err(), "both");
    assert!(
        prefetch(&["--all", "--shared-store-path", "stores"]).is_err(),
        "a store path without a URL"
    );
    assert!(
        prefetch(&["--all", "--branch", "main", "--revision", "main@1"]).is_err(),
        "a branch and a revision"
    );
}

/// `--max-capacity` and `--max-size` reach the clone's arguments, each is absent without its flag,
/// and 0 is refused, as `shared-store create` refuses it.
#[test]
fn clone_parses_the_store_limits() {
    let given = clone_args_of(&[
        "lore",
        "clone",
        "lores://host/repo",
        "--max-capacity",
        "50000000",
        "--max-size",
        "1099511627776",
    ]);
    assert_eq!(given.max_capacity.map(NonZeroU64::get), Some(50_000_000));
    assert_eq!(given.max_size.map(NonZeroU64::get), Some(1 << 40));

    let absent = clone_args_of(&["lore", "clone", "lores://host/repo"]);
    assert_eq!(absent.max_capacity, None);
    assert_eq!(absent.max_size, None);

    for flag in ["--max-capacity", "--max-size"] {
        assert!(
            LoreCli::try_parse_from(["lore", "clone", "lores://host/repo", flag, "0"]).is_err(),
            "{flag} 0 is refused"
        );
    }
}

fn rename_args_of(args: &[&str]) -> RepositoryRenameArgs {
    match crate::client_main::command_of(args) {
        LoreCommands::Repository(repository) => match repository.command {
            RepositoryCommands::Rename(rename) => rename,
            _ => panic!("{} is a rename", args.join(" ")),
        },
        _ => panic!("{} is a repository command", args.join(" ")),
    }
}

#[test]
fn rename_parses_the_name_and_an_optional_url() {
    let with_url = rename_args_of(&[
        "lore",
        "repository",
        "rename",
        "lores://host/old",
        "--name",
        "new",
    ]);
    assert_eq!(with_url.name, "new");
    assert_eq!(with_url.url.as_deref(), Some("lores://host/old"));

    let name_first = rename_args_of(&["lore", "repository", "rename", "--name", "new", "old"]);
    assert_eq!(name_first.name, "new");
    assert_eq!(name_first.url.as_deref(), Some("old"));

    let without_url = rename_args_of(&["lore", "repository", "rename", "--name", "new"]);
    assert_eq!(without_url.name, "new");
    assert_eq!(without_url.url, None);
}

/// An empty URL is refused rather than read as no URL, which would rename the current instance's
/// repository.
#[test]
fn rename_refuses_an_empty_url() {
    let refused = LoreCli::try_parse_from(["lore", "repository", "rename", "--name", "new", ""])
        .err()
        .expect("an empty URL is refused");
    assert_eq!(refused.kind(), clap::error::ErrorKind::InvalidValue);
}

#[test]
fn rename_requires_a_name() {
    for args in [
        &["lore", "repository", "rename"][..],
        &["lore", "repository", "rename", "lores://host/old"][..],
    ] {
        let refused = LoreCli::try_parse_from(args)
            .err()
            .unwrap_or_else(|| panic!("{} is refused", args.join(" ")));
        assert_eq!(
            refused.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }
}

#[test]
fn cli_vfs_fuse_maps_to_lore_fuse() {
    assert_eq!(VfsType::Fuse.to_lore(), LoreVfsType::Fuse);
}

/// `--shared-store-path` places a shared store, so it needs one: `--use-shared-store`, or a
/// `--vfs` that makes a virtual file system. With neither, an explicit `--vfs none` included, the
/// path would be ignored, so it is refused as clap refuses a missing argument.
#[test]
fn a_shared_store_path_needs_a_shared_store() {
    let refused = shared_store_mode(false, VfsType::None, true)
        .expect_err("a path with no shared store to place is refused");
    assert_eq!(
        refused.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );
    assert_eq!(refused.exit_code(), 2);

    let accepted = [
        (true, VfsType::None, LoreSharedStoreMode::Enabled),
        (false, VfsType::Fuse, LoreSharedStoreMode::Inherit),
        (false, VfsType::Swfs, LoreSharedStoreMode::Inherit),
    ];
    for (use_shared_store, vfs, mode) in accepted {
        let given = shared_store_mode(use_shared_store, vfs, true)
            .expect("a path with a shared store to place is accepted");
        assert_eq!(
            given,
            mode,
            "--use-shared-store {use_shared_store}, {:?}",
            vfs.to_lore()
        );
    }
    assert_eq!(
        shared_store_mode(false, VfsType::None, false).expect("no path, nothing to place"),
        LoreSharedStoreMode::Inherit
    );
}
