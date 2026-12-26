// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::str::FromStr;
use std::sync::Arc;

use futures::future::Either;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::file;
use lore_revision::file::audit::AuditOptions;
pub use lore_revision::file::audit::DEFAULT_MAX_REVISIONS;
use lore_revision::file::audit::Whitespace;
pub use lore_revision::file::diff::DEFAULT_CONTEXT_LINES;
use lore_revision::file::dump::DumpError;
use lore_revision::file::hash::HashError;
use lore_revision::file::history::HistoryOptions;
use lore_revision::file::info::InfoOptions;
use lore_revision::file::obliterate::ObliterateError;
use lore_revision::file::reset::ResetMergeSide;
use lore_revision::file::reset::ResetOptions;
use lore_revision::file::unmergeable::LoreFileUnmergeableEventData;
use lore_revision::file::unmergeable::LoreUnmergeableDecision;
use lore_revision::file::unmergeable::LoreUnmergeableSource;
use lore_revision::file::unstage::UnstageOptions;
use lore_revision::file::write::WriteAddressOptions;
use lore_revision::file::write::WriteError;
use lore_revision::file::write::WriteFileOptions;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreMetadataType;
use lore_revision::interface::LoreString;
use lore_revision::lore::execution_context;
use lore_revision::metadata;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::set::SetError;
use lore_revision::node;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::stage;
use lore_revision::stage::StageOptions;
use lore_revision::util::path::is_path_inside_repository;
use lore_revision::util::path::make_absolute;

use crate::call::armed_on_ordinary_instance;
use crate::call::repository_call_read;
use crate::call::repository_call_write;
use crate::call_delegation::dispatch_call;
use crate::util::convert_user_paths;

/// Arguments for retrieving file information (size, hash, staged status).
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(info_local)]
pub struct LoreFileInfoArgs {
    /// Array of paths
    pub paths: LoreArray<LoreString>,
    /// Revision to get info for
    pub revision: LoreString,
    /// Calculate the filtered local filesystem hash and size
    pub local: u8,
    /// Calculate the filtered repository size
    pub filtered: u8,
}

/// Retrieves information about one or more files including size, hash, and staged status.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileInfo`](crate::interface::LoreEvent::FileInfo) | Emitted for each file with its metadata (size, hash, staged status, etc.), including local/filtered info when requested |
pub fn info(
    globals: LoreGlobalArgs,
    args: LoreFileInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, info_local)
}

fn info_local(
    globals: LoreGlobalArgs,
    args: LoreFileInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, info, info_impl)
}

async fn info_impl(
    repository: Arc<RepositoryContext>,
    args: LoreFileInfoArgs,
) -> Result<(), file::info::InfoError> {
    let paths = {
        convert_user_paths(repository.require_path()?, args.paths)
            .forward::<file::info::InfoError>("Invalid path")?
    };

    let options = InfoOptions {
        revision: args.revision.into(),
        local: args.local != 0,
        filtered: args.filtered != 0,
    };

    file::info::info_stacked_in_debug(repository, paths, options).await
}

/// Arguments for diffing files between two revisions.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(diff_local)]
pub struct LoreFileDiffArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
    /// Source revision
    pub source_revision: LoreString,
    /// Target revision
    pub target_revision: LoreString,
    /// Produce three-way merge output with conflict markers
    pub diff3: u8,
    /// Number of unchanged context lines per unified-diff hunk
    pub context_lines: u32,
    /// Treat lines that differ only in trailing whitespace as equal
    pub ignore_whitespace_eol: u8,
    /// Collapse runs of internal whitespace to a single space for comparison
    pub ignore_whitespace_inline: u8,
}

/// Computes the diff of files between two revisions.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileDiff`](crate::interface::LoreEvent::FileDiff) | Emitted for each file that differs between the two revisions |
pub fn diff(
    globals: LoreGlobalArgs,
    args: LoreFileDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, diff_local)
}

fn diff_local(
    globals: LoreGlobalArgs,
    args: LoreFileDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, diff, diff_impl)
}

async fn diff_impl(
    repository: Arc<RepositoryContext>,
    args: LoreFileDiffArgs,
) -> Result<(), file::diff::DiffError> {
    let paths = if !args.paths.is_empty() {
        convert_user_paths(repository.require_path()?, args.paths)
            .forward::<file::diff::DiffError>("Invalid path")?
    } else {
        vec![]
    };

    file::diff::diff_stacked_in_debug(
        repository,
        args.source_revision.into(),
        args.target_revision.into(),
        paths,
        args.diff3 != 0,
        diff_options(
            args.context_lines,
            args.ignore_whitespace_eol,
            args.ignore_whitespace_inline,
        ),
    )
    .await
}

