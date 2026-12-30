// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The globals of a call, committing the working tree, naming a test remote, and waiting for a
//! condition.

use std::sync::Arc;

use lore::interface::LoreArray;
use lore::interface::LoreString;
use lore_revision::interface::LoreGlobalArgs;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::held_protocol::register_scheme;

/// The globals of an offline call on the instance at `root`.
pub(crate) fn globals_at(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        offline: 1,
        ..LoreGlobalArgs::default()
    }
}

/// [`globals_at`] for a call that carries `token`.
pub(crate) fn globals_with_token(root: &std::path::Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        cancel_token: token,
        ..globals_at(root)
    }
}

/// Stages every change under `root` and commits it with `message`.
pub(crate) async fn stage_and_commit(root: &std::path::Path, message: &str) {
    stage_and_commit_with(globals_at(root), message).await;
}

/// [`stage_and_commit`] on the instance `globals` names, with `globals`.
pub(crate) async fn stage_and_commit_with(globals: LoreGlobalArgs, message: &str) {
    let staged = lore::file::stage(
        globals.clone(),
        lore::file::LoreFileStageArgs {
            paths: LoreArray::from(vec![LoreString::from_str(".")].into_boxed_slice()),
            case_change: 0,
            scan: 1,
        },
        None,
    )
    .await;
    assert_eq!(staged, 0, "stage the files");
    let committed = lore::revision::commit(
        globals,
        lore::revision::LoreRevisionCommitArgs {
            message: message.into(),
            link: LoreString::default(),
            link_paths: LoreArray::default(),
            link_messages: LoreArray::default(),
            layer: LoreString::default(),
            layer_paths: LoreArray::default(),
            layer_messages: LoreArray::default(),
            metadata_keys: LoreArray::default(),
            metadata_values: LoreArray::default(),
            metadata_formats: LoreArray::default(),
        },
        None,
    )
    .await;
    assert_eq!(committed, 0, "commit the files");
}

/// Waits for `condition` for up to ten seconds, answering whether it came to hold.
pub(crate) async fn until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !condition() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    true
}

/// The globals of a call on the instance at `root` carrying `token`, online, acting as an
/// identity of its own, so that it opens the instance without connecting first.
pub(crate) fn online_globals_with_token(root: &std::path::Path, token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 0,
        identity: LoreString::from_str("test-identity"),
        ..globals_with_token(root, token)
    }
}

/// Names `remote` as the remote of the instance at `root`, under a scheme of its own.
pub(crate) fn name_the_remote(root: &std::path::Path, remote: Arc<HeldProtocol>) {
    let scheme = register_scheme(remote);
    name_the_remote_at(root, &format!("{scheme}://remote.invalid"));
}

/// Names the remote at `url` as the remote of the instance at `root`, in place of any it names.
pub(crate) fn name_the_remote_at(root: &std::path::Path, url: &str) {
    let config = root.join(".lore").join("config.toml");
    let held = std::fs::read_to_string(&config).expect("read the config");
    let rest: String = held
        .lines()
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(key, _)| key.trim() != "remote_url")
        })
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&config, format!("remote_url = \"{url}\"\n{rest}")).expect("name the remote");
}
