// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The command hook on Windows: its startup checks of a program, and runs of
//! `cmd.exe`.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use lore_base::test_util::TempDir;
use lore_revision::lore::RepositoryId;
use lore_server::hooks::Hook;
use lore_server::hooks::HookContext;
use lore_server::hooks::HookError;
use lore_server::hooks::HookFactory;
use lore_server::hooks::HookPoint;
use lore_server::hooks::StatusCode;
use lore_server::hooks::command::CommandHookFactory;

/// A `BranchPush` pre entry that runs `program` with `args`, with the further
/// fields in `extra`.
fn settings(program: &Path, args: &[&str], extra: &str) -> String {
    let string = |text: &str| toml::Value::String(text.to_owned()).to_string();
    let args: Vec<String> = args.iter().map(|arg| string(arg)).collect();
    format!(
        "[[run]]\nhook_points = [\"BranchPush\"]\nhandler = \"pre\"\nprogram = {}\nargs = [{}]\n{extra}\n",
        string(program.to_str().expect("UTF-8 path")),
        args.join(", "),
    )
}

fn create(settings: &str) -> Result<Box<dyn Hook>, HookError> {
    let value: toml::Value = toml::from_str(settings).expect("the test's settings are TOML");
    CommandHookFactory.create(&value)
}

/// Creates the hook for an entry whose program is `program`, a path in a
/// directory where the test creates the file `file`.
fn create_for_file(file: &str, program: &str) -> Result<Box<dyn Hook>, HookError> {
    let dir = TempDir::new("command-hook-windows-");
    std::fs::write(dir.child(file), "@exit /b 0\r\n").expect("write the program");
    create(&settings(&dir.child(program), &[], ""))
}

#[track_caller]
fn assert_refused(file: &str, program: &str) {
    let result = create_for_file(file, program);
    assert!(
        matches!(result, Err(HookError::ConfigError { .. })),
        "{program}: {:?}",
        result.err()
    );
}

#[test]
fn startup_refuses_a_batch_file() {
    assert_refused("x.bat", "x.bat");
    assert_refused("x.CMD", "x.CMD");
}

#[test]
fn startup_refuses_a_batch_file_named_with_a_trailing_dot() {
    assert_refused("x.bat", "x.bat.");
}

#[test]
fn startup_accepts_a_file_that_is_not_a_batch_file() {
    for program in ["x.exe", "x.exe."] {
        let result = create_for_file("x.exe", program);
        assert!(result.is_ok(), "{program}: {:?}", result.err());
    }
}

/// `cmd.exe` in the system directory.
fn cmd() -> PathBuf {
    let root = std::env::var_os("SystemRoot").expect("SystemRoot is set");
    Path::new(&root).join("System32").join("cmd.exe")
}

fn push_context() -> HookContext {
    HookContext::builder()
        .correlation_id("corr-windows")
        .hook_point(HookPoint::BranchPush)
        .repository(RepositoryId::default())
        .build()
}

/// Runs `cmd.exe` with `args` as a `BranchPush` pre entry with the further
/// fields `extra`. Each item of `args` is one argument; `cmd /c` runs the
/// items after it as one command line.
async fn run_cmd(args: &[&str], extra: &str) -> Result<(), HookError> {
    let hook = create(&settings(&cmd(), args, extra)).expect("the settings are valid");
    hook.pre_handler(&push_context()).await
}

#[tokio::test]
async fn exit_status_zero_allows() {
    let result = run_cmd(&["/d", "/c", "exit", "0"], "").await;
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn nonzero_exit_refuses_with_the_output_and_configured_status() {
    let result = run_cmd(
        &["/d", "/c", "echo", "no", "&", "exit", "/b", "3"],
        "refuse_status = \"FAILED_PRECONDITION\"",
    )
    .await;
    match result {
        Err(HookError::Rejected {
            message, status, ..
        }) => {
            assert_eq!(message, "no");
            assert_eq!(status, StatusCode::FailedPrecondition);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn program_running_past_its_timeout_times_out() {
    let started = Instant::now();
    let result = run_cmd(
        &["/d", "/c", "ping", "-n", "5", "127.0.0.1", ">nul"],
        "timeout_ms = 300",
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(HookError::Timeout { .. })),
        "{result:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(3),
        "the run ended after {elapsed:?}"
    );
}
