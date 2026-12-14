// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use clap::Args;
use clap::Subcommand;
use lore::call_delegation::run_command;
use lore::interface::LoreEvent;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreLinkChangeEventData;
use lore::interface::LoreLinkEntryEventData;
use lore::interface::LoreString;
use lore::link::LinkFlags;
use lore::link::LoreLinkAddArgs;
use lore::link::LoreLinkInfoArgs;
use lore::link::LoreLinkListArgs;
use lore::link::LoreLinkListStagedArgs;
use lore::link::LoreLinkRemoveArgs;
use lore::link::LoreLinkStagedState;
use lore::link::LoreLinkUpdateArgs;
use parking_lot::Mutex;

use crate::cli::EventCallbackExt;
use crate::cli::EventCallbackFn;
use crate::cli::output_formatter;
use crate::commands::revision;
use crate::eprintln;
use crate::println;
use crate::progress_bar::ProgressBar;
use crate::progress_bar::progress_debug;
use crate::styling::CommonStyles;
use crate::styling::FileActionStyle;
use crate::util;

#[derive(Args)]
pub struct LinkArgs {
    #[command(subcommand)]
    pub command: LinkCommands,
}

#[derive(Args)]
pub struct LinkAddArgs {
    /// Path in the current repository where the repository should be linked in
    #[clap(value_name = "link_path")]
    link_path: String,

    /// Name, ID or URL of a repository on this repository's remote
    #[clap(value_name = "repository")]
    link: String,

    /// Path in the link repository that should be linked in
    #[clap(value_name = "source_path")]
    source_path: String,

    /// A branch or revision of the linked repository to pin the link to, defaulting to latest on
    /// the main branch, or to the revision the other mounts of the repository pin
    #[clap(long, value_name = "pin")]
    pin: Option<String>,

    /// Disable automatic branch creation in the linked repository
    #[clap(long, action)]
    disable_branching: bool,
}

#[derive(Args)]
pub struct LinkRemoveArgs {
    /// Path in the current repository where the module is linked in
    #[clap(value_name = "link_path")]
    link_path: String,
}

#[derive(Args)]
pub struct LinkUpdateArgs {
    /// Path in the repository where the link should be updated
    #[clap(value_name = "link_path")]
    link_path: String,

    /// A branch or revision of the linked repository to pin the link to, defaulting to latest on
    /// the current branch
    #[clap(long, value_name = "pin")]
    pin: Option<String>,
}

#[derive(Args)]
pub struct LinkInfoArgs {
    /// Path in the repository of the link to describe
    #[clap(value_name = "link_path")]
    link_path: String,
}

#[derive(Args)]
pub struct LinkListArgs {
    /// Only show links with staged changes
    #[clap(long, action)]
    staged: bool,
}

#[derive(Subcommand)]
pub enum LinkCommands {
    /// Link to the given point in the repository and subpath from the given repository
    Add(LinkAddArgs),

    /// Remove the link at the given point in the repository
    Remove(LinkRemoveArgs),

    /// Update every mount of the linked repository to a new pin
    Update(LinkUpdateArgs),

    /// List all links in the repository
    List(LinkListArgs),

    /// Show detailed information about the link at the given path
    Info(LinkInfoArgs),
}

