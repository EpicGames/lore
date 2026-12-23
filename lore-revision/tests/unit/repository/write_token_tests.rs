// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)]

//! Regression coverage for `clone --no-tracking`: a `NoStore` context that
//! attaches the outer `Client` write token (held by clone for cross-thread
//! exclusion on the destination path) must grant write capability via
//! `try_write_mutable_store`. Without this, `branch::create`'s internal
//! writes (`create_record`'s metadata swap, `claim_name`, `store_latest`)
//! fail with `WriteRequired`.
use std::sync::Arc;

use lore_base::error::NoRemote;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::LockSharing;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::repository::get_or_create_repository_lock;
use lore_revision::test_util::context_built;
use lore_storage::local::store_lock::StoreHold;
use lore_transport::ProtocolError;

use crate::helper::default_repository_creation_args;

async fn in_memory_context() -> Arc<RepositoryContext> {
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    Arc::new(RepositoryContext::new(default_repository_creation_args(
        immutable, mutable,
    )))
}

/// A `NoStore` context with a `Client` write token attached must grant
/// write capability. This is the path `clone --no-tracking` takes: it
/// holds the per-path mutex via the outer Client token (clone.rs:877)
/// and shares siblings to every constructed context.
#[tokio::test]
async fn no_store_context_with_client_token_grants_write_capability() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-write-token-test-");
    let token = RepositoryWriteToken::acquire(&temp_dir).await;
    let ctx = in_memory_context().await;
    let with_token = Arc::new(
        Arc::try_unwrap(ctx)
            .expect("sole owner")
            .with_write_token(token),
    );
    assert!(
        with_token.try_write_mutable_store().is_some(),
        "context with Client token should expose a write handle"
    );
}

/// Without an attached token, an in-memory context is read-only — confirms
/// that `repository_call_no_store` callers (e.g. `config_get`) keep their
/// fail-loud behavior on accidental writes.
#[tokio::test]
async fn no_token_means_no_write_capability() {
    let ctx = in_memory_context().await;
    assert!(
        ctx.try_write_mutable_store().is_none(),
        "context without a token must not expose a write handle"
    );
}

/// A context without command locks holds no write token, so once the context it came from is
/// gone a later command takes the token while the copy lives. It holds another filesystem provider
/// and keeps the settings of the context it came from.
#[tokio::test]
async fn a_context_without_command_locks_holds_no_write_token() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-write-token-test-");
    let token = RepositoryWriteToken::acquire(&temp_dir).await;
    let ctx = Arc::try_unwrap(in_memory_context().await)
        .expect("sole owner")
        .with_write_token(token);
    ctx.set_direct_file_write(true);
    let provider = ctx.file_system();

    let unlocked = ctx.without_command_locks();
    drop(ctx);

    assert!(unlocked.try_write_token().is_none());
    let _later = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        RepositoryWriteToken::acquire(&temp_dir),
    )
    .await
    .expect("a later command takes the token while the copy lives");
    assert!(!Arc::ptr_eq(&unlocked.file_system(), &provider));
    assert!(unlocked.direct_file_write(), "the settings come along");
}

/// A context without command locks holds no reference to the repository lock: once the context it
/// came from is gone, the lock is released while the copy lives, and taken again at once.
#[tokio::test]
async fn a_context_without_command_locks_holds_no_repository_lock() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-repository-lock-test-");
    let dot_path = temp_dir.path().to_path_buf();
    let (lock, stores) = get_or_create_repository_lock(
        dot_path.clone(),
        StoreHold::default(),
        true,
        LockSharing::Shared,
    )
    .await
    .expect("the repository lock is taken");
    let held = Arc::downgrade(&lock);
    let ctx = Arc::try_unwrap(in_memory_context().await)
        .expect("sole owner")
        .with_repository_lock(lock, stores);

    let unlocked = ctx.without_command_locks();
    drop(ctx);

    assert!(held.upgrade().is_none(), "the copy holds the lock");
    let _later = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        get_or_create_repository_lock(dot_path, StoreHold::default(), true, LockSharing::Shared),
    )
    .await
    .expect("a later command takes the lock while the copy lives")
    .expect("the repository lock is taken again");
    drop(unlocked);
}

