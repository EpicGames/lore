// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(non_camel_case_types)]

use std::sync::Arc;

use lore_base::types::Partition;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::branch::merge::MergeError;
use lore_revision::commit::CommitError;
use lore_revision::commit::CommitOptions;
use lore_revision::find::FindError;
use lore_revision::find::FindOptions;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::execution_context;
use lore_revision::lore_warn;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataEntries;
use lore_revision::metadata::MetadataErrors;
use lore_revision::metadata::MetadataType;
use lore_revision::metadata::set::SetError;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::revision;
use lore_revision::revision::amend::AmendRevisionOptions;
use lore_revision::revision::bisect;
use lore_revision::revision::bisect::BisectOptions;
use lore_revision::revision::history::HistoryOptions;
use lore_revision::revision::info::InfoOptions;
use lore_revision::revision::restore::RestoreOptions;
use lore_revision::revision::sync;
use lore_revision::revision::sync::SyncOptions;

use crate::call::armed;
use crate::call::armed_on_ordinary_instance;
use crate::call::repository_call_read;
use crate::call::repository_call_write;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreMetadataType;
use crate::interface::LoreString;
use crate::util::convert_user_paths;
use crate::util::path_messages;

/// Arguments for committing staged changes into a new revision.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(commit_local)]
pub struct LoreRevisionCommitArgs {
    /// Commit message
    pub message: LoreString,
    /// If set, commit only this linked repository (mount path relative to repo root)
    pub link: LoreString,
    /// Array of link relative paths that have specific messages
    pub link_paths: LoreArray<LoreString>,
    /// Array of messages corresponding to each link path (parallel array with `link_paths`)
    pub link_messages: LoreArray<LoreString>,
    /// If set, commit only this layer (mount path relative to repo root)
    pub layer: LoreString,
    /// Array of layer mount paths that have specific messages
    pub layer_paths: LoreArray<LoreString>,
    /// Array of messages corresponding to each layer path (parallel array with `layer_paths`)
    pub layer_messages: LoreArray<LoreString>,
    /// Metadata keys to set on each revision the commit creates, over the keys the commit writes. In a
    /// commit of the whole instance, a per-link or per-layer message replaces `message` on its revision
    pub metadata_keys: LoreArray<LoreString>,
    /// Metadata values, parsed per the matching format
    pub metadata_values: LoreArray<LoreString>,
    /// Value type for each metadata entry. Arrays of different lengths, the key `branch`,
    /// `LORE_METADATA_TYPE_BINARY` or a value that doesn't parse fail with
    /// `LORE_ERROR_CODE_INVALID_ARGUMENTS`
    pub metadata_formats: LoreArray<LoreMetadataType>,
}

/// Commits all staged changes to the current branch as a new revision.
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
/// ## Commit Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when commit begins fragmenting files |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted periodically during commit with file processing counts |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when commit file processing completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed revision details (hash, branch, parents) |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the committed revision |
/// | [`LoreEvent::RevisionCommitStats`](crate::interface::LoreEvent::RevisionCommitStats) | Emitted once when the commit finishes, with per-action file counts and fragment write/dedup/upload totals. Requires `stats >= 1` on the global arguments |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each file fragment written or deduplicated. Requires `stats >= 2` on the global arguments |
pub fn commit(
    globals: LoreGlobalArgs,
    args: LoreRevisionCommitArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, commit_local)
}

#[lore_macro::test_pub]
fn commit_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCommitArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        commit,
        move |repository, token, args| async move {
            let entries = MetadataEntries::new(
                args.metadata_keys,
                args.metadata_values,
                args.metadata_formats,
            )?;
            let message = args.message.to_string();
            let link_str = args.link.to_string();
            let link = if link_str.is_empty() {
                None
            } else {
                Some(link_str)
            };
            let link_messages = path_messages("link", &args.link_paths, &args.link_messages)
                .forward::<CommitError>("Invalid link message path")?;
            let layer_str = args.layer.to_string();
            let layer = if layer_str.is_empty() {
                None
            } else {
                Some(layer_str)
            };
            let layer_messages = path_messages("layer", &args.layer_paths, &args.layer_messages)
                .forward::<CommitError>("Invalid layer message path")?;
            let options = CommitOptions {
                message,
                link,
                link_messages,
                layer,
                layer_messages,
            };

            // Enable upload to remote during commit unless offline or local
            let ctx = lore_revision::lore::execution_context();
            if !ctx.globals().local() && !ctx.globals().offline() {
                repository.set_disable_upload(false);
            }

            lore_revision::commit::commit_with_metadata_boxed(repository, &token, options, entries)
                .await
        },
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoreRevisionCommitWithMetadataArgs {
    // Message
    pub message: LoreString,
    /// An array of keys
    pub keys: LoreArray<LoreString>,
    /// An array of values
    pub values: LoreArray<LoreString>,
    /// An array of formats. Arrays of different lengths, the key `branch`, the binary format or a
    /// value that doesn't parse fail with `InvalidArguments`
    pub formats: LoreArray<LoreMetadataType>,
}

