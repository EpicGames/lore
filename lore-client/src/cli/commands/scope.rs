// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use clap::Args;
use clap::Subcommand;
use lore::call_delegation::run_command;
use lore::interface::LoreBranchScopeEventData;
use lore::interface::LoreEvent;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreScopeArchiveArgs;
use lore::interface::LoreScopeCreateArgs;
use lore::interface::LoreScopeEventData;
use lore::interface::LoreScopeInfoArgs;
use lore::interface::LoreScopePurgeArgs;
use lore::interface::LoreScopeRenameArgs;
use lore::interface::LoreString;
use parking_lot::Mutex;

use crate::cli::EventCallbackExt;
use crate::cli::EventCallbackFn;
use crate::cli::output_formatter;
use crate::commands::auth;
use crate::println;
use crate::styling::CommonStyles;
use crate::util;

#[derive(Args)]
pub struct ScopeArgs {
    #[command(subcommand)]
    pub command: ScopeCommands,
}

#[derive(Subcommand)]
pub enum ScopeCommands {
    /// Create a scope, and print its ID. The name `default` is reserved. With the ID of an
    /// archived scope, restore that scope under the name
    Create(ScopeCreateArgs),

    /// Show a scope, named by its ID or by the name of a live scope, with its live latest count:
    /// how many latest entries, tombstones and pending marks the server's lock store holds for it,
    /// where the server has a causal lock store
    Info(ScopeInfoArgs),

    /// Rename a live scope. The default scope can't be renamed
    Rename(ScopeRenameArgs),

    /// Archive a scope: its name stops naming it, and its branches keep working. The default
    /// scope can't be archived
    Archive(ScopeArchiveArgs),

    /// Purge a scope permanently, by its ID: remove its record, its name and the latest entries,
    /// tombstones and pending marks the server's lock store lists for it. Locks held in the scope
    /// stay until they're released, concluded or expire. Refused while a live branch is in the
    /// scope, which leaves the scope archived. Once that check passes the purge marks the scope,
    /// and from then on it can't be restored. A purge that fails or stops part way leaves the scope
    /// archived, and purging it again finishes it. Don't create the scope again with its ID while
    /// another purge of it may still run. The server runs a purge to its end even when the command
    /// stops waiting for it. A scope already purged isn't found, and its ID can create a fresh
    /// scope with `lore scope create --id`; on a `DynamoDB` lock store, whose scope listing can lag
    /// its writes, an entry written shortly before the purge can outlive it. Needs `owner` or
    /// `admin` on the repository, or `write` on a server without authentication. The default scope
    /// can't be purged
    Purge(ScopePurgeArgs),
}

#[derive(Args)]
pub struct ScopeCreateArgs {
    /// Name of the scope
    #[clap(value_name = "name")]
    name: String,

    /// Optional explicit scope ID (hex-encoded 16-byte identifier). The ID of an archived scope
    /// restores that scope under the name
    #[clap(long = "id", value_name = "id")]
    id: Option<String>,
}

#[derive(Args)]
pub struct ScopeInfoArgs {
    /// ID of the scope, or name of a live scope
    #[clap(value_name = "id|name")]
    scope: String,
}

#[derive(Args)]
pub struct ScopeRenameArgs {
    /// ID of the scope
    #[clap(value_name = "id")]
    id: String,
    /// New name of the scope
    #[clap(value_name = "name")]
    name: String,
}

#[derive(Args)]
pub struct ScopeArchiveArgs {
    /// ID of the scope
    #[clap(value_name = "id")]
    id: String,
}

#[derive(Args)]
pub struct ScopePurgeArgs {
    /// ID of the scope
    #[clap(value_name = "id")]
    id: String,
}

pub fn handle_scope_commands(cmd: &ScopeCommands, globals: LoreGlobalArgs) -> u8 {
    match cmd {
        ScopeCommands::Create(args) => handle_scope_create(globals, args),
        ScopeCommands::Info(args) => handle_scope_info(globals, args),
        ScopeCommands::Rename(args) => handle_scope_rename(globals, args),
        ScopeCommands::Archive(args) => handle_scope_archive(globals, args),
        ScopeCommands::Purge(args) => handle_scope_purge(globals, args),
    }
}

/// The scope `name`, with ID `id`, as a line names it: the name followed by the ID, or the ID
/// alone where the name is empty.
fn scope_label(name: &LoreString, id: impl std::fmt::Display) -> String {
    if name.is_empty() {
        id.to_string()
    } else {
        format!("{name} ({id})")
    }
}

/// The line that `lore branch create` and `lore branch info` print for the scope `data` reports.
pub fn branch_scope_line(data: &LoreBranchScopeEventData) -> String {
    let label = scope_label(&data.name, data.scope);
    if data.inherited != 0 {
        format!("{label}, inherited from the parent branch")
    } else {
        label
    }
}

