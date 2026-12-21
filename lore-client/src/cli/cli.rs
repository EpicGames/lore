// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::OsString;

use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
use lore::LORE_LIBRARY_VERSION;
use lore::interface::AuthMode;
use lore::interface::LoreEvent;
use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::commands::*;
use crate::config::config;
use crate::eprintln;
use crate::println;
use crate::styling::cli_styles;
use crate::util::get_repository_path;

#[derive(Parser)]
#[command(name = "lore", styles = cli_styles())]
#[clap(about, long_about = None)]
#[clap(version = LORE_LIBRARY_VERSION.as_str())]
pub struct LoreCli {
    #[command(subcommand)]
    pub command: Option<LoreCommands>,

    /// Use given path as repository path
    #[clap(global = true, long, value_name = "path")]
    pub repository: Option<String>,

    /// Set the logging level
    #[clap(global = true, long = "log-level", value_name = "level", conflicts_with_all = ["debug", "silent"])]
    pub level: Option<String>,

    /// Enable debug output
    #[clap(global = true, long, short, action, conflicts_with_all = ["level", "silent"])]
    pub debug: bool,

    /// Write no log file. `LORE_LOG_FILE` set to `0`, `false`, `no` or `off` does the same
    #[clap(global = true, long, action)]
    pub no_log_file: bool,

    /// Suppress all output
    #[clap(global = true, hide = true, long, short, action, conflicts_with_all = ["level", "debug"])]
    pub silent: bool,

    /// Time execution of command
    #[clap(global = true, hide = true, long, short, action)]
    pub time: bool,

    /// Force the operation if possible
    #[clap(global = true, long, short, action)]
    pub force: bool,

    /// Dry run mode, only report what would have been changed and perform no changes, locally or on the remote
    #[clap(global = true, long, action)]
    pub dry_run: bool,

    /// Write the command's events as JSON instead of formatted text: one object per line, with
    /// the event's name in `tagName` and its fields in `data`. Turns off pagination. `lore
    /// completions` and `lore logfile info` always write text
    #[clap(global = true, long, short, action)]
    pub json: bool,

    /// Disable pagination
    #[clap(global = true, long, short = 'P', action)]
    pub no_pager: bool,

    /// Force offline mode
    #[clap(global = true, long, action)]
    pub offline: bool,

    /// Fail at once with exit code 55 where opening the instance would wait for another command or
    /// process using it; retry later. Once the instance is open, the command runs as without it
    #[clap(global = true, long, action)]
    pub no_block: bool,

    /// Use remote data
    #[clap(global = true, long, action)]
    pub remote: bool,

    /// Use local data
    #[clap(global = true, long, action, conflicts_with = "remote")]
    pub local: bool,

    /// Use given identity
    #[clap(global = true, long, action)]
    pub identity: Option<String>,

    /// Use given authentication token instead of one from the secure store. Acts
    /// as the identity the token was issued to. Read from `LORE_IDENTITY_TOKEN` when
    /// omitted. Unsafe: a value given here is visible to other users in the
    /// process table and is kept in the shell history
    #[clap(global = true, long, value_name = "token", conflicts_with = "identity")]
    pub identity_token: Option<String>,

    /// Use given authorization token instead of exchanging one with the
    /// authentication service. Read from `LORE_ACCESS_TOKEN` when omitted. Unsafe:
    /// a value given here is visible to other users in the process table and is
    /// kept in the shell history
    #[clap(global = true, long, value_name = "token", conflicts_with = "identity")]
    pub access_token: Option<String>,

    /// Which authentication path to take if the server has enabled both its gRPC
    /// auth service and an OIDC issuer. `auto` follows the server's preference.
    /// `grpc` uses gRPC auth. `oidc` uses OIDC auth.
    #[clap(global = true, hide = true, long, value_name = "mode", value_enum)]
    pub auth_mode: Option<AuthModeArg>,

    /// Avoid using compression
    #[clap(global = true, hide = true, long, action)]
    pub nocompress: bool,

    /// Set the number of parallel storage connections (default 1, at most 10; always 1 when
    /// `LORE_UDS_SOCKET` names a socket)
    #[clap(global = true, long)]
    pub max_connections: Option<u32>,