pub async fn commit_with_metadata(
    globals: LoreGlobalArgs,
    args: LoreRevisionCommitWithMetadataArgs,
    callback: LoreEventCallback,
) -> i32 {
    repository_call_write(
        globals,
        callback,
        args,
        commit_with_metadata,
        move |repository, token, args| async move {
            let entries = MetadataEntries::new(args.keys, args.values, args.formats)?;
            let options = CommitOptions::new(args.message.to_string());

            // Enable upload to remote during commit unless offline or local
            let ctx = lore_revision::lore::execution_context();
            if !ctx.globals().local() && !ctx.globals().offline() {
                repository.set_disable_upload(false);
            }

            lore_revision::commit::commit_with_metadata_boxed(repository, &token, options, entries)
                .await
        },
    )
    .await
}

/// Arguments for amending the most recent revision's commit message.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(amend_local)]
pub struct LoreRevisionAmendArgs {
    /// New commit message
    pub message: LoreString,
}

/// Amends the most recent revision by updating its commit message.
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
/// ## Commit Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the amended revision details |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the amended revision |
pub fn amend(
    globals: LoreGlobalArgs,
    args: LoreRevisionAmendArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, amend_local)
}

#[lore_macro::test_pub]
fn amend_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionAmendArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        amend,
        move |repository, token, args| async move {
            let message = args.message.to_string();
            let options = AmendRevisionOptions {
                message: Some(message),
            };
            lore_revision::revision::amend::amend_revision_boxed(repository, &token, options).await
        },
    ))
}

/// Arguments for retrieving metadata and file information for a revision.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(info_local)]
pub struct LoreRevisionInfoArgs {
    /// Revision to get info for; empty for current
    pub revision: LoreString,
    /// Include delta against parent
    pub delta: u8,
    /// Include file metadata entries
    pub metadata: u8,
    /// Repository to read, through this instance; zero, or this instance's own ID, reads this
    /// instance's repository. Another repository's revision that names no branch, or an empty
    /// `revision`, is taken on that repository's default branch
    pub repository: Partition,
}

/// Retrieves metadata and file information for the specified revision.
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
/// ## Revision Info Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionInfo`](crate::interface::LoreEvent::RevisionInfo) | Emitted with revision metadata (hash, branch, parents, file count, etc.) |
/// | [`LoreEvent::RevisionInfoDelta`](crate::interface::LoreEvent::RevisionInfoDelta) | Emitted with delta information between the revision and its parent (when `delta=true`) |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata key/value of the revision (when `metadata=true`) |
pub fn info(
    globals: LoreGlobalArgs,
    args: LoreRevisionInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, info_local)
}

fn info_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed(repository_call_read(
        globals,
        callback,
        args,
        info,
        move |repository, args| {
            let options = InfoOptions {
                signature: args.revision.into(),
                delta: args.delta != 0,
                metadata: args.metadata != 0,
                repository: Some(args.repository).filter(|id| !id.is_zero()),
            };
            lore_revision::revision::info::info_boxed(repository, options)
        },
    ))
}

/// Arguments for clearing all metadata from the current revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_clear_local)]
pub struct LoreRevisionMetadataClearArgs {}

/// Clears all metadata from the current revision.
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
/// ## Metadata Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::MetadataClearRevision`](crate::interface::LoreEvent::MetadataClearRevision) | Emitted when metadata has been cleared for the current revision |
pub fn metadata_clear(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_clear_local)
}

fn metadata_clear_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_clear,
        move |repository, token, _args| async move {
            metadata::clear::clear_revision_boxed(repository, &token).await
        },
    )
}

/// Arguments for retrieving a single metadata value by key from a revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_get_local)]
pub struct LoreRevisionMetadataGetArgs {
    /// Metadata key to look up
    pub key: LoreString,
    /// Revision to get metadata for; empty for current
    pub revision: LoreString,
}

/// Retrieves a single metadata value by key from the specified revision.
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
/// ## Metadata Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted with the requested key/value for the revision |
pub fn metadata_get(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_get_local)
}

fn metadata_get_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, metadata_get, metadata_get_impl)
}

async fn metadata_get_impl(
    repository: Arc<RepositoryContext>,
    args: LoreRevisionMetadataGetArgs,
) -> Result<(), MetadataErrors> {
    metadata::get::get_revision_boxed(repository, args.revision.into(), args.key.as_str()).await
}