/// Runs the scope command `args`, printing the line `describe` makes of the scope it reports in
/// the event `reported` selects, and of whether the command is a dry run.
fn run_scope_command(
    globals: LoreGlobalArgs,
    args: impl Into<lore::remote::command::LoreCommand>,
    reported: fn(&LoreEvent) -> Option<&LoreScopeEventData>,
    describe: fn(&LoreScopeEventData, bool) -> String,
) -> u8 {
    let dry_run = globals.dry_run();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| {
            if let Some(data) = reported(event) {
                println!(
                    "{}{}{}",
                    CommonStyles::SUCCESS,
                    describe(data, dry_run),
                    anstyle::Reset
                );
            } else if let LoreEvent::Maintenance(data) = event {
                util::handle_maintenance_event(data);
            }
        }) as EventCallbackFn)
            .with_defaults(),
    ));
    run_command(globals, args.into(), callback) as u8
}

fn handle_scope_create(globals: LoreGlobalArgs, args: &ScopeCreateArgs) -> u8 {
    let create_args = LoreScopeCreateArgs {
        name: LoreString::from(&args.name),
        id: LoreString::from(args.id.as_deref().unwrap_or_default()),
    };
    run_scope_command(
        globals,
        create_args,
        |event| match event {
            LoreEvent::ScopeCreate(data) => Some(data),
            _ => None,
        },
        |data, dry_run| {
            if dry_run {
                format!("Would create scope {}", data.name)
            } else {
                format!("Created scope {}", scope_label(&data.name, data.id))
            }
        },
    )
}

fn handle_scope_rename(globals: LoreGlobalArgs, args: &ScopeRenameArgs) -> u8 {
    let rename_args = LoreScopeRenameArgs {
        id: LoreString::from(&args.id),
        name: LoreString::from(&args.name),
    };
    run_scope_command(
        globals,
        rename_args,
        |event| match event {
            LoreEvent::ScopeRename(data) => Some(data),
            _ => None,
        },
        |data, dry_run| {
            let verb = if dry_run { "Would rename" } else { "Renamed" };
            format!("{verb} scope {} to {}", data.id, data.name)
        },
    )
}

fn handle_scope_archive(globals: LoreGlobalArgs, args: &ScopeArchiveArgs) -> u8 {
    let archive_args = LoreScopeArchiveArgs {
        id: LoreString::from(&args.id),
    };
    run_scope_command(
        globals,
        archive_args,
        |event| match event {
            LoreEvent::ScopeArchive(data) => Some(data),
            _ => None,
        },
        |data, dry_run| {
            let verb = if dry_run { "Would archive" } else { "Archived" };
            format!("{verb} scope {}", data.id)
        },
    )
}

fn handle_scope_purge(globals: LoreGlobalArgs, args: &ScopePurgeArgs) -> u8 {
    let purge_args = LoreScopePurgeArgs {
        id: LoreString::from(&args.id),
    };
    run_scope_command(
        globals,
        purge_args,
        |event| match event {
            LoreEvent::ScopePurge(data) => Some(data),
            _ => None,
        },
        |data, dry_run| {
            let verb = if dry_run { "Would purge" } else { "Purged" };
            format!("{verb} scope {}", data.id)
        },
    )
}

fn handle_scope_info(globals: LoreGlobalArgs, args: &ScopeInfoArgs) -> u8 {
    let info_args = LoreScopeInfoArgs {
        scope: LoreString::from(&args.scope),
    };
    let reported = Arc::new(Mutex::new((None, None)));
    let reported_cb = reported.clone();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::ScopeInfo(data) => {
                reported_cb.lock().0 = Some(data.clone());
            }
            LoreEvent::ScopeLiveLatest(data) => {
                reported_cb.lock().1 = Some(data.count);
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
    let (Some(data), live_latest) = std::mem::take(&mut *reported.lock()) else {
        return status;
    };

    println!(
        "{}Scope{} {}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        if data.archived != 0 {
            "(archived)"
        } else {
            data.name.as_str()
        }
    );
    println!(
        "  {}ID:{} {}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        data.id
    );
    if !data.creator.is_empty() {
        let names = auth::resolve_user_ids(globals, vec![data.creator.clone()]);
        let creator = names
            .get(data.creator.as_str())
            .map_or(data.creator.as_str(), String::as_str);
        println!(
            "  {}Creator:{} {creator}",
            CommonStyles::HEADERS,
            anstyle::Reset
        );
    }
    if data.created != 0
        && let Some(created) = util::rfc2822_display(data.created)
    {
        println!(
            "  {}Created:{} {created}",
            CommonStyles::HEADERS,
            anstyle::Reset
        );
    }
    if let Some(count) = live_latest {
        println!(
            "  {}Live latest count:{} {count}",
            CommonStyles::HEADERS,
            anstyle::Reset
        );
    }
    status
}
