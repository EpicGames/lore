// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub use lore_base::cancellation::CancelOnDrop;
pub use lore_base::cancellation::Cancellation;
pub use lore_base::cancellation::CancellationCheck;
pub use lore_base::cancellation::CancellationWait;
pub use lore_base::cancellation::NoCancel;
pub use lore_base::cancellation::check_cancelled;
pub use lore_base::cancellation::current_cancellation;
pub use lore_base::cancellation::no_cancel;
pub use lore_base::cancellation::unless_cancelled;
pub use lore_base::runtime::LORE_CONTEXT;
pub use lore_base::runtime::runtime;

use crate::interface::ExecutionContext;
use crate::interface::WorkContext;

/// Get the `ExecutionContext` of the current call from the task-local. Panics if not set.
pub fn execution_context() -> std::sync::Arc<ExecutionContext> {
    try_execution_context().expect("ExecutionContext not set on LORE_CONTEXT")
}

/// Get the `ExecutionContext` of the current call if set, or `None`: the task-local itself, or
/// the call of the work context it holds.
pub fn try_execution_context() -> Option<std::sync::Arc<ExecutionContext>> {
    match lore_base::runtime::try_lore_context()?.downcast::<ExecutionContext>() {
        Ok(execution) => Some(execution),
        Err(context) => context.downcast_ref::<WorkContext>()?.call().cloned(),
    }
}

/// `context`, or none where an execution context is current at the call.
pub(crate) fn unless_current(
    context: Option<&std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Option<&std::sync::Arc<dyn std::any::Any + Send + Sync>> {
    context.filter(|_| LORE_CONTEXT.try_with(|_| ()).is_err())
}

/// Runs `work` under `context` unless one is current at the call ([`unless_current`]).
///
/// Not an `async fn`, which would hold `work` beside the scope that takes it: the future is the
/// scope or `work` itself.
#[cfg(target_os = "linux")]
#[lore_macro::test_pub]
pub(crate) fn scoped_in<F: std::future::Future>(
    context: Option<&std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    work: F,
) -> impl std::future::Future<Output = F::Output> {
    scope_or_run(unless_current(context), work)
}

/// Runs `work` under `context`, or as it is where `context` is none.
///
/// Not an `async fn`, which would hold `work` beside the scope that takes it: the future is the
/// scope or `work` itself.
pub(crate) fn scope_or_run<F: std::future::Future>(
    context: Option<&std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    work: F,
) -> impl std::future::Future<Output = F::Output> {
    match context {
        Some(context) => futures::future::Either::Left(lore_base::task_local::scope(
            &LORE_CONTEXT,
            context.clone(),
            work,
        )),
        None => futures::future::Either::Right(work),
    }
}
