// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that need a process of their own, as one test binary.
//!
//! Each starts with `lore_base::own_process!()`, which runs it in a child process of this binary
//! that runs it alone (`lore_base::test_util::own_process`). A module holds the tests of one
//! concern, and its documentation says what process-wide state or behaviour they need the process
//! for.

mod association_retry_metrics;
mod aws_env;
#[path = "../unit/store/fake.rs"]
#[allow(
    dead_code,
    reason = "the unit binary's fake services, of which this binary uses a part"
)]
mod fake;
mod instance_region;

mod store {
    /// Creates an execution context for `user_id` for use with the fake's stores. The context
    /// dispatches no events.
    pub fn setup_execution(
        user_id: String,
    ) -> std::sync::Arc<lore_revision::interface::ExecutionContext> {
        std::sync::Arc::new(lore_revision::interface::ExecutionContext::new_server(
            lore_revision::interface::LoreGlobalArgs::default(),
            lore_revision::relay::EventDispatcher::no_dispatch(),
            user_id,
        ))
    }
}
#[path = "../unit/aws/test_server.rs"]
#[allow(
    dead_code,
    reason = "the unit binary's stub service, of which this binary uses a part"
)]
mod test_server;
