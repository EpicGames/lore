// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What the launcher reads of cargo's output: the messages cargo prints with
//! [`MESSAGE_FORMAT`], and the target directory of `cargo metadata`.

use std::path::PathBuf;

use crate::json::Json;

/// The option that makes cargo print its messages as JSON lines on standard output, and the
/// compiler's diagnostics as text on standard error, as it does without the option.
pub const MESSAGE_FORMAT: &str = "--message-format=json-render-diagnostics";

/// One of cargo's messages, as far as the launcher reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A test binary cargo built or found up to date: the `executable` of a `compiler-artifact`
    /// message whose profile is a test's. Cargo gives the runner this path.
    TestBinary(PathBuf),
    /// The end of the build, `build-finished`. Cargo prints no message after it, and runs the
    /// tests after it.
    BuildFinished { success: bool },
    /// Any other message.
    Other,
}

/// The message on the line `line` of cargo's standard output, or `None` where the line is not a
/// JSON object with a `reason`, such as a line of a doc test's output.
pub fn parse_message(line: &str) -> Option<Message> {
    let message = Json::parse(line)?;
    let reason = message.get("reason")?.as_str()?;
    Some(match reason {
        "compiler-artifact" => {
            let test = message
                .get("profile")
                .and_then(|profile| profile.get("test"))
                .and_then(Json::as_bool);
            match message.get("executable").and_then(Json::as_str) {
                Some(exe) if test == Some(true) => Message::TestBinary(PathBuf::from(exe)),
                _ => Message::Other,
            }
        }
        "build-finished" => Message::BuildFinished {
            success: message.get("success").and_then(Json::as_bool) == Some(true),
        },
        _ => Message::Other,
    })
}

/// The `target_directory` of the output of `cargo metadata --format-version 1`.
pub fn target_directory(metadata: &str) -> Option<PathBuf> {
    Json::parse(metadata)?
        .get("target_directory")?
        .as_str()
        .map(PathBuf::from)
}
