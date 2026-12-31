// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Every task spawn in the client crates, and whether the task is the call's or the library's.
//!
//! A call completes only once every task spawned under its context has ended, so a task that
//! outlives its call is spawned outside the call's context: under `outside_call`, or with a spawn
//! that takes no context. The scan finds each spawn by the form it is written in, and fails where
//! the source and the inventory below disagree, so a new spawn is classified before it lands.

use std::collections::BTreeMap;
use std::path::Path;

/// The crates whose spawns run under a C API call.
const CRATES: &[&str] = &[
    "lore",
    "lore-revision",
    "lore-storage",
    "lore-transport",
    "lore-base",
    "lore-io",
    "lore-credential",
    "lore-notification",
    "lore-fuse",
];

/// The spawns the scan finds, as written.
const SPAWNS: &[&str] = &[
    "lore_spawn!(",
    "lore_spawn_net!(",
    "lore_spawn_core!(",
    "lore_spawn_blocking!(",
    "lore_spawn_guarded!(",
    "lore_spawn_nocontext!(",
    "lore_spawn_net_nocontext!(",
    "lore_spawn_core_nocontext!(",
    "runtime_spawn_guarded(",
    "tokio::spawn(",
    "thread::spawn(",
    ".spawn_blocking(",
    "Builder::new()",
];

/// The calls a spawn can be written inside, which decide the context it spawns under.
const SCOPES: &[(&str, Form)] = &[
    ("outside_call(", Form::OutsideCall),
    ("past_completion(", Form::PastCompletion),
    ("sync_scope(", Form::SyncScope),
];

/// Where a spawn is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Form {
    /// Under the context of the code that spawns it.
    Direct,
    /// Inside `outside_call`, under the call's detached context.
    OutsideCall,
    /// Inside `past_completion`, under the call's context and outside its count of tasks.
    PastCompletion,
    /// Inside a `sync_scope` of a context the spawning code chose.
    SyncScope,
}

/// Whose a spawned task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// The call's: it ends before the code that spawns it returns, or soon after, and the call's
    /// completion waits for it.
    Call,
    /// The library's: it can outlive the call that spawns it, and runs outside the call's
    /// context.
    Library,
    /// The call's, going on after the call completes, outside the call's count of tasks: a
    /// notification subscription's delivery.
    PastCompletion,
}

use Owner::Call;
use Owner::Library;
use Owner::PastCompletion;

