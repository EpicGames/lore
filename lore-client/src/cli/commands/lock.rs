// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use clap::Args;
use clap::Subcommand;
use lore::call_delegation::run_command;
use lore::interface::LoreArray;
use lore::interface::LoreEvent;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreLockFileAcquireArgs;
use lore::interface::LoreLockFileReleaseArgs;
use lore::interface::LoreLockFileRenewArgs;
use lore::interface::LoreLockFileStatusArgs;
use lore::interface::LoreString;
use lore::lock::LoreLockFileNotAcquiredEventData;
use lore::lock::LoreLockFileNotAcquiredReason;
use lore::lock::LoreLockFileQueryArgs;
use parking_lot::Mutex;

use crate::cli::EventCallbackExt;
use crate::cli::EventCallbackFn;
use crate::cli::output_formatter;
use crate::commands::auth;
use crate::println;
use crate::styling::CommonStyles;
use crate::styling::LogStyles;
use crate::util;
use crate::util::convert_to_lore_string_vec;

#[derive(Args)]
pub struct LockFileArgs {
    #[command(subcommand)]
    pub command: LockFileCommands,
}

#[derive(Subcommand)]
pub enum LockFileCommands {
    /// Acquire lock on file(s)
    Acquire(FileLockAcquireArgs),

    /// Get lock status on file(s)
    Status(FileLockStatusArgs),

    /// Query the lock status given a branch, owner or path
    ///
    /// Against a server that serves causal locks, a query shows when each lock expires, and one
    /// without --path asks only the current repository and leaves out the locks in repositories it
    /// links
    Query(FileLockQueryArgs),

    /// Release lock on file(s)
    ///
    /// You can name a file whether or not your view holds it. A path that is ignored and not in your
    /// revision is left out and named, unless you give --force. Against a server that doesn't serve
    /// causal locks, what you've staged decides in place of your revision.
    ///
    /// With --force, release the locks on the paths, or with no paths every lock the branch holds,
    /// whoever holds them. Against a server that serves causal locks, releasing the caller's own
    /// locks needs only that the caller holds them; releasing another user's needs a repository
    /// Owner or Admin. On a server without authentication, which records every caller as one user,
    /// every lock counts as the caller's own. With paths, it reads each file's lock first, and a
    /// lock of the caller's that changes hands before its release stays held, left out of "Lock
    /// released on files:" and of the count of locks released. With no paths, a listed lock that
    /// moves to another branch, or to a user other than the one --owner names, before its release
    /// stays held and is left out likewise. With no paths, or with --holder, it releases only the
    /// current repository's locks, not those in repositories it links
    Release(FileLockReleaseArgs),

    /// Renew lock on file(s)
    ///
    /// A lock on a server that serves causal locks expires seven days after it was taken, moved to
    /// another branch or last renewed. Renews the locks the branch holds for you on the paths, or
    /// with no paths every lock it holds for you in the current repository, whether or not your
    /// view holds the files. A lock in a repository it links is renewed by its path. A path that is
    /// ignored and not in your revision is left out and named. Any other path your revision doesn't
    /// hold fails it before it renews any lock, and so does an ignored one with --force. Prints
    /// each file with the time its lock now expires, then names each file whose lock the branch
    /// doesn't hold for you, and fails where there is one. With no paths it can't name a lock that
    /// had already gone, such as one that expired: name the paths to find out. Needs a server that
    /// serves causal locks
    Renew(FileLockRenewArgs),
}

#[derive(Args)]
#[group(required = true)]
pub struct FileLockAcquireArgs {
    /// Any number of file paths to lock
    #[clap(value_name = "paths", num_args=1..)]
    paths: Vec<String>,
    /// Branch where lock is to be acquired
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
    /// Keep the locks the server grants even where it denies others, and go on through every group
    /// of files the server takes at once, rather than stop at the first denial. A server that
    /// doesn't serve causal locks ignores it
    #[clap(long)]
    partial: bool,
    /// Lock a file whose history on the branch can't be placed ahead of or behind its chain
    /// latest. Needs a repository Owner or Admin; a server that doesn't serve causal locks ignores
    /// it
    #[clap(long)]
    override_indeterminate: bool,
    /// User, by name or ID, the locks are held for, rather than the caller. Needs a repository
    /// Owner or Admin
    #[clap(
        long,
        value_name = "user",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    owner: Option<String>,
    /// Move the locks this branch holds for you to the current branch, or the one --branch names,
    /// with no moment at which another branch can take them: those on the paths, or with no paths
    /// every one it holds in the current repository, not those in repositories it links. A path it
    /// holds no lock on is acquired; with no paths the command takes no new lock, and fails, naming
    /// the file, for a lock that ends before it moves. A lock that moves stays yours, whoever --owner
    /// names. Needs a branch in the same scope and a server that serves causal locks
    #[clap(
        long,
        value_name = "branch",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    from: Option<String>,
}