/// The options of a diff's patches, from the fields of a C API call's arguments that give them.
pub(crate) fn diff_options(
    context_lines: u32,
    ignore_whitespace_eol: u8,
    ignore_whitespace_inline: u8,
) -> file::diff::DiffOptions {
    file::diff::DiffOptions {
        context_lines,
        ignore_whitespace_eol: ignore_whitespace_eol != 0,
        ignore_whitespace_inline: ignore_whitespace_inline != 0,
    }
}

/// Arguments for clearing all metadata associated with a file.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_clear_local)]
pub struct LoreFileMetadataClearArgs {
    /// Which file to clear metadata for
    pub path: LoreString,
}

/// Clears all metadata associated with a file.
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
/// | [`LoreEvent::MetadataClearFile`](crate::interface::LoreEvent::MetadataClearFile) | Emitted when metadata has been cleared for the file |
pub fn metadata_clear(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_clear_local)
}

fn metadata_clear_local(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_clear,
        move |repository, token, args| async move {
            metadata::clear::clear_file_stacked_in_debug(repository, &token, args.path.to_string())
                .await
        },
    )
}

/// Arguments for retrieving a single metadata value for a file by key and revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_get_local)]
pub struct LoreFileMetadataGetArgs {
    /// Revision to get metadata for
    pub revision: LoreString,
    /// Where to get metadata for
    pub path: LoreString,
    /// Metadata key
    pub key: LoreString,
}

/// Retrieves a single metadata value for a file by key and revision.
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
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for the requested metadata key/value pair |
pub fn metadata_get(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_get_local)
}

fn metadata_get_local(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        metadata_get,
        move |repository, args| {
            metadata::get::get_file_stacked_in_debug(
                repository,
                args.revision.into(),
                args.path.to_string(),
                args.key.to_string(),
            )
        },
    )
}

/// Arguments for listing all metadata key/value pairs for a file at a revision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_list_local)]
pub struct LoreFileMetadataListArgs {
    /// What to list metadata for
    pub path: LoreString,
    /// Revision to list metadata for
    pub revision: LoreString,
}

/// Lists all metadata key/value pairs associated with a file at a given revision.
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
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata key/value pair associated with the file |
pub fn metadata_list(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_list_local)
}

fn metadata_list_local(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        metadata_list,
        move |repository, args| {
            metadata::list::list_file_stacked_in_debug(
                repository,
                args.revision.into(),
                args.path.to_string(),
            )
        },
    )
}

/// Arguments for setting metadata key/value pairs on one or more files.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(metadata_set_local)]
pub struct LoreFileMetadataSetArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
    /// An array of keys
    pub keys: LoreArray<LoreString>,
    /// An array of values. A value with the format
    /// `LORE_METADATA_TYPE_BINARY` is the UTF-8 path of a file: Lore stores the file's content and
    /// records its address as a `LORE_METADATA_TYPE_ADDRESS` value
    pub values: LoreArray<LoreString>,
    /// Pointer to an array of formats
    pub formats: LoreArray<LoreMetadataType>,
    /// Pointer to an array of entry counts per path
    pub entries: LoreArray<u32>,
}

/// Sets metadata key/value pairs on one or more files.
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
    args: LoreFileMetadataSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_set_local)
}

fn metadata_set_local(
    globals: LoreGlobalArgs,
    args: LoreFileMetadataSetArgs,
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
    args: LoreFileMetadataSetArgs,
) -> Result<(), SetError> {
    let paths = args.paths.as_slice();
    let entries = args.entries.as_slice();

    let count: u32 = entries.iter().sum();
    let keys = args.keys.as_slice();
    let values = args.values.as_slice();
    let formats = args.formats.as_slice();

    let mut path_slices = Vec::with_capacity(count as usize);
    let mut key_slices = Vec::with_capacity(count as usize);
    let mut value_slices = Vec::with_capacity(count as usize);
    let mut format_slices = Vec::with_capacity(count as usize);

    for path in paths.iter() {
        path_slices.push(path.as_str());
    }

    for key in keys.iter() {
        key_slices.push(key.as_str().as_bytes());
    }

    let mut encoded_values: Vec<Vec<u8>> = Vec::with_capacity(values.len());
    for (value, format) in values.iter().zip(formats.iter()) {
        let metadata_type = *format;
        encoded_values.push(
            Metadata::decode_to_value(value.as_str(), &metadata_type).map_err(|e| {
                lore_base::error::InvalidArguments {
                    reason: format!("invalid metadata value '{}': {e}", value.as_str()),
                }
            })?,
        );
        format_slices.push(metadata_type);
    }
    for v in &encoded_values {
        value_slices.push(v.as_slice());
    }

    metadata::set::set_file_stacked_in_debug(
        repository,
        token,
        &path_slices,
        &key_slices,
        &value_slices,
        &format_slices,
        entries,
    )
    .await
}

