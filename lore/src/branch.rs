// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::future::Either;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::branch::latest::ListOptions;
use lore_revision::branch::merge::MergeError;
use lore_revision::branch::merge::MergeIntoOptions;
use lore_revision::branch::merge::MergeScope;
use lore_revision::branch::merge::MergeStartOptions;
use lore_revision::branch::push::PushOptions;
use lore_revision::branch::reset::ResetError;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreEventCallback;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreMetadataType;
use lore_revision::layer;
use lore_revision::link;
use lore_revision::lore::BranchId;
use lore_revision::lore::execution_context;
use lore_revision::lore_debug;
use lore_revision::lore_warn;
use lore_revision::metadata::MetadataEntries;
use lore_revision::metadata::MetadataInherit;
use lore_revision::metadata::branch::BranchMetadataError;
use lore_revision::repository;
use lore_revision::repository::BranchSwitchOptions;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;

use crate::call::armed_on_ordinary_instance;
use crate::call::repository_call_read;
use crate::call::repository_call_write;
use crate::call_delegation::dispatch_call;
use crate::interface::Context;
use crate::interface::LoreString;
use crate::util::path_messages;

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(create_local)]
/// Arguments for creating a new branch with the given name and category.
pub struct LoreBranchCreateArgs {
    /// Name of the branch
    pub branch: LoreString,
    /// Category of the branch
    pub category: LoreString,
    /// Optional explicit branch ID (hex-encoded 16-byte context)
    pub id: LoreString,
    /// Optional scope to create the branch in, by ID or by name; empty for the scope the branch
    /// inherits from its parent, or keeps where the create restores it
    pub scope: LoreString,
}

/// Creates a new branch with the given name and category, in the scope `scope` names or, without
/// one, in the scope it inherits from its parent. Naming a scope asks the remote for it, and fails
/// before the branch is created for a scope the remote doesn't hold or an archived scope. A create
/// whose `id` names an archived branch restores it in the named scope, and without one the branch
/// keeps its scope. The branch's local metadata records a named scope, and the push that creates or
/// restores the branch on the remote names it.
///
/// The call also creates the branch in each linked repository, except those linked with
/// `disable_branching` set and those that refuse the caller. Where the pins to start it at there
/// diverged, the remote lacks the revision it would start at or, as far as the local store knows,
/// one below it, or the branch couldn't hold an uncommitted change below a link, it fails with
/// `InvalidArguments` and creates no branch. The branch is created in the layers last: where that
/// fails, the repository already has the branch, and a forced call has replaced the old one.
///
/// Where the call finds a branch with the name, it fails with `BranchAlreadyExists`, unless the
/// global `force` argument is set. It then checks the linked repositories as above, but not those
/// of layers, before it archives anything. It archives the branch with the name, in the local store
/// and, where it can, on the remote, and creates the new one. Where the archive fails and the name
/// is still taken, the call creates no branch and fails with the archive's failure, the local
/// store's where both failed: `DeleteProtected`, `DeleteDefault` or `DeleteCurrent` for a branch no
/// archive takes, or the error of the local store or the remote. Where the remote's archive fails
/// and the name is free, as where the remote can't be reached, the call creates the branch, and the
/// remote may keep the old one. A forced call can still fail with `BranchAlreadyExists`, as where
/// `id` names a live branch of another name, or where no archive failed and another branch took the
/// name meanwhile.
///
/// Warns, in a log event, of each edited file whose lock the branch it leaves holds for the caller.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchArchive`](crate::interface::LoreEvent::BranchArchive) | Emitted by a forced create once the local archive succeeds, before the branch is created or the call fails; `local` and `remote` tell where the archive is known to have reached the branch |
/// | [`LoreEvent::BranchCreate`](crate::interface::LoreEvent::BranchCreate) | Emitted when the branch has been successfully created, includes branch name and id |
/// | [`LoreEvent::BranchScope`](crate::interface::LoreEvent::BranchScope) | Emitted after a create that doesn't restore the branch, with the scope it is created in or inherits, unless the local store fails to read the scope it inherits |
///
/// ## Link Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::LinkBranchCreate`](crate::interface::LoreEvent::LinkBranchCreate) | Emitted once per linked repository mount, reporting whether its branch was created or an existing one reused |
pub fn create(
    globals: LoreGlobalArgs,
    args: LoreBranchCreateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, create_local)
}

fn create_local(
    globals: LoreGlobalArgs,
    args: LoreBranchCreateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        create,
        move |repository, token, args| async move {
            let branch = args.branch.to_string();
            let category = args.category.to_string();
            let id: Option<&str> = (&args.id).into();
            let id = id.and_then(|s| s.parse().ok());

            lore_revision::branch::create::create_stacked_in_debug(
                repository,
                &token,
                branch,
                id,
                category,
                (&args.scope).into(),
                execution_context().globals().force(),
            )
            .await
        },
    )
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(info_local)]
/// Arguments for retrieving branch metadata (name, id, category, protection status).
pub struct LoreBranchInfoArgs {
    /// Name of the branch
    pub branch: LoreString,
    /// Optional path of a link whose repository the branch belongs to
    pub link: LoreString,
}

/// Retrieves metadata for a branch including its name, id, category, and protection status.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchInfo`](crate::interface::LoreEvent::BranchInfo) | Emitted with branch metadata (name, id, category, protection status, etc.) |
/// | [`LoreEvent::BranchScope`](crate::interface::LoreEvent::BranchScope) | Emitted after `BranchInfo`, with the branch's scope, unless the local store fails to read the scope of a branch the remote doesn't hold |
pub fn info(
    globals: LoreGlobalArgs,
    args: LoreBranchInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, info_local)
}

