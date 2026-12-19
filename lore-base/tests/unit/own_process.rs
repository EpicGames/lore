// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::test_util::own_process::ChildOutcome;
use lore_base::test_util::own_process::OWN_PROCESS_VAR;
use lore_base::test_util::own_process::ran_in_child;
use lore_base::test_util::own_process::run_in_child;
use lore_base::test_util::own_process::run_in_child_forwarding;
use lore_base::test_util::own_process::runs_test_of;
use lore_base::test_util::own_process::test_in;

/// The test runs in a child process, which the variable names it in: a child that matched no test
/// would fail the test in the harness's process.
#[test]
fn a_test_runs_in_a_child_named_for_it() {
    lore_base::own_process!();
    assert_eq!(
        std::env::var(OWN_PROCESS_VAR).as_deref(),
        Ok("own_process::a_test_runs_in_a_child_named_for_it")
    );
}

/// An async test's body, an async block, runs in the child as well.
#[tokio::test]
async fn an_async_test_runs_in_a_child_named_for_it() {
    lore_base::own_process!();
    assert_eq!(
        std::env::var(OWN_PROCESS_VAR).as_deref(),
        Ok("own_process::an_async_test_runs_in_a_child_named_for_it")
    );
}

/// A test that returns a value returns the one it names once its child has passed.
#[test]
fn a_test_returning_a_result_returns_the_value_it_names() -> Result<(), String> {
    lore_base::own_process!(Ok(()));
    std::env::var(OWN_PROCESS_VAR)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// A test that fails in its child is reported as failed to the harness's process.
#[test]
fn a_test_that_fails_in_its_child_is_reported_as_failed() {
    if std::env::var_os(OWN_PROCESS_VAR).is_some() {
        panic!("the test fails in its child");
    }
    let outcome = run_in_child("own_process::a_test_that_fails_in_its_child_is_reported_as_failed");
    assert!(matches!(outcome, ChildOutcome::Failed(_)), "{outcome:?}");
}

/// The macro fails a test whose child failed: run on a thread named as the harness names a
/// test's, it panics for `a_test_that_fails_in_its_child_is_reported_as_failed`, which fails in its
/// child.
#[test]
fn the_macro_fails_a_test_that_failed_in_its_child() {
    let test = std::thread::Builder::new()
        .name("own_process::a_test_that_fails_in_its_child_is_reported_as_failed".to_owned())
        .spawn(ran_in_child)
        .expect("start a thread");
    assert!(test.join().is_err());
}

/// The macro fails a test whose child ran no test of its name.
#[test]
fn the_macro_fails_a_test_whose_child_ran_none() {
    let test = std::thread::Builder::new()
        .name("own_process::no_such_test".to_owned())
        .spawn(ran_in_child)
        .expect("start a thread");
    assert!(test.join().is_err());
}

/// Skipped by the harness. It fails in a child, which tells a child that ran it from one that
/// skipped it.
#[test]
#[ignore = "run in a child by an_ignored_test_runs_in_its_child"]
fn a_test_the_harness_skips() {
    assert!(std::env::var_os(OWN_PROCESS_VAR).is_none());
}

/// The child runs the test it is named for even when the test is marked ignored.
#[test]
fn an_ignored_test_runs_in_its_child() {
    let outcome = run_in_child("own_process::a_test_the_harness_skips");
    assert!(matches!(outcome, ChildOutcome::Failed(_)), "{outcome:?}");
}

/// Each line the child writes to its standard output and its standard error reaches the
/// harness's process. The child's harness writes the test's name at the start of the test's first
/// line of standard output.
#[test]
fn the_childs_output_reaches_the_harness_process() {
    if std::env::var_os(OWN_PROCESS_VAR).is_some() {
        println!("a line on standard output");
        eprintln!("a line on standard error");
        return;
    }
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let err = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (to_out, to_err) = (std::sync::Arc::clone(&out), std::sync::Arc::clone(&err));
    let outcome = run_in_child_forwarding(
        "own_process::the_childs_output_reaches_the_harness_process",
        move |line| {
            to_out
                .lock()
                .expect("lock")
                .push(line.trim_end().to_owned());
        },
        move |line| {
            to_err
                .lock()
                .expect("lock")
                .push(line.trim_end().to_owned());
        },
    );
    assert_eq!(outcome, ChildOutcome::Passed);
    let out = out.lock().expect("lock");
    let err = err.lock().expect("lock");
    assert!(
        out.iter()
            .any(|line| line.ends_with("a line on standard output")),
        "{out:?}"
    );
    assert!(
        err.iter().any(|line| line == "a line on standard error"),
        "{err:?}"
    );
}

#[test]
fn a_test_is_named_from_its_module_without_the_crate() {
    assert_eq!(test_in("unit::own_process", "test"), "own_process::test");
    assert_eq!(test_in("unit", "test"), "test");
}

/// `#[serial]` over an async test moves the test's body into a function inside it, and the child
/// is named for the test all the same.
#[serial_test::serial]
#[tokio::test]
async fn a_serial_async_test_runs_in_a_child_named_for_it() {
    lore_base::own_process!();
    assert_eq!(
        std::env::var(OWN_PROCESS_VAR).as_deref(),
        Ok("own_process::a_serial_async_test_runs_in_a_child_named_for_it")
    );
}

/// A child that runs no test of the name is reported as such rather than as passed.
#[test]
fn a_child_that_runs_no_test_is_reported_as_running_none() {
    assert_eq!(
        run_in_child("own_process::no_such_test"),
        ChildOutcome::RanNoTest
    );
}

/// A process the child starts and leaves running holds the child's output open, and the test
/// ends with its child all the same.
#[cfg(unix)]
#[test]
#[allow(
    clippy::zombie_processes,
    reason = "the test is that a process left running holds nothing"
)]
fn a_process_the_child_leaves_running_does_not_hold_the_test() {
    if std::env::var_os(OWN_PROCESS_VAR).is_some() {
        std::process::Command::new("sleep")
            .arg("20")
            .spawn()
            .expect("start sleep");
        return;
    }
    let started = std::time::Instant::now();
    let outcome =
        run_in_child("own_process::a_process_the_child_leaves_running_does_not_hold_the_test");
    assert_eq!(outcome, ChildOutcome::Passed);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

/// The child running a test runs a test of the test's module and of the modules above it, and of
/// no module whose path only starts with the same characters or lies below it.
#[test]
fn a_child_runs_a_test_of_its_own_module_alone() {
    lore_base::own_process!();
    assert!(runs_test_of(module_path!()));
    assert!(runs_test_of("unit"));
    assert!(!runs_test_of("unit::own"));
    assert!(!runs_test_of("unit::own_process::nested"));
}