/// Arguments for giving files an unmergeability decision.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(unmergeable_set_local)]
pub struct LoreFileUnmergeableSetArgs {
    /// Paths of the files, or of directories standing for every file below them
    pub paths: LoreArray<LoreString>,
    /// The decision to give each file
    pub decision: LoreUnmergeableDecision,
}

/// Gives each file the paths name an unmergeability decision, and stages it.
///
/// A path naming a directory stands for every file below it in the staged revision, except the
/// files below a link's mount. A file whose decision already is the one asked for is left as it is.
/// Otherwise the file is staged with the decision as an edit of it is staged: as added or moved
/// where it is staged so, as moved where it is marked dirty as moved, and as modified otherwise.
/// Nothing on disk changes. The next commit records the decision with what the working tree holds
/// then, edits not staged yet and a deletion included. Every path is resolved before any file is
/// staged or reported, and nothing is staged unless every path is accepted. Each file is reported
/// with the unmergeability the call leaves it with, and what decided it, as
/// [`unmergeable_show`] reports it.
///
/// Files the view leaves out are reached only where the global `force` argument is set, as a forced
/// stage reaches them: otherwise a directory passes them by and a path naming one is refused. A
/// file the view leaves out, with no file in the working tree at its path, keeps its committed
/// content where only decisions are staged for it.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileUnmergeable`](crate::interface::LoreEvent::FileUnmergeable) | Emitted for each file, with the unmergeability the call leaves it with and what decided it |
pub fn unmergeable_set(
    globals: LoreGlobalArgs,
    args: LoreFileUnmergeableSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, unmergeable_set_local)
}

fn unmergeable_set_local(
    globals: LoreGlobalArgs,
    args: LoreFileUnmergeableSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        unmergeable_set,
        |repository, token, args| async move {
            file::unmergeable::set_stacked_in_debug(
                repository,
                &token,
                args.paths.as_slice(),
                args.decision,
                execution_context().globals().offline_or_local(),
                send_unmergeability,
            )
            .await
        },
    )
}

/// Arguments for reporting the unmergeability of files.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(unmergeable_show_local)]
pub struct LoreFileUnmergeableShowArgs {
    /// Paths of the files, or of directories standing for every file below them
    pub paths: LoreArray<LoreString>,
}

/// Reports whether each file the paths name is unmergeable, and what decided it, in the staged
/// revision: the file's own decision, or the repository's extension list for a file that carries
/// none. The list is read from the remote, or from the local store for a local or offline call and
/// where the remote can't be reached. A path naming a directory stands for every file below it,
/// the view or not, except the files below a link's mount. Changes nothing.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileUnmergeable`](crate::interface::LoreEvent::FileUnmergeable) | Emitted for each file, with its unmergeability and what decided it |
pub fn unmergeable_show(
    globals: LoreGlobalArgs,
    args: LoreFileUnmergeableShowArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, unmergeable_show_local)
}

fn unmergeable_show_local(
    globals: LoreGlobalArgs,
    args: LoreFileUnmergeableShowArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        unmergeable_show,
        |repository, args| async move {
            file::unmergeable::show_stacked_in_debug(
                repository,
                args.paths.as_slice(),
                execution_context().globals().offline_or_local(),
                send_unmergeability,
            )
            .await
        },
    )
}

/// Sends the file at `path`'s unmergeability, `unmergeable`, and what decided it, `source`.
fn send_unmergeability(path: &str, unmergeable: bool, source: LoreUnmergeableSource) {
    LoreEvent::FileUnmergeable(LoreFileUnmergeableEventData {
        path: path.into(),
        unmergeable: u8::from(unmergeable),
        source,
    })
    .send();
}