fn info_local(
    globals: LoreGlobalArgs,
    args: LoreBranchInfoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, info, move |repository, args| {
        let branch_name = args.branch.to_string();
        let link_path = args.link.to_string();

        async move {
            let repository = if link_path.is_empty() {
                repository
            } else {
                lore_revision::link::link_context_at_path(repository, link_path.as_str())
                    .await
                    .forward::<lore_revision::branch::info::InfoError>("resolving link path")?
            };

            lore_revision::branch::info::info_boxed(repository, branch_name).await
        }
    })
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(diff_local)]
/// Arguments for diffing two branches, reporting changed and conflicting files.
pub struct LoreBranchDiffArgs {
    /// Source branch name
    pub source: LoreString,
    /// Target branch name
    pub target: LoreString,
    /// Optional path in the repository to limit the diff to
    pub path: LoreString,
    /// Attempt to auto resolve conflicts
    pub auto_resolve: u8,
    /// Send each listed file's patch, where it has one, after the file's event
    pub file_diff: u8,
    /// Number of unchanged context lines per unified-diff hunk
    pub context_lines: u32,
    /// Treat lines that differ only in trailing whitespace as equal
    pub ignore_whitespace_eol: u8,
    /// Collapse runs of internal whitespace to a single space for comparison
    pub ignore_whitespace_inline: u8,
}

/// Computes the diff between two branches, reporting changed and conflicting files.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchDiffBegin`](crate::interface::LoreEvent::BranchDiffBegin) | Emitted before diff results begin streaming. Includes the resolved branch names and revisions being compared |
/// | [`LoreEvent::BranchDiffChangeBegin`](crate::interface::LoreEvent::BranchDiffChangeBegin) | Emitted before the list of changed files begins |
/// | [`LoreEvent::BranchDiffChange`](crate::interface::LoreEvent::BranchDiffChange) | Emitted for each changed file between the two branches |
/// | [`LoreEvent::BranchDiffChangeEnd`](crate::interface::LoreEvent::BranchDiffChangeEnd) | Emitted after all changed files have been reported |
/// | [`LoreEvent::BranchDiffConflictBegin`](crate::interface::LoreEvent::BranchDiffConflictBegin) | Emitted before the list of conflicting files begins |
/// | [`LoreEvent::BranchDiffConflict`](crate::interface::LoreEvent::BranchDiffConflict) | Emitted for each file that has a conflict between the two branches |
/// | [`LoreEvent::FileDiff`](crate::interface::LoreEvent::FileDiff) | Emitted after a file's `BranchDiffChange` or `BranchDiffConflict` event with its patch, when `file_diff` is set and the file has a patch |
/// | [`LoreEvent::BranchDiffConflictEnd`](crate::interface::LoreEvent::BranchDiffConflictEnd) | Emitted after all conflict files have been reported |
/// | [`LoreEvent::BranchDiffEnd`](crate::interface::LoreEvent::BranchDiffEnd) | Emitted after all diff results have been streamed |
pub fn diff(
    globals: LoreGlobalArgs,
    args: LoreBranchDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, diff_local)
}

/// Runs [`diff`] in this process. The path with patches is boxed: only a call with `file_diff` set
/// takes it, once per call.
fn diff_local(
    globals: LoreGlobalArgs,
    args: LoreBranchDiffArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, diff, move |repository, args| {
        let source = args.source.to_string();
        let target = args.target.to_string();
        let path = args.path.to_string();
        let auto_resolve = args.auto_resolve != 0;
        if args.file_diff == 0 {
            Either::Left(lore_revision::branch::diff::diff_stacked_in_debug(
                repository,
                source,
                target,
                path,
                auto_resolve,
            ))
        } else {
            Either::Right(lore_revision::branch::diff::diff_with_patches_boxed(
                repository,
                source,
                target,
                path,
                auto_resolve,
                crate::file::diff_options(
                    args.context_lines,
                    args.ignore_whitespace_eol,
                    args.ignore_whitespace_inline,
                ),
            ))
        }
    })
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(list_local)]
/// Arguments for listing the branches of the repository.
pub struct LoreBranchListArgs {
    /// Include archived local branches in listing
    pub archived: u8,
}

/// Lists the local branches of the repository, or the remote's branches when the `remote` global
/// option is set.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchListBegin`](crate::interface::LoreEvent::BranchListBegin) | Emitted before branch list entries begin streaming |
/// | [`LoreEvent::BranchListEntry`](crate::interface::LoreEvent::BranchListEntry) | Emitted for each listed branch |
/// | [`LoreEvent::BranchListEnd`](crate::interface::LoreEvent::BranchListEnd) | Emitted after all branch entries have been streamed |
pub fn list(
    globals: LoreGlobalArgs,
    args: LoreBranchListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, list_local)
}

fn list_local(
    globals: LoreGlobalArgs,
    args: LoreBranchListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(globals, callback, args, list, move |repository, args| {
        branch::list_output(
            repository,
            execution_context().globals().remote(),
            args.archived != 0,
        )
    })
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_start_local)]
/// Arguments for merging a source branch into the current branch.
pub struct LoreBranchMergeStartArgs {
    /// Name of the source branch to merge into the current branch
    pub branch: LoreString,
    /// Message to use for an auto commit if no conflicts arise
    pub message: LoreString,
    /// Disable auto commit even if no conflicts arise
    pub no_commit: u8,
    /// Optional link path for link-scoped merge
    pub link: LoreString,
    /// Merge only the main repository, skipping all linked repositories
    pub ignore_links: u8,
    /// Metadata keys to carry from the source revision onto the merge
    /// revision. Empty carries nothing; the single entry `*` carries every
    /// key that is not reserved to the merge itself.
    pub inherit_metadata: LoreArray<LoreString>,
    /// Array of link relative paths that have specific auto commit messages
    pub link_paths: LoreArray<LoreString>,
    /// Array of messages corresponding to each link path (parallel array with `link_paths`)
    pub link_messages: LoreArray<LoreString>,
    /// Metadata keys to set on the merge revision, over the keys the merge carries and `merged-by`.
    /// The commit of the merge writes its own keys, such as `message` and `committed-by`, over them.
    /// With `link`, after the merge stops on a conflict or runs with `no_commit`, a
    /// `lore_revision_commit` without `link` that finishes it records them only when its
    /// `metadata_keys` hold them
    pub metadata_keys: LoreArray<LoreString>,
    /// Metadata values, parsed per the matching format
    pub metadata_values: LoreArray<LoreString>,
    /// Value type for each metadata entry. Arrays of different lengths, the key `branch`,
    /// `LORE_METADATA_TYPE_BINARY` or a value that doesn't parse fail with
    /// `LORE_ERROR_CODE_INVALID_ARGUMENTS`
    pub metadata_formats: LoreArray<LoreMetadataType>,
}