fn handle_link_add(globals: LoreGlobalArgs, args: &LinkAddArgs) -> u8 {
    // Passed through as given: a full URL, or a bare name or ID that the core resolves
    // against this repository's own remote.
    let repository_identifier = args.link.clone();

    let link_args = LoreLinkAddArgs {
        link: LoreString::from(&repository_identifier),
        link_path: LoreString::from(&args.link_path),
        source_path: LoreString::from(&args.source_path),
        pin: args.pin.as_ref().into(),
        disable_branching: args.disable_branching as u8,
    };

    let start = std::time::Instant::now();
    let bar = ProgressBar::new_spinner("Cloning ...");
    let dry_run = globals.dry_run();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::RepositoryCloneBegin(data) => {
                println!(
                    "{} repository {} branch {} into {}",
                    if dry_run { "Would clone" } else { "Cloning" },
                    data.repository,
                    data.branch,
                    data.path
                );
            }
            LoreEvent::RepositoryCloneProgress(data) => {
                crate::progress_bar::clone::apply_clone_progress(
                    data.count.file_count,
                    data.count.file_complete,
                    data.count.bytes_transferred,
                    data.count.bytes_total,
                    data.count.discovery_complete,
                    &bar,
                );
            }
            LoreEvent::RepositoryCloneEnd(_) if dry_run => {}
            LoreEvent::RepositoryCloneEnd(data) => {
                println!(
                    "Cloned {}/{} files ({}/{})",
                    data.count.file_complete,
                    data.count.file_count,
                    crate::util::format_bytes_to_string(data.count.bytes_transferred),
                    crate::util::format_bytes_to_string(data.count.bytes_total),
                );
                println!("Cloned in {:.2}s", start.elapsed().as_secs_f32());
            }
            LoreEvent::LinkChange(data) if dry_run => {
                print_link_dry_run("add", data);
                print_link_pin(data);
            }
            LoreEvent::LinkChange(data) => {
                println!(
                    "{}Added link and staged for commit{}",
                    CommonStyles::SUCCESS,
                    anstyle::Reset
                );
                print_link_pin(data);
                print_link_change(data);
            }
            LoreEvent::Complete(data) if data.status != 0 => {
                println!(
                    "{}Failed to add link{}",
                    CommonStyles::FAILURE,
                    anstyle::Reset
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, link_args.into(), callback) as u8;
}

fn handle_link_remove(globals: LoreGlobalArgs, args: &LinkRemoveArgs) -> u8 {
    let unlink_args = LoreLinkRemoveArgs {
        link_path: LoreString::from(&args.link_path),
    };
    let dry_run = globals.dry_run();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LinkChange(data) if dry_run => {
                print_link_dry_run("remove", data);
            }
            LoreEvent::LinkChange(data) => {
                println!(
                    "{}Removed link and staged for commit{}",
                    CommonStyles::SUCCESS,
                    anstyle::Reset,
                );
                print_link_change(data);
            }
            LoreEvent::Complete(data) if data.status != 0 => {
                println!(
                    "{}Failed to remove link{}",
                    CommonStyles::FAILURE,
                    anstyle::Reset
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, unlink_args.into(), callback) as u8;
}

fn format_link_staged_state(state: LoreLinkStagedState) -> &'static str {
    match state {
        LoreLinkStagedState::None => "none",
        LoreLinkStagedState::Added => "added",
        LoreLinkStagedState::Removed => "removed",
        LoreLinkStagedState::Modified => "modified",
    }
}

/// Prints a link's rows for `link info`, which adds its own below.
fn print_link_entry(data: &LoreLinkEntryEventData) {
    println!(
        "{}Link {}{}",
        CommonStyles::HEADERS,
        data.link,
        anstyle::Reset
    );
    println!(
        "  {}Link path:{} {} (node {})",
        CommonStyles::HEADERS,
        anstyle::Reset,
        data.link_path,
        data.link_node
    );
    println!(
        "  {}Source path:{} {} (node {})",
        CommonStyles::HEADERS,
        anstyle::Reset,
        data.source_path,
        data.source_node
    );
    print_link_branch(data);
    print_link_revision(data);
    print_link_flags(data);
}

/// Prints each repository `entries` link once per branch and flags its mounts share, in the order
/// they first appear: its pin, then those mounts, each with the revision it pins where they
/// disagree.
fn print_linked_repositories(entries: &[LoreLinkEntryEventData]) {
    let shared =
        |entry: &LoreLinkEntryEventData| (entry.link, entry.branch, entry.tracking, entry.flags);
    let mut groups = Vec::new();
    for entry in entries {
        if !groups.contains(&shared(entry)) {
            groups.push(shared(entry));
        }
    }
    for group in groups {
        let mounts: Vec<_> = entries
            .iter()
            .filter(|entry| shared(entry) == group)
            .collect();
        let first = mounts[0];
        let agreed = mounts.iter().all(|mount| mount.revision == first.revision);
        println!(
            "{}Link {}{}",
            CommonStyles::HEADERS,
            first.link,
            anstyle::Reset
        );
        print_link_branch(first);
        if agreed {
            print_link_revision(first);
        }
        print_link_flags(first);
        println!("  {}Mounts:{}", CommonStyles::HEADERS, anstyle::Reset);
        for mount in mounts {
            let pin = if agreed {
                String::new()
            } else {
                format!(" @ {}", mount.revision)
            };
            println!("    {} <- {}{pin}", mount.link_path, mount.source_path);
        }
        println!("");
    }
}

fn print_link_branch(data: &LoreLinkEntryEventData) {
    let branch_name = data.branch_name.as_str();
    let branch_id = data.branch.to_string();
    let branch = if branch_name.is_empty() || branch_name == branch_id {
        branch_id
    } else {
        format!("{branch_name} ({branch_id})")
    };
    println!(
        "  {}Branch:{} {} [{}]",
        CommonStyles::HEADERS,
        anstyle::Reset,
        branch,
        if data.tracking != 0 {
            "tracking"
        } else {
            "pinned"
        }
    );
}

fn print_link_revision(data: &LoreLinkEntryEventData) {
    println!(
        "  {}Revision:{} {}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        data.revision
    );
}

fn print_link_flags(data: &LoreLinkEntryEventData) {
    println!(
        "  {}Flags:{} {}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        format_link_flags(data.flags)
    );
}

fn handle_link_info(globals: LoreGlobalArgs, args: &LinkInfoArgs) -> u8 {
    let info_args = LoreLinkInfoArgs {
        link_path: LoreString::from(&args.link_path),
    };

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LinkInfo(data) => {
                print_link_entry(&data.entry);
                if !data.remote_revision.is_zero() {
                    println!(
                        "  {}Remote revision:{} {}",
                        CommonStyles::HEADERS,
                        anstyle::Reset,
                        data.remote_revision
                    );
                }
                println!(
                    "  {}Staged:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    format_link_staged_state(data.staged_state)
                );
                println!(
                    "  {}Staged files:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    data.staged_file_count
                );
            }
            LoreEvent::Complete(data) if data.status != 0 => {
                eprintln!("Failed to read link info");
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, info_args.into(), callback) as u8;
}

fn handle_link_list(globals: LoreGlobalArgs, args: &LinkListArgs) -> u8 {
    if args.staged {
        return handle_link_list_staged(globals);
    }

    let list_args = LoreLinkListArgs {};

    // Collected rather than printed in the callback: a repository's mounts are
    // printed together, under the pin they share.
    let entries = Arc::new(Mutex::new(Vec::new()));
    let entries_cb = entries.clone();
    let formatter = output_formatter();
    let formatted = formatter.is_some();
    let callback = formatter.unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LinkEntry(data) => {
                entries_cb.lock().push(data.clone());
            }
            LoreEvent::Complete(data) if data.status != 0 => {
                eprintln!("Failed to list links");
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals, list_args.into(), callback) as u8;
    if formatted {
        return status;
    }

    let entries = entries.lock().split_off(0);
    if entries.is_empty() {
        println!("No links found in this repository");
        return status;
    }

    print_linked_repositories(&entries);

    return status;
}

fn handle_link_list_staged(globals: LoreGlobalArgs) -> u8 {
    let discovered_links: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::default()));
    let discovered_links_clone = discovered_links.clone();
    let formatter = output_formatter();
    let formatted = formatter.is_some();
    let callback = formatter.unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| {
            if let LoreEvent::LinkStagedEntry(data) = event {
                discovered_links_clone
                    .lock()
                    .push((data.path.to_string(), data.staged_file_count));
            }
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let status = run_command(globals, LoreLinkListStagedArgs {}.into(), callback) as u8;
    if status != 0 || formatted {
        return status;
    }

    let links = discovered_links.lock();
    if links.is_empty() {
        println!("No linked repositories with staged changes");
    } else {
        for (path, file_count) in links.iter() {
            println!(
                "{}{}{} ({} file{} changed)",
                CommonStyles::SUCCESS,
                path,
                anstyle::Reset,
                file_count,
                if *file_count == 1 { "" } else { "s" }
            );
        }
    }

    0
}