    /// Set maximum number of parallel files opened
    #[clap(global = true, long, value_name = "count")]
    pub file_count_limit: Option<usize>,

    /// Set maximum total size in bytes of parallel files opened
    #[clap(global = true, long, value_name = "size")]
    pub file_size_limit: Option<usize>,

    /// Set maximum number of parallel compress operations
    #[clap(global = true, long, value_name = "count")]
    pub compress_limit: Option<usize>,

    /// Set maximum total number of threads Lore sizes its pools for
    #[clap(global = true, hide = true, long, value_name = "count")]
    pub max_threads: Option<usize>,

    #[arg(long, hide = true)]
    pub markdown_help: bool,

    /// Set maximum number of revisions to search when matching or finding revisions
    #[clap(global = true, long)]
    search_limit: Option<usize>,

    /// Set to search for nearest match when matching revisions
    #[clap(global = true, long, action)]
    search_nearest: bool,

    /// Prevent automatic incremental garbage collection for this command; it otherwise runs in the background on writes. `lore repository gc` always runs a full pass regardless
    #[clap(global = true, long = "no-gc", action)]
    no_gc: bool,

    /// Leave the local stores' background index writes, eviction's included, until the command ends.
    /// In the Lore service, the background writes of every other command on the same store wait
    /// as well
    #[clap(global = true, long, action)]
    no_background_flush: bool,

    /// Force sync data to storage media during flush
    #[clap(global = true, long, action)]
    sync_data: bool,

    /// Have the command's flushes write the local stores' index in place rather than replacing each
    /// of its files through a temporary file. Faster where creating files is slow, but if the
    /// process stops or a write fails while a file is being written, the store drops every entry
    /// that file held, including those of revisions and branches not yet pushed
    #[clap(global = true, long, action)]
    fast_flush: bool,

    /// Cache fragment payloads fetched from remote in the local store
    #[clap(global = true, long, action)]
    pub cache: bool,

    /// Trust the remote as part of this machine's infrastructure: data fetched from it is not hash
    /// verified. For machines where performance comes first, such as a build server streaming from
    /// a server in its own backend
    #[clap(global = true, long, action)]
    trust_remote: bool,

    /// Disable interactive prompts (e.g., per-link commit messages)
    #[clap(global = true, long, action)]
    pub non_interactive: bool,

    /// Report what the operation cost: `--stats` for totals, `--stats=2` to add
    /// per-fragment detail
    #[clap(
        global = true,
        long,
        value_name = "level",
        num_args = 0..=1,
        require_equals = true,
        default_value_t = 0,
        default_missing_value = "1"
    )]
    pub stats: u32,

    /// How often to emit progress events, in milliseconds
    #[clap(global = true, long, value_name = "milliseconds")]
    pub event_interval: Option<u64>,
}

pub type EventCallbackFn = Box<dyn Fn(&LoreEvent) + Send + Sync>;

pub trait EventCallbackExt {
    /// Wraps the callback with default handling for `LoreEvent::Log`.
    fn with_defaults(self) -> Self;
}

impl EventCallbackExt for EventCallbackFn {
    fn with_defaults(self) -> Self {
        Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Log(data) => {
                crate::logging::handle_log_event(data);
            }
            other => self(other),
        })
    }
}

pub fn output_formatter() -> Option<LoreEventCallback> {
    if config().json {
        Some(Some(Box::new(move |event: &LoreEvent| {
            // Filter log events since we receive all log events for log file,
            // but output should adhere to the configured log level limit
            if let LoreEvent::Log(data) = event
                && data.level < config().log_level
            {
                return;
            }
            // Ignore the end of events event
            if let LoreEvent::End(_) = event {
                return;
            }

            #[derive(Serialize, Deserialize)]
            struct JsonError {
                error: String,
            }

            match serde_json::to_string(event) {
                Ok(string) => println!("{string}"),
                Err(err) => {
                    eprintln!(
                        "{}",
                        serde_json::to_string(&JsonError {
                            error: err.to_string()
                        })
                        .unwrap()
                    );
                }
            }
        }) as Box<_>))
    } else {
        None
    }
}

