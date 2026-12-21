// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::OsStr;

use clap::Parser;
use lore::interface::LoreLogConfig;
use lore_client::cli::LoreCli;
use lore_client::logging::log_config;

/// The log configuration `args` parse to, given `log_file_var` as the value of `LORE_LOG_FILE`.
fn config_of(args: &[&str], log_file_var: Option<&str>) -> LoreLogConfig {
    let cli = LoreCli::try_parse_from(args).expect("the arguments must parse");
    log_config(&cli, log_file_var.map(OsStr::new)).expect("the log configuration must resolve")
}

/// Without the flag or the variable, the command writes its log file.
#[test]
fn the_log_file_is_on_by_default() {
    assert_eq!(config_of(&["lore", "status"], None).file, 1);
}

/// `--no-log-file` turns the log file off, wherever it is on the command line.
#[test]
fn the_flag_turns_the_log_file_off() {
    for args in [
        ["lore", "--no-log-file", "status"],
        ["lore", "status", "--no-log-file"],
    ] {
        assert_eq!(config_of(&args, None).file, 0, "{}", args.join(" "));
    }
}

/// A value of `LORE_LOG_FILE` that reads as off turns the log file off.
#[test]
fn the_variable_turns_the_log_file_off() {
    assert_eq!(config_of(&["lore", "status"], Some("0")).file, 0);
}

/// A value that doesn't read as off, a blank one included, leaves the log file on.
#[test]
fn other_values_of_the_variable_leave_the_log_file_on() {
    for value in ["", "1"] {
        assert_eq!(
            config_of(&["lore", "status"], Some(value)).file,
            1,
            "{value:?} leaves the log file on"
        );
    }
}

/// A value of the variable that leaves the log file on doesn't turn on what the flag turns off.
#[test]
fn the_flag_turns_the_log_file_off_whatever_the_variable_says() {
    assert_eq!(
        config_of(&["lore", "--no-log-file", "status"], Some("1")).file,
        0
    );
}
