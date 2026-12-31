// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_macro::LoreArgs;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lock::file::acquire::AcquireOptions;
pub use lore_revision::lock::file::acquire::LoreLockFileNotAcquiredEventData;
pub use lore_revision::lock::file::acquire::LoreLockFileNotAcquiredReason;
use lore_revision::lock::file::query::QueryOptions;
use lore_revision::lock::file::release::ReleaseOptions;
use lore_revision::lock::file::renew::RenewOptions;
use lore_revision::lock::file::status::StatusOptions;

use crate::call::armed;
use crate::call::repository_call_read;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreString;

/// Arguments for acquiring file locks on the given paths for a branch.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(file_acquire_local)]
pub struct LoreLockFileAcquireArgs {
    /// Paths to acquire locks on
    pub paths: LoreArray<LoreString>,
    /// Branch the locks are acquired on; empty for the current branch
    pub branch: LoreString,
    /// `1` to confirm the locks the causal lock service grants in each part when it denies others,
    /// and run every part, rather than take none of a part with a denial and stop; `0` otherwise.
    /// The original lock service ignores it
    pub partial: u8,
    /// `1` to ask the causal lock service for a lock the caught-up check can't place, which only a
    /// repository `Owner` or `Admin` is granted; `0` otherwise. The original lock service ignores
    /// it
    pub override_indeterminate: u8,
    /// User, by name or ID, the locks are held for; empty for the caller. Needs a repository
    /// `Owner` or `Admin`
    pub owner: LoreString,
    /// Branch, by name or ID, in the same scope, whose locks for the caller move to `branch`: those
    /// on `paths`, or every one it holds in the repository where `paths` is empty; empty to move
    /// none. A path it holds no lock on is acquired, and where `paths` is empty no new lock is taken.
    /// A lock that moves stays the caller's, whoever `owner` names. Needs a server that serves causal
    /// locks
    pub branch_from: LoreString,
}

/// Acquires file locks on the specified paths for a given branch.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## Lock Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LockFileAcquireBegin`](crate::interface::LoreEvent::LockFileAcquireBegin) | Emitted before each group of lock-acquire results |
/// | [`LoreEvent::LockFileAcquire`](crate::interface::LoreEvent::LockFileAcquire) | Emitted for each file related to the lock-acquired report |
/// | [`LoreEvent::LockFileNotAcquired`](crate::interface::LoreEvent::LockFileNotAcquired) | Emitted for each file whose lock the causal lock service didn't take, or whose lock is unknown |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path left out; `reason` says which filter does |
pub fn file_acquire(
    globals: LoreGlobalArgs,
    args: LoreLockFileAcquireArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, file_acquire_local)
}

fn file_acquire_local(
    globals: LoreGlobalArgs,
    args: LoreLockFileAcquireArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed(repository_call_read(
        globals,
        callback,
        args,
        file_acquire,
        move |repository, args| {
            let options: AcquireOptions = AcquireOptions {
                paths: args.paths,
                branch: args.branch.to_string(),
                owner: args.owner.to_string(),
                partial: args.partial != 0,
                override_indeterminate: args.override_indeterminate != 0,
                branch_from: args.branch_from.to_string(),
            };

            lore_revision::lock::file::acquire::acquire_stacked_in_debug(repository, options)
        },
    ))
}

/// Arguments for returning the lock status of the given files on a branch.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(file_status_local)]
pub struct LoreLockFileStatusArgs {
    /// Paths to get the lock status of
    pub paths: LoreArray<LoreString>,
    /// Branch the locks were acquired on; empty for the current branch. The causal lock service
    /// reports a lock whichever branch of the file's scope holds it
    pub branch: LoreString,
}

/// Returns the lock status of the specified files on a given branch.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## Lock Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LockFileStatusBegin`](crate::interface::LoreEvent::LockFileStatusBegin) | Emitted before lock status results begin streaming |
/// | [`LoreEvent::LockFileStatus`](crate::interface::LoreEvent::LockFileStatus) | Emitted for each locked file with owner and lock details |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path left out; `reason` says which filter does |
pub fn file_status(
    globals: LoreGlobalArgs,
    args: LoreLockFileStatusArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, file_status_local)
}

fn file_status_local(
    globals: LoreGlobalArgs,
    args: LoreLockFileStatusArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        file_status,
        move |repository, args| {
            let options = StatusOptions {
                paths: args.paths,
                branch: args.branch.to_string(),
            };

            lore_revision::lock::file::status::status_stacked_in_debug(repository, options)
        },
    )
}

/// Arguments for querying file locks on a branch, optionally filtered by owner and path.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(file_query_local)]
pub struct LoreLockFileQueryArgs {
    /// Branch to query locks on; empty queries every branch through the original lock service and
    /// every branch of the current branch's scope through the causal one, or, with `path`, the
    /// current branch through the original lock service and any branch of the file's scope through
    /// the causal one
    pub branch: LoreString,
    /// Owner filter; empty matches any owner. Can't be combined with `path`
    pub owner: LoreString,
    /// Path filter; empty matches any path. Can't be combined with `owner`
    pub path: LoreString,
}