/// Arguments for listing all metadata key/value pairs of a revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_list_local)]
pub struct LoreRevisionMetadataListArgs {
    /// Revision to list metadata for; empty for current
    pub revision: LoreString,
}

/// Lists all metadata key/value pairs associated with the specified revision.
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
/// ## Metadata Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata key/value associated with the revision |
pub fn metadata_list(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_list_local)
}

fn metadata_list_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        metadata_list,
        move |repository, args| {
            let revision = if !args.revision.is_empty() {
                Some(args.revision.to_string())
            } else {
                None
            };
            metadata::list::list_revision_stacked_in_debug(repository, revision)
        },
    )
}

/// Arguments for setting metadata key/value pairs on the current revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_set_local)]
pub struct LoreRevisionMetadataSetArgs {
    /// Metadata keys (parallel with `values` and `formats`)
    pub keys: LoreArray<LoreString>,
    /// Metadata values, decoded per the matching format. A value with the format
    /// `LORE_METADATA_TYPE_BINARY` is the UTF-8 path of a file: Lore stores the file's content and
    /// records its address as a `LORE_METADATA_TYPE_ADDRESS` value
    pub values: LoreArray<LoreString>,
    /// Value type for each entry
    pub formats: LoreArray<LoreMetadataType>,
}

/// Sets one or more metadata key/value pairs on the current revision.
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
pub fn metadata_set(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_set_local)
}

fn metadata_set_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionMetadataSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_set,
        |repository, token, args| async move { metadata_set_impl(repository, &token, args).await },
    )
}

async fn metadata_set_impl(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    args: LoreRevisionMetadataSetArgs,
) -> Result<(), SetError> {
    let keys: Vec<_> = args
        .keys
        .as_slice()
        .iter()
        .map(|k| k.as_str().as_bytes())
        .collect();

    let mut encoded_values: Vec<Vec<u8>> = Vec::with_capacity(args.values.as_slice().len());
    let mut formats: Vec<MetadataType> = Vec::with_capacity(args.formats.as_slice().len());
    for (value, format) in args
        .values
        .as_slice()
        .iter()
        .zip(args.formats.as_slice().iter())
    {
        let metadata_type = *format;
        encoded_values.push(
            Metadata::decode_to_value(value.as_str(), &metadata_type).map_err(|e| {
                lore_base::error::InvalidArguments {
                    reason: format!("invalid metadata value '{}': {e}", value.as_str()),
                }
            })?,
        );
        formats.push(metadata_type);
    }
    let values: Vec<&[u8]> = encoded_values.iter().map(|v| v.as_slice()).collect();

    metadata::set::set_revision_boxed(repository, token, &keys, &values, &formats).await
}

/// Arguments for retrieving the revision history of a branch or revision.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(history_local)]
pub struct LoreRevisionHistoryArgs {
    /// Start from this revision; empty for current
    pub revision: LoreString,
    /// Restrict to this branch; empty for current
    pub branch: LoreString,
    /// Stop at revisions created before this date (milliseconds since the
    /// Unix epoch; 0 disables)
    pub date: u64,
    /// Maximum number of revisions to return; 0 for unlimited
    pub length: u32,
    /// Stop when reaching a different branch
    pub only_branch: u8,
}

/// Retrieves the revision history for the current branch or a specified revision.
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
/// ## History Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionHistory`](crate::interface::LoreEvent::RevisionHistory) | Emitted once with summary info before entries stream |
/// | [`LoreEvent::RevisionHistoryEntry`](crate::interface::LoreEvent::RevisionHistoryEntry) | Emitted for each revision in the history |
pub fn history(
    globals: LoreGlobalArgs,
    args: LoreRevisionHistoryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, history_local)
}

fn history_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionHistoryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, history, move |repository, args| {
        let options = HistoryOptions {
            revision: args.revision.into(),
            branch: args.branch.into(),
            date: args.date,
            length: args.length,
            only_branch: args.only_branch != 0,
        };
        lore_revision::revision::history::history_boxed(repository, options)
    })
}

/// Arguments for restoring the current branch to a previously synced revision.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(restore_local)]
pub struct LoreRevisionRestoreArgs {
    /// Commit message for the restored revision
    pub message: LoreString,
}