#[derive(Args)]
pub struct FileLockStatusArgs {
    /// Any number of file paths to get the lock status
    #[clap(value_name = "paths", num_args=1..)]
    paths: Vec<String>,
    /// Branch where lock was acquired
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

#[derive(Args)]
pub struct FileLockQueryArgs {
    /// Branch to query locks on. By default every branch, or the current branch with `--path`;
    /// with a server that serves causal locks, every branch in the current branch's scope, or with
    /// `--path` every branch of the file's scope
    #[arg(long, value_name = "branch-name")]
    branch: Option<String>,
    /// Owner to query locks belonging to them. Can't be combined with `--path`
    #[arg(
        long,
        value_name = "owner-id",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    owner: Option<String>,
    /// Path to query lock information on. Can't be combined with `--owner`
    #[arg(long, value_name = "path")]
    path: Option<String>,
}

#[derive(Args)]
pub struct FileLockReleaseArgs {
    /// Any number of file paths to release the lock
    #[clap(value_name = "paths", num_args=1..)]
    paths: Vec<String>,
    /// Branch where lock was acquired
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
    /// Owner of the lock
    #[clap(
        long,
        value_name = "owner",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    owner: Option<String>,
    /// With --force and no paths, release every lock this user, by name or ID, holds in the
    /// repository, on whichever branch holds it, and the user's reservations. With --dry-run, lists
    /// the user's held locks only. Needs a repository Owner or Admin, and a server that serves
    /// causal locks
    #[clap(
        long,
        value_name = "user",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    holder: Option<String>,
}

#[derive(Args)]
pub struct FileLockRenewArgs {
    /// Any number of file paths to renew the lock
    #[clap(value_name = "paths", num_args=1..)]
    paths: Vec<String>,
    /// Branch that holds the lock
    #[clap(long, value_name = "branch")]
    branch: Option<String>,
}

fn handle_lock_acquire(globals: LoreGlobalArgs, args: &FileLockAcquireArgs) -> u8 {
    let paths = convert_to_lore_string_vec(&args.paths);

    let acquire_args = LoreLockFileAcquireArgs {
        paths: LoreArray::from_vec(paths),
        branch: LoreString::from(&args.branch),
        partial: u8::from(args.partial),
        override_indeterminate: u8::from(args.override_indeterminate),
        owner: LoreString::from(&args.owner),
        branch_from: LoreString::from(&args.from),
    };

    let display_path = util::cwd_relativizer(&globals);
    let unsettled: Arc<Mutex<Unsettled>> = Arc::default();

    let unsettled_events = unsettled.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LockFileAcquireBegin(data) if data.count > 0 => {
                let header = if data.ignored != 0 {
                    "Lock already owned on files:"
                } else if globals.dry_run != 0 {
                    "Lock would be acquired on files:"
                } else {
                    "Lock acquired on files:"
                };
                println!("{}{}{}", CommonStyles::HEADERS, header, anstyle::Reset);
            }
            LoreEvent::LockFileAcquire(data) => {
                println!("{}", display_path(data.path.as_str()));
            }
            LoreEvent::LockFileNotAcquired(data) => {
                unsettled_events.lock().add(data);
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals.clone(), acquire_args.into(), callback) as u8;
    unsettled.lock().print(&util::cwd_relativizer(&globals));
    status
}

/// The files of a lock acquisition that no denial names: those the acquisition didn't ask for, as
/// it stopped first, or took nothing for, as their transaction was cancelled or failed, and those
/// whose lock is unknown. Each denial prints its own message.
#[derive(Default)]
struct Unsettled {
    not_acquired: Vec<String>,
    unknown: Vec<String>,
}

impl Unsettled {
    /// Keeps the file of `data` where its reason names no denial.
    fn add(&mut self, data: &LoreLockFileNotAcquiredEventData) {
        let reason = data.reason;
        if reason == LoreLockFileNotAcquiredReason::Unknown as u8 {
            self.unknown.push(data.path.to_string());
        } else if reason == LoreLockFileNotAcquiredReason::Cancelled as u8
            || reason == LoreLockFileNotAcquiredReason::NotOpened as u8
        {
            self.not_acquired.push(data.path.to_string());
        }
    }