/// Arguments for staging one or more files for the next commit.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(stage_local)]
pub struct LoreFileStageArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
    /// Case change handling, 0 = error, 1 = update filesystem (keep), 2 = update repository (rename)
    pub case_change: u32,
    /// Walk directory paths recursively on the filesystem, as the global `force` argument also
    /// does (no effect on file paths)
    pub scan: u8,
}

/// Stages one or more files for inclusion in the next commit.
///
/// # Path handling
///
/// Each path in [`LoreFileStageArgs::paths`] is classified as either an
/// individual file path or a directory path:
///
/// - **Individual file paths** are always reconciled against the filesystem.
///   The file is read and its current state is staged regardless of dirty
///   flags. The [`scan`](LoreFileStageArgs::scan) flag has no effect.
/// - **Directory paths** (including the repository root) by default stage
///   only the files and child directories that are currently marked dirty in
///   the repository state — this is the fast path and relies on prior
///   notifications or `status --scan` calls to keep dirty flags accurate.
///   When [`scan`](LoreFileStageArgs::scan) is set, the directory is walked
///   recursively, every contained file is reconciled against the filesystem,
///   and the dirty flags are disregarded. Use this when you need a full
///   reconciliation (e.g. after operations that may have changed files
///   without going through the dirty-tracking path).
/// - **Forced directory paths**, with the global `force` argument, are walked
///   as with [`scan`](LoreFileStageArgs::scan), past the ignore file and the
///   view: everything in the directory but Lore's own entries is staged,
///   unchanged files included, with the deletion of what the working tree no
///   longer holds, except what the view leaves out.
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
/// ## Stage Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileStageBegin`](crate::interface::LoreEvent::FileStageBegin) | Emitted when staging begins, includes path count |
/// | [`LoreEvent::FileStageProgress`](crate::interface::LoreEvent::FileStageProgress) | Emitted periodically during staging with file counts |
/// | [`LoreEvent::FileStageEnd`](crate::interface::LoreEvent::FileStageEnd) | Emitted when staging completes |
/// | [`LoreEvent::FileStageRevision`](crate::interface::LoreEvent::FileStageRevision) | Emitted with the resulting staged revision, or when no changes are found |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged or staged for deletion |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by filters |
pub fn stage(
    globals: LoreGlobalArgs,
    args: LoreFileStageArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, stage_local)
}

fn stage_local(
    globals: LoreGlobalArgs,
    args: LoreFileStageArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        stage,
        move |repository, token, args| async move {
            let options = StageOptions {
                case_change: stage::StageCaseChange::from_u32(args.case_change),
                node_flags: node::NodeFlags::NoFlags,
                file_id: None,
                no_children: false,
                scan: args.scan != 0,
            };

            file::stage::stage_boxed_in_debug(repository, &token, args.paths, options).await
        },
    ))
}

/// Arguments for staging one or more files as merge resolutions.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(stage_merge_local)]
pub struct LoreFileStageMergeArgs {
    /// Paths to files to stage as merge
    pub paths: LoreArray<LoreString>,
}

/// Stages one or more files as merge resolutions.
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
/// ## Stage Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileStageBegin`](crate::interface::LoreEvent::FileStageBegin) | Emitted when merge-staging begins |
/// | [`LoreEvent::FileStageProgress`](crate::interface::LoreEvent::FileStageProgress) | Emitted periodically during merge-staging |
/// | [`LoreEvent::FileStageRevision`](crate::interface::LoreEvent::FileStageRevision) | Emitted with the resulting staged revision |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged |
pub fn stage_merge(
    globals: LoreGlobalArgs,
    args: LoreFileStageMergeArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, stage_merge_local)
}

fn stage_merge_local(
    globals: LoreGlobalArgs,
    args: LoreFileStageMergeArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        stage_merge,
        move |repository, token, args| async move {
            file::stage::stage_merge_boxed_in_debug(repository, &token, args.paths).await
        },
    ))
}

/// Arguments for staging a file move from one path to another.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(stage_move_local)]
pub struct LoreFileStageMoveArgs {
    /// Original path of file
    pub from_path: LoreString,
    /// New path of file
    pub to_path: LoreString,
}

/// Stages a file move from one path to another.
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
/// ## Stage Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileStageBegin`](crate::interface::LoreEvent::FileStageBegin) | Emitted when move staging begins |
/// | [`LoreEvent::FileStageEnd`](crate::interface::LoreEvent::FileStageEnd) | Emitted when move staging completes |
/// | [`LoreEvent::FileStageRevision`](crate::interface::LoreEvent::FileStageRevision) | Emitted with the resulting staged revision |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for deletion of the original path and for the new path being staged |
pub fn stage_move(
    globals: LoreGlobalArgs,
    args: LoreFileStageMoveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, stage_move_local)
}