#[derive(Subcommand)]
pub enum LoreCommands {
    /// Repository commands
    Repository(repository::RepositoryArgs),

    /// Branch commands
    Branch(branch::BranchArgs),

    /// Revision commands
    Revision(revision::RevisionArgs),

    /// File commands
    File(file::FileArgs),

    /// Authentication commands
    Auth(auth::AuthArgs),

    /// Layer commands
    Layer(layer::LayerArgs),

    /// Logfile commands
    Logfile(logfile::LogfileArgs),

    /// Authenticate the CLI
    Login(auth::AuthLoginArgs),

    /// Link commands
    Link(link::LinkArgs),

    // Config commands
    /// Show current repository status.
    ///
    /// Reports the staged revision (if any) plus the files and
    /// directories currently marked dirty. By default no filesystem
    /// walk is performed — only the tracked dirty flags are read, so
    /// changes made without prior `lore dirty` or `--scan` will not
    /// appear.
    ///
    /// Pass `--scan` to walk the filesystem under the given paths,
    /// reconcile every file against the current revision, and refresh
    /// dirty flags (setting them on detected modifications/adds/deletes
    /// and clearing stale ones). The refreshed flags are persisted so
    /// subsequent `lore stage` / `lore status` calls see an accurate
    /// picture without rescanning.
    Status(repository::RepositoryStatusArgs),

    /// Clone a remote repository into the given path
    ///
    /// Cloning needs the remote, so `--offline` does not keep it from connecting: it prepares the
    /// new instance for working offline instead. With it, as with `--cache`, cloning into an
    /// instance that writes its files caches every file metadata block of the cloned revision, which
    /// staging and committing write to, so both work without the remote, and fails if it cannot. A
    /// bare or virtual instance writes no files and reads them from the remote when a command needs
    /// them.
    Clone(repository::RepositoryCloneArgs),

    /// Stage changes for commit.
    ///
    /// Without `--scan` or `--force`, a directory path (including `.`)
    /// stages only files already marked dirty under that directory. No
    /// filesystem walk is performed; clean or unmarked files are skipped. Mark files first with
    /// `lore dirty` (or `lore status --scan` to reconcile in bulk), or
    /// pass `--scan` here to discover and stage in one pass.
    ///
    /// Specific file path: checked against the filesystem and staged
    /// if its on-disk content differs from the current revision,
    /// regardless of its dirty flag.
    ///
    /// `--scan`: forces a filesystem walk under the given paths, marks
    /// modified, added, and deleted files dirty, and stages them in
    /// one step. Use this when changes were made externally without
    /// going through `lore dirty`, or to recover after losing track of
    /// dirty state.
    ///
    /// `--force`: walks a directory path as `--scan` does and stages
    /// everything in it but Lore's own entries, past the ignore file and
    /// the view: unchanged files included, with the deletion of what the
    /// working tree no longer holds, except what the view leaves out.
    /// `lore --force stage .` stages the whole working tree.
    Stage(file::FileStageArgs),
    /// Mark files as dirty so they show up in `lore status` and get
    /// picked up by `lore stage` (no content is read or staged).
    ///
    /// Use this when your editor or build tool has modified files and
    /// you want to inform Lore of the change without performing a full
    /// `--scan`. For bulk reconciliation across a tree, prefer
    /// `lore status --scan` or `lore stage --scan`.
    Dirty(file::FileDirtyArgs),
    /// Unstage changes to a file or directory
    Unstage(file::FileUnstageArgs),
    /// Reset changes to a file or directory
    Reset(file::FileResetArgs),
    /// Show differences between two revisions of a file
    Diff(file::FileDiffArgs),

    /// List revisions of a repository
    History(revision::RevisionHistoryArgs),

    /// Commit the staged revision
    Commit(revision::RevisionCommitArgs),

    /// Synchronize to a repository state
    #[clap(visible_alias("synchronize"))]
    Sync(revision::RevisionSyncArgs),

    /// Push commits to remote
    Push(branch::BranchPushArgs),

    /// Lock file
    Lock(lock::LockFileArgs),

    /// Manage the scopes of the repository
    Scope(scope::ScopeArgs),

    /// Manage the repository in a service process
    Service(service::ServiceArgs),