    /// Prints each group of files, with paths as `display_path` shows them.
    fn print(&self, display_path: &dyn Fn(&str) -> String) {
        for (header, paths) in [
            (
                "Lock not acquired, as its group was cancelled or not reached, on files:",
                &self.not_acquired,
            ),
            (
                "Lock state unknown, as a failed confirm or release may have left it held, on files:",
                &self.unknown,
            ),
        ] {
            if paths.is_empty() {
                continue;
            }
            println!("{}{}{}", LogStyles::WARNING, header, anstyle::Reset);
            for path in paths {
                println!("{}", display_path(path));
            }
        }
    }
}

struct LockEventData {
    branch: String,
    path: String,
    owner: String,
    locked_at: u64,
    expires_at: u64,
}

fn handle_lock_status(globals: LoreGlobalArgs, args: &FileLockStatusArgs) -> u8 {
    let paths = convert_to_lore_string_vec(&args.paths);

    let status_args = LoreLockFileStatusArgs {
        paths: LoreArray::from_vec(paths),
        branch: LoreString::from(&args.branch),
    };

    let status_data: Arc<Mutex<Vec<LockEventData>>> = Arc::new(Mutex::new(Vec::default()));

    let status_data_clone = status_data.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LockFileStatusBegin(data) if data.count > 0 => {
                println!(
                    "{}Files locked for edit:{}",
                    CommonStyles::HEADERS,
                    anstyle::Reset
                );
            }
            LoreEvent::LockFileStatus(data) => {
                status_data_clone.lock().push(LockEventData {
                    branch: String::default(),
                    path: data.path.to_string(),
                    owner: data.owner.to_string(),
                    locked_at: data.locked_at,
                    expires_at: 0,
                });
            }
            LoreEvent::PathIgnore(data) => {
                util::handle_path_ignore_event(data);
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let result_status = run_command(globals.clone(), status_args.into(), callback) as u8;

    let display_path = util::cwd_relativizer(&globals);

    let auth_data = auth::resolve_user_ids(globals, owners(&status_data));

    let status_data = status_data.lock();
    for data in status_data.iter() {
        let owner = auth_data.get(&data.owner).unwrap_or(&data.owner);
        println!(
            "{} by {} on {}",
            display_path(&data.path),
            owner,
            util::rfc2822_display(data.locked_at).unwrap_or_default()
        );
    }

    result_status
}

fn handle_lock_query(globals: LoreGlobalArgs, args: &FileLockQueryArgs) -> u8 {
    let query_args = LoreLockFileQueryArgs {
        branch: LoreString::from(&args.branch),
        owner: LoreString::from(&args.owner),
        path: LoreString::from(&args.path),
    };

    let query_data: Arc<Mutex<Vec<LockEventData>>> = Arc::new(Mutex::new(Vec::default()));

    let query_data_clone = query_data.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LockFileQueryBegin(_data) => {
                println!("{}Locks found:{}", CommonStyles::HEADERS, anstyle::Reset);
            }
            LoreEvent::LockFileQuery(data) => {
                query_data_clone.lock().push(LockEventData {
                    branch: data.branch.to_string(),
                    path: data.path.to_string(),
                    owner: data.owner.to_string(),
                    locked_at: data.locked_at,
                    expires_at: data.expires_at,
                });
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let result_query = run_command(globals.clone(), query_args.into(), callback) as u8;

    let display_path = util::cwd_relativizer(&globals);

    let auth_data = auth::resolve_user_ids(globals, owners(&query_data));
    let query_data = query_data.lock();
    for data in query_data.iter() {
        let owner = auth_data.get(&data.owner).unwrap_or(&data.owner);
        println!(
            "{} by {} on branch {}{}",
            display_path(&data.path),
            owner,
            data.branch,
            until(data.expires_at)
        );
    }

    result_query
}

fn handle_lock_release(globals: LoreGlobalArgs, args: &FileLockReleaseArgs) -> u8 {
    let paths = convert_to_lore_string_vec(&args.paths);

    let release_args = LoreLockFileReleaseArgs {
        paths: LoreArray::from_vec(paths),
        branch: LoreString::from(&args.branch),
        owner: LoreString::from(&args.owner),
        owner_id: LoreString::default(),
        holder: LoreString::from(&args.holder),
    };

    let display_path = util::cwd_relativizer(&globals);
    let released = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let released_events = released.clone();
    let release_globals = globals.clone();
    let first_left_out = std::sync::Once::new();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LockFileReleaseBegin(data) => {
                released_events.store(data.count, std::sync::atomic::Ordering::Relaxed);
                let globals = &release_globals;
                if data.not_found != 0 {
                    let files = if first_left_out.is_completed() {
                        "the other requested files"
                    } else {
                        "requested files"
                    };
                    println!(
                        "{}Lock does not exist for {files}{}",
                        LogStyles::WARNING,
                        anstyle::Reset
                    );
                } else if data.count > 0 {
                    let header = if globals.dry_run != 0 {
                        "Lock would be released on files:"
                    } else {
                        "Lock released on files:"
                    };
                    println!("{}{}{}", CommonStyles::HEADERS, header, anstyle::Reset);
                }
            }
            LoreEvent::LockFileRelease(data) => {
                println!("{}", display_path(data.path.as_str()));
            }
            LoreEvent::FilterExclude(data) => {
                print_warned(
                    &first_left_out,
                    "Lock not released, as the file is ignored, on files:",
                    &display_path(data.path.as_str()),
                );
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let forced = globals.force != 0 && globals.dry_run == 0;
    let status = run_command(globals, release_args.into(), callback) as u8;
    let released = released.load(std::sync::atomic::Ordering::Relaxed);
    if forced && released > 0 {
        println!("Released {released} lock(s)");
    }
    status
}

fn handle_lock_renew(globals: LoreGlobalArgs, args: &FileLockRenewArgs) -> u8 {
    let renew_args = LoreLockFileRenewArgs {
        paths: LoreArray::from_vec(convert_to_lore_string_vec(&args.paths)),
        branch: LoreString::from(&args.branch),
    };

    let display_path = util::cwd_relativizer(&globals);
    let dry_run = globals.dry_run != 0;
    let first_left_out = std::sync::Once::new();
    let first_not_renewed = std::sync::Once::new();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LockFileRenewBegin(data) => {
                let (style, header) = if data.count == 0 {
                    (LogStyles::WARNING, "No lock to renew")
                } else if dry_run {
                    (CommonStyles::HEADERS, "Lock would be renewed on files:")
                } else {
                    (CommonStyles::HEADERS, "Lock renewed on files:")
                };
                println!("{style}{header}{}", anstyle::Reset);
            }
            LoreEvent::LockFileRenew(data) => {
                let path = display_path(data.path.as_str());
                println!("{path}{}", until(data.expires_at));
            }
            LoreEvent::LockFileNotRenewed(data) => {
                print_warned(
                    &first_not_renewed,
                    "Lock not renewed, as the branch doesn't hold it for you, on files:",
                    &display_path(data.path.as_str()),
                );
            }
            LoreEvent::FilterExclude(data) => {
                print_warned(
                    &first_left_out,
                    "Lock not renewed, as the file is ignored, on files:",
                    &display_path(data.path.as_str()),
                );
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    run_command(globals, renew_args.into(), callback) as u8
}

/// Prints `path`, one of a group of files a command warns of, below `heading` where it's the group's
/// first, as `first` tells.
fn print_warned(first: &std::sync::Once, heading: &str, path: &str) {
    first.call_once(|| println!("{}{heading}{}", LogStyles::WARNING, anstyle::Reset));
    println!("{path}");
}

pub fn handle_lock_file_commands(globals: LoreGlobalArgs, cmd: &LockFileCommands) -> u8 {
    match cmd {
        LockFileCommands::Acquire(args) => handle_lock_acquire(globals, args),
        LockFileCommands::Status(args) => handle_lock_status(globals, args),
        LockFileCommands::Query(args) => handle_lock_query(globals, args),
        LockFileCommands::Release(args) => handle_lock_release(globals, args),
        LockFileCommands::Renew(args) => handle_lock_renew(globals, args),
    }
}

/// The end of a lock's line that says when it expires, `expires_at` in milliseconds since the Unix
/// epoch; empty where that is zero.
fn until(expires_at: u64) -> String {
    if expires_at == 0 {
        return String::new();
    }
    util::rfc2822_display(expires_at).map_or_default(|expires| format!(" until {expires}"))
}

fn owners(data: &Mutex<Vec<LockEventData>>) -> Vec<LoreString> {
    data.lock()
        .iter()
        .map(|data| LoreString::from(&data.owner))
        .collect()
}