fn handle_link_update(globals: LoreGlobalArgs, args: &LinkUpdateArgs) -> u8 {
    let debug = progress_debug();

    let update_args = LoreLinkUpdateArgs {
        link_path: LoreString::from(&args.link_path),
        pin: args.pin.as_ref().into(),
    };

    let progress_bar = ProgressBar::new(0);
    let dry_run = globals.dry_run();

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::LinkChange(data) => {
                if data.branch.is_zero() && data.revision.is_zero() {
                    println!(
                        "{} is already up to date; not pinned",
                        data.link_path.as_str()
                    );
                } else if dry_run {
                    print_link_dry_run("update", data);
                    print_link_pin(data);
                } else {
                    println!(
                        "{}Updated link and staged for commit{}",
                        CommonStyles::SUCCESS,
                        anstyle::Reset,
                    );
                    print_link_pin(data);
                    print_link_change(data);
                }
            }
            LoreEvent::Complete(data) if data.status != 0 => {
                println!(
                    "{}Failed to update link{}",
                    CommonStyles::FAILURE,
                    anstyle::Reset
                );
            }
            _ => revision::handle_sync_event(event, &progress_bar, debug),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    return run_command(globals, update_args.into(), callback) as u8;
}

fn print_link_pin(data: &LoreLinkChangeEventData) {
    println!(
        "{}Branch:{}{} {}{}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        CommonStyles::DEFAULT,
        data.branch,
        anstyle::Reset
    );
    println!(
        "{}Revision:{}{} {}{}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        CommonStyles::DEFAULT,
        data.revision,
        anstyle::Reset
    );
}