/// Restores the current branch to a previously synced revision, downloading fragments as needed.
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
/// ## Restore Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionRestoreFileBegin`](crate::interface::LoreEvent::RevisionRestoreFileBegin) | Emitted when restore starts processing files |
/// | [`LoreEvent::RevisionRestoreFile`](crate::interface::LoreEvent::RevisionRestoreFile) | Emitted for each file being restored |
/// | [`LoreEvent::RevisionRestoreFileEnd`](crate::interface::LoreEvent::RevisionRestoreFileEnd) | Emitted when file processing completes |
/// | [`LoreEvent::RevisionRestoreFragmentBegin`](crate::interface::LoreEvent::RevisionRestoreFragmentBegin) | Emitted when fragment download begins for a file |
/// | [`LoreEvent::RevisionRestoreFragmentProgress`](crate::interface::LoreEvent::RevisionRestoreFragmentProgress) | Emitted periodically during fragment download |
/// | [`LoreEvent::RevisionRestoreFragmentEnd`](crate::interface::LoreEvent::RevisionRestoreFragmentEnd) | Emitted when fragment download completes |
/// | [`LoreEvent::RevisionRestoreRevision`](crate::interface::LoreEvent::RevisionRestoreRevision) | Emitted with the restored revision details |
///
/// ## Commit Events (auto-commit of the restored revision)
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-commit of the restored revision starts |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted periodically during auto-commit |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit file processing completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed restored revision |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the restored revision |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each fragment written during restore commit |
pub fn restore(
    globals: LoreGlobalArgs,
    args: LoreRevisionRestoreArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, restore_local)
}

fn restore_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRestoreArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        restore,
        move |repository, token, args| async move {
            let options = RestoreOptions {
                message: args.message.into(),
            };
            lore_revision::revision::restore::restore_boxed(repository, &token, options).await
        },
    )
}

/// Arguments for synchronizing the working directory to a target revision.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(sync_local)]
pub struct LoreRevisionSyncArgs {
    /// Revision to synchronize to; empty for branch tip
    pub revision: LoreString,
    /// Fast forward and keep local changes when syncing to a local revision
    pub forward_changes: u8,
    /// Reset local modified files to match the incoming revision
    pub reset: u8,
    /// Root files for dependency-based selective sync. A root file inside a link is skipped, and
    /// error code 9 (not supported) is returned when every root file is.
    pub root_files: LoreArray<LoreString>,
    /// Tags to filter dependencies by during resolution
    pub dependency_tags: LoreArray<LoreString>,
    /// Follow transitive dependencies recursively
    pub dependency_recursive: u8,
    /// Maximum dependency traversal depth; 0 means unlimited
    pub dependency_depth_limit: u32,
    /// View filter file to leave the working files materialized under; empty to keep the view the
    /// instance holds
    pub view: LoreString,
}

/// Synchronizes the working directory to a target revision, optionally merging divergent branches.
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
/// ## Sync Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionSyncTarget`](crate::interface::LoreEvent::RevisionSyncTarget) | Emitted once after resolving the target revision with source/target info, branch, and remote URL |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file deleted, modified, added, or merged during sync |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted periodically during file realization and once at completion with cumulative counts |
/// | [`LoreEvent::RevisionSyncRevision`](crate::interface::LoreEvent::RevisionSyncRevision) | Emitted with the resulting revision when a merge occurs and at the end of sync |
/// | [`LoreEvent::RevisionResolve`](crate::interface::LoreEvent::RevisionResolve) | Emitted when resolving a revision number |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by view or ignore filters |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged for deletion during merge realization |
///
/// ## Merge Events (when local and remote branches have diverged)
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeStartBegin`](crate::interface::LoreEvent::BranchMergeStartBegin) | Emitted when an auto-merge is initiated due to divergent branches |
/// | [`LoreEvent::BranchMergeStartEnd`](crate::interface::LoreEvent::BranchMergeStartEnd) | Emitted when the auto-merge operation completes, includes sync stats and conflict flag |
/// | [`LoreEvent::BranchMergeConflictFile`](crate::interface::LoreEvent::BranchMergeConflictFile) | Emitted for each file with an unresolved merge conflict |
///
/// ## Commit Events (when an auto-merge commits with no conflicts)
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-merge auto-commit starts fragmenting files |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted periodically during auto-commit with file processing counts |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit file processing completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed merge revision details |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the auto-merge commit |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each file fragment written or deduplicated during auto-merge commit |
pub fn sync(
    globals: LoreGlobalArgs,
    args: LoreRevisionSyncArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, sync_local)
}

fn sync_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionSyncArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        sync,
        move |repository, token, args| async move {
            let root_files: Vec<String> = args
                .root_files
                .as_slice()
                .iter()
                .map(|s| s.to_string())
                .collect();
            let dependency_tags: Vec<String> = args
                .dependency_tags
                .as_slice()
                .iter()
                .map(|s| s.to_string())
                .collect();
            let view = if args.view.length > 0 {
                Some(
                    lore_revision::util::path::make_absolute(args.view.as_str())
                        .forward_with::<sync::SyncError, _>(|| {
                            format!("Invalid path: {}", args.view)
                        })?,
                )
            } else {
                None
            };
            let options = SyncOptions {
                revision: args.revision.into(),
                forward_changes: args.forward_changes != 0,
                reset: args.reset != 0,
                force_hash_check: false,
                filter_mode: lore_revision::filter::FilterMode::View,
                root_files,
                dependency_tags,
                dependency_recursive: args.dependency_recursive != 0,
                dependency_depth_limit: args.dependency_depth_limit,
                view,
            };

            sync::sync_boxed(repository, &token, options).await
        },
    ))
}

/// Arguments for bisecting the revision range between two revisions.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(bisect_local)]
pub struct LoreRevisionBisectArgs {
    /// Starting (known-good) revision of the bisect range
    pub start: LoreString,
    /// Ending (known-bad) revision of the bisect range
    pub end: LoreString,
}

/// Takes one step of a bisect between two revisions, syncing the working tree to the revision
/// halfway between them.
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
/// ## Bisect Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionBisect`](crate::interface::LoreEvent::RevisionBisect) | Emitted once the working tree is synced to the selected revision, with the revision numbers of the range and whether the search is done |
///
/// ## Sync Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionSyncTarget`](crate::interface::LoreEvent::RevisionSyncTarget) | Emitted once after resolving the selected revision |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file deleted, modified, added, or merged during sync |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted periodically during file realization and once at completion |
/// | [`LoreEvent::RevisionSyncRevision`](crate::interface::LoreEvent::RevisionSyncRevision) | Emitted once at the end with the resulting revision |
/// | [`LoreEvent::RevisionResolve`](crate::interface::LoreEvent::RevisionResolve) | Emitted when resolving a revision |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by view or ignore filters |
pub fn bisect(
    globals: LoreGlobalArgs,
    args: LoreRevisionBisectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, bisect_local)
}