/// Begins merging a source branch into the current branch, auto-committing if there are no conflicts.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeStartBegin`](crate::interface::LoreEvent::BranchMergeStartBegin) | Emitted when merge begins, includes source branch and revision info |
/// | [`LoreEvent::BranchMergeStartEnd`](crate::interface::LoreEvent::BranchMergeStartEnd) | Emitted when merge operation completes, includes sync stats and conflict flag |
/// | [`LoreEvent::BranchMergeConflictFile`](crate::interface::LoreEvent::BranchMergeConflictFile) | Emitted for each file with an unresolved merge conflict |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during the apply_diff phase of the merge |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file modified during merge realization |
/// | [`LoreEvent::FileStageFile`](crate::interface::LoreEvent::FileStageFile) | Emitted for each file staged for deletion during merge realization |
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-commit starts (no conflicts, no_commit=false) |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted periodically during auto-commit |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit file processing completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed revision details |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the committed revision |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each fragment written during auto-commit |
pub fn merge_start(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeStartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_start_local)
}

fn merge_start_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeStartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_start,
        move |repository, token, args| {
            let link_str = args.link.to_string();
            let scope = if args.ignore_links != 0 {
                MergeScope::MainOnly
            } else if link_str.is_empty() {
                MergeScope::All
            } else {
                MergeScope::Link(link_str)
            };

            async move {
                let metadata = MetadataEntries::new(
                    args.metadata_keys,
                    args.metadata_values,
                    args.metadata_formats,
                )?;
                let options = MergeStartOptions {
                    message: args.message.to_string(),
                    link_messages: path_messages("link", &args.link_paths, &args.link_messages)
                        .forward::<MergeError>("Invalid link message path")?,
                    no_commit: args.no_commit != 0,
                    scope,
                    inherit_metadata: MetadataInherit::from_keys(
                        args.inherit_metadata
                            .as_slice()
                            .iter()
                            .map(LoreString::as_str),
                    ),
                    metadata,
                };

                let branch =
                    branch::resolve_stacked_in_debug(repository.clone(), args.branch.as_str())
                        .await
                        .forward::<MergeError>("resolving branch")?;

                branch::merge::merge_start_boxed_in_debug(repository, &token, branch.id, options)
                    .await
            }
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_abort_local)]
/// Arguments for aborting an in-progress branch merge.
pub struct LoreBranchMergeAbortArgs {
    /// Optional link path for link-scoped abort
    pub link: LoreString,
    /// Abort only the main repository merge, keeping link pin updates
    pub ignore_links: u8,
}

/// Aborts an in-progress branch merge, reverting the working directory to its pre-merge state.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeAbortBegin`](crate::interface::LoreEvent::BranchMergeAbortBegin) | Emitted when aborting a branch merge, includes staged and current revision hashes |
/// | [`LoreEvent::BranchMergeAbortEnd`](crate::interface::LoreEvent::BranchMergeAbortEnd) | Emitted after the merge abort has been completed |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization while reverting merge changes |
///
/// ## Unstage Events
///
/// A link the abort restores to the pin the current revision holds is unstaged, with the events
/// of an unstage of its path.
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::FileUnstageBegin`](crate::interface::LoreEvent::FileUnstageBegin) | Emitted when unstaging the link begins |
/// | [`LoreEvent::FileUnstageProgress`](crate::interface::LoreEvent::FileUnstageProgress) | Emitted periodically during unstaging |
/// | [`LoreEvent::FileUnstageFile`](crate::interface::LoreEvent::FileUnstageFile) | Emitted for each file that was unstaged |
/// | [`LoreEvent::FileUnstageEnd`](crate::interface::LoreEvent::FileUnstageEnd) | Emitted when unstaging the link completes |
/// | [`LoreEvent::FileUnstageRevision`](crate::interface::LoreEvent::FileUnstageRevision) | Emitted with the resulting staged revision, where one remains |
pub fn merge_abort(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_abort_local)
}

fn merge_abort_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeAbortArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_abort,
        move |repository, token, args| {
            let link_str = args.link.to_string();
            let link = if link_str.is_empty() {
                None
            } else {
                Some(link_str)
            };
            let ignore_links = args.ignore_links != 0;
            async move {
                branch::merge::branch_merge_abort_boxed_in_debug(
                    repository,
                    &token,
                    link,
                    ignore_links,
                )
                .await
            }
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_conflicts_list_local)]
/// Arguments for listing the conflicts an open merge holds.
pub struct LoreBranchMergeConflictsListArgs {}

/// Lists every conflict the open merge still holds, files and link rows alike.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeConflictFile`](crate::interface::LoreEvent::BranchMergeConflictFile) | Emitted for each file still in conflict |
/// | [`LoreEvent::BranchMergeLinkPinConflict`](crate::interface::LoreEvent::BranchMergeLinkPinConflict) | Emitted for each link row still awaiting a side |
pub fn merge_conflicts_list(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeConflictsListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_conflicts_list_local)
}

fn merge_conflicts_list_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeConflictsListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_read(
        globals,
        callback,
        args,
        merge_conflicts_list,
        move |repository, _args| branch::merge::merge_conflicts_list_boxed_in_debug(repository),
    )
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_unresolve_local)]
/// Arguments for marking resolved merge paths as unresolved again.
pub struct LoreBranchMergeUnresolveArgs {
    /// Paths to mark unresolved
    pub paths: LoreArray<LoreString>,
}

/// Marks previously resolved merge paths as unresolved, restoring their conflict state.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeUnresolveFile`](crate::interface::LoreEvent::BranchMergeUnresolveFile) | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | [`LoreEvent::BranchMergeUnresolveRevision`](crate::interface::LoreEvent::BranchMergeUnresolveRevision) | Emitted with the updated staged revision after unresolve completes |
pub fn merge_unresolve(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_unresolve_local)
}

fn merge_unresolve_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeUnresolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_unresolve,
        move |repository, token, args| async move {
            branch::merge::branch_merge_unresolve_boxed_in_debug(repository, &token, args.paths)
                .await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_into_local)]