fn print_link_change(data: &LoreLinkChangeEventData) {
    let mut link_path = data.link_path.to_string();
    link_path.push('/');

    println!(
        "{}{}{} {}",
        FileActionStyle::from_action(data.action),
        data.action.as_string_short(),
        anstyle::Reset,
        link_path
    );
}

fn print_link_dry_run(verb: &str, data: &LoreLinkChangeEventData) {
    println!(
        "{}Would {verb} link at {}/{}",
        CommonStyles::SUCCESS,
        data.link_path,
        anstyle::Reset
    );
}

pub(crate) fn format_link_flags(flags: u32) -> String {
    let flags = LinkFlags::from_bits_truncate(flags);
    let name = if flags.is_empty() {
        "None".to_string()
    } else {
        let mut names = vec![];
        if flags.contains(LinkFlags::DisableAutoFollow) {
            names.push("DisableAutoFollow");
        }
        names.join(", ")
    };
    format!("{name} ({:#x})", flags.bits())
}

pub fn handle_link_commands(cmd: &LinkCommands, globals: LoreGlobalArgs) -> u8 {
    match cmd {
        LinkCommands::Add(args) => {
            return handle_link_add(globals, args);
        }
        LinkCommands::Remove(args) => {
            return handle_link_remove(globals, args);
        }
        LinkCommands::Update(args) => {
            return handle_link_update(globals, args);
        }
        LinkCommands::List(args) => {
            return handle_link_list(globals, args);
        }
        LinkCommands::Info(args) => {
            return handle_link_info(globals, args);
        }
    }
}