/// Queries file locks on a branch, optionally filtered by owner or by path. A query giving both
/// `owner` and `path` fails with the invalid-arguments error before the remote is asked.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## Lock Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LockFileQueryBegin`](crate::interface::LoreEvent::LockFileQueryBegin) | Emitted before query results begin streaming |
/// | [`LoreEvent::LockFileQuery`](crate::interface::LoreEvent::LockFileQuery) | Emitted for each file matching the query |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted where `path` is left out; `reason` says which filter does |
pub fn file_query(
    globals: LoreGlobalArgs,
    args: LoreLockFileQueryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, file_query_local)
}

fn file_query_local(
    globals: LoreGlobalArgs,
    args: LoreLockFileQueryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        file_query,
        move |repository, args| {
            let options = QueryOptions {
                branch: args.branch.to_string(),
                owner: args.owner.to_string(),
                path: args.path.to_string(),
            };

            lore_revision::lock::file::query::query_stacked_in_debug(repository, options)
        },
    )
}

/// Arguments for releasing file locks on the given paths for a branch and owner.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(file_release_local)]
pub struct LoreLockFileReleaseArgs {
    /// Paths to release locks on
    pub paths: LoreArray<LoreString>,
    /// Branch the locks were acquired on; empty for the current branch, and with `holder`, which
    /// takes no branch
    pub branch: LoreString,
    /// User, by name or ID, whose locks alone to release; empty for no user. With `paths`, a file
    /// on which the user holds no lock counts as one without a lock, and where the server can look
    /// users up, the call fails before it releases any lock if no single user has the name and no
    /// user the ID. Without `paths`, a forced release releases the locks the branch holds for the
    /// user
    pub owner: LoreString,
    /// ID of that user, which counts in place of `owner` and isn't looked up; empty for none
    pub owner_id: LoreString,
    /// User, by name or ID, whose every lock in the repository a forced release releases through
    /// the causal lock service, on whichever branch holds it; empty for none. Needs a repository
    /// `Owner` or `Admin`, a forced release and no paths. It also releases the user's reservations;
    /// a dry run reports the user's held locks only
    pub holder: LoreString,
}

/// Releases file locks on the specified paths for a given branch and owner.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## Lock Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LockFileReleaseBegin`](crate::interface::LoreEvent::LockFileReleaseBegin) | Emitted before each group of lock-release results |
/// | [`LoreEvent::LockFileRelease`](crate::interface::LoreEvent::LockFileRelease) | Emitted for each file related to the lock-released report |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
pub fn file_release(
    globals: LoreGlobalArgs,
    args: LoreLockFileReleaseArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, file_release_local)
}

fn file_release_local(
    globals: LoreGlobalArgs,
    args: LoreLockFileReleaseArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        file_release,
        move |repository, args| {
            let options = ReleaseOptions {
                paths: args.paths,
                branch: args.branch.to_string(),
                owner: args.owner.to_string(),
                owner_id: args.owner_id.to_string(),
                holder: args.holder.to_string(),
            };

            lore_revision::lock::file::release::release_stacked_in_debug(repository, options)
        },
    )
}

/// Arguments for renewing the leases of the locks a branch holds for the caller.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(file_renew_local)]
pub struct LoreLockFileRenewArgs {
    /// Paths to renew the locks on; empty to renew every lock the branch holds for the caller in
    /// the repository
    pub paths: LoreArray<LoreString>,
    /// Branch that holds the locks; empty for the current branch
    pub branch: LoreString,
}

/// Renews the leases of the locks a branch holds for the caller.
///
/// # Events
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Log`](crate::interface::LoreEvent::Log) | Diagnostic messages throughout execution |
/// | [`LoreEvent::Complete`](crate::interface::LoreEvent::Complete) | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | [`LoreEvent::End`](crate::interface::LoreEvent::End) | Always emitted after `Complete` to signal callback termination |
///
/// ## Lock Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LockFileRenewBegin`](crate::interface::LoreEvent::LockFileRenewBegin) | Emitted before the locks renewed, unless none was and some file's lock isn't held, every path is left out, or the call fails before it finishes a repository |
/// | [`LoreEvent::LockFileRenew`](crate::interface::LoreEvent::LockFileRenew) | Emitted for each file whose lock was renewed or, in a dry run, whose lock the call would ask to renew |
/// | [`LoreEvent::LockFileNotRenewed`](crate::interface::LoreEvent::LockFileNotRenewed) | Emitted for each file whose lock the branch doesn't hold for the caller |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
pub fn file_renew(
    globals: LoreGlobalArgs,
    args: LoreLockFileRenewArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, file_renew_local)
}

fn file_renew_local(
    globals: LoreGlobalArgs,
    args: LoreLockFileRenewArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        file_renew,
        move |repository, args| {
            let options = RenewOptions {
                paths: args.paths,
                branch: args.branch.to_string(),
            };

            lore_revision::lock::file::renew::renew_stacked_in_debug(repository, options)
        },
    )
}