/// Arguments for merging the current branch's staged changes into a target branch.
pub struct LoreBranchMergeIntoArgs {
    /// Name of the target branch to merge into
    pub branch: LoreString,
    /// ID of the target branch to merge into
    pub branch_id: Context,
    /// Commit message for the auto-commit
    pub message: LoreString,
    /// Optional link path for link-scoped merge into
    pub link: LoreString,
    /// Merge only the main repository, skipping all linked repositories
    pub ignore_links: u8,
    /// Metadata keys to carry from the current branch onto the revision
    /// created on the target branch. Empty carries nothing; the single entry
    /// `*` carries every key that is not reserved to the merge itself.
    pub inherit_metadata: LoreArray<LoreString>,
    /// Metadata keys to set on the revision created on the target branch, over the keys the merge
    /// carries and writes
    pub metadata_keys: LoreArray<LoreString>,
    /// Metadata values, parsed per the matching format
    pub metadata_values: LoreArray<LoreString>,
    /// Value type for each metadata entry. Arrays of different lengths, the key `branch`,
    /// `LORE_METADATA_TYPE_BINARY` or a value that doesn't parse fail with
    /// `LORE_ERROR_CODE_INVALID_ARGUMENTS`
    pub metadata_formats: LoreArray<LoreMetadataType>,
}

/// Merges the current branch's staged changes into a target branch and auto-commits if conflict-free.
///
/// A target branch whose latest revision the current branch has not merged fails with
/// [`BranchAdvanced`](lore_base::error::BranchAdvanced), before anything is written.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeIntoFileBegin`](crate::interface::LoreEvent::BranchMergeIntoFileBegin) | Emitted when starting to merge files into the target branch |
/// | [`LoreEvent::BranchMergeIntoFile`](crate::interface::LoreEvent::BranchMergeIntoFile) | Emitted for each file being merged into the target branch |
/// | [`LoreEvent::BranchMergeIntoFileEnd`](crate::interface::LoreEvent::BranchMergeIntoFileEnd) | Emitted after all files have been merged |
/// | [`LoreEvent::BranchMergeIntoFragmentBegin`](crate::interface::LoreEvent::BranchMergeIntoFragmentBegin) | Emitted when starting fragment transfer for a file |
/// | [`LoreEvent::BranchMergeIntoFragmentProgress`](crate::interface::LoreEvent::BranchMergeIntoFragmentProgress) | Emitted periodically during fragment transfer |
/// | [`LoreEvent::BranchMergeIntoFragmentEnd`](crate::interface::LoreEvent::BranchMergeIntoFragmentEnd) | Emitted when fragment transfer for a file completes |
/// | [`LoreEvent::BranchMergeIntoRevision`](crate::interface::LoreEvent::BranchMergeIntoRevision) | Emitted with the resulting revision after the merge into is complete |
/// | [`LoreEvent::RevisionCommitBegin`](crate::interface::LoreEvent::RevisionCommitBegin) | Emitted when auto-commit starts (if no conflicts) |
/// | [`LoreEvent::RevisionCommitProgress`](crate::interface::LoreEvent::RevisionCommitProgress) | Emitted periodically during auto-commit file processing |
/// | [`LoreEvent::RevisionCommitEnd`](crate::interface::LoreEvent::RevisionCommitEnd) | Emitted when auto-commit file processing completes |
/// | [`LoreEvent::RevisionCommitRevision`](crate::interface::LoreEvent::RevisionCommitRevision) | Emitted with the committed revision details |
/// | [`LoreEvent::Metadata`](crate::interface::LoreEvent::Metadata) | Emitted for each metadata entry of the committed revision |
/// | [`LoreEvent::FragmentWrite`](crate::interface::LoreEvent::FragmentWrite) | Emitted for each file fragment written or deduplicated during commit |
pub fn merge_into(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeIntoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_into_local)
}

fn merge_into_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeIntoArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        merge_into,
        move |repository, token, args| {
            let link_str = args.link.to_string();
            let ignore_links = args.ignore_links != 0;
            async move {
                let options = MergeIntoOptions {
                    message: args.message.to_string(),
                    link: if ignore_links || link_str.is_empty() {
                        None
                    } else {
                        Some(link_str)
                    },
                    ignore_links,
                    inherit_metadata: MetadataInherit::from_keys(
                        args.inherit_metadata
                            .as_slice()
                            .iter()
                            .map(LoreString::as_str),
                    ),
                    metadata: MetadataEntries::new(
                        args.metadata_keys,
                        args.metadata_values,
                        args.metadata_formats,
                    )?,
                };

                let branch =
                    branch::resolve_stacked_in_debug(repository.clone(), args.branch.as_str())
                        .await
                        .forward::<MergeError>("resolving branch")?;

                branch::merge::merge_into_boxed_in_debug(repository, &token, branch.id, options)
                    .await
            }
        },
    )
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_restart_local)]
/// Arguments for re-applying merge conflict resolution for the given paths.
pub struct LoreBranchMergeRestartArgs {
    /// Paths to re-materialize
    pub paths: LoreArray<LoreString>,
}

/// Re-applies merge conflict resolution for specified paths, re-materializing their working copies.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeConflictFile`](crate::interface::LoreEvent::BranchMergeConflictFile) | Emitted for each file with a remaining merge conflict |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted during file realization during restart |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file re-materialized during restart |
pub fn merge_restart(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_restart_local)
}

fn merge_restart_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeRestartArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_restart,
        move |repository, token, args| async move {
            branch::merge::merge_restart_boxed_in_debug(repository, &token, args.paths).await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_resolve_local)]
/// Arguments for marking conflicted paths as resolved.
pub struct LoreBranchMergeResolveArgs {
    /// Paths to mark resolved
    pub paths: LoreArray<LoreString>,
}

/// Marks specified conflicted paths as resolved in the current branch merge.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeResolveFile`](crate::interface::LoreEvent::BranchMergeResolveFile) | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | [`LoreEvent::BranchMergeResolveRevision`](crate::interface::LoreEvent::BranchMergeResolveRevision) | Emitted with the updated staged revision after resolve completes |
pub fn merge_resolve(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_resolve_local)
}