/// A context for the repository a layer or a link mounts holds a write token of the same authority
/// where the context it is built from holds one, and holds none where that context holds none.
/// Each is checked from a parent whose remote is settled and from one whose connect has not run,
/// the two ways [`RepositoryContext::to_layer_context`] and [`RepositoryContext::to_link_context`]
/// build it.
#[tokio::test]
async fn a_layer_or_link_context_holds_a_write_token_where_the_context_it_is_built_from_does() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-write-token-mounted-");
    let token = RepositoryWriteToken::acquire(&temp_dir).await;
    let pending = || {
        RemoteState::Pending(futures::FutureExt::shared(futures::FutureExt::boxed(
            async { Err(ProtocolError::from(NoRemote)) },
        )))
    };
    let parents = [
        (
            "settled, writable",
            true,
            context_built(RemoteState::Offline, |context| {
                context.with_write_token(token.share())
            })
            .await,
        ),
        (
            "connecting, writable",
            true,
            context_built(pending(), |context| context.with_write_token(token.share())).await,
        ),
        (
            "settled, read-only",
            false,
            context_built(RemoteState::Offline, |context| context).await,
        ),
        (
            "connecting, read-only",
            false,
            context_built(pending(), |context| context).await,
        ),
    ];
    let mounted = RepositoryId::from(uuid::Uuid::now_v7());

    for (parent_kind, writable, parent) in parents {
        assert_eq!(
            parent.try_write_token().is_some(),
            writable,
            "a {parent_kind} parent"
        );
        let layer = parent.to_layer_context(mounted).await;
        let link = parent.to_link_context(mounted).await;
        for (child_kind, child) in [("layer", &layer), ("link", &link)] {
            let held = child.try_write_token();
            if writable {
                assert!(
                    held.is_some_and(|held| held.is_same_authority(&token)),
                    "the {child_kind} context of a {parent_kind} parent"
                );
            } else {
                assert!(
                    held.is_none(),
                    "the {child_kind} context of a {parent_kind} parent"
                );
            }
        }
    }
}

/// Trying for the write token takes nothing while another command holds it, and takes it once
/// that command lets it go.
#[tokio::test]
async fn trying_for_a_write_token_another_command_holds_takes_nothing() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-write-token-try-");
    let held = RepositoryWriteToken::acquire(&temp_dir).await;

    assert!(
        RepositoryWriteToken::try_acquire(&temp_dir).is_none(),
        "a held write token is not taken"
    );
    drop(held);
    let taken = RepositoryWriteToken::try_acquire(&temp_dir);
    assert!(taken.is_some(), "a free write token is taken");
    assert!(
        RepositoryWriteToken::try_acquire(&temp_dir).is_none(),
        "and held by the token taken"
    );
}

struct ServerMarker;
impl lore_revision::repository::ServerContext for ServerMarker {}

/// A client token and its shares have the same authority. No other token has that authority,
/// including a token for another path. A server or in-memory token has the same authority as
/// every token of its kind and no token of another kind.
#[tokio::test]
async fn a_write_token_is_the_same_authority_as_its_shares_and_its_kind_alone() {
    let temp_dir = lore_base::test_util::TempDir::new("lore-write-token-same-");
    let other_dir = lore_base::test_util::TempDir::new("lore-write-token-other-");
    let client = RepositoryWriteToken::acquire(&temp_dir).await;
    let share = client.share();
    let other_path = RepositoryWriteToken::acquire(&other_dir).await;
    let server = RepositoryWriteToken::server(&ServerMarker);
    let in_memory = crate::helper::in_memory::token();

    assert!(client.is_same_authority(&share), "a share");
    assert!(share.is_same_authority(&client), "the token a share is of");
    assert!(
        !client.is_same_authority(&other_path),
        "a token of another path"
    );
    assert!(!client.is_same_authority(&server), "a server token");
    assert!(!client.is_same_authority(&in_memory), "an in-memory token");
    assert!(
        server.is_same_authority(&RepositoryWriteToken::server(&ServerMarker)),
        "another server token"
    );
    assert!(
        in_memory.is_same_authority(&crate::helper::in_memory::token()),
        "another in-memory token"
    );
    assert!(
        !server.is_same_authority(&in_memory),
        "server and in-memory"
    );
    assert!(!server.is_same_authority(&client), "server and client");
    assert!(
        !in_memory.is_same_authority(&client),
        "in-memory and client"
    );
}
