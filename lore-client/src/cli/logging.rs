// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::OsStr;

use lore::interface::LoreLogConfig;
use lore::interface::LoreLogEventData;
use lore::interface::LoreLogLevel;
use lore_base::env::reads_as_off;

use crate::cli::LoreCli;
use crate::cli::LoreCliError;
use crate::cli::LoreCommands;
use crate::client_main::runs_the_service;
use crate::config::config;
use crate::eprintln;
use crate::println;
use crate::styling::LogStyles;

/// Environment variable that turns off the command's log file, as `--no-log-file` does.
const LOG_FILE_VAR: &str = "LORE_LOG_FILE";

/// The log configuration `args` and this process's `LORE_LOG_FILE` ask for.
pub fn log_config_from_args(args: &LoreCli) -> Result<LoreLogConfig, LoreCliError> {
    log_config(args, std::env::var_os(LOG_FILE_VAR).as_deref())
}

/// The log configuration `args` ask for, given `log_file_var`, the value of `LORE_LOG_FILE`. The
/// log file is on unless `--no-log-file` turns it off, or the variable reads as off.
#[lore_macro::test_pub]
fn log_config(args: &LoreCli, log_file_var: Option<&OsStr>) -> Result<LoreLogConfig, LoreCliError> {
    let log_file_off = args.no_log_file
        || log_file_var.is_some_and(|value| reads_as_off(&value.to_string_lossy()));
    let mut config = LoreLogConfig {
        file: u8::from(!log_file_off),
        file_max_count: 7,
        file_rolling: 1,
        level: LoreLogLevel::Info,
        ..Default::default()
    };

    // Check and set the log level
    if let Some(level) = &args.level {
        config.level = log_level_from_string(level)?;
    }

    // Check and set the debug mode
    if args.debug {
        config.level = LoreLogLevel::Debug;
    }

    Ok(config)
}

/// Sets up this process's logging for `command` with `config`.
///
/// Where the command writes no log file, because `config` turns it off or the file can't be
/// created, the log macros drop each line below the configured level, Debug at the lowest, before
/// formatting it: no file takes such a line, and the command doesn't print it. The service keeps
/// every debug line, which a command relayed to it with `--debug` prints.
pub fn configure(config: &LoreLogConfig, command: &LoreCommands) {
    let file_written = lore::log::configure(config) == 0 && config.file != 0;
    if !file_written && !runs_the_service(command) {
        let lowest_kept = if config.level < LoreLogLevel::Debug {
            LoreLogLevel::Debug
        } else {
            config.level
        };
        lore_base::log::set_log_level(lowest_kept);
    }
}

pub fn log_level_from_string(level_string: &str) -> Result<LoreLogLevel, LoreCliError> {
    let level = match level_string.to_lowercase().as_str() {
        "trace" => LoreLogLevel::Trace,
        "debug" => LoreLogLevel::Debug,
        "info" => LoreLogLevel::Info,
        "warn" => LoreLogLevel::Warn,
        "error" => LoreLogLevel::Error,
        _ => return Err(LoreCliError::ParseLogLevel(level_string.to_string())),
    };

    Ok(level)
}

pub fn handle_log_event(event: &LoreLogEventData) {
    handle_log_event_with(event);
}

/// Writes a log event at or above the log level as text. Errors go to stderr, and so does every
/// level while JSON output is on, which keeps stdout for JSON lines; the rest go to stdout.
pub fn handle_log_event_with(event: &LoreLogEventData) {
    if event.level < config().log_level {
        return;
    }

    let to_stderr = event.level == LoreLogLevel::Error || config().json;

    // Info messages that currently are output don't need a level
    if event.level == LoreLogLevel::Info {
        if to_stderr {
            eprintln!("{}", event.message.as_str());
        } else {
            println!("{}", event.message.as_str());
        }
        return;
    }

    let log_message = format!("[{}] {}", event.level, event.message.as_str());

    let color = LogStyles::from_level(event.level);

    if to_stderr {
        eprintln!("{}{}{}", color, log_message.as_str(), anstyle::Reset);
    } else {
        println!("{}{}{}", color, log_message.as_str(), anstyle::Reset);
    }
}