    /// Notifications
    Notification(notification::NotificationArgs),

    /// Generate terminal autocompletions
    Completions(completions::CompletionsArgs),

    /// Manage the shared store
    SharedStore(shared_store::SharedStoreArgs),
}

pub fn handle_lore_commands(cmd: &LoreCommands, globals: LoreGlobalArgs) -> u8 {
    match cmd {
        LoreCommands::Repository(sub_cmd) => {
            repository::handle_repository_commands(&sub_cmd.command, globals)
        }
        LoreCommands::Status(args) => repository::handle_repository_status(globals, args),
        LoreCommands::Clone(args) => repository::handle_repository_clone(globals, args),
        LoreCommands::Branch(sub_cmd) => branch::handle_branch_commands(&sub_cmd.command, globals),
        LoreCommands::Revision(sub_cmd) => {
            revision::handle_revision_commands(&sub_cmd.command, globals)
        }
        LoreCommands::File(sub_cmd) => file::handle_file_commands(&sub_cmd.command, globals),
        LoreCommands::Stage(args) => file::handle_file_stage(globals, args),
        LoreCommands::Dirty(args) => file::handle_file_dirty(globals, args),
        LoreCommands::Unstage(args) => file::handle_file_unstage(globals, args),
        LoreCommands::Reset(args) => file::handle_file_reset(globals, args),
        LoreCommands::Diff(args) => file::handle_file_diff(globals, args),
        LoreCommands::History(args) => revision::handle_revision_history(globals, args),
        LoreCommands::Commit(args) => revision::handle_revision_commit(globals, args),
        LoreCommands::Sync(args) => revision::handle_revision_sync(globals, args),
        LoreCommands::Push(args) => branch::handle_branch_push(globals, args),
        LoreCommands::Auth(sub_cmd) => auth::handle_auth_commands(&sub_cmd.command, globals),
        LoreCommands::Layer(sub_cmd) => layer::handle_layer_commands(&sub_cmd.command, globals),
        LoreCommands::Login(args) => auth::handle_login_command(globals, args),
        LoreCommands::Logfile(sub_cmd) => logfile::handle_logfile_commands(&sub_cmd.command),
        LoreCommands::Lock(sub_cmd) => lock::handle_lock_file_commands(globals, &sub_cmd.command),
        LoreCommands::Scope(sub_cmd) => scope::handle_scope_commands(&sub_cmd.command, globals),
        LoreCommands::Link(sub_cmd) => link::handle_link_commands(&sub_cmd.command, globals),
        LoreCommands::Service(sub_cmd) => {
            service::handle_service_commands(&sub_cmd.command, globals)
        }
        LoreCommands::Notification(sub_cmd) => {
            notification::handle_notification_commands(&sub_cmd.command, globals)
        }
        LoreCommands::Completions(sub_cmd) => completions::handle_completions_commands(sub_cmd),
        LoreCommands::SharedStore(sub_cmd) => {
            shared_store::handle_store_commands(&sub_cmd.command, globals)
        }
    }
}

#[derive(Error, Debug, PartialEq, Eq)]
pub enum LoreCliError {
    #[error("Log level '{0}' is not valid. Choose one of [trace, debug, info, warn, error].")]
    ParseLogLevel(String),
    #[error("Auth mode '{0}' in {AUTH_MODE_VAR} is not valid. Choose one of [auto, grpc, oidc].")]
    ParseAuthMode(String),
}

/// The authentication path, as the `--auth-mode` flag names it.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthModeArg {
    /// Follow the server's preference: OIDC where the server marks it
    /// preferred, the gRPC auth service otherwise
    Auto,
    /// The gRPC auth service at the advertised auth URL
    Grpc,
    /// The advertised OIDC issuer
    Oidc,
}

impl AuthModeArg {
    pub fn to_lore(self) -> AuthMode {
        match self {
            AuthModeArg::Auto => AuthMode::Auto,
            AuthModeArg::Grpc => AuthMode::Grpc,
            AuthModeArg::Oidc => AuthMode::Oidc,
        }
    }
}

pub const AUTH_MODE_VAR: &str = "LORE_AUTH_MODE";

