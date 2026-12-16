// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_macro::LoreArgs;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::scope::remote;

use crate::call::repository_call_read;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreString;

/// Arguments for creating a scope in the repository.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(create_local)]
pub struct LoreScopeCreateArgs {
    /// Name of the scope
    pub name: LoreString,
    /// ID of the scope, empty for a new ID. An archived scope's ID restores the scope under the
    /// name
    pub id: LoreString,
}

/// Creates a scope in the repository, under the ID the arguments name or a new one. A create of
/// an archived scope's ID restores the scope under the name. The name `default`, a name a branch
/// can't take, an ID that isn't valid and the default scope's ID fail with the invalid-arguments
/// error before the remote is asked.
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
/// ## Scope Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::ScopeCreate`](crate::interface::LoreEvent::ScopeCreate) | Emitted with the created or restored scope |
pub fn create(
    globals: LoreGlobalArgs,
    args: LoreScopeCreateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, create_local)
}

fn create_local(
    globals: LoreGlobalArgs,
    args: LoreScopeCreateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        create,
        |repository, args| async move {
            remote::create(repository, args.name.as_str(), args.id.as_str()).await
        },
    )
}

/// Arguments for retrieving a scope of the repository.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(info_local)]
pub struct LoreScopeInfoArgs {
    /// ID of the scope, which names an archived scope too, or name of a live scope
    pub scope: LoreString,
}

/// Retrieves a scope of the repository by its ID or its name.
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
/// ## Scope Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::ScopeInfo`](crate::interface::LoreEvent::ScopeInfo) | Emitted with the scope |
/// | [`LoreEvent::ScopeLiveLatest`](crate::interface::LoreEvent::ScopeLiveLatest) | Emitted after `ScopeInfo` with the scope's live latest count: how many latest entries, tombstones and pending marks the remote's lock store holds for it, where the remote has a causal lock store |
pub fn info(
    globals: LoreGlobalArgs,
    args: LoreScopeInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, info_local)
}

fn info_local(
    globals: LoreGlobalArgs,
    args: LoreScopeInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        info,
        |repository, args| async move { remote::info(repository, args.scope.as_str()).await },
    )
}

/// Arguments for renaming a scope of the repository.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(rename_local)]
pub struct LoreScopeRenameArgs {
    /// ID of the scope
    pub id: LoreString,
    /// New name of the scope
    pub name: LoreString,
}

/// Renames a live scope of the repository. The default scope's ID fails with the
/// invalid-arguments error before the remote is asked.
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
/// ## Scope Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::ScopeRename`](crate::interface::LoreEvent::ScopeRename) | Emitted with the renamed scope |
pub fn rename(
    globals: LoreGlobalArgs,
    args: LoreScopeRenameArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, rename_local)
}

fn rename_local(
    globals: LoreGlobalArgs,
    args: LoreScopeRenameArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        rename,
        |repository, args| async move {
            remote::rename(repository, args.id.as_str(), args.name.as_str()).await
        },
    )
}

/// Arguments for archiving a scope of the repository.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(archive_local)]
pub struct LoreScopeArchiveArgs {
    /// ID of the scope
    pub id: LoreString,
}

/// Archives a scope of the repository: its name stops naming it, and its ID, its record and the
/// branches in it stay. The default scope's ID fails with the invalid-arguments error before the
/// remote is asked.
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
/// ## Scope Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::ScopeArchive`](crate::interface::LoreEvent::ScopeArchive) | Emitted with the archived scope |
pub fn archive(
    globals: LoreGlobalArgs,
    args: LoreScopeArchiveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, archive_local)
}

fn archive_local(
    globals: LoreGlobalArgs,
    args: LoreScopeArchiveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        archive,
        |repository, args| async move { remote::archive(repository, args.id.as_str()).await },
    )
}

/// Arguments for purging a scope of the repository.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(purge_local)]
pub struct LoreScopePurgeArgs {
    /// ID of the scope, or name of a live scope
    pub scope: LoreString,
}

/// Purges a scope of the repository, named by its ID or by the name of a live scope: the remote
/// removes its record, its name and every latest entry, tombstone and pending mark its lock store
/// holds for it. The remote refuses a scope that a live branch is in, and leaves it archived. The
/// default scope fails with the invalid-arguments error before the remote is asked to purge it.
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
/// ## Scope Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::ScopePurge`](crate::interface::LoreEvent::ScopePurge) | Emitted with the purged scope's ID |
pub fn purge(
    globals: LoreGlobalArgs,
    args: LoreScopePurgeArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, purge_local)
}

fn purge_local(
    globals: LoreGlobalArgs,
    args: LoreScopePurgeArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        purge,
        |repository, args| async move { remote::purge(repository, args.scope.as_str()).await },
    )
}