fn stage_move_local(
    globals: LoreGlobalArgs,
    args: LoreFileStageMoveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        stage_move,
        move |repository, token, args| async move {
            let from = args.from_path.to_string();
            let to = args.to_path.to_string();
            let options = StageOptions {
                case_change: stage::StageCaseChange::Error,
                node_flags: node::NodeFlags::NoFlags,
                file_id: None,
                no_children: false,
                scan: true,
            };

            file::stage::stage_move_boxed_in_debug(repository, &token, from, to, options).await
        },
    ))
}

// ---- Dirty API ----

/// Arguments for marking files dirty in the staged state (add/modify/delete inferred from filesystem).
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(dirty_local)]
pub struct LoreFileDirtyArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
    /// Marks a file the current revision holds only where its name as the file system spells it
    /// differs from the name Lore holds for it, a rename marked with `lore dirty move` included,
    /// its size or its mode from that revision, or its modified time from its modified-time record.
    /// A file that matches has its dirty mark cleared, unless it is staged or marked moved, or lies
    /// in a folder of a linked repository that another link also mounts. No content is read, so a
    /// file with no record, or of a FUSE instance, is marked.
    pub check_dirty: u8,
}

pub fn dirty(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, dirty_local)
}

fn dirty_local(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        dirty,
        move |repository, _token, args| {
            if args.check_dirty != 0 {
                Either::Left(file::dirty::check_dirty_stacked_in_debug(
                    repository, args.paths,
                ))
            } else {
                Either::Right(file::dirty::dirty_stacked_in_debug(repository, args.paths))
            }
        },
    ))
}

/// Arguments for marking a file dirty-moved (relocates the staged node, no filesystem checks).
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(dirty_move_local)]
pub struct LoreFileDirtyMoveArgs {
    /// Original path of file
    pub from_path: LoreString,
    /// New path of file
    pub to_path: LoreString,
}

pub fn dirty_move(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyMoveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, dirty_move_local)
}

fn dirty_move_local(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyMoveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        dirty_move,
        move |repository, _token, args| {
            let from = args.from_path.to_string();
            let to = args.to_path.to_string();
            file::dirty::dirty_move_stacked_in_debug(repository, from, to)
        },
    ))
}

/// Arguments for marking a file dirty-copied (creates a new staged destination node, no filesystem checks).
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(dirty_copy_local)]
pub struct LoreFileDirtyCopyArgs {
    /// Source path of file
    pub from_path: LoreString,
    /// Destination path of copy
    pub to_path: LoreString,
}

pub fn dirty_copy(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyCopyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, dirty_copy_local)
}

fn dirty_copy_local(
    globals: LoreGlobalArgs,
    args: LoreFileDirtyCopyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        dirty_copy,
        move |repository, _token, args| {
            let from = args.from_path.to_string();
            let to = args.to_path.to_string();
            file::dirty::dirty_copy_stacked_in_debug(repository, from, to)
        },
    ))
}

// ---- Unstage API ----

/// Arguments for removing one or more files from the staged changeset.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(unstage_local)]
pub struct LoreFileUnstageArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
}

/// Removes one or more files from the staged changeset.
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
/// ## Stage Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileUnstageBegin`](crate::interface::LoreEvent::FileUnstageBegin) | Emitted when unstage begins, includes path count |
/// | [`LoreEvent::FileUnstageProgress`](crate::interface::LoreEvent::FileUnstageProgress) | Emitted periodically during unstaging |
/// | [`LoreEvent::FileUnstageEnd`](crate::interface::LoreEvent::FileUnstageEnd) | Emitted when unstaging completes |
/// | [`LoreEvent::FileUnstageRevision`](crate::interface::LoreEvent::FileUnstageRevision) | Emitted with the resulting staged revision |
/// | [`LoreEvent::FileUnstageFile`](crate::interface::LoreEvent::FileUnstageFile) | Emitted for each file that was unstaged |
pub fn unstage(
    globals: LoreGlobalArgs,
    args: LoreFileUnstageArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, unstage_local)
}

fn unstage_local(
    globals: LoreGlobalArgs,
    args: LoreFileUnstageArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        unstage,
        move |repository, token, args| async move {
            let options = UnstageOptions::default();
            file::unstage::unstage_boxed_in_debug(repository, &token, args.paths, options).await
        },
    ))
}