fn merge_resolve_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_resolve,
        move |repository, token, args| async move {
            branch::merge::branch_merge_resolve_boxed_in_debug(repository, &token, args.paths).await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_resolve_mine_local)]
/// Arguments for resolving conflicts by accepting the local ("mine") version.
pub struct LoreBranchMergeResolveMineArgs {
    /// Paths to resolve as "mine"
    pub paths: LoreArray<LoreString>,
}

/// Resolves merge conflicts for specified paths by accepting the local ("mine") version.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeResolveFile`](crate::interface::LoreEvent::BranchMergeResolveFile) | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | [`LoreEvent::BranchMergeResolveRevision`](crate::interface::LoreEvent::BranchMergeResolveRevision) | Emitted with the updated staged revision |
pub fn merge_resolve_mine(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_resolve_mine_local)
}

fn merge_resolve_mine_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveMineArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_resolve_mine,
        move |repository, token, args| async move {
            branch::merge::merge_resolve_mine_boxed_in_debug(repository, &token, args.paths).await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(merge_resolve_theirs_local)]
/// Arguments for resolving conflicts by accepting the incoming ("theirs") version.
pub struct LoreBranchMergeResolveTheirsArgs {
    /// Paths to resolve as "theirs"
    pub paths: LoreArray<LoreString>,
}

/// Resolves merge conflicts for specified paths by accepting the incoming ("theirs") version.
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
/// ## Merge Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchMergeResolveFile`](crate::interface::LoreEvent::BranchMergeResolveFile) | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | [`LoreEvent::BranchMergeResolveRevision`](crate::interface::LoreEvent::BranchMergeResolveRevision) | Emitted with the updated staged revision |
pub fn merge_resolve_theirs(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, merge_resolve_theirs_local)
}

fn merge_resolve_theirs_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMergeResolveTheirsArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        merge_resolve_theirs,
        move |repository, token, args| async move {
            branch::merge::merge_resolve_theirs_boxed_in_debug(repository, &token, args.paths).await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(push_local)]
/// Arguments for pushing a branch and its revisions to the remote.
pub struct LoreBranchPushArgs {
    /// Optional branch to push, current branch if not given
    pub branch: LoreString,
    /// Allow the server to fast-forward merge if the target branch head has moved
    pub fast_forward_merge: u8,
}

/// Pushes the current or specified branch and its revisions to the remote.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchPush`](crate::interface::LoreEvent::BranchPush) | Emitted when push begins, includes branch name and revision info |
/// | [`LoreEvent::BranchPushBranchCreateBegin`](crate::interface::LoreEvent::BranchPushBranchCreateBegin) | Emitted when creating the remote branch (first push) |
/// | [`LoreEvent::BranchPushBranchCreateEnd`](crate::interface::LoreEvent::BranchPushBranchCreateEnd) | Emitted when remote branch creation completes |
/// | [`LoreEvent::BranchPushRevisionUpdateBegin`](crate::interface::LoreEvent::BranchPushRevisionUpdateBegin) | Emitted when updating a revision on the remote |
/// | [`LoreEvent::BranchPushRevisionUpdateEnd`](crate::interface::LoreEvent::BranchPushRevisionUpdateEnd) | Emitted when a revision update completes |
/// | [`LoreEvent::BranchPushFragmentBegin`](crate::interface::LoreEvent::BranchPushFragmentBegin) | Emitted when uploading fragment data begins |
/// | [`LoreEvent::BranchPushFragmentProgress`](crate::interface::LoreEvent::BranchPushFragmentProgress) | Emitted periodically during fragment upload |
/// | [`LoreEvent::BranchPushFragmentEnd`](crate::interface::LoreEvent::BranchPushFragmentEnd) | Emitted when fragment upload completes |
/// | [`LoreEvent::BranchPushRevisionPushBegin`](crate::interface::LoreEvent::BranchPushRevisionPushBegin) | Emitted when pushing a revision to the remote begins |
/// | [`LoreEvent::BranchPushRevisionPushUpdate`](crate::interface::LoreEvent::BranchPushRevisionPushUpdate) | Emitted with progress updates during revision push |
/// | [`LoreEvent::BranchPushRevisionPushEnd`](crate::interface::LoreEvent::BranchPushRevisionPushEnd) | Emitted when revision push completes |
/// | [`LoreEvent::BranchPushStats`](crate::interface::LoreEvent::BranchPushStats) | Emitted once when the push finishes, with fragment dedup/copy/upload totals for the whole push. Requires `stats >= 1` on the global arguments |
pub fn push(
    globals: LoreGlobalArgs,
    args: LoreBranchPushArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, push_local)
}

fn push_local(
    globals: LoreGlobalArgs,
    args: LoreBranchPushArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        push,
        |repository, token, args| async move { push_impl(repository, &token, args).await },
    )
}

#[lore_macro::test_pub]
async fn push_impl(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    args: LoreBranchPushArgs,
) -> Result<(), branch::push::PushError> {
    repository
        .remote()
        .await
        .forward::<branch::push::PushError>("acquiring remote")?;

    let options = PushOptions {
        branch: args.branch.into(),
        fast_forward_merge: args.fast_forward_merge != 0,
    };

    // Push is never local
    repository.set_disable_upload(false);

    lore_revision::branch::push::push_boxed(repository, token, options).await
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(switch_local)]
/// Arguments for switching the working directory to a different branch or revision.
pub struct LoreBranchSwitchArgs {
    /// Name of the branch
    pub branch: LoreString,
    /// Hash of the revision
    pub revision: LoreString,
    /// Reset local modified files to match the incoming revision
    pub reset: u8,
    /// Only update anchor tracking without modifying or verifying files
    pub bare: u8,
}

