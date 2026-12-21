// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that need a process of their own, as one test binary.
//!
//! Each starts with `lore_base::own_process!()`, which runs it in a child process of this binary
//! that runs it alone (`lore_base::test_util::own_process`). A module holds the tests of one
//! concern, and its documentation says what process-wide state or behaviour they need the process
//! for.

mod abandoned_loans;
mod branch_metadata_warning;
mod calls_after_shutdown;
mod close_flush_warning;
mod dispatch_runtime;
mod events;
mod ffi_error_events;
mod held_store_warning;
mod no_remote;
mod relay_failed_warning;
mod relay_sizing;
mod repository_flush_cancel;
mod service_api;
mod service_sizing;
mod shutdown;
mod shutdown_ends_calls_in_time;
mod shutdown_waits_for_calls;
mod shutdown_waits_for_cancelled_call_flush;
mod store_retention;
#[path = "../support/test_util.rs"]
mod test_util;
