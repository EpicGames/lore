// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Runs a test in a process of its own, inside a test binary that holds many such tests.
//!
//! A test that changes process-wide state other tests would observe, or exercises process-level
//! behaviour such as shutdown, needs a process of its own. A crate keeps its tests of that kind
//! in one `tests/standalone/` binary (`lore-integration-tests` in its one test target), each in a
//! module named for what it tests, and each such test starts with
//! [`own_process!`](crate::own_process). Run by the harness, the test starts this binary again as a
//! child that runs that one test, with [`OWN_PROCESS_VAR`] naming it, and passes or fails as the
//! child does. The child's output reaches the harness as the child writes it. The harness is the
//! standard one, so `--list`, name filters, `--exact`, `--ignored` and the output formats behave as
//! in any test binary, and tests run side by side, each in its own child.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

/// The environment variable that marks a process as the child running one test, set to the
/// test's name. A test that starts this binary again for a test of its own passes it on, so that
/// test runs in place too.
pub const OWN_PROCESS_VAR: &str = "LORE_TEST_OWN_PROCESS";

/// Runs the calling test in a child process of its own, and returns from the test with the
/// child's outcome. In the child, does nothing, and the test runs on.
///
/// The test's first statement, or the first after a check that skips the test. A test that returns
/// a value names the value it returns once the child has passed: `own_process!(Ok(()))`.
///
/// Not for a `#[should_panic]` test: the harness then judges what the macro did, not the test's
/// body. Where the child passes, the test returns and fails. Where the child fails, the macro
/// panics and the test passes.
#[macro_export]
macro_rules! own_process {
    () => {
        $crate::own_process!(())
    };
    ($passed:expr) => {
        if $crate::test_util::own_process::ran_in_child() {
            return $passed;
        }
    };
}

/// Whether the test running on the calling thread ran in a child process and passed there. Panics
/// where it failed there. False in the child.
///
/// libtest runs each test on a thread it names after the test's path in the binary, which is the
/// name the child is given.
#[doc(hidden)]
pub fn ran_in_child() -> bool {
    if std::env::var_os(OWN_PROCESS_VAR).is_some() {
        return false;
    }
    let thread = std::thread::current();
    let name = thread
        .name()
        .filter(|name| *name != "main")
        .expect("own_process! runs on the thread the harness runs the test on");
    match run_in_child(name) {
        ChildOutcome::Passed => true,
        ChildOutcome::Failed(status) => panic!("{name} failed in its own process: {status}"),
        ChildOutcome::RanNoTest => panic!("the child for {name} ran no test of that name"),
    }
}

/// How the child process that was to run one test ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildOutcome {
    /// The child ran the test, which passed.
    Passed,
    /// The child exited with this status: the test failed, or the child did.
    Failed(ExitStatus),
    /// The child matched no test of the name. Such a child exits successfully, and must not pass
    /// for the test.
    RanNoTest,
}

/// How long a test waits for the rest of its child's output once the child has exited.
const DRAIN: Duration = Duration::from_secs(2);

/// Runs the test `name` in a child process of this binary, forwarding its output as it arrives,
/// and returns how the child ended.
///
/// The outcome is the child's own. A process the child started and left running holds the
/// child's output open for as long as it lives, so the test waits a bounded time after the
/// child's exit for the rest of its output and then ends: such a process never holds the test,
/// and what arrives after that is not shown with the test.
///
/// The output is printed from threads the test starts, which go through the test's output
/// capture, so the harness shows it where the test fails.
pub fn run_in_child(name: &str) -> ChildOutcome {
    run_in_child_forwarding(name, |line| print!("{line}"), |line| eprint!("{line}"))
}

/// As [`run_in_child`], passing each line of the child's standard output to `out` and each line
/// of its standard error to `err`.
#[doc(hidden)]
pub fn run_in_child_forwarding(
    name: &str,
    mut out: impl FnMut(&str) + Send + 'static,
    err: impl FnMut(&str) + Send + 'static,
) -> ChildOutcome {
    let mut child = Command::new(std::env::current_exe().expect("locate this test binary"))
        .args([
            name,
            "--exact",
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(OWN_PROCESS_VAR, name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("starting the child for {name}: {error}"));
    let stdout = child.stdout.take().expect("the child's standard output");
    let stderr = child.stderr.take().expect("the child's standard error");
    let ran_one_test = Arc::new(AtomicBool::new(false));
    let (ended, forwarders_ended) = mpsc::channel();
    let stdout_ended = ended.clone();
    let saw_one_test = Arc::clone(&ran_one_test);
    std::thread::spawn(move || {
        forward(stdout, |line| {
            if line.trim_end() == "running 1 test" {
                saw_one_test.store(true, Ordering::Relaxed);
            }
            out(line);
        });
        let _ = stdout_ended.send(());
    });
    std::thread::spawn(move || {
        forward(stderr, err);
        let _ = ended.send(());
    });
    let status = child
        .wait()
        .unwrap_or_else(|error| panic!("waiting for the child for {name}: {error}"));
    let drained_by = Instant::now() + DRAIN;
    for _forwarder in 0..2 {
        let left = drained_by.saturating_duration_since(Instant::now());
        if forwarders_ended.recv_timeout(left).is_err() {
            break;
        }
    }
    if !status.success() {
        ChildOutcome::Failed(status)
    } else if ran_one_test.load(Ordering::Relaxed) {
        ChildOutcome::Passed
    } else {
        ChildOutcome::RanNoTest
    }
}

/// Passes each line read from `from` to `print` as it arrives.
fn forward(from: impl Read, mut print: impl FnMut(&str)) {
    let mut reader = BufReader::new(from);
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .is_ok_and(|read| read > 0)
    {
        print(&String::from_utf8_lossy(&line));
        line.clear();
    }
}

/// The harness's name for the test `test` in the module `module` (its `module_path!()`), for a
/// test that starts this binary again to run that test itself.
pub fn test_in(module: &str, test: &str) -> String {
    match module.split_once("::") {
        Some((_crate_name, path)) => format!("{path}::{test}"),
        None => test.to_owned(),
    }
}

/// Whether this process is the child running a test of the module `module` (its
/// `module_path!()`) or of a module below it, for a constructor that sets process-wide state up
/// for that module's tests alone.
///
/// A process that the test starts inherits the variable, so this answers for the starting test's
/// module there too.
pub fn runs_test_of(module: &str) -> bool {
    std::env::var(OWN_PROCESS_VAR).is_ok_and(|test| test.starts_with(&test_in(module, "")))
}