/// Switches the working directory to a different branch or revision.
///
/// Warns, in a log event, of each edited file whose lock the branch it leaves holds for the caller.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchSwitchBegin`](crate::interface::LoreEvent::BranchSwitchBegin) | Emitted when branch switch starts |
/// | [`LoreEvent::BranchSwitchEnd`](crate::interface::LoreEvent::BranchSwitchEnd) | Emitted when branch switch completes successfully |
/// | [`LoreEvent::RevisionSyncTarget`](crate::interface::LoreEvent::RevisionSyncTarget) | Emitted with target revision info after resolving the switch target |
/// | [`LoreEvent::RevisionSyncFile`](crate::interface::LoreEvent::RevisionSyncFile) | Emitted for each file modified/added/deleted during switch |
/// | [`LoreEvent::RevisionSyncProgress`](crate::interface::LoreEvent::RevisionSyncProgress) | Emitted periodically during file realization |
/// | [`LoreEvent::RevisionSyncRevision`](crate::interface::LoreEvent::RevisionSyncRevision) | Emitted with the resulting revision after switch |
/// | [`LoreEvent::FilterExclude`](crate::interface::LoreEvent::FilterExclude) | Emitted for each path excluded by view or ignore filters |
/// | [`LoreEvent::RevisionResolve`](crate::interface::LoreEvent::RevisionResolve) | Emitted when resolving a revision number |
pub fn switch(
    globals: LoreGlobalArgs,
    args: LoreBranchSwitchArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, switch_local)
}

fn switch_local(
    globals: LoreGlobalArgs,
    args: LoreBranchSwitchArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    armed_on_ordinary_instance(repository_call_write(
        globals,
        callback,
        args,
        switch,
        move |repository, token, args| async move {
            let context = execution_context();
            let call = context.globals();
            let branch = args.branch.to_string();

            let options = BranchSwitchOptions {
                signature: args.revision.into(),
                local: call.local() || call.offline(),
                reset: args.reset != 0,
                search_nearest: call.search_nearest(),
                bare: args.bare != 0,
            };

            repository::branch_switch_boxed_in_debug(repository, &token, branch, options).await
        },
    ))
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(protect_local)]
/// Arguments for applying write protection to a branch.
pub struct LoreBranchProtectArgs {
    /// Name of the branch
    pub branch: LoreString,
}

/// Applies write protection to a branch.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchProtect`](crate::interface::LoreEvent::BranchProtect) | Emitted when the branch has been successfully protected |
pub fn protect(
    globals: LoreGlobalArgs,
    args: LoreBranchProtectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, protect_local)
}

fn protect_local(
    globals: LoreGlobalArgs,
    args: LoreBranchProtectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        protect,
        move |repository, _token, args| async move {
            branch::require_online_for_protect()?;
            let branch =
                branch::resolve_stacked_in_debug(repository.clone(), args.branch.as_str()).await?;

            branch::protect_stacked_in_debug(repository, branch.id).await
        },
    )
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(unprotect_local)]
/// Arguments for removing write protection from a branch.
pub struct LoreBranchUnprotectArgs {
    /// Name of the branch
    pub branch: LoreString,
}

/// Removes write protection from a branch.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchUnprotect`](crate::interface::LoreEvent::BranchUnprotect) | Emitted when the branch has been successfully unprotected |
pub fn unprotect(
    globals: LoreGlobalArgs,
    args: LoreBranchUnprotectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, unprotect_local)
}

fn unprotect_local(
    globals: LoreGlobalArgs,
    args: LoreBranchUnprotectArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        unprotect,
        move |repository, _token, args| async move {
            branch::require_online_for_protect()?;
            let branch =
                branch::resolve_stacked_in_debug(repository.clone(), args.branch.as_str()).await?;

            branch::unprotect_stacked_in_debug(repository, branch.id).await
        },
    )
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(archive_local)]
/// Arguments for archiving a branch locally and (unless local mode) on the remote.
pub struct LoreBranchArchiveArgs {
    /// Name of the branch
    pub branch: LoreString,
    /// If set, archive only in this layer (mount path relative to repo root)
    pub layer: LoreString,
    /// Also archive the branch in every configured layer
    pub include_layers: u8,
    /// If set, archive only in this link (mount path relative to repo root)
    pub link: LoreString,
    /// Also archive the branch in every configured link
    pub include_links: u8,
}

/// Archives a branch locally and, unless running in local mode, on the remote.
///
/// Archiving a remote branch that was never pushed or that another client already
/// archived is not an error. Any other remote failure, such as a missing
/// authorization, fails the call.
///
/// The current branch is refused with `DeleteCurrent`. A layer or link that fails to archive
/// the branch is logged as a warning naming its repository, and the call does not fail for it.
///
/// A dry run makes the same checks and archives nothing, locally, on the remote, or in a layer or
/// link. It reads the remote to tell whether the remote holds the branch, and fails where the
/// remote can't answer, as the archive would, without the event.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchArchive`](crate::interface::LoreEvent::BranchArchive) | Emitted once the local archive succeeds, even where the remote then fails, or on a dry run once the local checks pass and the remote has answered; `local` and `remote` tell where the archive reaches the branch |
pub fn archive(
    globals: LoreGlobalArgs,
    args: LoreBranchArchiveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, archive_local)
}

fn archive_local(
    globals: LoreGlobalArgs,
    args: LoreBranchArchiveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        archive,
        |repository, _token, args| archive_impl(repository, args),
    )
}

#[lore_macro::test_pub]
async fn archive_impl(
    repository: Arc<RepositoryContext>,
    args: LoreBranchArchiveArgs,
) -> Result<(), BranchError> {
    let branch = branch::resolve_stacked_in_debug(repository.clone(), args.branch.as_str()).await?;

    let layer_scope =
        CascadeScope::new(&args.layer, args.include_layers, "layer", "include_layers")?;
    let link_scope = CascadeScope::new(&args.link, args.include_links, "link", "include_links")?;

    // `branch::delete` refuses the current branch too, but the remote archive and the cascade
    // would still run after it, so the refusal comes first.
    if let Ok((_revision, current_branch)) =
        lore_revision::instance::load_current_anchor_boxed(&repository).await
        && current_branch == branch.id
    {
        return Err(BranchError::from(lore_base::error::DeleteCurrent {
            branch: branch.id.to_string(),
        }));
    }

    lore_debug!("Attempt archive of local branch");
    let remote = || {
        if execution_context().globals().local() {
            Either::Left(std::future::ready(Ok(false)))
        } else {
            Either::Right(branch::archive_remote_stacked_in_debug(
                &repository,
                branch.id,
            ))
        }
    };
    let (local_archive, remote_archive) =
        branch::archive_reporting(repository.clone(), branch.id, remote).await;

    // Runs even when the outer archive failed, so that a repeat of a partially
    // applied archive still converges on the layers and links.
    let cascade = match archive_layers(repository.clone(), branch.id, layer_scope).await {
        Ok(()) => archive_links(repository, branch.id, link_scope).await,
        Err(err) => Err(err),
    };

    // The local failure takes precedence over the remote's, and both over the cascade's.
    local_archive?;
    remote_archive?;
    cascade
}

