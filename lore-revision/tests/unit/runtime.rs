// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod spawn_tests;

mod check_cancelled {
    use std::sync::Arc;

    use lore_base::error::Cancelled;
    use lore_base::lore_spawn;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::runtime::Cancellation;
    use lore_revision::runtime::check_cancelled;

    /// A client context, which nothing can cancel.
    fn client_execution() -> Arc<ExecutionContext> {
        Arc::new(ExecutionContext::new_client(
            LoreGlobalArgs::default(),
            lore_revision::relay::EventDispatcher::no_dispatch(),
        ))
    }

    fn context_with(token: &Cancellation) -> Arc<ExecutionContext> {
        Arc::new(
            ExecutionContext::new_server(
                LoreGlobalArgs::default(),
                lore_revision::relay::EventDispatcher::no_dispatch(),
                String::default(),
            )
            .with_cancellation(token.clone()),
        )
    }

    #[tokio::test]
    async fn passes_outside_any_context() {
        check_cancelled().expect("no context means nothing to cancel");
    }

    #[tokio::test]
    async fn passes_in_a_context_without_a_token() {
        LORE_CONTEXT
            .scope(client_execution(), async {
                check_cancelled().expect("a context without a token is never cancelled");
            })
            .await;
    }

    #[tokio::test]
    async fn fails_once_the_token_is_cancelled() {
        let token = Cancellation::new();
        LORE_CONTEXT
            .scope(context_with(&token), async {
                check_cancelled().expect("the token is not cancelled yet");
                token.cancel();
                let Cancelled = check_cancelled().expect_err("the token is cancelled");
            })
            .await;
    }

    #[tokio::test]
    async fn a_spawned_task_sees_its_spawner_cancelled() {
        let token = Cancellation::new();
        token.cancel();
        let result = LORE_CONTEXT
            .scope(context_with(&token), async {
                lore_spawn!(async { check_cancelled() })
                    .await
                    .expect("the task runs to its end")
            })
            .await;
        let Cancelled = result.expect_err("the task inherits the cancelled token");
    }
}

mod no_cancel {
    use std::sync::Arc;
    use std::time::Duration;

    use lore_base::error::Cancelled;
    use lore_base::lore_spawn;
    use lore_base::lore_spawn_blocking;
    use lore_base::runtime::LORE_CONTEXT;
    use lore_revision::interface::ExecutionContext;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::runtime::Cancellation;
    use lore_revision::runtime::CancellationCheck;
    use lore_revision::runtime::check_cancelled;
    use lore_revision::runtime::current_cancellation;
    use lore_revision::runtime::no_cancel;

    fn context_with(token: &Cancellation) -> Arc<ExecutionContext> {
        Arc::new(
            ExecutionContext::new_client(
                LoreGlobalArgs::default(),
                lore_revision::relay::EventDispatcher::no_dispatch(),
            )
            .with_cancellation(token.clone()),
        )
    }

    #[tokio::test]
    async fn a_check_under_the_guard_passes_in_the_call_and_its_tasks() {
        let token = Cancellation::new();
        token.cancel();
        LORE_CONTEXT
            .scope(context_with(&token), async {
                let loop_check = CancellationCheck::current();
                let guard = no_cancel();
                check_cancelled().expect("a check under the guard passes");
                loop_check
                    .check()
                    .expect("a loop's check under the guard passes");
                lore_spawn!(async { check_cancelled() })
                    .await
                    .expect("the task runs to its end")
                    .expect("a spawned task's check under the guard passes");
                lore_spawn_blocking!(check_cancelled)
                    .await
                    .expect("the task runs to its end")
                    .expect("a blocking task's check under the guard passes");
                drop(guard);
                let Cancelled = check_cancelled().expect_err("the guard is dropped");
                let Cancelled = loop_check.check().expect_err("the guard is dropped");
                let Cancelled = lore_spawn!(async { check_cancelled() })
                    .await
                    .expect("the task runs to its end")
                    .expect_err("a spawned task's check fails once the guard is dropped");
                let Cancelled = lore_spawn_blocking!(check_cancelled)
                    .await
                    .expect("the task runs to its end")
                    .expect_err("a blocking task's check fails once the guard is dropped");
            })
            .await;
    }

    #[tokio::test]
    async fn a_check_passes_until_every_nested_guard_is_dropped() {
        let token = Cancellation::new();
        token.cancel();
        LORE_CONTEXT
            .scope(context_with(&token), async {
                let outer = no_cancel();
                let inner = no_cancel();
                drop(inner);
                check_cancelled().expect("the outer guard is still held");
                drop(outer);
                let Cancelled = check_cancelled().expect_err("every guard is dropped");
            })
            .await;
    }

    #[tokio::test]
    async fn a_wait_under_the_guard_ends_once_the_guard_is_dropped() {
        let token = Cancellation::new();
        LORE_CONTEXT
            .scope(context_with(&token), async {
                let guard = no_cancel();
                let cancellation = current_cancellation().expect("the call can be cancelled");
                let waiting = lore_spawn!(async move { cancellation.cancelled().await });
                token.cancel();
                tokio::time::sleep(Duration::from_millis(10)).await;
                assert!(!waiting.is_finished(), "the wait goes on under the guard");
                drop(guard);
                tokio::time::timeout(Duration::from_secs(5), waiting)
                    .await
                    .expect("the wait ends once the guard is dropped")
                    .expect("the task runs to its end");
            })
            .await;
    }

    #[tokio::test]
    async fn the_guard_does_nothing_outside_a_call_that_can_be_cancelled() {
        drop(no_cancel());
        check_cancelled().expect("no context means nothing to cancel");
    }
}
