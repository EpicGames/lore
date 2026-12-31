// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use clap::Args;
use clap::Subcommand;
use lore::branch::LoreBranchMetadataClearArgs;
use lore::branch::LoreBranchMetadataGetArgs;
use lore::branch::LoreBranchMetadataSetArgs;
use lore::call_delegation::run_command;
use lore::interface::Context;
use lore::interface::LoreArray;
use lore::interface::LoreBranchArchiveArgs;
use lore::interface::LoreBranchCreateArgs;
use lore::interface::LoreBranchDiffArgs;
use lore::interface::LoreBranchInfoArgs;
use lore::interface::LoreBranchLatestListArgs;
use lore::interface::LoreBranchListArgs;
use lore::interface::LoreBranchLocation;
use lore::interface::LoreBranchMergeAbortArgs;
use lore::interface::LoreBranchMergeConflictsListArgs;
use lore::interface::LoreBranchMergeIntoArgs;
use lore::interface::LoreBranchMergeLinkPinConflictEventData;
use lore::interface::LoreBranchMergeLinkPinResolvedEventData;
use lore::interface::LoreBranchMergeResolveArgs;
use lore::interface::LoreBranchMergeResolveMineArgs;
use lore::interface::LoreBranchMergeResolveTheirsArgs;
use lore::interface::LoreBranchMergeRestartArgs;
use lore::interface::LoreBranchMergeStartArgs;
use lore::interface::LoreBranchMergeUnresolveArgs;
use lore::interface::LoreBranchProtectArgs;
use lore::interface::LoreBranchPushArgs;
use lore::interface::LoreBranchResetArgs;
use lore::interface::LoreBranchSwitchArgs;
use lore::interface::LoreBranchUnprotectArgs;
use lore::interface::LoreEvent;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreLinkPinResolution;
use lore::interface::LoreMetadataType;
use lore::interface::LoreString;
use lore::interface::Partition;
use parking_lot::Mutex;

use crate::cli::EventCallbackExt;
use crate::cli::EventCallbackFn;
use crate::cli::output_formatter;
use crate::commands::auth;
use crate::commands::file::FileDiffPatchArgs;
use crate::commands::file::print_file_diff;
use crate::commands::scope;
use crate::eprintln;
use crate::pager::Pager;
use crate::println;
use crate::progress_bar::ProgressBar;
use crate::progress_bar::progress_debug;
use crate::progress_bar::sync::apply_sync_progress_to_bar;
use crate::stats_display;
use crate::styling::BranchStyles;
use crate::styling::CommonStyles;
use crate::styling::FileActionStyle;
use crate::styling::LogStyles;
use crate::util;
use crate::util::convert_paths_and_targets;
use crate::util::format_bytes_to_string;
use crate::util::merge_result_display;
use crate::util::progress_info_display;

#[derive(Args)]
pub struct BranchCreateArgs {
    /// Name of the branch
    #[clap(value_name = "branch")]
    name: String,

    /// Optional explicit branch ID (hex-encoded 16-byte identifier)
    #[clap(long = "id", value_name = "id")]
    id: Option<String>,

    /// Scope to create the branch in, by ID or by the name of a live scope, which the remote is
    /// asked for. Without it a new branch inherits the scope of its parent, and an archived branch
    /// that `--id` restores keeps its scope. Push a branch created with `--scope` before the
    /// branches created off it: a branch the remote creates takes the scope of the nearest branch
    /// of its stack the remote holds, and keeps it. A server that predates scopes fails the create
    /// as unsupported, and puts a branch whose first push it receives in the default scope
    #[clap(long = "scope", value_name = "id|name")]
    scope: Option<String>,
}

#[derive(Args)]
pub struct BranchInfoArgs {
    /// Name of the branch
    #[clap(value_name = "branch")]
    name: Option<String>,
}

#[derive(Args)]
pub struct BranchPushArgs {
    /// Optional name or identifier of the branch, push current branch if not specified
    #[clap(value_name = "branch")]
    name: Option<String>,

    /// Allow the server to fast-forward merge if the target branch head has moved
    #[clap(long)]
    fast_forward_merge: bool,
}

#[derive(Args)]
pub struct BranchSwitchArgs {
    /// Name of the branch
    #[clap(value_name = "branch")]
    name: String,

    /// Revision to switch to
    #[clap(value_name = "revision")]
    revision: Option<String>,

    /// Do a dry run sync and only report what changes would be done, do not change anything in the file system
    #[clap(long, action)]
    dry_run: bool,

    /// Keep last local latest revision, do not sync latest revision from remote (implied by offline mode)
    #[clap(long, action)]
    local: bool,

    /// Reset any local modified files to match the incoming revision
    #[clap(long, action)]
    reset: bool,

    /// Only update anchor tracking without modifying or verifying files, useful for bare repositories. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
    #[clap(long, action)]
    bare: bool,
}

#[derive(Clone, Args)]
#[group(required = true, multiple = false)]
pub struct BranchSourceSpecifier {
    /// Name of the source branch to merge into the current branch
    #[clap(value_name = "branch")]
    name: Option<String>,

    /// ID of the source branch to merge into the current branch
    #[clap(long, value_name = "branch-id", conflicts_with = "name")]
    id: Option<Context>,
}

impl From<&BranchSourceSpecifier> for LoreString {
    fn from(value: &BranchSourceSpecifier) -> Self {
        if let Some(name) = value.name.as_deref() {
            return name.into();
        }

        eprintln!(
            "Use of --branch-id is deprecated, the branch name argument can now take an ID directly"
        );
        value.id.unwrap_or_default().to_string().into()
    }
}

#[derive(Args)]
#[command(subcommand_negates_reqs = true)]
pub struct BranchMergeArgs {
    /// Merge action
    #[command(subcommand)]
    subcommand: Option<BranchMergeCommands>,

    /// Source branch to merge into the current branch
    #[clap(flatten)]
    branch: BranchSourceSpecifier,

    /// Change the message for committing when no conflicts arise from the merge
    #[clap(long, action)]
    message: Option<String>,

    /// Carry this metadata key from the source revision onto the merge
    /// revision. Repeatable. Pass `*` to carry every key that is not reserved
    /// to the merge itself. Carries nothing when not given.
    #[clap(long = "inherit-metadata", value_name = "KEY")]
    inherit_metadata: Vec<String>,

    /// Set this metadata on the merge revision, over what the merge carries and `merged-by`, as a
    /// string. The commit of the merge writes its own keys, such as `message` and `committed-by`,
    /// over it. Repeatable. The value starts after the first `=`. The key `branch` is refused.
    #[clap(long = "metadata", value_name = "KEY=VALUE", value_parser = util::parse_metadata_entry)]
    metadata: Vec<(String, String)>,

    /// Per-link auto commit message. Takes two values: <path> <message>. Can be specified multiple times.
    #[clap(long = "link-message", num_args = 2, value_names = ["PATH", "MESSAGE"])]
    link_messages: Vec<String>,
}

#[derive(Args)]
pub struct BranchMergeStartArgs {
    /// Source branch to merge into the current branch
    #[clap(flatten)]
    branch: BranchSourceSpecifier,

    /// Change the message for committing when no conflicts arise from the merge
    #[clap(long, action)]
    message: Option<String>,

    /// Disable auto commits even if no conflicts arise from the merge.
    #[clap(long, action)]
    no_commit: bool,

    /// Do a dry run merge start and only report what changes would be done, do not change anything in the file system
    #[clap(long, action)]
    dry_run: bool,

    /// Merge only a specific linked repository at the given mount path
    #[clap(long, conflicts_with = "ignore_links")]
    link: Option<String>,

    /// Merge only the main repository, skipping all linked repositories
    #[clap(long, action, conflicts_with = "link")]
    ignore_links: bool,