/// Arguments for resetting files to a revision, optionally deleting what the revision does not
/// hold.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(reset_local)]
pub struct LoreFileResetArgs {
    /// Pointer to an array of paths
    pub paths: LoreArray<LoreString>,
    /// Revision to reset files into
    pub revision: LoreString,
    /// Delete what the revision does not hold within the view: untracked files, whatever the
    /// ignore file says, and files the view excludes. Nested repositories stay
    pub purge: u8,
}

/// Resets one or more files to a specified revision, optionally deleting what the revision does
/// not hold.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileResetBegin`](crate::interface::LoreEvent::FileResetBegin) | Emitted when reset starts, includes path count |
/// | [`LoreEvent::FileResetProgress`](crate::interface::LoreEvent::FileResetProgress) | Emitted periodically during file reset with progress counts |
/// | [`LoreEvent::FileResetEnd`](crate::interface::LoreEvent::FileResetEnd) | Emitted when reset completes |
/// | [`LoreEvent::FileResetFile`](crate::interface::LoreEvent::FileResetFile) | Emitted for each file that was reset |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file materialized |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by filters |
pub fn reset(
    globals: LoreGlobalArgs,
    args: LoreFileResetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, reset_local)
}

fn reset_local(
    globals: LoreGlobalArgs,
    args: LoreFileResetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        reset,
        move |repository, token, args| async move {
            let options = ResetOptions {
                purge: args.purge != 0,
                single_node: false,
            };

            file::reset::reset_boxed_in_debug(
                repository,
                &token,
                args.paths,
                args.revision,
                options,
            )
            .await
        },
    ))
}

/// Arguments for resetting files to the last merged revision on a branch.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(reset_to_last_merged_local)]
pub struct LoreFileResetToLastMergedArgs {
    /// Pointer to an array of paths
    pub paths: LoreArray<LoreString>,
    /// Branch whose last merge to reset to: a branch the current branch was created from, or one
    /// created from the current branch
    pub branch: LoreString,
    /// Delete what the revision does not hold within the view: untracked files, whatever the
    /// ignore file says, and files the view excludes. Nested repositories stay
    pub purge: u8,
    /// Merge side to restore, 0 = resolved (the merge revision), 1 = self ("mine"), 2 = other ("theirs")
    pub merge_side: u32,
}

/// Resets files to the state they were in at the last merged revision on a branch.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileResetBegin`](crate::interface::LoreEvent::FileResetBegin) | Emitted when reset starts |
/// | [`LoreEvent::FileResetProgress`](crate::interface::LoreEvent::FileResetProgress) | Emitted periodically during file reset |
/// | [`LoreEvent::FileResetEnd`](crate::interface::LoreEvent::FileResetEnd) | Emitted when reset completes |
/// | [`LoreEvent::FileResetFile`](crate::interface::LoreEvent::FileResetFile) | Emitted for each file that was reset |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file materialized |
pub fn reset_to_last_merged(
    globals: LoreGlobalArgs,
    args: LoreFileResetToLastMergedArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, reset_to_last_merged_local)
}

fn reset_to_last_merged_local(
    globals: LoreGlobalArgs,
    args: LoreFileResetToLastMergedArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        reset,
        move |repository, token, args| async move {
            let options = ResetOptions {
                purge: args.purge != 0,
                single_node: false,
            };

            file::reset::reset_to_last_merged_boxed_in_debug(
                repository,
                &token,
                args.paths,
                args.branch,
                ResetMergeSide::from_u32(args.merge_side),
                options,
            )
            .await
        },
    ))
}

/// Arguments for writing a file to a destination by path/revision or by address.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(write_local)]
pub struct LoreFileWriteArgs {
    /// Address of data to write; takes precedence over `path` when non-empty
    pub address: LoreString,
    /// Repository path to the file; used when `address` is empty
    pub path: LoreString,
    /// Revision of the file to write (used with `path`)
    pub revision: LoreString,
    /// Destination filesystem path to write to
    pub output: LoreString,
}

/// Writes a file to the repository by path/revision or by address.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileWrite`](crate::interface::LoreEvent::FileWrite) | Emitted when the file has been successfully written to the repository |
/// | [`LoreEvent::FileWrite`](crate::interface::LoreEvent::FileWrite) | Emitted when writing an address-based file |
pub fn write(
    globals: LoreGlobalArgs,
    args: LoreFileWriteArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, write_local)
}