fn bisect_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionBisectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        bisect,
        move |repository, token, args| async move {
            let options = BisectOptions {
                start: args.start.to_string(),
                end: args.end.to_string(),
            };
            bisect::bisect_boxed(repository, &token, options).await
        },
    )
}

/// Arguments for finding revisions by metadata or revision number.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(find_local)]
pub struct LoreRevisionFindArgs {
    /// Metadata key to search for; non-empty selects key/value search
    pub key: LoreString,
    /// Metadata value to match against `key`
    pub value: LoreString,
    /// Revision number to search for when `key` is empty; 0 disables
    pub number: u64,
}

/// Finds revisions matching a metadata key/value pair or revision number.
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
/// ## Find Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionFind`](crate::interface::LoreEvent::RevisionFind) | Emitted for each matching revision found (exact or partial match) |
pub fn find(
    globals: LoreGlobalArgs,
    args: LoreRevisionFindArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, find_local)
}

pub fn find_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionFindArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, find, find_impl)
}

async fn find_impl(
    repository: Arc<RepositoryContext>,
    args: LoreRevisionFindArgs,
) -> Result<(), FindError> {
    let options = if args.key.length > 0 {
        FindOptions::KeyValue {
            key: args.key,
            value: args.value,
        }
    } else if args.number > 0 {
        FindOptions::Number(args.number)
    } else {
        lore_warn!("Nothing to find - specify metadata or revision number");
        return Err(FindError::internal("no revision specified"));
    };

    lore_revision::find::find_boxed(repository, options).await
}

/// Arguments for computing file-level differences between two revisions.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(diff_local)]
pub struct LoreRevisionDiffArgs {
    /// Source revision to diff from
    pub revision_source: LoreString,
    /// Target revision to diff to; empty for current
    pub revision_target: LoreString,
    /// Repository-relative paths to restrict the diff to; empty for all
    pub paths: LoreArray<LoreString>,
    /// Send each listed file's patch, where it has one, after the file's event
    pub file_diff: u8,
    /// Number of unchanged context lines per unified-diff hunk
    pub context_lines: u32,
    /// Treat lines that differ only in trailing whitespace as equal
    pub ignore_whitespace_eol: u8,
    /// Collapse runs of internal whitespace to a single space for comparison
    pub ignore_whitespace_inline: u8,
}

/// Computes the file-level differences between two revisions.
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
/// ## Diff Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionDiffFile`](crate::interface::LoreEvent::RevisionDiffFile) | Emitted for each file that differs between the two revisions |
/// | [`LoreEvent::FileDiff`](crate::interface::LoreEvent::FileDiff) | Emitted after a file's `RevisionDiffFile` event with its patch, when `file_diff` is set and the file has a patch |
/// | [`LoreEvent::RevisionResolve`](crate::interface::LoreEvent::RevisionResolve) | Emitted when resolving a revision number |
pub fn diff(
    globals: LoreGlobalArgs,
    args: LoreRevisionDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, diff_local)
}