    /// Carry this metadata key from the source revision onto the merge
    /// revision. Repeatable. Pass `*` to carry every key that is not reserved
    /// to the merge itself. Carries nothing when not given.
    #[clap(long = "inherit-metadata", value_name = "KEY")]
    inherit_metadata: Vec<String>,

    /// Set this metadata on the merge revision, over what the merge carries and `merged-by`, as a
    /// string. The commit of the merge writes its own keys, such as `message` and `committed-by`,
    /// over it. With `--link`, after the merge stops on a conflict or runs with `--no-commit`, the
    /// `lore commit` of the whole instance that finishes it records this metadata only when given
    /// it as `--metadata`. Repeatable. The value starts after the first `=`. The key `branch` is
    /// refused.
    #[clap(long = "metadata", value_name = "KEY=VALUE", value_parser = util::parse_metadata_entry)]
    metadata: Vec<(String, String)>,

    /// Per-link auto commit message. Takes two values: <path> <message>. Can be specified multiple times.
    #[clap(
        long = "link-message",
        num_args = 2,
        value_names = ["PATH", "MESSAGE"],
        conflicts_with = "ignore_links"
    )]
    link_messages: Vec<String>,
}

#[derive(Args)]
pub struct BranchMergeAbortArgs {
    /// Abort only a specific linked repository merge at the given mount path
    #[clap(long, conflicts_with = "ignore_links")]
    link: Option<String>,

    /// Abort only the main repository merge, keeping link pin updates
    #[clap(long, conflicts_with = "link")]
    ignore_links: bool,
}

#[derive(Clone, Args)]
#[group(required = true, multiple = false)]
pub struct BranchTargetSpecifier {
    /// Name of the target branch to merge the current branch into
    #[clap(value_name = "branch")]
    name: String,

    /// ID of the target branch to merge the current branch into
    #[clap(long, value_name = "branch-id", conflicts_with = "name")]
    id: Option<Context>,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct BranchMergeUnresolveArgs {
    /// Any number of paths or files to unresolve
    #[clap(value_name = "paths", num_args = 1..)]
    paths: Option<Vec<String>>,

    /// Path to a targets file.
    /// Relative entries are resolved from the directory containing the targets file.
    #[clap(long, value_name = "file")]
    targets: Option<String>,
}

#[derive(Args)]
pub struct BranchMergeIntoArgs {
    /// Name of the branch to merge into
    #[clap(flatten)]
    branch: BranchTargetSpecifier,

    /// Commit message
    message: String,

    /// Merge only a specific linked repository at the given mount path
    #[clap(long, conflicts_with = "ignore_links")]
    link: Option<String>,

    /// Merge only the main repository, skipping all linked repositories
    #[clap(long, action, conflicts_with = "link")]
    ignore_links: bool,

    /// Carry this metadata key from the current branch onto the revision
    /// created on the target branch. Repeatable. Pass `*` to carry every key
    /// that is not reserved to the merge itself. Carries nothing when not
    /// given.
    #[clap(long = "inherit-metadata", value_name = "KEY")]
    inherit_metadata: Vec<String>,