async fn write_local(
    globals: LoreGlobalArgs,
    args: LoreFileWriteArgs,
    callback: LoreEventCallback,
) -> i32 {
    // The destination is the only thing `write` mutates. Per the
    // `lore-revision/clippy.toml` disallow-list policy, repository-level
    // filesystem writes must hold a `RepositoryWriteToken`; if the
    // destination lies outside the repo, no repository-level write happens
    // and the command can dispatch through `repository_call_read`.
    // Resolution failures fall through to the write dispatch — the safe
    // default.
    let output_inside_repo = make_absolute(globals.repository_path.as_str())
        .map_or(true, |repo_abs| {
            is_path_inside_repository(repo_abs.as_path(), args.output.as_str())
        });

    if output_inside_repo {
        armed_on_ordinary_instance(repository_call_write(
            globals,
            callback,
            args,
            write,
            |repository, token, args| async move {
                write_impl(repository, Some(&token), args).await
            },
        ))
        .await
    } else {
        armed_on_ordinary_instance(repository_call_read(
            globals,
            callback,
            args,
            write,
            |repository, args| async move { write_impl(repository, None, args).await },
        ))
        .await
    }
}

async fn write_impl(
    repository: Arc<RepositoryContext>,
    token: Option<&RepositoryWriteToken>,
    args: LoreFileWriteArgs,
) -> Result<(), WriteError> {
    let output = args.output.to_string();

    if !args.address.is_empty() {
        let options = WriteAddressOptions {};

        let address = args.address.to_string();

        lore_revision::file::write::write_address_stacked_in_debug(
            repository, token, address, output, options,
        )
        .await?;
    } else {
        let options = WriteFileOptions {
            revision: args.revision.into(),
        };

        let path = args.path.to_string();

        lore_revision::file::write::write_file_boxed(repository, token, path, output, options)
            .await?;
    }

    Ok(())
}

/// Arguments for permanently removing a file or address from repository history.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(obliterate_local)]
pub struct LoreFileObliterateArgs {
    /// Address of data to obliterate; takes precedence over `path` when non-empty
    pub address: LoreString,
    /// Repository path to obliterate; used when `address` is empty
    pub path: LoreString,
}

/// Permanently removes a file or address from repository history.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileObliterate`](crate::interface::LoreEvent::FileObliterate) | Emitted for each file permanently removed from repository history |
pub fn obliterate(
    globals: LoreGlobalArgs,
    args: LoreFileObliterateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, obliterate_local)
}

fn obliterate_local(
    globals: LoreGlobalArgs,
    args: LoreFileObliterateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        obliterate,
        |repository, token, args| async move { obliterate_impl(repository, &token, args).await },
    )
}

async fn obliterate_impl(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    args: LoreFileObliterateArgs,
) -> Result<(), ObliterateError> {
    if !args.address.is_empty() {
        let address = Address::from_str(args.address.as_str()).map_err(|_err| {
            ObliterateError::from(lore_base::error::InvalidAddress {
                address: args.address.to_string(),
            })
        })?;

        lore_revision::file::obliterate::obliterate_address_boxed(repository, token, address)
            .await?;
    } else {
        let path = args.path.to_string();

        lore_revision::file::obliterate::obliterate_file_boxed(repository, token, path).await?;
    }

    Ok(())
}

/// Arguments for dumping the binary content of a file by path or address.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(dump_local)]
pub struct LoreFileDumpArgs {
    /// Address of data to dump; takes precedence over `path` when non-empty
    pub address: LoreString,
    /// Repository path to dump; used when `address` is empty
    pub path: LoreString,
}

/// Dumps the binary content of a file by path or address.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileDump`](crate::interface::LoreEvent::FileDump) | Emitted with binary content of the requested file |
pub fn dump(
    globals: LoreGlobalArgs,
    args: LoreFileDumpArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, dump_local)
}

fn dump_local(
    globals: LoreGlobalArgs,
    args: LoreFileDumpArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, dump, dump_impl)
}

async fn dump_impl(
    repository: Arc<RepositoryContext>,
    args: LoreFileDumpArgs,
) -> Result<(), DumpError> {
    if args.address.length > 0 {
        let address =
            Address::from_str(args.address.as_str()).internal("invalid address for dump")?;

        lore_revision::file::dump::dump_address_boxed(repository, address).await?;
    } else {
        let path = args.path.to_string();

        lore_revision::file::dump::dump_file_boxed(repository, path).await?;
    }

    Ok(())
}