fn diff_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, diff, diff_impl)
}

/// Diffs the revisions `args` names, with patches where its `file_diff` is set. An empty target is
/// the current revision.
///
/// Takes `args` apart before building the future, which holds only the fields it reads. Not an
/// `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn diff_impl(
    repository: Arc<RepositoryContext>,
    args: LoreRevisionDiffArgs,
) -> impl Future<Output = Result<(), revision::diff::DiffError>> {
    let LoreRevisionDiffArgs {
        revision_source,
        revision_target,
        paths,
        file_diff,
        context_lines,
        ignore_whitespace_eol,
        ignore_whitespace_inline,
    } = args;
    let options = (file_diff != 0).then(|| {
        crate::file::diff_options(
            context_lines,
            ignore_whitespace_eol,
            ignore_whitespace_inline,
        )
    });
    async move {
        let paths = if !paths.is_empty() {
            Some(
                convert_user_paths(repository.require_path()?, paths)
                    .forward::<revision::diff::DiffError>("invalid path argument")?,
            )
        } else {
            None
        };

        let source_hash = revision::resolve_boxed(
            repository.clone(),
            revision_source.as_str(),
            execution_context().globals().search_location(),
        )
        .await
        .forward::<revision::diff::DiffError>("invalid revision")?;

        let target_hash = if revision_target.is_empty() {
            lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .map_or_default(|(revision, _branch)| revision)
        } else {
            revision::resolve_boxed(
                repository.clone(),
                revision_target.as_str(),
                execution_context().globals().search_location(),
            )
            .await
            .forward::<revision::diff::DiffError>("invalid revision")?
        };

        match options {
            Some(options) => {
                lore_revision::revision::diff::diff_with_patches_boxed(
                    repository,
                    source_hash,
                    target_hash,
                    paths,
                    options,
                )
                .await
            }
            None => {
                lore_revision::revision::diff::diff_boxed(
                    repository,
                    source_hash,
                    target_hash,
                    paths,
                )
                .await
            }
        }
    }
}

/// Arguments for cherry-picking a revision onto the current branch.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_local)]
pub struct LoreRevisionCherryPickArgs {
    /// Revision to cherry pick
    pub revision: LoreString,
    /// Message to use for an auto-commit if no conflicts arise; empty uses the
    /// picked revision's message
    pub message: LoreString,
    /// Disable auto-commit even if no conflicts arise
    pub no_commit: u8,
    /// Metadata keys to carry from the picked revision onto the revision this
    /// creates. Empty carries nothing; the single entry `*` carries every key
    /// that is not reserved to the cherry-pick itself.
    pub inherit_metadata: LoreArray<LoreString>,
}

/// Cherry-picks a revision onto the current branch, applying its changes to the working directory.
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
/// ## Cherry-Pick Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::CherryPickStartBegin`](crate::interface::LoreEvent::CherryPickStartBegin) | Emitted when cherry-pick begins, includes picked revision info |
/// | [`LoreEvent::CherryPickStartEnd`](crate::interface::LoreEvent::CherryPickStartEnd) | Emitted when cherry-pick completes, includes conflict flag |
/// | [`LoreEvent::CherryPickConflictFile`](crate::interface::LoreEvent::CherryPickConflictFile) | Emitted for each file with an unresolved cherry-pick conflict |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during the `apply_diff` phase |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file modified during cherry-pick realization |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged for deletion during cherry-pick |
///
/// ## Commit Events (when `no_commit` is false and no conflicts arise)
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-commit starts |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted during auto-commit |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed cherry-pick revision |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the auto-commit |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each fragment written during auto-commit |
pub fn cherry_pick(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_local)
}

fn cherry_pick_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick,
        async move |repository, token, args| {
            let target_revision = revision::resolve_boxed(
                repository.clone(),
                args.revision.as_str(),
                execution_context().globals().search_location(),
            )
            .await
            .forward::<MergeError>("resolving cherry-pick revision")?;

            let options = revision::cherry_pick::CherryPickOptions {
                message: args.message.to_string(),
                no_commit: args.no_commit != 0,
                inherit_metadata: lore_revision::metadata::MetadataInherit::from_keys(
                    args.inherit_metadata
                        .as_slice()
                        .iter()
                        .map(LoreString::as_str),
                ),
            };

            revision::cherry_pick::cherry_pick_boxed(repository, &token, target_revision, options)
                .await
        },
    ))
}

/// Arguments for aborting a cherry-pick operation in progress.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_abort_local)]
pub struct LoreRevisionCherryPickAbortArgs {}

pub fn cherry_pick_abort(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_abort_local)
}

