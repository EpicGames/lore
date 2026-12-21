// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Sets up a command's logging as the client does, which sets the level the log macros compare
//! against and the log callback, both process-wide state, so each test runs in a process of its
//! own.
use std::fmt;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use clap::Parser;
use lore::interface::LoreLogLevel;
use lore_base::lore_debug;
use lore_base::lore_info;
use lore_base::test_util::TempDir;
use lore_client::cli::LoreCli;
use lore_client::logging::configure;
use lore_client::logging::log_config;

static FORMATTED: AtomicUsize = AtomicUsize::new(0);
static SENT: AtomicUsize = AtomicUsize::new(0);

/// A log argument that counts the times it is formatted.
struct CountsFormatting;

impl fmt::Display for CountsFormatting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        FORMATTED.fetch_add(1, Ordering::Relaxed);
        f.write_str("line")
    }
}

fn count_sent(_level: LoreLogLevel, _location: &str, _message: &str) {
    SENT.fetch_add(1, Ordering::Relaxed);
}

/// Sets up logging for a command run with `args`, as the client does, with its log file in the
/// directory `logs`, and counts the lines sent from then on in place of handling them.
fn set_up(args: &[&str], logs: &Path) {
    let cli = LoreCli::try_parse_from(args).expect("the arguments must parse");
    let mut config = log_config(&cli, None).expect("the log configuration must resolve");
    config.file_path = logs.to_string_lossy().as_ref().into();
    configure(&config, cli.command.as_ref().expect("a command"));
    lore_base::log::set_log_callback(Some(count_sent));
}

/// The times a debug line, then an info line, were formatted and sent.
fn debug_then_info() -> [(usize, usize); 2] {
    lore_debug!("{}", CountsFormatting);
    let debug = (
        FORMATTED.load(Ordering::Relaxed),
        SENT.load(Ordering::Relaxed),
    );
    lore_info!("{}", CountsFormatting);
    let info = (
        FORMATTED.load(Ordering::Relaxed) - debug.0,
        SENT.load(Ordering::Relaxed) - debug.1,
    );
    [debug, info]
}

/// With the log file off, a debug line below the level is neither formatted nor sent, and an
/// info line is.
#[test]
fn with_the_log_file_off_a_line_below_the_level_is_neither_formatted_nor_sent() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-off-");
    set_up(&["lore", "--no-log-file", "status"], logs.path());
    assert_eq!(debug_then_info(), [(0, 0), (1, 1)]);
}

/// With the log file off, `--debug` keeps debug lines.
#[test]
fn with_the_log_file_off_debug_keeps_debug_lines() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-debug-");
    set_up(&["lore", "--no-log-file", "--debug", "status"], logs.path());
    assert_eq!(debug_then_info(), [(1, 1), (1, 1)]);
}

/// With the log file off, the service keeps debug lines, which a command relayed to it with
/// `--debug` prints.
#[test]
fn with_the_log_file_off_the_service_keeps_debug_lines() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-service-");
    set_up(&["lore", "--no-log-file", "service", "run"], logs.path());
    assert_eq!(debug_then_info(), [(1, 1), (1, 1)]);
}

/// With the log file off, a level above info drops info lines too.
#[test]
fn with_the_log_file_off_a_level_above_info_drops_info_lines() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-warn-");
    set_up(
        &["lore", "--no-log-file", "--log-level", "warn", "status"],
        logs.path(),
    );
    assert_eq!(debug_then_info(), [(0, 0), (0, 0)]);
}

/// With the log file off, a level below debug keeps the macros at debug level, as a log file
/// does.
#[test]
fn with_the_log_file_off_a_level_below_debug_keeps_debug_level() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-trace-");
    set_up(
        &["lore", "--no-log-file", "--log-level", "trace", "status"],
        logs.path(),
    );
    assert_eq!(lore_base::log::log_level(), LoreLogLevel::Debug);
    assert_eq!(debug_then_info(), [(1, 1), (1, 1)]);
}

/// With the log file on, it takes every debug line, so each is formatted and sent.
#[test]
fn with_the_log_file_on_debug_lines_are_kept() {
    lore_base::own_process!();
    let logs = TempDir::new("log-level-gate-file-");
    set_up(&["lore", "status"], logs.path());
    assert_eq!(debug_then_info(), [(1, 1), (1, 1)]);
}

/// Where the log file can't be created, a debug line below the level is neither formatted nor
/// sent, as with the file off.
#[test]
fn where_the_log_file_cannot_be_created_a_line_below_the_level_is_neither_formatted_nor_sent() {
    lore_base::own_process!();
    let scratch = TempDir::new("log-level-gate-blocked-");
    let blocker = scratch.child("file");
    std::fs::write(&blocker, b"").expect("write a file where the log directory would be");
    set_up(&["lore", "status"], &blocker);
    assert_eq!(debug_then_info(), [(0, 0), (1, 1)]);
}
