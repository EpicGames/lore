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