/// Every spawn site: the file, the function it is written in, the spawn, where it is written, how
/// many such sites the function holds, and whose the tasks are.
#[rustfmt::skip]
const INVENTORY: &[(&str, &str, &str, Form, usize, Owner)] = &[
    ("lore-base/src/allocator/reap.rs", "start_heap_reap", "Builder::new()", Form::Direct, 1, Library),
    ("lore-base/src/allocator/tracking.rs", "spawn_allocation_file_dump", "thread::spawn", Form::Direct, 1, Library),
    ("lore-base/src/runtime.rs", "runtime_flush_guarded_unless_cancelled", "runtime_spawn_guarded", Form::Direct, 1, Library),
    ("lore-base/src/runtime.rs", "runtime_shutdown_timeout", "Builder::new()", Form::Direct, 1, Library),
    ("lore-base/src/runtime.rs", "shutdown_block_on", "Builder::new()", Form::Direct, 1, Library),
    ("lore-base/src/test_util/child.rs", "start", "thread::spawn", Form::Direct, 1, Library),
    ("lore-base/src/test_util/own_process.rs", "run_in_child_forwarding", "thread::spawn", Form::Direct, 2, Library),
    ("lore-credential/src/token_store.rs", "secret_from_secure_store", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-credential/src/token_store.rs", "set_secret_in_store", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-fuse/src/dispatch.rs", "defer", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-fuse/src/mount.rs", "unmount_path_on_blocking_thread", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-fuse/src/session.rs", "spawn_worker", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-io/src/iocp.rs", "new", "Builder::new()", Form::Direct, 1, Library),
    ("lore-io/src/pool.rs", "run_on_own_thread", "Builder::new()", Form::Direct, 1, Library),
    ("lore-io/src/pool.rs", "spawn_worker_thread", "Builder::new()", Form::Direct, 1, Library),
    ("lore-io/src/uring.rs", "new", "Builder::new()", Form::Direct, 1, Library),
    ("lore-notification/src/client.rs", "subscribe", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-notification/src/client.rs", "subscribe_repository", "lore_spawn_net!", Form::PastCompletion, 1, PastCompletion),
    ("lore-revision/src/branch.rs", "create_at", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/branch.rs", "find_ancestor_walker", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch.rs", "list_output", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/branch.rs", "search_common_ancestor_from_merges", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/branch/diff.rs", "diff_following", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/branch/merge.rs", "apply_diff_grafts", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/merge.rs", "collect", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/merge.rs", "merge_file_metadata", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/merge.rs", "merge_into", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/push.rs", "handle_join_result", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/push.rs", "mark_present_durable", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/branch/push.rs", "push_fragments_within", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/branch/push.rs", "query_and_push_fragments", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/commit.rs", "commit_child", "lore_spawn!", Form::Direct, 4, Call),
    ("lore-revision/src/commit.rs", "commit_execute", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/commit.rs", "commit_roots", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/commit.rs", "commit_walks", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/commit.rs", "rehash_directory", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/dependency/resolve.rs", "transitive_closure", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/diff.rs", "diff_filesystem_paths_in", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/diff.rs", "diff_revision_paths", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/diff.rs", "validate_symbolic_links_between", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/diff.rs", "spawn", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/file/info.rs", "calculate_filtered_size_recurse", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/info.rs", "calculate_local_filtered_size_hash", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/file/info.rs", "info", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/info.rs", "local_size_subtree_dispatch", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/reset.rs", "purge_untracked_children", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/reset.rs", "reset_file_consume", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/reset.rs", "reset_walk_directory", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/reset.rs", "run_reset_pipeline", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/stage.rs", "route_and_resolve_targets", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/stage.rs", "spawn_target_walks", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/stage.rs", "stage_into_single_layer", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/stage.rs", "stage_merge_paths", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/file/unstage.rs", "unstage_each_path", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/find.rs", "spawn", "lore_spawn!", Form::SyncScope, 1, Call),
    ("lore-revision/src/fs/fuse/access_recorder.rs", "start", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/filesystem.rs", "mount_state", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/filesystem.rs", "new_writable_over", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/fs/fuse/fragment_cache.rs", "fetch_all", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/fragment_cache/prefetch.rs", "start_stream", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/listing.rs", "spawn_decision", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/mount.rs", "is_attached", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/mount.rs", "mount_with", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/mount_manager.rs", "remount_instance", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/mount_manager.rs", "remove_interrupted_clone", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/fs/fuse/notifications.rs", "start", "Builder::new()", Form::Direct, 1, Library),
    ("lore-revision/src/fs/fuse/read.rs", "start_readahead", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/fuse/write.rs", "stage_copy", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/clone.rs", "answer_between", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/clone.rs", "clone_through", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "content_source", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "directories_held", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "file_info", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "file_list_item_in_root", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "list_path_in_root", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "next_with_untracked", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/os/mod.rs", "write_node", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/prefetch.rs", "run", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/prefetch.rs", "start", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/prefetch.rs", "start_in_background", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/fs/realize.rs", "realize_change_modify_add", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/realize.rs", "realize_changes", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/fs/realize.rs", "realize_changes_merge", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/realize.rs", "realize_subtree_delete", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/realize.rs", "verify_filesystem_for_changes", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/swfs/absent_paths.rs", "schedule_save", "lore_spawn_guarded!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/fs/swfs/across_threads.rs", "answered_across_threads", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/swfs/across_threads.rs", "sorted_across_threads", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/fs/swfs/api_interface.rs", "call_blocking", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/swfs/mount_manager.rs", "close_all", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/fs/walk/walker.rs", "spawn_walker", "Builder::new()", Form::Direct, 1, Library),
    ("lore-revision/src/global/external_dir/locks.rs", "store_set", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/moving.rs", "blocking", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/moving.rs", "move_root", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "access_blocking", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "attempt_at_start", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "blocking", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "copy_faithfully", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "is_real_directory", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "load_marker", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "recover", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "recover_in_background", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "remove_leftovers", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/recovery.rs", "rename_root", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/redirect.rs", "place", "lore_spawn_blocking!", Form::Direct, 3, Call),
    ("lore-revision/src/global/external_dir/redirect.rs", "redirect_to", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/redirect.rs", "remove_durably", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/takeover.rs", "abandon", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/takeover.rs", "adopt", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/global/external_dir/takeover.rs", "refuse_nested", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/history.rs", "ask_remote", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/immutable.rs", "cache_through", "lore_spawn!", Form::Direct, 3, Call),
    ("lore-revision/src/instance.rs", "instance_clone_finish", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/instance.rs", "instance_clone_plan_with", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/instance.rs", "move_clone_into_place", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/instance.rs", "place_clone", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/instance.rs", "place_mount", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/instance.rs", "release_in_progress_lock", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/instance.rs", "remove_leftover_clones", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/lock/file/acquire.rs", "acquire_original", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/lock/file/release.rs", "unlock_original", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/lock/file/status.rs", "status_original", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/merge.rs", "merge3_text_in_operation", "lore_spawn!", Form::Direct, 3, Call),
    ("lore-revision/src/metadata/set.rs", "set_file", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/progress.rs", "start", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/projfs/serve.rs", "prefetch_files", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/projfs/serve.rs", "serve", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/protocol.rs", "lazy_shared_connect", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-revision/src/protocol.rs", "lazy_shared_connect", "lore_spawn_net!", Form::SyncScope, 1, Library),
    ("lore-revision/src/protocol.rs", "shared_connect", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/records.rs", "set_all", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/records.rs", "write_back", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/relay.rs", "counting", "lore_spawn_core_nocontext!", Form::Direct, 1, Library),
    ("lore-revision/src/repository.rs", "create_local", "lore_spawn_blocking!", Form::Direct, 2, Call),
    ("lore-revision/src/repository.rs", "keep_stores_alive", "lore_spawn!", Form::SyncScope, 1, Library),
    ("lore-revision/src/repository.rs", "try_spawn_post_command_flush", "lore_spawn_guarded!", Form::SyncScope, 1, Library),
    ("lore-revision/src/repository/clone.rs", "clone_execute", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "clone_in_path", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/clone.rs", "clone_into", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/clone.rs", "queue", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "spawn_clone_directory", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "spawn_clone_file", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "spawn_clone_link", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "spawn_fragment_cache", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone.rs", "warm_enter_mounted", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone/walkers.rs", "run", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/clone/walkers.rs", "spawn_item", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/clone/walkers.rs", "spawn_large", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/clone/walkers.rs", "walk_directory", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/prefetch.rs", "fetch_changed_blocks", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/prefetch.rs", "spawn_warm_block", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/prefetch.rs", "start", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/prefetch/command.rs", "fetch_every_file", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/prefetch/command.rs", "start", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/status.rs", "count_subtrees", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/status.rs", "report_staged_diffs", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/repository/status.rs", "resolve_scan_targets", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/status.rs", "scan_paths", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/store.rs", "immutable_query_address", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/repository/verify.rs", "verify_node_single", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/revision.rs", "merged_across", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/revision/deletions.rs", "walk_from_start", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/revision/restore.rs", "restore", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/revision/sync.rs", "sync", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/stage.rs", "stage_directory", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/stage.rs", "stage_from_parent_revision_in_operation", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/stage.rs", "stage_from_parent_state", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "collect_fragments", "lore_spawn!", Form::Direct, 11, Call),
    ("lore-revision/src/state.rs", "collect_name_fragments", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "collect_new_file_fragments", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "load_children_with_nametables", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "serialize_agreeing", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "serialize_file_metadata_blocks", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "serialize_node_blocks", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state.rs", "spawn_lookups", "lore_spawn!", Form::Direct, 3, Call),
    ("lore-revision/src/state.rs", "store", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/state.rs", "walk_hierarchy", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/diff.rs", "dispatch_subtree_diff", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/diff.rs", "find_sorted_children", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/state/node/discard.rs", "free_below", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/node/discard.rs", "walk_below", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/os_diff.rs", "diff_filesystem_new_excluded_dispatch", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/os_diff.rs", "diff_filesystem_subtree_dispatch", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/state/stream.rs", "spawn_walk", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/composite.rs", "copy_implementation", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/composite.rs", "get_implementation", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite.rs", "get_metadata_from_remotes", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite.rs", "next", "lore_spawn!", Form::OutsideCall, 2, Library),
    ("lore-revision/src/store/composite.rs", "obliterate", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite.rs", "put", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/composite.rs", "query", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite.rs", "replicate_put", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/composite.rs", "spawn_replica", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite.rs", "start_next", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore-revision/src/store/composite/replica_factory.rs", "make_replica_targets", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/composite/topology_refresh.rs", "new", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/store/mutable.rs", "migrate_initial_to_typed", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/store/seeder.rs", "do_seed_local_store", "Builder::new()", Form::Direct, 1, Library),
    ("lore-revision/src/store/seeder.rs", "do_seed_local_store", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/util/collect_stream.rs", "collect_stream_with_summary", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/util/config.rs", "save_strict", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore-revision/src/util/fan_out.rs", "create_shared_ancestors", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/util/fs.rs", "collect", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-revision/src/util/task_queue.rs", "new", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-revision/src/util/task_queue.rs", "start_observability_loop", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/chunker.rs", "start_read", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/defragment.rs", "defragment_pipeline", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/defragment.rs", "defragment_pipeline_leaves", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/defragment.rs", "fetch_ordered_from", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/defragment.rs", "fetch_resuming", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/defragment.rs", "fetch_unordered", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/defragment.rs", "read_defragment", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/defragment.rs", "spawn_fetch_and_write", "lore_spawn!", Form::Direct, 4, Call),
    ("lore-storage/src/defragment.rs", "walk_intermediate_level", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/defragment.rs", "write_to_file", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/defragment.rs", "write_unbuffered", "lore_spawn!", Form::Direct, 2, Call),
    ("lore-storage/src/fragment_engine.rs", "write_fragmented", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/fragment_engine.rs", "write_fragmented_from_file", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/fragment_engine.rs", "write_fragmentlist_impl", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "compact_packfiles_claiming", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "deserialize_all_buckets", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "drop", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-storage/src/local/immutable_store.rs", "evict_group_sized", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "flush_all", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "is_available", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "schedule_flush", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-storage/src/local/immutable_store.rs", "survey_groups", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "upgrade_global_packfiles", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store.rs", "write_bucket_of", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store/oodle_migration.rs", "flush_locked_group_to_end", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/immutable_store/oodle_migration.rs", "migrate_group", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/mutable_store.rs", "flush_all", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/mutable_store.rs", "list", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/mutable_store.rs", "schedule_flush", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-storage/src/local/mutable_store.rs", "survey_groups", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/store_lock.rs", "advance", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/local/store_lock.rs", "release_if_idle", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-storage/src/maintenance.rs", "fire", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-storage/src/maintenance.rs", "spawn_gc", "lore_spawn_nocontext!", Form::Direct, 2, Library),
    ("lore-storage/src/mutable_conformance.rs", "race_swaps", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/packstore.rs", "settle", "lore_spawn_guarded!", Form::OutsideCall, 1, Library),
    ("lore-storage/src/read.rs", "read_resolved_stream", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/read.rs", "stream_root", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/resume.rs", "finish", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/store_types.rs", "spawn", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/write.rs", "start_window_read", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-storage/src/write_tracker.rs", "spawn", "lore_spawn!", Form::Direct, 1, Call),
    ("lore-transport/src/auth/exchange.rs", "refresh_if_expired", "lore_spawn_guarded!", Form::Direct, 1, Call),
    ("lore-transport/src/auth/oidc/discovery.rs", "fetch_on_net_runtime", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-transport/src/auth/oidc/mod.rs", "on_net_runtime", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-transport/src/auth/ucs_auth.rs", "execute", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/connection.rs", "check_idle_connections", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/connection.rs", "close_idle_connections", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/connection.rs", "connect_impl", "lore_spawn_net!", Form::OutsideCall, 5, Library),
    ("lore-transport/src/connection.rs", "drop", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/grpc/mod.rs", "connect_to_endpoint", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-transport/src/grpc/mod.rs", "from_tokens", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/mod.rs", "new_for_custom_resource", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_copy_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_get_metadata_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_get_resolved_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_get_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_put_resolved_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/grpc/storage_client.rs", "spawn_put_stream", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/quic/client.rs", "push_stream", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/quic/net_runtime.rs", "spawn", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/quic/response_reader.rs", "new", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/quic/storage_service/sessions.rs", "rebind", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-transport/src/session.rs", "drop", "lore_spawn_net!", Form::OutsideCall, 1, Library),
    ("lore-transport/src/session.rs", "session_pool", "lore_spawn_net!", Form::Direct, 1, Call),
    ("lore-transport/src/test_util/lock_server.rs", "acquire", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/test_util/lock_server.rs", "serve", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/test_util/revision_server.rs", "serve", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore-transport/src/uds/mod.rs", "spawn_io", "lore_spawn_net_nocontext!", Form::Direct, 1, Library),
    ("lore/src/call_delegation.rs", "spawn_call", "lore_spawn_nocontext!", Form::Direct, 1, Library),
    ("lore/src/call_delegation.rs", "starts_a_service", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/log.rs", "init", "Builder::new()", Form::Direct, 1, Library),
    ("lore/src/remote/call.rs", "relay_events", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/call.rs", "run_service_call", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/call.rs", "run_service_stop", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/connection.rs", "handle_connection", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/remote/connection.rs", "handle_connection", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/connection.rs", "send_message", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/connection.rs", "serve_connection", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore/src/remote/connection.rs", "stop", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/occupy.rs", "claim", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/remote/occupy.rs", "serve", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore/src/remote/service_process.rs", "connect_attempt", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/remote/service_process.rs", "start_service", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/revision_graph/branch_list.rs", "build_records", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/add.rs", "apply_links", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/add.rs", "apply_wave", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/delete.rs", "delete_batch", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/delete.rs", "fan_out", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/mod.rs", "drain_in_parallel", "lore_spawn!", Form::OutsideCall, 1, Library),
    ("lore/src/revision_tree/modify.rs", "apply_pins", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/revision_tree/modify.rs", "rewrite_files", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/service.rs", "root_status", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/service/external_root.rs", "occupy_socket", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/service/external_root.rs", "take_exclusive_access", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/service/service_main.rs", "drop", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/service/service_main.rs", "service_main", "lore_spawn!", Form::Direct, 1, Call),
    ("lore/src/service/service_main.rs", "start_accept_loop", "Builder::new()", Form::Direct, 1, Call),
    ("lore/src/service/set_external_directory.rs", "probe_serving_executable", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/service/set_external_directory.rs", "set_external_directory", "lore_spawn_blocking!", Form::Direct, 1, Call),
    ("lore/src/storage/close.rs", "spawn_flush", "lore_spawn_guarded!", Form::SyncScope, 1, Library),
    ("lore/src/storage/mod.rs", "drain_in_parallel", "lore_spawn!", Form::Direct, 1, Call),
];

/// `text` with its comments and the contents of its string literals blanked, keeping offsets.
fn code_only(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut code = bytes.to_vec();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' {
                code[index] = b' ';
                index += 1;
            }
        } else if let Some(end) = bytes[index..]
            .starts_with(b"/*")
            .then(|| {
                text[index + 2..]
                    .find("*/")
                    .map_or(bytes.len(), |end| index + 2 + end + 2)
            })
            .or_else(|| raw_string_end(bytes, index))
        {
            for byte in &mut code[index..end] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
            index = end;
        } else if bytes[index] == b'"' {
            index += 1;
            while index < bytes.len() && bytes[index] != b'"' {
                let width = if bytes[index] == b'\\' { 2 } else { 1 };
                for byte in code.iter_mut().skip(index).take(width) {
                    *byte = b' ';
                }
                index += width;
            }
            index += 1;
        } else {
            index += 1;
        }
    }
    code
}

/// The offset past the raw string literal, `r"…"` or `r#"…"#` with a `b` or `c` prefix or none,
/// that starts at `at`, or `None` where none starts there.
fn raw_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    let is_word = |index: usize| bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_';
    let prefix = match bytes[at] {
        b'b' | b'c' if bytes.get(at + 1) == Some(&b'r') => 2,
        b'r' => 1,
        _ => return None,
    };
    if at > 0 && is_word(at - 1) {
        return None;
    }
    let hashes = bytes[at + prefix..]
        .iter()
        .take_while(|byte| **byte == b'#')
        .count();
    let open = at + prefix + hashes;
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut closing = vec![b'"'];
    closing.resize(1 + hashes, b'#');
    let end = bytes[open + 1..]
        .windows(closing.len())
        .position(|window| window == closing.as_slice())
        .map_or(bytes.len(), |offset| open + 1 + offset + closing.len());
    Some(end)
}

/// The offset past the bracket that closes the one opened just before `from`.
fn closing(code: &[u8], from: usize) -> usize {
    let mut depth = 1;
    let mut index = from;
    while depth > 0 && index < code.len() {
        match code[index] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    index
}

/// The offsets at which `needle` starts in `code`.
fn offsets<'a>(code: &'a [u8], needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let needle = needle.as_bytes();
    (0..code.len().saturating_sub(needle.len() - 1))
        .filter(move |&at| code[at..].starts_with(needle))
}

/// Whether the word that ends just before `at` is `word`, after whitespace.
fn word_before(code: &[u8], at: usize, word: &[u8]) -> bool {
    code[..at].trim_ascii_end().ends_with(word)
}

/// The spawns of one file, counted by function, spawn and form.
fn scan_file(text: &str, file: &str, found: &mut BTreeMap<(String, String, String, Form), usize>) {
    let code = &code_only(text);
    let macros: Vec<(usize, usize)> = offsets(code, "macro_rules!")
        .filter_map(|at| {
            let open = at + code[at..].iter().position(|&byte| byte == b'{')? + 1;
            Some((at, closing(code, open)))
        })
        .collect();
    let scopes: Vec<(usize, usize, Form)> = SCOPES
        .iter()
        .flat_map(|&(opening, form)| {
            offsets(code, opening).map(move |at| (at, closing(code, at + opening.len()), form))
        })
        .collect();
    let functions: Vec<(usize, String)> = offsets(code, "fn ")
        .filter(|&at| at == 0 || !code[at - 1].is_ascii_alphanumeric() && code[at - 1] != b'_')
        .filter_map(|at| {
            let name: String = code[at + 3..]
                .iter()
                .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
                .map(|&byte| byte as char)
                .collect();
            (!name.is_empty()).then_some((at, name))
        })
        .collect();
    for spawn in SPAWNS {
        for at in offsets(code, spawn) {
            if macros.iter().any(|&(start, end)| start <= at && at < end) {
                continue;
            }
            if *spawn == "Builder::new()" {
                let rest = &code[at..code.len().min(at + 400)];
                let spawns = offsets(rest, ".spawn").next().is_some();
                if !spawns || !word_before(code, at, b"thread::") {
                    continue;
                }
            }
            let function = functions
                .iter()
                .take_while(|(start, _)| *start < at)
                .last()
                .map_or("-", |(_, name)| name.as_str());
            let form = scopes
                .iter()
                .filter(|&&(start, end, _)| start < at && at < end)
                .max_by_key(|&&(start, _, _)| start)
                .map_or(Form::Direct, |&(_, _, form)| form);
            *found
                .entry((
                    file.to_string(),
                    function.to_string(),
                    spawn.trim_end_matches('(').to_string(),
                    form,
                ))
                .or_default() += 1;
        }
    }
}

/// Every `.rs` file below `directory`.
fn sources(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn every_spawn_in_the_client_crates_is_classified() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeMap::new();
    for crate_name in CRATES {
        let mut files = Vec::new();
        sources(&workspace.join(crate_name).join("src"), &mut files);
        for path in files {
            let text = std::fs::read_to_string(&path).expect("read a source file");
            let file = path
                .strip_prefix(&workspace)
                .expect("the file is in the workspace")
                .to_string_lossy()
                .replace('\\', "/");
            scan_file(&text, &file, &mut found);
        }
    }
    let listed: BTreeMap<_, _> = INVENTORY
        .iter()
        .map(|&(file, function, spawn, form, count, _)| {
            (
                (
                    file.to_string(),
                    function.to_string(),
                    spawn.to_string(),
                    form,
                ),
                count,
            )
        })
        .collect();
    let unlisted: Vec<_> = found
        .iter()
        .filter(|(site, count)| listed.get(*site) != Some(count))
        .collect();
    let gone: Vec<_> = listed
        .iter()
        .filter(|(site, count)| found.get(*site) != Some(count))
        .collect();
    assert!(
        unlisted.is_empty() && gone.is_empty(),
        "spawns not in the inventory: {unlisted:#?}\ninventory entries not in the source: {gone:#?}"
    );
}

#[test]
fn a_library_task_spawned_with_a_context_is_spawned_outside_the_call() {
    let propagating = [
        "lore_spawn!",
        "lore_spawn_net!",
        "lore_spawn_core!",
        "lore_spawn_blocking!",
        "lore_spawn_guarded!",
    ];
    for &(file, function, spawn, form, _, owner) in INVENTORY {
        if owner == Library && propagating.contains(&spawn) {
            assert!(
                matches!(form, Form::OutsideCall | Form::SyncScope),
                "{file}: {function} spawns a library task under the call's context"
            );
        }
        if owner == PastCompletion {
            assert_eq!(form, Form::PastCompletion, "{file}: {function}");
        }
        if form == Form::OutsideCall {
            assert_eq!(owner, Library, "{file}: {function}");
        }
    }
}
