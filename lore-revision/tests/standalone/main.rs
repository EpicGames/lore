// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests that need a process of their own, as one test binary.
//!
//! Each starts with `lore_base::own_process!()`, which runs it in a child process of this binary
//! that runs it alone (`lore_base::test_util::own_process`). A module holds the tests of one
//! concern, and its documentation says what process-wide state or behaviour they need the process
//! for. The shared fixtures in `../support/` are declared here once, as the modules name them
//! (`crate::helper`).
//!
//! The tests that mount SWFS take `#[serial_test::serial(swfs_mount)]`, so they mount one at a
//! time: the `EpicVFS` driver has 256 mount slots, shared by every process on the machine, and
//! refuses one more (error 1450), parking the process that asked.

#[cfg(target_os = "linux")]
#[path = "../support/bench_stats.rs"]
mod bench_stats;
mod caught_up_bench;
mod diff_walk_bench;
mod filter_bench;
mod filter_descend_bench;
mod filter_walk_bench;
#[path = "../support/filter_workload.rs"]
mod filter_workload;
mod fuse_allocations;
#[cfg(target_os = "linux")]
#[path = "../support/fuse_fixture.rs"]
mod fuse_fixture;
mod fuse_lookup_latency;
mod fuse_mount;
#[cfg(target_os = "linux")]
#[path = "../support/fuse_service.rs"]
mod fuse_service;
#[cfg(target_os = "linux")]
#[path = "../support/fuse_test_util.rs"]
mod fuse_test_util;
#[path = "../support/helper.rs"]
mod helper;
mod instance_delete_swfs_guard;
mod lock_scale_bench;
mod path_allocations;
mod reset_file_permits;
mod reset_purge_tasks;
mod resolve_one_side;
mod stage_dirty_steps;
mod state;
mod swfs_external_root;
mod swfs_freeze;
#[cfg(all(windows, target_arch = "x86_64"))]
#[path = "../support/swfs_mount_fixture.rs"]
mod swfs_mount_fixture;
mod swfs_read_batches;
mod swfs_read_errors;
mod task_queue;
mod token_store;
mod tree_walk_slow_down;
mod walk_hops;
#[cfg(target_os = "linux")]
#[path = "../support/xorshift.rs"]
mod xorshift;
