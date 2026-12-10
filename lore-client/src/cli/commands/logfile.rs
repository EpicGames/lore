// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::io;
use std::path::Path;

use clap::Args;
use clap::Subcommand;

use crate::println;
use crate::styling::CommonStyles;
use crate::util::format_bytes_to_string;

#[lore_macro::test_pub]
#[derive(Args)]
pub struct LogfileArgs {
    #[command(subcommand)]
    pub command: LogfileCommands,
}

#[derive(Subcommand)]
pub enum LogfileCommands {
    /// Show the log directory and its files, sizes, and modification times
    Info,
}

#[lore_macro::test_pub]
#[derive(Debug)]
struct LogFileInfo {
    name: String,
    size: u64,
    modified: i64,
}

fn handle_logfile_info() -> u8 {
    let logfile_path = lore::log_file_path();
    println!(
        "{}Location:{} {}",
        CommonStyles::HEADERS,
        anstyle::Reset,
        logfile_path.as_str()
    );

    let path = Path::new(logfile_path.as_str());
    match list_log_files(path) {
        Ok(files) if files.is_empty() => {
            println!("No log files found");
        }
        Ok(files) => {
            println!(
                "{}{:<40} {:<20} {}{}",
                CommonStyles::HEADERS,
                "NAME",
                "SIZE",
                "LAST MODIFIED (UTC)",
                anstyle::Reset
            );
            for file in files {
                println!(
                    "{:<40} {:<20} {}",
                    file.name,
                    format_bytes_to_string(file.size),
                    format_modified_time(file.modified)
                );
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            println!("Log directory does not exist.");
            return logfile_info_error_exit_code(&error);
        }
        Err(error) => {
            crate::eprintln!("Error while getting log files: {}", error);
            return logfile_info_error_exit_code(&error);
        }
    }
    0
}
#[lore_macro::test_pub]
fn list_log_files(path: &Path) -> io::Result<Vec<LogFileInfo>> {
    let mut files = Vec::new();

    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;

        if !metadata.is_file() {
            continue;
        }

        files.push(LogFileInfo {
            name: entry.file_name().to_string_lossy().into_owned(),
            size: metadata.len(),
            modified: metadata
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_secs() as i64,
        });
    }

    Ok(files)
}

#[lore_macro::test_pub]
fn logfile_info_error_exit_code(error: &io::Error) -> u8 {
    if error.kind() == io::ErrorKind::NotFound {
        0
    } else {
        1
    }
}

fn format_modified_time(unix_seconds: i64) -> String {
    let millis = unix_seconds * 1000;

    match lore_base::timestamp::from_unix_millis(millis) {
        Some(timestamp) => lore_base::timestamp::rfc2822(timestamp).map_or_else(
            || "Unknown".to_string(),
            |date| date.trim_end_matches(" +0000").to_string(),
        ),
        None => "Unknown".to_string(),
    }
}

pub fn handle_logfile_commands(cmd: &LogfileCommands) -> u8 {
    match cmd {
        LogfileCommands::Info => {
            return handle_logfile_info();
        }
    }
}