fn cherry_pick_abort_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_abort,
        move |repository, token, _args| async move {
            revision::cherry_pick::cherry_pick_abort_boxed(repository, &token).await
        },
    ))
}

/// Arguments for marking cherry-pick paths as unresolved again.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_unresolve_local)]
pub struct LoreRevisionCherryPickUnresolveArgs {
    /// Repository-relative paths to mark unresolved
    pub paths: LoreArray<LoreString>,
}

pub fn cherry_pick_unresolve(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_unresolve_local)
}

fn cherry_pick_unresolve_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_unresolve,
        move |repository, token, args| async move {
            revision::cherry_pick::cherry_pick_unresolve_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for restarting cherry-pick conflict resolution for paths.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_restart_local)]
pub struct LoreRevisionCherryPickRestartArgs {
    /// Repository-relative paths to re-materialize for resolution
    pub paths: LoreArray<LoreString>,
}

pub fn cherry_pick_restart(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_restart_local)
}

fn cherry_pick_restart_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_restart,
        move |repository, token, args| async move {
            revision::cherry_pick::cherry_pick_restart_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for marking cherry-pick conflicts as resolved for paths.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_resolve_local)]
pub struct LoreRevisionCherryPickResolveArgs {
    /// Repository-relative paths to mark resolved
    pub paths: LoreArray<LoreString>,
}

pub fn cherry_pick_resolve(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_resolve_local)
}

fn cherry_pick_resolve_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_resolve,
        move |repository, token, args| async move {
            revision::cherry_pick::cherry_pick_resolve_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for resolving cherry-pick conflicts by keeping the "mine" version.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_resolve_mine_local)]
pub struct LoreRevisionCherryPickResolveMineArgs {
    /// Repository-relative paths to resolve in favor of "mine"
    pub paths: LoreArray<LoreString>,
}

pub fn cherry_pick_resolve_mine(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_resolve_mine_local)
}

fn cherry_pick_resolve_mine_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_resolve_mine,
        move |repository, token, args| async move {
            revision::cherry_pick::cherry_pick_resolve_mine_boxed(repository, &token, args.paths)
                .await
                .forward::<MergeError>("resolving cherry-pick with mine")
        },
    ))
}

/// Arguments for resolving cherry-pick conflicts by keeping the "theirs" version.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(cherry_pick_resolve_theirs_local)]
pub struct LoreRevisionCherryPickResolveTheirsArgs {
    /// Repository-relative paths to resolve in favor of "theirs"
    pub paths: LoreArray<LoreString>,
}

pub fn cherry_pick_resolve_theirs(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, cherry_pick_resolve_theirs_local)
}

fn cherry_pick_resolve_theirs_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionCherryPickResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        cherry_pick_resolve_theirs,
        move |repository, token, args| async move {
            revision::cherry_pick::cherry_pick_resolve_theirs_boxed(repository, &token, args.paths)
                .await
                .forward::<MergeError>("resolving cherry-pick with theirs")
        },
    ))
}

/// Arguments for reverting the working directory to a specified revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_local)]
pub struct LoreRevisionRevertArgs {
    /// Revision to revert
    pub revision: LoreString,
    /// Message to use for an auto-commit if no conflicts arise
    pub message: LoreString,
    /// Disable auto-commit even if no conflicts arise
    pub no_commit: u8,
}

/// Reverts the working directory to the specified revision, applying the inverse of its changes.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertStartBegin`](crate::interface::LoreEvent::RevertStartBegin) | Emitted when revert begins, includes target revision info |
/// | [`LoreEvent::RevertStartEnd`](crate::interface::LoreEvent::RevertStartEnd) | Emitted when revert completes, includes conflict flag |
/// | [`LoreEvent::RevertConflictFile`](crate::interface::LoreEvent::RevertConflictFile) | Emitted for each file with an unresolved revert conflict |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during the `apply_diff` phase |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file modified during revert realization |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged for deletion during revert |
///
/// ## Commit Events (when `no_commit` is false and no conflicts arise)
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-commit starts |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted during auto-commit |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed revert revision |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the auto-commit |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each fragment written during auto-commit |
pub fn revert(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_local)
}

pub fn revert_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert,
        async move |repository, token, args| {
            let target_revision = revision::resolve_boxed(
                repository.clone(),
                args.revision.as_str(),
                execution_context().globals().search_location(),
            )
            .await
            .forward::<MergeError>("resolving revert revision")?;

            let options = revision::revert::RevertOptions {
                message: args.message.to_string(),
                no_commit: args.no_commit != 0,
            };

            revision::revert::revert_boxed(repository, &token, target_revision, options).await
        },
    ))
}

