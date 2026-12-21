// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that need a process of their own, as one test binary.
//!
//! Each starts with `lore_base::own_process!()`, which runs it in a child process of this binary
//! that runs it alone (`lore_base::test_util::own_process`). A module holds the tests of one
//! concern, and its documentation says what process-wide state or behaviour they need the process
//! for.

mod configured_io_threads;
mod default_runtime;
mod guarded_flush_cancel;
mod heap_reap;
mod limited_runtime;
#[cfg(target_family = "windows")]
mod local_app_data;
mod log_rotate_utc;
#[path = "../support/observer.rs"]
mod observer;
/// The report the runtime tests print, shared by `default_runtime` and `serving_runtime`.
#[path = "../support/report.rs"]
mod report;
mod runtime_shutdown;
mod serving_runtime;
mod serving_runtime_shared_timer;
mod stamp;
mod task_lifecycle_observer;
mod task_spawn_location;
/// The timer checks of the runtime tests, shared with the unit tests.
#[path = "../support/timer.rs"]
mod timer;