    /// Set this metadata on the revision created on the target branch, over what the merge
    /// carries and writes, as a string. Repeatable. The value starts after the first `=`.
    /// The key `branch` is refused.
    #[clap(long = "metadata", value_name = "KEY=VALUE", value_parser = util::parse_metadata_entry)]
    metadata: Vec<(String, String)>,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct BranchMergeRestartArgs {
    /// Any number of paths or files to restart
    #[clap(value_name = "paths", num_args = 1..)]
    paths: Option<Vec<String>>,

    /// Path to a targets file.
    /// Relative entries are resolved from the directory containing the targets file.
    #[clap(long, value_name = "file")]
    targets: Option<String>,
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct BranchMergeResolveArgs {
    /// Merge action
    #[command(subcommand)]
    subcommand: Option<BranchMergeResolveCommands>,

    /// Any number of paths or files to reset
    #[clap(value_name = "paths", num_args = 1..)]
    paths: Option<Vec<String>>,

    /// Path to a targets file.
    /// Relative entries are resolved from the directory containing the targets file.
    #[clap(long, value_name = "file")]
    targets: Option<String>,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct BranchMergeResolveSubcommandArgs {
    /// Any number of paths or files to stage
    #[clap(value_name = "paths", num_args = 1..)]
    paths: Option<Vec<String>>,

    /// Path to a targets file.
    /// Relative entries are resolved from the directory containing the targets file.
    #[clap(long, value_name = "file")]
    targets: Option<String>,
}

#[derive(Subcommand)]
pub enum BranchMergeResolveCommands {
    /// Resolve using my changes
    Mine(BranchMergeResolveSubcommandArgs),

    /// Resolve using their changes
    Theirs(BranchMergeResolveSubcommandArgs),
}

#[derive(Args)]
pub struct BranchDiffArgs {
    /// Name of the source branch
    #[clap(long, value_name = "source")]
    source: Option<String>,

    /// Name of the target branch
    #[clap(value_name = "target")]
    target: String,

    /// Attempt to auto resolve conflicts if true
    #[clap(long, action)]
    auto_resolve: bool,

    #[clap(flatten)]
    patch: FileDiffPatchArgs,
}

#[derive(Args)]
pub struct BranchProtectArgs {
    /// Name of the branch to protect
    #[clap(value_name = "branch")]
    branch: String,
}

#[derive(Args)]
pub struct BranchUnprotectArgs {
    /// Name of the branch to unprotect
    #[clap(value_name = "branch")]
    branch: String,
}

#[derive(Args)]
pub struct BranchArchiveArgs {
    /// Name of the branch to archive
    #[clap(value_name = "branch")]
    branch: String,

    /// Also archive the branch in every configured layer
    #[clap(long, action, conflicts_with = "layer")]
    include_layers: bool,

    /// Also archive the branch in the layer at the given mount path
    #[clap(long, value_name = "path", conflicts_with = "include_layers")]
    layer: Option<String>,

    /// Also archive the branch in every configured link
    #[clap(long, action, conflicts_with = "link")]
    include_links: bool,

    /// Also archive the branch in the link at the given mount path
    #[clap(long, value_name = "path", conflicts_with = "include_links")]
    link: Option<String>,
}

#[derive(Subcommand)]
pub enum BranchMergeCommands {
    /// Marks the merge unresolved
    Unresolve(BranchMergeUnresolveArgs),

    /// Merge into branch
    ///
    /// A target branch whose latest revision the current branch has not merged is refused with exit
    /// status 41: merge the target branch into the current branch first.
    Into(BranchMergeIntoArgs),

    /// Start a merge process
    Start(BranchMergeStartArgs),

    /// Restart the merge, resetting the current merge state
    Restart(BranchMergeRestartArgs),

    /// Resolves the merge
    Resolve(BranchMergeResolveArgs),

    /// Abort a merge process
    Abort(BranchMergeAbortArgs),

    /// Conflicts held by the merge in progress
    Conflicts(BranchMergeConflictsArgs),
}

#[derive(Args)]
pub struct BranchMergeConflictsArgs {
    #[command(subcommand)]
    subcommand: BranchMergeConflictsCommands,
}

#[derive(Subcommand)]
pub enum BranchMergeConflictsCommands {
    /// List every conflict the merge still holds
    List,
}

#[derive(Args)]
pub struct BranchArgs {
    #[command(subcommand)]
    pub command: BranchCommands,
}

#[derive(Args)]
pub struct BranchListArgs {
    /// Include archived local branches
    #[clap(long)]
    archived: bool,
}

#[derive(Args)]
pub struct BranchResetArgs {
    /// Revision to reset the local latest pointer to
    #[clap(value_name = "revision")]
    revision: String,
    /// Branch to reset, or the current branch if not set
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

#[derive(Subcommand)]
pub enum BranchCommands {
    /// List the local branches, or the remote's branches with `--remote`
    List(BranchListArgs),

    /// Get info about the given branch
    Info(BranchInfoArgs),

    /// Create a new branch
    ///
    /// The command also creates the branch in each linked repository, except those linked with
    /// --disable-branching and those that refuse you. Where it can't start there, as the links pin
    /// revisions that diverged, the remote lacks the one it would start at or, as far as the local
    /// store knows, one below it, or the branch couldn't hold an uncommitted change below a link,
    /// the command fails and creates no branch. The branch is created in the layers last: where
    /// that fails, the repository already has the branch, and with --force the old one is replaced.
    ///
    /// With --force, a branch the command finds under the name is archived, locally and, where it
    /// can be, on the remote, and the new branch takes the name. The repository's links are checked
    /// before anything is archived, but not those of its layers. Where the archive fails and the
    /// name is still taken, the command creates no branch and fails with the reason, such as that
    /// the branch is protected, that it is the default or the current branch, or that the remote
    /// refused. Where the remote's archive fails and the name is free, as where the remote can't be
    /// reached, the command creates the branch, and the remote may keep the old one.
    ///
    /// Uncommitted edits come along to the new branch, and locks stay with the branch that holds
    /// them. Where the server serves causal locks, the command names each file with an edit marked
    /// dirty or staged whose lock the branch you leave holds for you, with the command that moves
    /// it, or, where the branch you come to is in another scope, the command that locks the file
    /// there. It doesn't ask the server with --local, --offline or --dry-run
    Create(BranchCreateArgs),

    /// Switch to a different branch
    ///
    /// Uncommitted edits come along, unless --reset discards them, and locks stay with the branch
    /// that holds them. Where the server serves causal locks, the command names each file with an
    /// edit marked dirty, or staged under --force, whose lock the branch you leave holds for you,
    /// with the command that moves it, or, where the branch you come to is in another scope, the
    /// command that locks the file there. It doesn't ask the server with --local, --offline or
    /// --dry-run
    Switch(BranchSwitchArgs),

    /// Push commits to remote
    Push(BranchPushArgs),

    /// Merge two branches
    Merge(Box<BranchMergeArgs>),

    /// Diff two branches using the common ancestor base revision
    /// Will calculate the set of changes between source branch latest revision
    /// and the base revision that is not in the set of changes between the
    /// target branch latest revision and the base revision
    Diff(BranchDiffArgs),

    /// Archive an existing branch
    Archive(BranchArchiveArgs),

    /// Reset local latest pointer for a branch
    Reset(BranchResetArgs),

    // History,
    // Find,
    /// Protect a branch from direct pushes
    Protect(BranchProtectArgs),

    /// Remove push protection from a branch
    Unprotect(BranchUnprotectArgs),

    /// Branch latest related commands
    Latest(BranchLatestArgs),

    /// Branch metadata operations
    Metadata(BranchMetadataArgs),
}

#[derive(Args)]
pub struct BranchLatestArgs {
    #[command(subcommand)]
    subcommand: BranchLatestCommands,
}

#[derive(Subcommand)]
pub enum BranchLatestCommands {
    /// List previous latest pointers of a branch
    List(BranchLatestListArgs),
}

#[derive(Args)]
pub struct BranchLatestListArgs {
    /// Branch to query
    #[clap(long, value_name = "branch")]
    pub branch: Option<String>,

    /// Max number of history entries to show
    pub limit: Option<u32>,
}

#[derive(Args)]
pub struct BranchMetadataArgs {
    #[command(subcommand)]
    pub command: BranchMetadataCommands,
}

#[derive(Subcommand)]
pub enum BranchMetadataCommands {
    /// Get metadata from the branch (omit key to list all)
    Get(BranchMetadataGetArgs),

    /// Set metadata on the branch
    Set(BranchMetadataSetArgs),

    /// Clear metadata from the branch
    Clear(BranchMetadataClearArgs),
}

#[derive(Args)]
pub struct BranchMetadataGetArgs {
    /// Attribute to get (omit to list all)
    #[clap(value_name = "key")]
    key: Option<String>,

    /// Branch name (uses current branch if not specified)
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

#[derive(Args)]
pub struct BranchMetadataSetArgs {
    /// Metadata key/value pairs
    #[clap(value_name = "pairs", num_args = 1..)]
    pairs: Option<Vec<String>>,

    /// Indicator that values are paths to binary files
    #[clap(long, action)]
    binary: bool,

    /// Indicator that values are numeric (u64)
    #[clap(long, action, conflicts_with = "binary")]
    numeric: bool,

    /// Branch name (uses current branch if not specified)
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

#[derive(Args)]
pub struct BranchMetadataClearArgs {
    /// Keys to clear (omit to clear all user-defined keys)
    #[clap(value_name = "keys", num_args = 0..)]
    keys: Option<Vec<String>>,

    /// Branch name (uses current branch if not specified)
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

fn handle_branch_latest_commands(globals: LoreGlobalArgs, args: &BranchLatestArgs) -> u8 {
    match &args.subcommand {
        BranchLatestCommands::List(args) => handle_branch_latest_list(globals, args),
    }
}

fn handle_branch_latest_list(globals: LoreGlobalArgs, args: &BranchLatestListArgs) -> u8 {
    let args = LoreBranchLatestListArgs {
        branch: args.branch.clone().into(),
        limit: args.limit.unwrap_or_default(),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchLatestListEntry(data) => {
                println!("{}", data.revision);
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));
    return run_command(globals, args.into(), callback) as u8;
}

fn handle_branch_create(globals: LoreGlobalArgs, args: &BranchCreateArgs) -> u8 {
    let _spinner = ProgressBar::new_spinner("Creating branch...");

    let branch = LoreString::from(&args.name);
    let category = LoreString::default();

    let id = LoreString::from(args.id.as_deref().unwrap_or_default());
    let create_args = LoreBranchCreateArgs {
        branch,
        category,
        id,
        scope: LoreString::from(&args.scope),
    };

    let dry_run = globals.dry_run();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchCreate(data) => {
                if dry_run {
                    println!(
                        "{}Would create branch{} {}{}{} at revision {}",
                        CommonStyles::SUCCESS,
                        anstyle::Reset,
                        BranchStyles::CURRENT_BRANCH,
                        data.name.as_str(),
                        anstyle::Reset,
                        data.latest,
                    );
                } else if data.is_commit == 0 {
                    println!(
                        "{}Created branch{} {}{}{} at revision {}",
                        CommonStyles::SUCCESS,
                        anstyle::Reset,
                        BranchStyles::CURRENT_BRANCH,
                        data.name.as_str(),
                        anstyle::Reset,
                        data.latest,
                    );
                } else {
                    println!(
                        "{}Created branch{} {}{}{} at new revision {} (updated for linked repositories)",
                        CommonStyles::SUCCESS,
                        anstyle::Reset,
                        BranchStyles::CURRENT_BRANCH,
                        data.name.as_str(),
                        anstyle::Reset,
                        data.latest,
                    );
                }
            }
            LoreEvent::BranchScope(data) => {
                println!(
                    "  {}Scope:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    scope::branch_scope_line(data),
                );
            }
            LoreEvent::LinkBranchCreate(data) => {
                let outcome = if data.reused != 0 {
                    "reusing existing branch"
                } else {
                    "created branch"
                };
                println!(
                    "Link {}: {outcome} {}{}{} at revision {}",
                    data.link_path.as_str(),
                    BranchStyles::CURRENT_BRANCH,
                    data.branch,
                    anstyle::Reset,
                    data.revision,
                );
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, create_args.into(), callback) as u8;
}

fn handle_branch_info(globals: LoreGlobalArgs, args: &BranchInfoArgs) -> u8 {
    let branch = LoreString::from(&args.name);

    let info_args = LoreBranchInfoArgs {
        branch,
        link: LoreString::default(),
    };

    let description = Arc::new(Mutex::new(None));
    let description_cb = description.clone();
    let scope_line = Arc::new(Mutex::new(None));
    let scope_line_cb = scope_line.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchInfo(data) => {
                *description_cb.lock() = Some(data.clone());
            }
            LoreEvent::BranchScope(data) => {
                *scope_line_cb.lock() = Some(scope::branch_scope_line(data));
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals.clone(), info_args.into(), callback) as u8;

    if status != 0 {
        return status;
    }

    if let Some(data) = description.lock().clone() {
        println!(
            "{}Branch{} {}{}",
            CommonStyles::HEADERS,
            BranchStyles::CURRENT_BRANCH,
            data.name,
            anstyle::Reset
        );
        println!(
            "  {}ID:{} {}",
            CommonStyles::HEADERS,
            anstyle::Reset,
            data.id
        );
        println!(
            "  {}Latest: {}{}",
            CommonStyles::HEADERS,
            anstyle::Reset,
            data.latest
        );
        println!(
            "  {}Remote Latest: {}{}",
            CommonStyles::HEADERS,
            anstyle::Reset,
            data.latest_remote
        );
        if !data.stack.is_empty() {
            let mut branches = util::BranchNameResolver::new(globals.clone());
            for (index, entry) in data.stack.as_slice().iter().enumerate() {
                let name = branches.name(entry.branch, "");
                println!(
                    "  {}{}{}{}{} at {}",
                    CommonStyles::HEADERS,
                    if index == 0 { "Parent: " } else { "        " },
                    BranchStyles::CURRENT_BRANCH,
                    name,
                    anstyle::Reset,
                    entry.revision,
                );
            }
        }
        if !data.category.is_empty() {
            println!(
                "  {}Category: {}{}",
                CommonStyles::HEADERS,
                anstyle::Reset,
                data.category
            );
        }
        if let Some(scope_line) = scope_line.lock().take() {
            println!(
                "  {}Scope:{} {scope_line}",
                CommonStyles::HEADERS,
                anstyle::Reset
            );
        }
        if !data.creator.is_empty() {
            let names = auth::resolve_user_ids(globals, vec![data.creator.clone()]);
            let creator = if let Some(creator) = names.get(&data.creator.to_string()) {
                creator.clone()
            } else {
                data.creator.to_string()
            };
            println!(
                "  {}Creator:{} {creator}",
                CommonStyles::HEADERS,
                anstyle::Reset
            );
        }

        if let Some(created) = util::rfc2822_display(data.created) {
            println!(
                "  {}Created:{} {created}",
                CommonStyles::HEADERS,
                anstyle::Reset
            );
        }
    }

    return status;
}

fn handle_branch_switch(globals: LoreGlobalArgs, args: &BranchSwitchArgs) -> u8 {
    let switch_args = LoreBranchSwitchArgs {
        branch: LoreString::from(&args.name),
        revision: LoreString::from(&args.revision),
        reset: args.reset.into(),
        bare: args.bare.into(),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchSwitchBegin(data) => match data.branch.location {
                LoreBranchLocation::Local => {
                    println!(
                        "Switching branch to {}{}{}, using current local latest revision {}",
                        BranchStyles::CURRENT_BRANCH,
                        data.branch.name,
                        anstyle::Reset,
                        data.branch.latest_local
                    );
                }
                LoreBranchLocation::Remote => {
                    println!(
                        "Switching branch to {}{}{}, using current remote latest revision {}",
                        BranchStyles::CURRENT_BRANCH,
                        data.branch.name,
                        anstyle::Reset,
                        data.branch.latest_remote
                    );
                }
            },
            LoreEvent::BranchSwitchEnd(data) => {
                println!(
                    "Switched to branch {}{}{} revision {}",
                    BranchStyles::CURRENT_BRANCH,
                    data.branch.name,
                    anstyle::Reset,
                    data.branch.revision
                );
            }
            LoreEvent::BranchMultipleInstance(data) => {
                println!(
                    "{}Warning: Branch {} is checked out in other instance(s):{}",
                    LogStyles::WARNING,
                    data.branch,
                    anstyle::Reset,
                );
                for (id, path) in data
                    .instance_ids
                    .as_slice()
                    .iter()
                    .zip(data.instance_paths.as_slice().iter())
                {
                    println!("  {}({id}) {path}{}", LogStyles::WARNING, anstyle::Reset);
                }
            }
            LoreEvent::RevisionResolve(data) => util::handle_revision_resolve_event(data),
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, switch_args.into(), callback) as u8;
}

/// The fragments one branch of a push has registered, of the revisions it finished and of the
/// one in flight.
#[derive(Default)]
struct FragmentProgress {
    finished: u64,
    finished_count: u64,
    complete: u64,
    count: u64,
}

impl FragmentProgress {
    fn begin(&mut self, count: u64) {
        self.complete = 0;
        self.count = count;
    }

    fn progress(&mut self, complete: u64, count: u64) {
        self.complete = complete;
        self.count = count;
    }

    fn end(&mut self) {
        self.finished += self.complete;
        self.finished_count += self.count;
        self.begin(0);
    }

    fn complete(&self) -> u64 {
        self.finished + self.complete
    }

    fn count(&self) -> u64 {
        self.finished_count + self.count
    }
}

pub fn handle_branch_push(globals: LoreGlobalArgs, args: &BranchPushArgs) -> u8 {
    let response_message = Arc::new(Mutex::new(String::new()));
    // Reported once the push succeeds: a push that finds the remote past its revision can still
    // fail as diverged.
    let remote_moved_forward = Arc::new(Mutex::new(false));

    // The push events identify a branch by ID, so keep the names reported by the
    // `BranchPush` event of every branch the cascade visits — it precedes that
    // branch's own revision events. A linked repository reuses the parent's
    // branch ID under its own name, so the repository is part of the key.
    let branch_names = Arc::new(Mutex::new(BTreeMap::<(Partition, Context), String>::new()));
    let name_of = {
        let branch_names = branch_names.clone();
        move |repository: Partition, branch: Context| {
            branch_names
                .lock()
                .get(&(repository, branch))
                .cloned()
                .unwrap_or_else(|| branch.to_string())
        }
    };

    let push_args = LoreBranchPushArgs {
        branch: args.name.clone().into(),
        fast_forward_merge: args.fast_forward_merge.into(),
    };

    let debug = progress_debug();
    let dry_run = globals.dry_run();
    let progress_bar = ProgressBar::new(0);
    // Branches push at once, so the bar shows the fragments of every branch together.
    let fragments = Mutex::new(BTreeMap::<(Partition, Context), FragmentProgress>::new());
    let show_fragments = move |update: &dyn Fn(&mut FragmentProgress), repository, branch| {
        let mut fragments = fragments.lock();
        update(fragments.entry((repository, branch)).or_default());
        let (complete, count) = fragments
            .values()
            .fold((0, 0), |(complete, count), branch| {
                (complete + branch.complete(), count + branch.count())
            });
        progress_bar.set_max_progress(count);
        progress_bar.set_progress(complete);
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchPush(data) => {
                branch_names
                    .lock()
                    .insert((data.repository, data.branch), data.branch_name.to_string());

                let main_branch_prints = data.branch_name.as_str() == "main"
                    && !data.remote_revision.is_zero()
                    && globals.force == 0;

                if data.remote_revision == data.local_revision {
                    if data.flag_link == 0 && data.flag_layer == 0 {
                        println!("Revision is already pushed and at remote latest");
                    }
                } else if data.local_history == 0
                    && !data.remote_revision.is_zero()
                    && globals.force == 0
                {
                    if data.flag_link == 0 && data.flag_layer == 0 {
                        *remote_moved_forward.lock() = true;
                    }
                } else if data.remote_history == 0 && main_branch_prints {
                    println!(
                        "Local branch is {} revision(s) ahead of remote, {} all revisions",
                        data.local_history,
                        if dry_run { "would push" } else { "pushing" }
                    );
                    if data.flag_link != 0 {
                        println!("Linked repository {}", data.repository);
                    } else if data.flag_layer != 0 {
                        println!("Layer repository {}", data.repository);
                    } else {
                        println!("Repository {}", data.repository);
                    }
                }
            }
            LoreEvent::BranchPushRevisionUpdateBegin(data) => {
                println!(
                    "Update revision {} from parent {} to new parent {}",
                    data.revision, data.old_parent, data.new_parent
                );
            }
            LoreEvent::BranchPushRevisionUpdateEnd(data) => {
                println!("Updated revision to {}", data.revision);
            }
            LoreEvent::BranchPushFragmentBegin(data) => {
                if data.fragments > 0 {
                    println!(
                        "{} {} fragment(s)",
                        if dry_run { "Would push" } else { "Pushing" },
                        data.fragments
                    );
                }
                show_fragments(
                    &|branch| branch.begin(data.fragments),
                    data.repository,
                    data.branch,
                );
            }
            LoreEvent::BranchPushFragmentProgress(data) => {
                if debug {
                    println!(
                        "[Debug] Push {}/{} fragment(s), {}/{}",
                        data.complete,
                        data.count,
                        format_bytes_to_string(data.bytes_transferred),
                        format_bytes_to_string(data.bytes_total)
                    );
                }
                show_fragments(
                    &|branch| branch.progress(data.complete, data.count),
                    data.repository,
                    data.branch,
                );
            }
            LoreEvent::BranchPushFragmentEnd(data) => {
                show_fragments(&FragmentProgress::end, data.repository, data.branch);
                if data.fragments > 0 {
                    if data.bytes_transferred > 0 {
                        println!(
                            "Pushed {} fragment(s), {}",
                            data.fragments,
                            format_bytes_to_string(data.bytes_transferred)
                        );
                    } else {
                        println!("Pushed {} fragment(s)", data.fragments);
                    }
                }
            }
            LoreEvent::BranchPushStats(data) => {
                stats_display::print_push_totals(data);
            }
            LoreEvent::BranchPushBranchCreateBegin(data) => {
                println!(
                    "{} branch {} at {}",
                    if dry_run { "Would create" } else { "Creating" },
                    name_of(data.repository, data.branch),
                    data.local_revision
                );
            }
            LoreEvent::BranchPushRevisionPushBegin(data)
                if !dry_run && data.local_revision != data.remote_revision => {
                    println!(
                        "Pushing {} to branch {}",
                        data.local_revision,
                        name_of(data.repository, data.branch)
                    );
                }
            LoreEvent::BranchPushRevisionPushUpdate(data) => {
                println!(
                    "Revision assigned number {} and rewritten to {}",
                    data.new_revision_number, data.new_revision
                );
            }
            LoreEvent::BranchPushRevisionPushEnd(data) => {
                *response_message.lock() = data.message.to_string();
                if data.fast_forward_merged != 0 {
                    println!(
                        "Pushed revision {} -> {} to branch {} (fast-forward merged on server, run 'lore sync' to update)",
                        data.new_remote_revision_number,
                        data.new_remote_revision,
                        name_of(data.repository, data.branch)
                    );
                } else if data.old_remote_revision != data.new_remote_revision {
                    println!(
                        "{} revision {} -> {} to branch {}",
                        if dry_run { "Would push" } else { "Pushed" },
                        data.new_remote_revision_number,
                        data.new_remote_revision,
                        name_of(data.repository, data.branch)
                    );
                } else {
                    println!(
                        "Revision {} -> {} already at latest of branch {}",
                        data.new_remote_revision_number,
                        data.new_remote_revision,
                        name_of(data.repository, data.branch)
                    );
                }
            }
            LoreEvent::Complete(data)
                if data.status == 0 => {
                    if *remote_moved_forward.lock() {
                        println!("Revision is already pushed and remote has moved forward");
                    }
                    let message = response_message.lock();
                    if !message.is_empty() {
                        println!("{}", *message);
                    }
                }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, push_args.into(), callback) as u8;
}

fn handle_branch_merge_unresolve(globals: LoreGlobalArgs, args: &BranchMergeUnresolveArgs) -> u8 {
    let paths = convert_paths_and_targets(&args.paths, &args.targets);

    let merge_unresolve_args = LoreBranchMergeUnresolveArgs { paths };

    let count_atomic = AtomicU64::default();
    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeUnresolveFile(data) => {
                let count = count_atomic.load(Ordering::Relaxed);
                if count == 0 {
                    println!(
                        "{}Marked unresolved:{}",
                        CommonStyles::HEADERS,
                        anstyle::Reset
                    );
                }
                println!(
                    "{}{}{}",
                    BranchStyles::CONFLICT,
                    display_path(data.path.as_str()),
                    anstyle::Reset
                );

                count_atomic.fetch_add(1, Ordering::Relaxed);
            }
            LoreEvent::Complete(_) => {
                let count = count_atomic.load(Ordering::Relaxed);
                if count == 0 {
                    println!("No files marked as unresolved");
                }
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_unresolve_args.into(), callback) as u8;
}

fn handle_branch_merge_into(globals: LoreGlobalArgs, args: &BranchMergeIntoArgs) -> u8 {
    let branch = LoreString::from(&args.branch.name);
    let branch_id = args.branch.id.unwrap_or_default();
    let message = LoreString::from(&args.message);

    let (metadata_keys, metadata_values, metadata_formats) =
        util::metadata_entry_arrays(&args.metadata);
    let merge_into_args = LoreBranchMergeIntoArgs {
        branch,
        branch_id,
        message,
        link: LoreString::from(&args.link),
        ignore_links: args.ignore_links as u8,
        inherit_metadata: LoreArray::from_vec(util::convert_to_lore_string_vec(
            &args.inherit_metadata,
        )),
        metadata_keys,
        metadata_values,
        metadata_formats,
    };

    let debug = progress_debug();
    let progress_bar = ProgressBar::new(0);

    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeIntoFileBegin(data) => {
                println!(
                    "Found {} files and/or directories potentially affected by merge into",
                    data.count
                );
            }
            LoreEvent::BranchMergeIntoFile(data) => {
                println!("{}", display_path(data.path.as_str()));
            }
            LoreEvent::BranchMergeIntoFragmentBegin(data) => {
                if data.fragments > 0 {
                    println!("Query {} fragment(s)", data.fragments);
                }
                progress_bar.set_max_progress(data.fragments);
            }
            LoreEvent::BranchMergeIntoFragmentProgress(data) => {
                if debug {
                    println!("[Debug] Push {}/{} fragment(s)", data.complete, data.count);
                }
                progress_bar.set_max_progress(data.count);
                progress_bar.set_progress(data.complete);
            }
            LoreEvent::BranchMergeIntoFragmentEnd(data) if data.fragments > 0 => {
                println!("\rPushed {} fragment(s)", data.fragments);
            }
            LoreEvent::BranchMergeIntoRevision(data) => {
                println!(
                    "{}Revision  :{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    data.revision_number
                );
                println!(
                    "{}Signature :{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    data.revision
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_into_args.into(), callback) as u8;
}

fn handle_branch_merge_start(globals: LoreGlobalArgs, args: &BranchMergeStartArgs) -> u8 {
    let (link_paths, link_messages) = util::split_path_messages(&args.link_messages);
    let (metadata_keys, metadata_values, metadata_formats) =
        util::metadata_entry_arrays(&args.metadata);
    let merge_start_args = LoreBranchMergeStartArgs {
        branch: LoreString::from(&args.branch),
        message: LoreString::from(&args.message),
        no_commit: args.no_commit as u8,
        link_paths: LoreArray::from_vec(link_paths),
        link_messages: LoreArray::from_vec(link_messages),
        link: LoreString::from(&args.link),
        ignore_links: args.ignore_links as u8,
        inherit_metadata: LoreArray::from_vec(util::convert_to_lore_string_vec(
            &args.inherit_metadata,
        )),
        metadata_keys,
        metadata_values,
        metadata_formats,
    };

    let debug = progress_debug();
    let progress_bar = ProgressBar::new(0);

    let link_conflicts = LinkPinConflicts::default();
    let seen_link_conflicts = link_conflicts.clone();
    // Printed once the command returns, under one header: a carried linked repository reports its
    // conflicts before the stats, and the parent after them.
    let files = ConflictFiles::default();
    let seen_files = files.clone();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeStartBegin(_data) => {}
            LoreEvent::BranchMergeLinkPinConflict(data) => seen_link_conflicts.push(data),
            LoreEvent::RevisionSyncProgress(data) => {
                apply_sync_progress_to_bar(&progress_bar, data);
                if debug {
                    println!("[Debug] {}", progress_info_display(data));
                }
            }
            LoreEvent::BranchMergeStartEnd(data) => {
                println!("\r{}", merge_result_display(&data.stats));
                println!("\rStaged merged repository state {}", data.signature);
            }
            LoreEvent::RevisionCommitRevision(data) => {
                println!(
                    "Committed merged repository state {} -> {}",
                    data.revision_number, data.revision
                );
            }
            LoreEvent::BranchMergeConflictFile(data) => seen_files.push(&data.path),
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals.clone(), merge_start_args.into(), callback) as u8;
    files.print_any(&globals);
    link_conflicts.print_any(globals);
    status
}

fn handle_branch_merge_resolve(globals: LoreGlobalArgs, args: &BranchMergeResolveArgs) -> u8 {
    if let Some(subcommand) = &args.subcommand {
        // Resolve action
        match subcommand {
            BranchMergeResolveCommands::Mine(sub_args) => {
                handle_branch_merge_resolve_mine(globals, sub_args)
            }
            BranchMergeResolveCommands::Theirs(sub_args) => {
                handle_branch_merge_resolve_theirs(globals, sub_args)
            }
        }
    } else {
        let sub_args = BranchMergeResolveSubcommandArgs {
            paths: args.paths.clone(),
            targets: args.targets.clone(),
        };

        handle_branch_merge_resolve_impl(globals, &sub_args)
    }
}

fn handle_branch_merge_resolve_impl(
    globals: LoreGlobalArgs,
    args: &BranchMergeResolveSubcommandArgs,
) -> u8 {
    let paths = convert_paths_and_targets(&args.paths, &args.targets);

    let merge_resolve_args = LoreBranchMergeResolveArgs { paths };

    let resolved = ResolvedConflicts::default();
    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeResolveFile(data) => {
                resolved.print(&display_path(data.path.as_str()));
            }
            LoreEvent::BranchMergeLinkPinResolved(data) => {
                resolved.print_link(data, &display_path(data.link_path.as_str()));
            }
            LoreEvent::Complete(data) if data.status == 0 && !resolved.any() => {
                println!("No conflicts resolved");
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_resolve_args.into(), callback) as u8;
}

fn handle_branch_merge_resolve_mine(
    globals: LoreGlobalArgs,
    args: &BranchMergeResolveSubcommandArgs,
) -> u8 {
    let paths = convert_paths_and_targets(&args.paths, &args.targets);

    let merge_resolve_mine_args = LoreBranchMergeResolveMineArgs { paths };

    let resolved = ResolvedConflicts::default();
    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeLinkPinResolved(data) => {
                resolved.print_link(data, &display_path(data.link_path.as_str()));
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_resolve_mine_args.into(), callback) as u8;
}

fn handle_branch_merge_resolve_theirs(
    globals: LoreGlobalArgs,
    args: &BranchMergeResolveSubcommandArgs,
) -> u8 {
    let paths = convert_paths_and_targets(&args.paths, &args.targets);

    let merge_resolve_theirs_args = LoreBranchMergeResolveTheirsArgs { paths };

    let resolved = ResolvedConflicts::default();
    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeLinkPinResolved(data) => {
                resolved.print_link(data, &display_path(data.link_path.as_str()));
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_resolve_theirs_args.into(), callback) as u8;
}

fn handle_branch_merge_restart(globals: LoreGlobalArgs, args: &BranchMergeRestartArgs) -> u8 {
    let paths = convert_paths_and_targets(&args.paths, &args.targets);

    let merge_restart_args = LoreBranchMergeRestartArgs { paths };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_restart_args.into(), callback) as u8;
}

fn handle_branch_merge_abort(globals: LoreGlobalArgs, args: &BranchMergeAbortArgs) -> u8 {
    let merge_abort_args = LoreBranchMergeAbortArgs {
        link: LoreString::from(&args.link),
        ignore_links: args.ignore_links as u8,
    };

    let debug = progress_debug();
    let progress_bar = ProgressBar::new(0);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeAbortBegin(data) => {
                println!(
                    "Merge abort from staged revision {} to current revision {}",
                    data.state_staged_revision, data.state_current_revision
                );
            }
            LoreEvent::RevisionSyncProgress(data) => {
                apply_sync_progress_to_bar(&progress_bar, data);
                if debug {
                    println!("[Debug] {}", progress_info_display(data));
                }
            }
            LoreEvent::BranchMergeAbortEnd(_data) => {
                println!("Merge abort reverted changes");
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, merge_abort_args.into(), callback) as u8;
}

pub fn handle_branch_merge(globals: LoreGlobalArgs, args: &BranchMergeArgs) -> u8 {
    // Default action - start merge
    if args.subcommand.is_none() {
        let sub_args = BranchMergeStartArgs {
            branch: args.branch.clone(),
            message: args.message.clone(),
            no_commit: false,
            dry_run: false,
            link: None,
            ignore_links: false,
            inherit_metadata: args.inherit_metadata.clone(),
            metadata: args.metadata.clone(),
            link_messages: args.link_messages.clone(),
        };

        return handle_branch_merge_start(globals, &sub_args);
    }

    // Merge action
    match args.subcommand.as_ref().unwrap() {
        BranchMergeCommands::Unresolve(sub_args) => {
            return handle_branch_merge_unresolve(globals, sub_args);
        }

        BranchMergeCommands::Into(sub_args) => {
            return handle_branch_merge_into(globals, sub_args);
        }
        BranchMergeCommands::Start(sub_args) => {
            return handle_branch_merge_start(globals, sub_args);
        }
        BranchMergeCommands::Restart(sub_args) => {
            return handle_branch_merge_restart(globals, sub_args);
        }
        BranchMergeCommands::Abort(sub_args) => {
            return handle_branch_merge_abort(globals, sub_args);
        }
        BranchMergeCommands::Resolve(sub_args) => {
            return handle_branch_merge_resolve(globals, sub_args);
        }
        BranchMergeCommands::Conflicts(sub_args) => {
            return handle_branch_merge_conflicts(globals, sub_args);
        }
    }
}

fn handle_branch_merge_conflicts(globals: LoreGlobalArgs, args: &BranchMergeConflictsArgs) -> u8 {
    match args.subcommand {
        BranchMergeConflictsCommands::List => handle_branch_merge_conflicts_list(globals),
    }
}

fn handle_branch_merge_conflicts_list(globals: LoreGlobalArgs) -> u8 {
    let files = ConflictFiles::default();
    let links = LinkPinConflicts::default();
    let (seen_files, seen_links) = (files.clone(), links.clone());

    let formatter = output_formatter();
    let formatted = formatter.is_some();
    let callback = formatter.unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchMergeConflictFile(data) => seen_files.push(&data.path),
            LoreEvent::BranchMergeLinkPinConflict(data) => seen_links.push(data),
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(
        globals.clone(),
        LoreBranchMergeConflictsListArgs {}.into(),
        callback,
    ) as u8;
    if status != 0 || formatted {
        return status;
    }

    let any_files = files.print_any(&globals);
    if !links.print_any(globals) && !any_files {
        println!("No conflicts");
    }

    status
}

/// The paths of the files in conflict, printed under one header once the command returns.
#[derive(Clone, Default)]
struct ConflictFiles(Arc<Mutex<Vec<String>>>);

impl ConflictFiles {
    fn push(&self, path: &LoreString) {
        self.0.lock().push(path.to_string());
    }

    fn print_any(&self, globals: &LoreGlobalArgs) -> bool {
        let files = self.0.lock();
        if files.is_empty() {
            return false;
        }
        println!(
            "{}Files in conflict:{}",
            CommonStyles::HEADERS,
            anstyle::Reset
        );
        let display_path = util::cwd_relativizer(globals);
        for path in files.iter() {
            println!(
                "{}{}{}",
                BranchStyles::CONFLICT,
                display_path(path.as_str()),
                anstyle::Reset
            );
        }
        true
    }
}

/// Link pin conflicts render after the command returns: naming a branch runs a
/// sub-command, which cannot be driven from inside the callback's runtime thread.
#[derive(Clone, Default)]
struct LinkPinConflicts(Arc<Mutex<Vec<LoreBranchMergeLinkPinConflictEventData>>>);

impl LinkPinConflicts {
    fn push(&self, data: &LoreBranchMergeLinkPinConflictEventData) {
        self.0.lock().push(data.clone());
    }

    fn print_any(&self, globals: LoreGlobalArgs) -> bool {
        let conflicts = self.0.lock();
        if conflicts.is_empty() {
            return false;
        }

        println!(
            "{}Linked repositories in conflict:{}",
            CommonStyles::HEADERS,
            anstyle::Reset
        );
        let display_path = util::cwd_relativizer(&globals);
        let mut branches = util::BranchNameResolver::new(globals);
        for data in conflicts.iter() {
            print_link_pin_conflict(data, &display_path(data.link_path.as_str()), &mut branches);
        }
        true
    }
}

#[derive(Default)]
struct ResolvedConflicts(AtomicBool);

impl ResolvedConflicts {
    fn print(&self, path: &str) {
        if !self.0.swap(true, Ordering::Relaxed) {
            println!(
                "{}Resolved conflicts:{}",
                CommonStyles::HEADERS,
                anstyle::Reset
            );
        }
        println!("{}{}{}", CommonStyles::SUCCESS, path, anstyle::Reset);
    }

    fn print_link(&self, data: &LoreBranchMergeLinkPinResolvedEventData, display_path: &str) {
        let side = match data.resolution {
            LoreLinkPinResolution::Mine => "mine",
            LoreLinkPinResolution::Theirs => "theirs",
        };
        self.print(&format!("{display_path} ({side})"));
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

fn link_pin_conflict_kind(data: &LoreBranchMergeLinkPinConflictEventData) -> &'static str {
    let mounts_read = !data.mine.source_path.is_empty() && !data.theirs.source_path.is_empty();
    if mounts_read && data.mine.source_path != data.theirs.source_path {
        "mount change"
    } else if data.mine.branch != data.theirs.branch {
        "branch change"
    } else if data.mine.flags != data.theirs.flags {
        "flag change"
    } else {
        "revision divergence"
    }
}

/// Only the attributes that differ, and each side's message, so the output carries the decision
/// rather than the whole row twice.
fn print_link_pin_conflict(
    data: &LoreBranchMergeLinkPinConflictEventData,
    display_path: &str,
    branches: &mut util::BranchNameResolver,
) {
    let link_path = data.link_path.as_str();
    println!(
        "\n- Link conflict: {} ({})",
        display_path,
        link_pin_conflict_kind(data)
    );

    for (label, side, other) in [
        ("Mine", &data.mine, &data.theirs),
        ("Theirs", &data.theirs, &data.mine),
    ] {
        println!("    {}:", label);
        if side.branch != other.branch {
            println!("      Branch: {}", branches.name(side.branch, link_path));
        }
        if side.flags != other.flags {
            println!(
                "      Flags: {}",
                super::link::format_link_flags(side.flags)
            );
        }
        if side.source_path != other.source_path {
            println!("      Source path: {}", side.source_path);
        }
        if side.revision != other.revision {
            println!("      Revision: {}", side.revision);
        }
        if !side.message.as_str().is_empty() {
            println!("      Message: {}", side.message);
        }
    }
}

pub fn handle_branch_list(globals: LoreGlobalArgs, args: &BranchListArgs) -> u8 {
    let list_args = LoreBranchListArgs {
        archived: args.archived as u8,
    };

    let archived_section = std::sync::atomic::AtomicBool::new(false);
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchListBegin(data) => {
                if data.location == LoreBranchLocation::Local
                    && archived_section.load(std::sync::atomic::Ordering::Relaxed)
                {
                    println!(
                        "{}Archived local branches:{}",
                        CommonStyles::HEADERS,
                        anstyle::Reset
                    );
                } else {
                    println!(
                        "{}{}{}",
                        CommonStyles::HEADERS,
                        match data.location {
                            LoreBranchLocation::Local => "Local branches:",
                            LoreBranchLocation::Remote => "Remote branches:",
                        },
                        anstyle::Reset
                    );
                }
            }
            LoreEvent::BranchListEntry(data) => {
                println!(
                    "{}{} {}{}",
                    if data.archived != 0 {
                        BranchStyles::ARCHIVED
                    } else if data.is_current != 0 {
                        BranchStyles::CURRENT_BRANCH
                    } else {
                        CommonStyles::DEFAULT
                    },
                    if data.is_current != 0 { "*" } else { " " },
                    data.name,
                    anstyle::Reset,
                );
            }
            LoreEvent::BranchListEnd(data) => {
                if data.location == LoreBranchLocation::Local
                    && !archived_section.load(std::sync::atomic::Ordering::Relaxed)
                {
                    archived_section.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if data.count == 0 {
                    match data.location {
                        LoreBranchLocation::Local => println!("No local branches found"),
                        LoreBranchLocation::Remote => println!("No remote branches found"),
                    }
                }
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, list_args.into(), callback) as u8;
}

pub fn handle_branch_diff(globals: LoreGlobalArgs, args: &BranchDiffArgs) -> u8 {
    let diff_args = LoreBranchDiffArgs {
        source: LoreString::from(&args.source),
        target: LoreString::from(&args.target),
        path: LoreString::default(),
        auto_resolve: args.auto_resolve.into(),
        file_diff: args.patch.file_diff.into(),
        context_lines: args.patch.display.context,
        ignore_whitespace_eol: args.patch.display.ignore_space_at_eol.into(),
        ignore_whitespace_inline: args.patch.display.ignore_space_change.into(),
    };

    let _pager = args.patch.file_diff.then(Pager::new);

    let display_path = util::cwd_relativizer(&globals);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchDiffBegin(data) => {
                println!(
                    "Branch diff branch {} revision {} -> branch {} revision {}",
                    data.source_branch,
                    data.source_revision,
                    data.target_branch,
                    data.target_revision
                );
                println!(
                    "Revision diff base {} source {} target {}",
                    data.base_revision, data.source_revision, data.target_revision
                );
            }
            LoreEvent::BranchDiffChangeBegin(data) => {
                println!(
                    "{}Found {} changes{}",
                    CommonStyles::HEADERS,
                    data.changes_count,
                    anstyle::Reset
                );
            }
            LoreEvent::BranchDiffChange(data) => {
                let automerged = if data.change.automerged != 0 {
                    " (automerged)"
                } else {
                    ""
                };

                if data.change.from_path.is_empty() {
                    println!(
                        "{}{}{} {}{}",
                        FileActionStyle::from_action(data.change.action),
                        data.change.action.as_string_short(),
                        anstyle::Reset,
                        data.change.path.as_str(),
                        automerged
                    );
                } else {
                    println!(
                        "{}{}{} {} -> {}{}",
                        FileActionStyle::from_action(data.change.action),
                        data.change.action.as_string_short(),
                        anstyle::Reset,
                        data.change.from_path.as_str(),
                        data.change.path.as_str(),
                        automerged
                    );
                }
            }
            LoreEvent::BranchDiffChangeEnd(_data) => {}
            LoreEvent::BranchDiffConflictBegin(data) if data.conflicts_count > 0 => {
                println!(
                    "{}Found {} conflicts{}",
                    CommonStyles::HEADERS,
                    data.conflicts_count,
                    anstyle::Reset
                );
            }
            LoreEvent::BranchDiffConflict(data) => {
                println!(
                    "{}C{} {}{}",
                    BranchStyles::CONFLICT,
                    anstyle::Reset,
                    data.source_change.path.as_str(),
                    if data.source_change.automerged != 0 {
                        " (automerged)"
                    } else {
                        ""
                    }
                );
            }
            LoreEvent::FileDiff(data) => print_file_diff(
                data.path.as_str(),
                data.patch.as_str(),
                data.action,
                &display_path,
            ),
            LoreEvent::BranchDiffConflictEnd(_data) => {}
            LoreEvent::BranchDiffEnd(_data) => {}
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, diff_args.into(), callback) as u8;
}

pub fn handle_branch_protect(globals: LoreGlobalArgs, args: &BranchProtectArgs) -> u8 {
    let protect_args = LoreBranchProtectArgs {
        branch: LoreString::from(&args.branch),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchProtect(data) => {
                println!(
                    "{}Branch {} protected{}",
                    CommonStyles::SUCCESS,
                    data.name,
                    anstyle::Reset
                );
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, protect_args.into(), callback) as u8;
}

pub fn handle_branch_unprotect(globals: LoreGlobalArgs, args: &BranchUnprotectArgs) -> u8 {
    let unprotect_args = LoreBranchUnprotectArgs {
        branch: LoreString::from(&args.branch),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchUnprotect(data) => {
                println!(
                    "{}Branch {} unprotected{}",
                    CommonStyles::SUCCESS,
                    data.name,
                    anstyle::Reset
                );
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, unprotect_args.into(), callback) as u8;
}

/// Where an archive reaches the branch, in the local store or on the remote, as a dry run of
/// `lore branch archive` prints it after the branch's name.
fn archive_places(local: bool, remote: bool) -> &'static str {
    match (local, remote) {
        (true, true) => " locally and on the remote",
        (true, false) => " locally",
        (false, true) => " on the remote",
        (false, false) => "",
    }
}

pub fn handle_branch_archive(globals: LoreGlobalArgs, args: &BranchArchiveArgs) -> u8 {
    let archive_args = LoreBranchArchiveArgs {
        branch: LoreString::from(&args.branch),
        layer: LoreString::from(args.layer.as_deref().unwrap_or("")),
        include_layers: u8::from(args.include_layers),
        link: LoreString::from(args.link.as_deref().unwrap_or("")),
        include_links: u8::from(args.include_links),
    };

    let dry_run = globals.dry_run();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchArchive(data) if dry_run => {
                println!(
                    "{}Would archive branch {}{}{}",
                    CommonStyles::SUCCESS,
                    data.name,
                    archive_places(data.local != 0, data.remote != 0),
                    anstyle::Reset
                );
            }
            LoreEvent::BranchArchive(data) => {
                println!(
                    "{}Archived branch {}{}",
                    CommonStyles::SUCCESS,
                    data.name,
                    anstyle::Reset
                );
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, archive_args.into(), callback) as u8;
}

pub fn handle_branch_reset(globals: LoreGlobalArgs, args: &BranchResetArgs) -> u8 {
    let _spinner = ProgressBar::new_spinner("Resetting branch...");

    let reset_args = LoreBranchResetArgs {
        revision: LoreString::from(&args.revision),
        branch: args.branch.as_ref().into(),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::BranchReset(data) => {
                println!(
                    "{}Reset branch {} to {}{}",
                    CommonStyles::SUCCESS,
                    data.name,
                    data.revision,
                    anstyle::Reset
                );
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, reset_args.into(), callback) as u8;
}

fn resolve_branch_arg(branch: &Option<String>) -> LoreString {
    LoreString::from(branch.as_deref().unwrap_or(""))
}

pub fn handle_branch_metadata_get(globals: LoreGlobalArgs, args: &BranchMetadataGetArgs) -> u8 {
    let get_args = LoreBranchMetadataGetArgs {
        branch: resolve_branch_arg(&args.branch),
        key: LoreString::from(&args.key),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Metadata(data) => {
                super::file::print_metadata(data, None, None);
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    run_command(globals, get_args.into(), callback) as u8
}

pub fn handle_branch_metadata_set(globals: LoreGlobalArgs, args: &BranchMetadataSetArgs) -> u8 {
    let format = if args.binary {
        LoreMetadataType::Binary
    } else if args.numeric {
        LoreMetadataType::Numeric
    } else {
        LoreMetadataType::String
    };

    let elements = convert_paths_and_targets(&args.pairs, &None);
    if !elements.as_slice().len().is_multiple_of(2) {
        eprintln!(
            "error: metadata set requires <key> <value> pairs; each key must be followed by a value"
        );
        return 1;
    }

    let mut keys = vec![];
    let mut values = vec![];
    let mut formats = vec![];
    for (index, element) in elements.as_slice().iter().enumerate() {
        if index.is_multiple_of(2) {
            keys.push(element.clone());
        } else {
            values.push(element.clone());
            formats.push(format);
        }
    }

    let set_args = LoreBranchMetadataSetArgs {
        branch: resolve_branch_arg(&args.branch),
        keys: LoreArray::from_vec(keys),
        values: LoreArray::from_vec(values),
        formats: LoreArray::from_vec(formats),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Metadata(data) => {
                super::file::print_metadata(data, None, None);
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    run_command(globals, set_args.into(), callback) as u8
}

pub fn handle_branch_metadata_clear(globals: LoreGlobalArgs, args: &BranchMetadataClearArgs) -> u8 {
    let keys: Vec<LoreString> = args
        .keys
        .as_ref()
        .map_or_default(|k| k.iter().map(|s| LoreString::from(s.as_str())).collect());

    let clear_args = LoreBranchMetadataClearArgs {
        branch: resolve_branch_arg(&args.branch),
        keys: LoreArray::from_vec(keys),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    run_command(globals, clear_args.into(), callback) as u8
}

pub fn handle_branch_metadata_commands(
    cmd: &BranchMetadataCommands,
    globals: LoreGlobalArgs,
) -> u8 {
    match cmd {
        BranchMetadataCommands::Get(args) => handle_branch_metadata_get(globals, args),
        BranchMetadataCommands::Set(args) => handle_branch_metadata_set(globals, args),
        BranchMetadataCommands::Clear(args) => handle_branch_metadata_clear(globals, args),
    }
}

pub fn handle_branch_commands(cmd: &BranchCommands, globals: LoreGlobalArgs) -> u8 {
    match cmd {
        BranchCommands::Create(args) => {
            return handle_branch_create(globals, args);
        }
        BranchCommands::Info(args) => {
            return handle_branch_info(globals, args);
        }
        BranchCommands::Switch(args) => {
            return handle_branch_switch(globals, args);
        }
        BranchCommands::Push(args) => {
            return handle_branch_push(globals, args);
        }
        BranchCommands::Merge(args) => {
            return handle_branch_merge(globals, args);
        }
        BranchCommands::List(args) => {
            return handle_branch_list(globals, args);
        }
        BranchCommands::Diff(args) => {
            return handle_branch_diff(globals, args);
        }
        BranchCommands::Protect(args) => {
            return handle_branch_protect(globals, args);
        }
        BranchCommands::Unprotect(args) => {
            return handle_branch_unprotect(globals, args);
        }
        BranchCommands::Archive(args) => handle_branch_archive(globals, args),
        BranchCommands::Reset(args) => {
            return handle_branch_reset(globals, args);
        }
        BranchCommands::Latest(args) => {
            return handle_branch_latest_commands(globals, args);
        }
        BranchCommands::Metadata(args) => {
            return handle_branch_metadata_commands(&args.command, globals);
        }
    }
}