/// Arguments for aborting a revert operation in progress.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_abort_local)]
pub struct LoreRevisionRevertAbortArgs {}

/// Aborts a revert operation in progress and restores the working directory to its prior state.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertAbortBegin`](crate::interface::LoreEvent::RevertAbortBegin) | Emitted when revert abort begins |
/// | [`LoreEvent::RevertAbortEnd`](crate::interface::LoreEvent::RevertAbortEnd) | Emitted when revert abort completes |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization while reverting |
pub fn revert_abort(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_abort_local)
}

fn revert_abort_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_abort,
        move |repository, token, _args| async move {
            revision::revert::revert_abort_boxed(repository, &token).await
        },
    ))
}

/// Arguments for marking revert paths as unresolved again.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_unresolve_local)]
pub struct LoreRevisionRevertUnresolveArgs {
    /// Repository-relative paths to mark unresolved
    pub paths: LoreArray<LoreString>,
}

/// Marks the specified paths as unresolved again during a revert operation.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertUnresolveFile`](crate::interface::LoreEvent::RevertUnresolveFile) | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | [`LoreEvent::RevertUnresolveRevision`](crate::interface::LoreEvent::RevertUnresolveRevision) | Emitted with the updated staged revision after unresolve completes |
pub fn revert_unresolve(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_unresolve_local)
}

fn revert_unresolve_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_unresolve,
        move |repository, token, args| async move {
            revision::revert::revert_unresolve_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for restarting revert conflict resolution for paths.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_restart_local)]
pub struct LoreRevisionRevertRestartArgs {
    /// Repository-relative paths to re-materialize for resolution
    pub paths: LoreArray<LoreString>,
}

/// Restarts a revert operation in progress, re-materializing conflicted files.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertConflictFile`](crate::interface::LoreEvent::RevertConflictFile) | Emitted for each file with a remaining revert conflict |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file re-materialized during restart |
pub fn revert_restart(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_restart_local)
}

fn revert_restart_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_restart,
        move |repository, token, args| async move {
            revision::revert::revert_restart_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for marking revert conflicts as resolved for paths.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_resolve_local)]
pub struct LoreRevisionRevertResolveArgs {
    /// Repository-relative paths to mark resolved
    pub paths: LoreArray<LoreString>,
}

/// Marks the specified conflicting paths as resolved after a revert operation.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertResolveFile`](crate::interface::LoreEvent::RevertResolveFile) | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | [`LoreEvent::RevertResolveRevision`](crate::interface::LoreEvent::RevertResolveRevision) | Emitted with the updated staged revision after resolve completes |
pub fn revert_resolve(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_resolve_local)
}

fn revert_resolve_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_resolve,
        move |repository, token, args| async move {
            revision::revert::revert_resolve_boxed(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for resolving revert conflicts by keeping the "mine" version.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_resolve_mine_local)]
pub struct LoreRevisionRevertResolveMineArgs {
    /// Repository-relative paths to resolve in favor of "mine"
    pub paths: LoreArray<LoreString>,
}

/// Resolves revert conflicts for the specified paths by accepting the "mine" version.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertResolveFile`](crate::interface::LoreEvent::RevertResolveFile) | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | [`LoreEvent::RevertResolveRevision`](crate::interface::LoreEvent::RevertResolveRevision) | Emitted with the updated staged revision after resolve completes |
pub fn revert_resolve_mine(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_resolve_mine_local)
}

fn revert_resolve_mine_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_resolve_mine,
        move |repository, token, args| async move {
            revision::revert::revert_resolve_mine_boxed(repository, &token, args.paths)
                .await
                .forward::<MergeError>("resolving revert with mine")
        },
    ))
}

/// Arguments for resolving revert conflicts by keeping the "theirs" version.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(revert_resolve_theirs_local)]
pub struct LoreRevisionRevertResolveTheirsArgs {
    /// Repository-relative paths to resolve in favor of "theirs"
    pub paths: LoreArray<LoreString>,
}

/// Resolves revert conflicts for the specified paths by accepting the "theirs" version.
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
/// ## Revert Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::RevertResolveFile`](crate::interface::LoreEvent::RevertResolveFile) | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | [`LoreEvent::RevertResolveRevision`](crate::interface::LoreEvent::RevertResolveRevision) | Emitted with the updated staged revision after resolve completes |
pub fn revert_resolve_theirs(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revert_resolve_theirs_local)
}

fn revert_resolve_theirs_local(
    globals: LoreGlobalArgs,
    args: LoreRevisionRevertResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        revert_resolve_theirs,
        move |repository, token, args| async move {
            revision::revert::revert_resolve_theirs_boxed(repository, &token, args.paths)
                .await
                .forward::<MergeError>("resolving revert with theirs")
        },
    ))
}
