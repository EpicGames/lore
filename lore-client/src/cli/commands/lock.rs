// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use clap::Args;
use clap::Subcommand;
use lore::call_delegation::run_command;
use lore::interface::FilterReason;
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
    ///
    /// Leaves out a path outside your view, or one that is ignored and not in your revision: it
    /// takes and moves no lock on the file, names it and why it's left out, and doesn't fail for
    /// it. With --force, it leaves out no path, so it locks a file outside your view, and fails for
    /// one your revision doesn't hold. With --from and no paths, it moves the branch's locks
    /// whether or not your view holds the files. Against a server that doesn't serve causal locks,
    /// or in a dry run that names paths, what you've staged decides in place of your revision
    Acquire(FileLockAcquireArgs),

    /// Get lock status on file(s)
    ///
    /// Doesn't check a file outside your view, or one that is ignored and not in your revision: it
    /// names each such file and why it's left out, and someone can hold its lock. With --force, it
    /// leaves out no file. Against a server that doesn't serve causal locks, what you've staged
    /// decides in place of your revision
    Status(FileLockStatusArgs),

    /// Query the lock status given a branch, owner or path
    ///
    /// Against a server that serves causal locks, a query shows when each lock expires, and one
    /// without --path asks only the current repository and leaves out the locks in repositories it
    /// links.
    ///
    /// With --path, it doesn't check a file outside your view, or one that is ignored and not in
    /// your revision: it names the file and why it's left out, and someone can hold its lock. With
    /// --force, it leaves out no file. Against a server that serves causal locks, it can't look up
    /// a file that your revision doesn't hold, also with --force: it lists no lock, though someone
    /// can hold one. Against a server that doesn't, what you've staged decides in place of your
    /// revision
    Query(FileLockQueryArgs),

    /// Release lock on file(s)
    ///
    /// You can name a file whether or not your view holds it. A path that is ignored and not in your
    /// revision is left out and named, unless you give --force. Against a server that doesn't serve
    /// causal locks, what you've staged decides in place of your revision.
    ///
    /// With --force, release the locks on the paths, or with no paths every lock the branch holds,
    /// whoever holds them, unless --owner names a user. Against a server that serves causal locks,
    /// releasing the caller's own locks needs only that the caller holds them; releasing another
    /// user's needs a repository Owner or Admin. On a server without authentication, which records
    /// every caller as one user, every lock counts as the caller's own, but such a server refuses a
    /// release of paths for another named user it records a lock for. With paths, against a server
    /// that serves causal locks, it reads each file's lock first, and a lock of the caller's, or
    /// with --owner any lock, that changes hands before its release stays held, left out of "Lock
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
    #[clap(
        long,
        value_name = "branch",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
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
    #[clap(
        long,
        value_name = "branch",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    branch: Option<String>,
}

#[derive(Args)]
pub struct FileLockQueryArgs {
    /// Branch to query locks on. By default every branch, or the current branch with `--path`;
    /// with a server that serves causal locks, every branch in the current branch's scope, or with
    /// `--path` every branch of the file's scope
    #[arg(
        long,
        value_name = "branch-name",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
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
    #[clap(
        long,
        value_name = "branch",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
    branch: Option<String>,
    /// Release only the locks this user, by name or ID, holds: on the paths, or with --force and no
    /// paths, those the branch holds. A file on which the user holds no lock counts as one without
    /// a lock
    ///
    /// Beside paths, your own ID, and the username your login's token carries, always name you. For
    /// any other, the command fails before it releases any lock where no single user has the name
    /// and no user the ID; where the server can't look users up, it's taken as an ID, unless it's
    /// the display name that token carries. Without paths, a name the server doesn't know is taken
    /// as an ID.
    ///
    /// Against a server that serves causal locks, the locks of another user need --force. On one
    /// without authentication, so do the locks it records for `<unknown>`, which can be yours,
    /// unless you run without an identity or with an identity token alone.
    /// Against a server that doesn't serve them, the command reads the locks on the paths first:
    /// one that passes to another user around that read can still be released, and one taken just
    /// before it can be missed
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
    #[clap(
        long,
        value_name = "branch",
        value_parser = clap::builder::NonEmptyStringValueParser::new()
    )]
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

    let display_path: DisplayPath = Arc::new(util::cwd_relativizer(&globals));
    let unsettled: Arc<Mutex<Unsettled>> = Arc::default();

    let unsettled_events = unsettled.clone();
    let left_out = LeftOut::new("acquired", &display_path);
    let display_acquired = display_path.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match left_out.note(event) {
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
                println!("{}", display_acquired(data.path.as_str()));
            }
            LoreEvent::LockFileNotAcquired(data) => {
                unsettled_events.lock().add(data);
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals, acquire_args.into(), callback) as u8;
    unsettled.lock().print(&display_path);
    status
}

