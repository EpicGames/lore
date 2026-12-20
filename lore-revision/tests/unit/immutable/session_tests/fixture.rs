// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::future::Future;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;
use lore_transport::ProtocolError;
use lore_transport::StorageSession;

/// Build and run the future `body` returns under an execution context, which is where the
/// correlation id a session is attributed to comes from. The future is built inside the
/// context, as a wrapper resolves its session when built.
pub(crate) async fn under_execution_context<F: Future>(body: impl FnOnce() -> F) -> F::Output {
    under_globals(LoreGlobalArgs::default(), body).await
}

/// [`under_execution_context`] with the command's `globals`.
pub(crate) async fn under_globals<F: Future>(
    globals: LoreGlobalArgs,
    body: impl FnOnce() -> F,
) -> F::Output {
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::no_dispatch(),
    ));
    LORE_CONTEXT
        .scope(execution, async move { body().await })
        .await
}

/// A session whose start the remote refuses with `refusal`, so every request on it fails with it.
pub(crate) fn refusing_session(refusal: ProtocolError) -> Arc<StorageSession> {
    Arc::new(StorageSession::pending(move || {
        let refusal = refusal.clone();
        async move { Err(refusal) }
    }))
}