/// Arguments for computing the hash and size of one or more files.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(hash_local)]
pub struct LoreFileHashArgs {
    /// An array of paths
    pub paths: LoreArray<LoreString>,
}

/// Computes the hash and size of one or more files.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileHash`](crate::interface::LoreEvent::FileHash) | Emitted with the computed hash and size of the specified file |
pub fn hash(
    globals: LoreGlobalArgs,
    args: LoreFileHashArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, hash_local)
}

fn hash_local(
    globals: LoreGlobalArgs,
    args: LoreFileHashArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, hash, hash_impl)
}

async fn hash_impl(
    repository: Arc<RepositoryContext>,
    args: LoreFileHashArgs,
) -> Result<(), HashError> {
    for path in args.paths.as_slice().iter() {
        file::hash::hash_stacked_in_debug(repository.clone(), path.as_str()).await?;
    }
    Ok(())
}

/// Arguments for retrieving the revision history of a specific file.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(history_local)]
pub struct LoreFileHistoryArgs {
    /// A path to a file
    pub path: LoreString,
    /// Optional revision specifier to start from
    pub revision: LoreString,

    /// Restrict history to revisions on this branch
    pub branch: LoreString,

    /// Number of revisions to list
    pub length: u32,

    /// Number of revisions to search initially
    pub depth: u32,
}

/// Retrieves the revision history for a specific file.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileHistory`](crate::interface::LoreEvent::FileHistory) | Emitted for each revision in which the file was modified |
pub fn history(
    globals: LoreGlobalArgs,
    args: LoreFileHistoryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, history_local)
}

fn history_local(
    globals: LoreGlobalArgs,
    args: LoreFileHistoryArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, history, move |repository, args| {
        let path = args.path.to_string();

        let options = HistoryOptions {
            revision: args.revision.into(),
            branch: args.branch.into(),
            length: args.length,
            depth: args.depth,
        };

        file::history::history_stacked_in_debug(repository, path, options)
    })
}

/// Arguments for attributing the lines of a file to the revisions that last changed them.
#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(audit_local)]
pub struct LoreFileAuditArgs {
    /// A path to a file
    pub path: LoreString,

    /// Revision to read the file at, in any form a revision specifier takes: a
    /// whole hash signature, `[branch]@<number>`, `[branch]@LATEST` or
    /// `<branch>@<hash>`, optionally followed by `~<count>` to step back that many
    /// parents. Empty reads the revision the instance is synced to and accounts for
    /// the file on disk
    pub revision: LoreString,

    /// Revisions of the file's predecessor chain to walk, `0` for the default of
    /// 100 and `UINT32_MAX` for the whole chain. Zero means the default rather
    /// than no limit, as `lore_file_history_args_t::length` does, so a
    /// zero-initialized value is bounded
    pub max_revisions: u32,

    /// Count a line that differs only in trailing whitespace as changed.
    /// Trailing whitespace is ignored by default, so the field is stated as the
    /// refusal and a zero-initialized value carries the default
    pub no_ignore_space_at_eol: u8,

    /// Collapse runs of internal whitespace to a single space before comparing,
    /// which leaves a reindented line with the revision that wrote its text
    pub ignore_space_change: u8,
}

/// Attributes each line of a file to the revision that last changed it.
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
/// ## File Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileAudit`](crate::interface::LoreEvent::FileAudit) | Emitted for each range of consecutive lines sharing an attribution |
pub fn audit(
    globals: LoreGlobalArgs,
    args: LoreFileAuditArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, audit_local)
}

fn audit_local(
    globals: LoreGlobalArgs,
    args: LoreFileAuditArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, audit, move |repository, args| {
        let path = args.path.to_string();

        let options = AuditOptions {
            revision: args.revision.into(),
            max_revisions: audit_bound(args.max_revisions),
            whitespace: Whitespace {
                ignore_space_at_eol: args.no_ignore_space_at_eol == 0,
                ignore_space_change: args.ignore_space_change != 0,
            },
        };

        file::audit::audit_stacked_in_debug(repository, path, options)
    })
}

/// The bound an audit walk runs under: none where the largest bound asks for
/// the whole chain, and the default where the caller named no number.
#[lore_macro::test_pub]
fn audit_bound(max_revisions: u32) -> Option<u32> {
    match max_revisions {
        0 => Some(DEFAULT_MAX_REVISIONS),
        u32::MAX => None,
        _ => Some(max_revisions),
    }
}
