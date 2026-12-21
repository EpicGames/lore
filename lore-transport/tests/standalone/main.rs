// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that need a process of their own, as one test binary.
//!
//! Each starts with `lore_base::own_process!()`, which runs it in a child process of this binary
//! that runs it alone (`lore_base::test_util::own_process`). A module holds the tests of one
//! concern, and its documentation says what process-wide state or behaviour they need the process
//! for.

mod branch_list_throttle_warning;
mod congestion_algorithm_env;
mod discovery_cache;
mod drop_connections;
mod idle_connections;
mod tcp_zero_linger;
mod tls_roots;
mod uds_route;
mod uds_sigpipe;