/// Shows a path of the repository relative to the working directory, as [`util::cwd_relativizer`]
/// does, and is shared between a command and its event callback.
type DisplayPath = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// The files a lock command leaves out, which it prints before the files it reports, those of each
/// filter below a heading that says that the command left their locks not `done`, and why.
struct LeftOut {
    done: &'static str,
    display_path: DisplayPath,
    files: Mutex<LeftOutFiles>,
}

/// The files of a [`LeftOut`] not yet printed, as they are shown, and whether it kept any.
#[derive(Default)]
struct LeftOutFiles {
    ignored: Vec<String>,
    outside_view: Vec<String>,
    any: bool,
}

impl LeftOut {
    fn new(done: &'static str, display_path: &DisplayPath) -> Self {
        Self {
            done,
            display_path: display_path.clone(),
            files: Mutex::default(),
        }
    }

    /// Keeps the file a `LoreEvent::FilterExclude` names, and prints those kept at the first event
    /// that reports a file or its lock, which follows every such file. Answers `event`.
    fn note<'a>(&self, event: &'a LoreEvent) -> &'a LoreEvent {
        match event {
            LoreEvent::FilterExclude(data) => {
                let path = (self.display_path)(data.path.as_str());
                let mut files = self.files.lock();
                files.any = true;
                if data.reason == FilterReason::View as u8 {
                    files.outside_view.push(path);
                } else {
                    files.ignored.push(path);
                }
            }
            LoreEvent::LockFileAcquireBegin(_)
            | LoreEvent::LockFileNotAcquired(_)
            | LoreEvent::LockFileStatusBegin(_)
            | LoreEvent::LockFileQueryBegin(_)
            | LoreEvent::LockFileReleaseBegin(_)
            | LoreEvent::LockFileRenewBegin(_)
            | LoreEvent::LockFileNotRenewed(_)
            | LoreEvent::Complete(_) => self.print(),
            _ => {}
        }
        event
    }

    /// Prints the files kept since the last call, each once, in path order. Each call prints the
    /// headings of its own files, as one without a heading would read as one of the files above it.
    fn print(&self) {
        let mut files = self.files.lock();
        for (why, mut paths) in [
            ("ignored", std::mem::take(&mut files.ignored)),
            ("outside your view", std::mem::take(&mut files.outside_view)),
        ] {
            paths.sort_unstable();
            paths.dedup();
            let heading = format_args!("Lock not {}, as the file is {why}, on files:", self.done);
            print_group(heading, paths.into_iter());
        }
    }

    /// Whether the command left out any file so far.
    fn any(&self) -> bool {
        self.files.lock().any
    }
}

/// Prints `paths` below `heading`, a warning, or nothing where there is none.
fn print_group(heading: impl std::fmt::Display, mut paths: impl Iterator<Item = String>) {
    let Some(first) = paths.next() else {
        return;
    };
    println!("{}{heading}{}", LogStyles::WARNING, anstyle::Reset);
    for path in std::iter::once(first).chain(paths) {
        println!("{path}");
    }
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
    fn print(&self, display_path: &DisplayPath) {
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
            print_group(header, paths.iter().map(|path| display_path(path)));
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
    let display_path: DisplayPath = Arc::new(util::cwd_relativizer(&globals));
    let left_out = LeftOut::new("checked", &display_path);
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match left_out.note(event) {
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
    let display_path: DisplayPath = Arc::new(util::cwd_relativizer(&globals));
    let left_out = LeftOut::new("checked", &display_path);
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match left_out.note(event) {
            LoreEvent::LockFileQueryBegin(_data) if !left_out.any() => {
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

    let display_path: DisplayPath = Arc::new(util::cwd_relativizer(&globals));
    let released = Arc::new(AtomicU64::new(0));

    let released_events = released.clone();
    let release_globals = globals.clone();
    let left_out = LeftOut::new("released", &display_path);
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match left_out.note(event) {
            LoreEvent::LockFileReleaseBegin(data) => {
                released_events.store(data.count, Ordering::Relaxed);
                let globals = &release_globals;
                if data.not_found != 0 {
                    let files = if left_out.any() {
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
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let forced = globals.force != 0 && globals.dry_run == 0;
    let status = run_command(globals, release_args.into(), callback) as u8;
    let released = released.load(Ordering::Relaxed);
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

    let display_path: DisplayPath = Arc::new(util::cwd_relativizer(&globals));
    let dry_run = globals.dry_run != 0;
    let left_out = LeftOut::new("renewed", &display_path);
    let first_not_renewed = std::sync::Once::new();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match left_out.note(event) {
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
                first_not_renewed.call_once(|| {
                    println!(
                        "{}Lock not renewed, as the branch doesn't hold it for you, on files:{}",
                        LogStyles::WARNING,
                        anstyle::Reset
                    );
                });
                println!("{}", display_path(data.path.as_str()));
            }
            _ => {}
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    run_command(globals, renew_args.into(), callback) as u8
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
