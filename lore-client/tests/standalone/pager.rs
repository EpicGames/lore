// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Makes a process the current pager, which every print of the process then reaches, and raises a
//! signal the process handles, so each test runs in a process of its own.
//!
//! The prints are the client's own, made by its functions, so the test covers the macros as the
//! client's code expands them.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use lore::interface::LorePathIgnoreEventData;
use lore_base::test_util::TempDir;
use lore_client::pager::Pager;
use lore_client::util::TerminationSignals;
use lore_client::util::handle_path_ignore_event;

/// A pager that writes what it reads to the file at `path`.
fn pager_into(path: &Path) -> Pager {
    let child = Command::new("sh")
        .arg("-c")
        .arg("cat > \"$0\"")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("the pager must start");
    Pager::from_child(child)
}

/// Raises SIGTERM in this process, which must hold a handler for it, since the default
/// disposition ends the process.
fn raise_sigterm() {
    assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
}

/// The client's prints to stdout and to stderr reach the current pager, not the process's stdout
/// or stderr: the pager's file holds a line for each, the first naming the ignored path.
#[tokio::test]
async fn the_clients_prints_reach_the_current_pager() {
    lore_base::own_process!();
    let dir = TempDir::new("pager-");
    let paged = dir.path().join("paged");
    let pager = pager_into(&paged);
    let mut signals = TerminationSignals::register().expect("the handlers must register");

    handle_path_ignore_event(&LorePathIgnoreEventData {
        path: "ignored".into(),
    });
    raise_sigterm();
    signals.recv().await;
    drop(pager);

    let paged = std::fs::read_to_string(&paged).expect("the pager must have written its file");
    let lines: Vec<&str> = paged.lines().collect();
    assert_eq!(lines.len(), 2, "{paged}");
    assert!(lines[0].contains("ignored"), "{paged}");
}