/// A layer or link is a separate repository owning its own branch lifecycle, and
/// archiving deletes, so the cascade is asked for rather than assumed.
#[lore_macro::test_pub]
#[derive(Debug)]
enum CascadeScope {
    OuterOnly,
    Single(String),
    All,
}

impl CascadeScope {
    /// The CLI rejects the pair at the parser, but the IPC and C ABI callers
    /// reach these fields directly, where silently preferring one would archive
    /// somewhere the caller did not ask for.
    #[lore_macro::test_pub]
    fn new(
        path: &LoreString,
        include_all: u8,
        path_field: &str,
        include_field: &str,
    ) -> Result<Self, BranchError> {
        let path: Option<&str> = path.into();
        match (path, include_all) {
            (Some(_), 1..) => Err(lore_base::error::InvalidArguments {
                reason: format!("{path_field} and {include_field} cannot both be set"),
            }
            .into()),
            (Some(path), _) => Ok(Self::Single(path.to_string())),
            (None, 1..) => Ok(Self::All),
            (None, 0) => Ok(Self::OuterOnly),
        }
    }
}

async fn archive_layers(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    scope: CascadeScope,
) -> Result<(), BranchError> {
    let layers = match scope {
        CascadeScope::OuterOnly => return Ok(()),
        CascadeScope::All => layer::list_with_context(repository)
            .await
            .forward::<BranchError>("Failed to list layers")?
            .into_iter()
            .map(|(_layer, context)| context)
            .collect(),
        CascadeScope::Single(path) => {
            let layer = layer::list(repository.clone())
                .await
                .forward::<BranchError>("Failed to list layers")?
                .into_iter()
                .find(|layer| layer.target_path == path)
                .ok_or_else(|| -> BranchError { lore_base::error::NotALayer { path }.into() })?;
            vec![repository.to_layer_context(layer.repository).await]
        }
    };

    archive_in_repositories(layers, branch).await;
    Ok(())
}

async fn archive_links(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    scope: CascadeScope,
) -> Result<(), BranchError> {
    let links = match scope {
        CascadeScope::OuterOnly => return Ok(()),
        CascadeScope::All => link::list_with_context(repository)
            .await
            .forward::<BranchError>("Failed to list links")?
            .into_iter()
            .map(|target| target.context)
            .collect(),
        CascadeScope::Single(path) => vec![
            link::find_with_context(repository, &path)
                .await
                .forward::<BranchError>("Failed to resolve link")?
                .context,
        ],
    };

    archive_in_repositories(links, branch).await;
    Ok(())
}

/// A repository that never had the branch, or has no remote, has nothing to archive, which is the
/// cascade converging rather than a failure, so it is not reported. Any other failure is a
/// warning naming the repository: the outer archive stands. A dry run archives nothing, locally
/// or on a remote.
#[lore_macro::test_pub]
async fn archive_in_repositories(repositories: Vec<Arc<RepositoryContext>>, branch: BranchId) {
    let archive_remote = !execution_context().globals().local();

    for repository in repositories {
        lore_debug!("Attempt archive of branch in {}", repository.id);
        if let Err(err) = branch::delete_stacked_in_debug(repository.clone(), branch).await
            && !err.is_branch_not_found()
        {
            lore_warn!(
                "Failed to archive branch {branch} in repository {}: {err}",
                repository.id
            );
        }

        if archive_remote
            && let Err(err) = branch::archive_remote_stacked_in_debug(&repository, branch).await
        {
            lore_warn!(
                "Failed to archive branch {branch} on the remote of repository {}: {err}",
                repository.id
            );
        }
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(reset_local)]
/// Arguments for resetting a branch's local LATEST pointer to a specific revision.
pub struct LoreBranchResetArgs {
    /// Revision to reset the local LATEST pointer to
    pub revision: LoreString,
    /// Branch to reset, current branch if empty
    pub branch: LoreString,
}

/// Resets the local LATEST pointer of a branch to a specific revision.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchReset`](crate::interface::LoreEvent::BranchReset) | Emitted when the branch has been reset to the target revision |
pub fn reset(
    globals: LoreGlobalArgs,
    args: LoreBranchResetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, reset_local)
}

fn reset_local(
    globals: LoreGlobalArgs,
    args: LoreBranchResetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        reset,
        |repository, token, args| async move { reset_impl(repository, &token, args).await },
    )
}

async fn reset_impl(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    args: LoreBranchResetArgs,
) -> Result<(), ResetError> {
    branch::reset::reset_boxed_in_debug(
        repository,
        token,
        args.branch.to_string(),
        args.revision.to_string(),
    )
    .await
}

#[repr(C)]
#[derive(
    Debug, Clone, PartialEq, LoreArgs, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[handler(latest_list_local)]
/// Arguments for listing a branch's LATEST revision history.
pub struct LoreBranchLatestListArgs {
    /// Branch to list, current branch if empty
    pub branch: LoreString,
    /// Maximum entries to return (`0` uses the default of 30)
    pub limit: u32,
}

/// Lists a branch's LATEST revision history, most recent first.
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
/// ## Branch Events
///
/// | Event | Description |
/// |-------|-------------|
/// | [`LoreEvent::BranchLatestListEntry`](crate::interface::LoreEvent::BranchLatestListEntry) | Emitted for each revision the branch LATEST has held, most recent first |
pub fn latest_list(
    globals: LoreGlobalArgs,
    args: LoreBranchLatestListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, latest_list_local)
}