pub fn resolve_auth_mode(
    from_flag: Option<AuthModeArg>,
    from_env: Option<OsString>,
) -> Result<AuthMode, LoreCliError> {
    if let Some(from_flag) = from_flag {
        return Ok(from_flag.to_lore());
    }
    if let Some(from_env) = from_env {
        let from_env = from_env.to_string_lossy();
        if !from_env.trim().is_empty() {
            return from_env
                .parse()
                .map_err(|error: lore::interface::UnknownAuthMode| {
                    LoreCliError::ParseAuthMode(error.0)
                });
        }
    }
    Ok(AuthMode::Auto)
}

pub const IDENTITY_TOKEN_VAR: &str = "LORE_IDENTITY_TOKEN";
pub const ACCESS_TOKEN_VAR: &str = "LORE_ACCESS_TOKEN";

/// A secret from its flag, or else from its environment variable. A blank variable reads
/// as unset.
pub fn resolve_secret(from_flag: Option<&str>, from_env: Option<OsString>) -> Option<String> {
    if let Some(from_flag) = from_flag {
        return Some(from_flag.to_owned());
    }
    from_env
        .map(|from_env| from_env.to_string_lossy().into_owned())
        .filter(|from_env| !from_env.trim().is_empty())
}

/// [`resolve_secret`] from the variable `var`. A secret given as `flag` warns, since other
/// users can read it in the process table and the shell history keeps it.
pub fn secret_from_flag_or_env(flag: &str, from_flag: Option<&str>, var: &str) -> Option<String> {
    if from_flag.is_some() {
        eprintln!(
            "Warning: the value of {flag} is visible to other users in the process table and is \
             kept in the shell history. Set {var} instead."
        );
    }
    resolve_secret(from_flag, std::env::var_os(var))
}

pub fn lore_globals_from_args(cli: &LoreCli) -> Result<LoreGlobalArgs, LoreCliError> {
    let mut args = LoreGlobalArgs {
        repository_path: get_repository_path(cli.repository.clone()),

        force: cli.force.into(),
        dry_run: cli.dry_run.into(),
        offline: cli.offline.into(),
        no_block: cli.no_block.into(),
        remote: cli.remote.into(),
        local: cli.local.into(),
        no_gc: cli.no_gc.into(),
        no_background_flush: cli.no_background_flush.into(),
        sync_data: cli.sync_data.into(),
        fast_flush: cli.fast_flush.into(),
        cache: cli.cache.into(),
        trust_remote: cli.trust_remote.into(),

        identity: cli.identity.clone().into(),

        search_limit: cli.search_limit.unwrap_or_default() as u32,
        search_nearest: cli.search_nearest.into(),

        stats: cli.stats,
        event_interval_ms: cli.event_interval.unwrap_or_default(),

        ..Default::default()
    };

    if let Some(limit) = cli.file_count_limit
        && limit > 0
    {
        args.file_count_limit = limit as u64;
    }

    if let Some(limit) = cli.file_size_limit
        && limit > 0
    {
        args.file_size_limit = limit as u64;
    }

    if let Some(limit) = cli.compress_limit
        && limit > 0
    {
        args.compress_task_limit = limit as u64;
    }

    args.max_connections = if let Some(max_connections) = cli.max_connections {
        max_connections
    } else if let Ok(max_connections) = std::env::var("LORE_MAX_CONNECTIONS")
        && let Ok(max_connections) = str::parse(max_connections.as_str())
    {
        max_connections
    } else {
        0
    };

    // An explicit identity outranks a token in the environment, as it conflicts with
    // the token flags.
    if cli.identity.is_none() {
        args.identity_token = secret_from_flag_or_env(
            "--identity-token",
            cli.identity_token.as_deref(),
            IDENTITY_TOKEN_VAR,
        )
        .into();
        args.access_token = secret_from_flag_or_env(
            "--access-token",
            cli.access_token.as_deref(),
            ACCESS_TOKEN_VAR,
        )
        .into();
    }

    args.auth_mode = resolve_auth_mode(cli.auth_mode, std::env::var_os(AUTH_MODE_VAR))?;

    Ok(args)
}

// TODO(vri): Add command shortcuts