fn latest_list_local(
    globals: LoreGlobalArgs,
    args: LoreBranchLatestListArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        latest_list,
        |repository, _token, args| latest_list_impl(repository, args),
    )
}

async fn latest_list_impl(
    repository: Arc<RepositoryContext>,
    args: LoreBranchLatestListArgs,
) -> Result<(), BranchError> {
    let options = ListOptions {
        branch: args.branch.into(),
        limit: args.limit,
    };

    branch::latest::list_stacked_in_debug(repository, options).await
}

// --- Branch metadata commands ---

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
#[handler(metadata_get_local)]
/// Arguments for retrieving branch metadata (one key or all).
pub struct LoreBranchMetadataGetArgs {
    /// Branch name or identifier
    pub branch: LoreString,
    /// Metadata key (empty string lists all)
    pub key: LoreString,
}

/// Resolve a branch name or identifier to its id, defaulting to the current branch when the
/// name is empty. Branch metadata commands accept an optional branch and operate on the
/// instance's current branch when none is given.
async fn resolve_branch_id_or_current(
    repository: Arc<RepositoryContext>,
    branch: &str,
) -> Result<BranchId, BranchMetadataError> {
    if branch.is_empty() {
        let (_revision, current_branch) =
            lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .map_err(|_err| lore_base::error::InvalidArguments {
                    reason: "no current branch to operate on; specify --branch".into(),
                })?;
        return Ok(current_branch);
    }

    match branch::resolve_stacked_in_debug(repository, branch).await {
        Ok(status) => Ok(status.id),
        Err(err) if !err.is_branch_not_found() => Err(err).forward_any("resolving branch"),
        Err(_err) => Err(BranchMetadataError::from(
            lore_base::error::InvalidArguments {
                reason: format!("branch '{branch}' not found"),
            },
        )),
    }
}

/// Retrieves branch metadata. If `key` is non-empty, returns that single key's value.
/// If `key` is empty, returns all metadata entries.
pub fn metadata_get(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_get_local)
}

fn metadata_get_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataGetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_get,
        move |repository, _token, args| {
            let branch_name = args.branch.to_string();
            let key = if args.key.is_empty() {
                None
            } else {
                Some(args.key.to_string())
            };
            async move {
                let branch_id =
                    resolve_branch_id_or_current(repository.clone(), &branch_name).await?;

                lore_revision::metadata::branch::get_boxed(
                    repository,
                    branch_id,
                    key.as_deref(),
                    execution_context().globals().local(),
                )
                .await
            }
        },
    )
}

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
#[handler(metadata_set_local)]
/// Arguments for setting one or more key-value pairs on branch metadata.
pub struct LoreBranchMetadataSetArgs {
    /// Branch name or identifier
    pub branch: LoreString,
    /// Metadata keys to set (parallel with `values`/`formats`)
    pub keys: LoreArray<LoreString>,
    /// Values to set, one per key (decoded per the matching `formats` entry). A value with the format
    /// `LORE_METADATA_TYPE_BINARY` is the UTF-8 path of a file: Lore stores the file's content and
    /// records its address as a `LORE_METADATA_TYPE_ADDRESS` value
    pub values: LoreArray<LoreString>,
    /// Value type for each key, one per key
    pub formats: LoreArray<LoreMetadataType>,
}

/// Sets one or more metadata key-value pairs on the branch metadata.
pub fn metadata_set(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_set_local)
}

fn metadata_set_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataSetArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_set,
        |repository, _token, args| metadata_set_impl(repository, args),
    )
}

/// Sets the metadata `args` names on the branch it names, or on the current branch.
#[lore_macro::test_pub]
async fn metadata_set_impl(
    repository: Arc<RepositoryContext>,
    args: LoreBranchMetadataSetArgs,
) -> Result<(), BranchMetadataError> {
    use lore_revision::metadata::Metadata;
    use lore_revision::metadata::MetadataType;

    let branch_id = resolve_branch_id_or_current(repository.clone(), args.branch.as_str()).await?;

    let keys: Vec<_> = args
        .keys
        .as_slice()
        .iter()
        .map(|k| k.as_str().as_bytes())
        .collect();

    let mut encoded_values: Vec<Vec<u8>> = Vec::with_capacity(args.values.as_slice().len());
    let mut formats: Vec<MetadataType> = Vec::with_capacity(args.formats.as_slice().len());
    for (v, f) in args
        .values
        .as_slice()
        .iter()
        .zip(args.formats.as_slice().iter())
    {
        let metadata_type = *f;
        encoded_values.push(
            Metadata::decode_to_value(v.as_str(), &metadata_type).map_err(|e| {
                lore_base::error::InvalidArguments {
                    reason: format!("invalid metadata value '{}': {e}", v.as_str()),
                }
            })?,
        );
        formats.push(metadata_type);
    }
    let values: Vec<&[u8]> = encoded_values.iter().map(|v| v.as_slice()).collect();

    lore_revision::metadata::branch::set_boxed(repository, branch_id, &keys, &values, &formats)
        .await
}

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
#[handler(metadata_clear_local)]
/// Arguments for removing keys from branch metadata.
pub struct LoreBranchMetadataClearArgs {
    /// Branch name or identifier
    pub branch: LoreString,
    /// Keys to clear (empty array clears all user-defined keys)
    pub keys: LoreArray<LoreString>,
}

/// Removes metadata keys from the branch metadata.
pub fn metadata_clear(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, metadata_clear_local)
}

fn metadata_clear_local(
    globals: LoreGlobalArgs,
    args: LoreBranchMetadataClearArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    repository_call_write(
        globals,
        callback,
        args,
        metadata_clear,
        move |repository, _token, args| {
            let branch_name = args.branch.to_string();
            let keys: Vec<String> = args.keys.as_slice().iter().map(|k| k.to_string()).collect();
            async move {
                let branch_id =
                    resolve_branch_id_or_current(repository.clone(), &branch_name).await?;

                let key_refs: Vec<&str> = keys.iter().map(|s| s.as_str()).collect();
                lore_revision::metadata::branch::clear_boxed(repository, branch_id, &key_refs).await
            }
        },
    )
}
