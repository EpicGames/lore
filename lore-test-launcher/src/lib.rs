// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Runs the test binaries of `cargo test` in parallel, within one budget of test threads.
//!
//! `cargo unit [cargo test options] [TESTNAME] [-- libtest options]`, an alias in
//! `.cargo/config.toml`, runs the launcher with those arguments, and the launcher passes them all
//! to `cargo test` unchanged, so the tests build on the `dev` profile unless they name another,
//! such as `cargo unit --release`. It reads only `--target`, `--no-fail-fast`, `--release`,
//! `--profile`, the options that decide which workspace and target directory cargo uses, the
//! `--test-threads` of libtest's options, the options that select which tests run, those that show
//! the tests' output (`--nocapture`, `--no-capture` and `--show-output`, and the test binaries'
//! `RUST_TEST_NOCAPTURE`), and the options it leaves to plain `cargo test`.
//!
//! Cargo's `--locked`, `--frozen` and `--offline` after `unit` reach the `cargo test` the launcher
//! runs, but not the `cargo run` with which `cargo unit` first builds the launcher, and that build
//! may update `Cargo.lock` or use the network. Given before `unit` as well, as in
//! `cargo --locked unit --locked`, they hold for both.
//!
//! # A run
//!
//! 1. The launcher runs `cargo test --no-fail-fast --message-format=json-render-diagnostics` with
//!    itself as the runner of the target's test binaries (`--config target.<triple>.runner`, which
//!    takes precedence over a runner in any configuration file). It is given after `test`, as the
//!    options the launcher passes on are, so that cargo keeps both. The test binaries are the
//!    executables of the `compiler-artifact` messages of a test's profile that cargo prints while
//!    it builds, wherever cargo puts them, and the runner waits for their list until cargo's
//!    `build-finished` message, after which cargo runs them. As the runner it writes a record of
//!    each test binary cargo runs, with its arguments, working directory and environment, and
//!    exits at once. Cargo then runs the doc tests as it always does, through the runner, which
//!    runs each doc test binary as rustdoc runs one without a runner, so each doc test runs in a
//!    process of its own as under `cargo test` ([`target::doc_test_command`]). Cargo's standard
//!    error shows as it comes; the rest of its standard output, the doc tests' output, is printed
//!    once cargo exits. When the build fails, the launcher exits with cargo's exit code.
//! 2. Each recorded binary lists its tests with its recorded arguments, so filters apply. One
//!    that lists no test or benchmark doesn't run. The launcher reads a binary's output, its list
//!    included, a line at a time as it comes, and keeps of it only the counts and the names of the
//!    failed tests it reports ([`libtest::OutputReader`]), and the times of at most its last
//!    `threads + 1` result lines ([`libtest::TimedOutput`]).
//! 3. The binaries run in parallel: those without a time in the previous run first, most tests
//!    first, then the rest, most work first, with the wall time as the work of one that has no run
//!    profile, and of each where the run selects tests ([`schedule::Priority`]). Each gets a share
//!    of the thread budget in proportion to its share of the work left, rounded up, as
//!    `--test-threads`, and, where `LORE_MAX_THREADS` is above zero, a matching share of it of at
//!    least 16. The shares are smaller where the run is predicted to end sooner with them, as where
//!    more binaries then start at once ([`schedule::soonest_work_per_thread`]). Where no waiting
//!    binary's share fits the free threads, the first whose share they are at least half of starts
//!    with them ([`schedule::next_start`]). A binary's work is the thread-seconds its tests ran in
//!    its run profile, the record of its last run of every test, from the times of its result lines
//!    ([`libtest::RunTimes`]), in proportion to its listed tests where their number changed;
//!    without one, or where the run selects tests, its listed tests. Its share is at most its
//!    listed tests, and, while their number is the run profile's, at most the threads of its long
//!    tests and those that run the rest of its work within a tenth of its tail, the time from the
//!    start of the last test to start to the end of the last to end, which its longest test took at
//!    least: more threads would leave its wall to its long tests
//!    ([`schedule::RunProfile::useful_threads`]). Where it ran with more threads than the run
//!    before and took as long or longer, its share is at most the run before's threads for the next
//!    five runs, while it runs within them and its tests stay the same; a run of every test that
//!    measures no times counts as one of them. The threads these limits hold back go to the other
//!    binaries ([`schedule::work_per_thread`]). The launcher reads the result lines from a binary's
//!    output file while it runs, each time it wakes, every 50 ms or sooner unless printing a
//!    binary's output holds it up, and times them from the binary's start. The environment
//!    otherwise stays as cargo set it, so a test that starts its binary again gives the copy what
//!    it would get under `cargo test`. While cargo runs, the doc tests get, and the launcher holds
//!    back from the budget, the threads `--test-threads` gives every test, else a quarter of the
//!    budget, one to eight ([`schedule::doc_test_threads`]). A binary's standard output and
//!    standard error go to one file, which is printed when it ends; when only one binary waits to
//!    run as the runs begin, it prints to the launcher's own output as it comes. Every binary runs,
//!    whether or not another failed, as under `cargo test --no-fail-fast`.
//! 4. The launcher prints a summary with each failed test, up to 1,000 of a binary, and the
//!    command that runs it again, with the run's options but for its test name filter and its
//!    selection of packages and targets, and exits with 0 when every test passed, doc tests
//!    included, else with 101. A binary that printed to the launcher's own output is named in the
//!    summary without its failed tests, which its output lists. A test binary cargo built and the
//!    launcher did not record fails the run, as when a runner given on the command line as an
//!    array takes the place of the launcher's and cargo runs the binaries through it. Given as a
//!    string, such a runner fails the run before the build: cargo refuses to merge it with the
//!    launcher's array.
//!
//! `--no-run`, `--doc` and `--help` among cargo's options, and `--list` and `--help` among
//! libtest's, leave nothing to run in parallel, cargo's `--message-format` and libtest's
//! `--format` an output the launcher doesn't read, and libtest's `--logfile` one file that
//! binaries running at once would write over: the launcher runs plain `cargo test` with them.
//! So does a build for another target than the host's, with `--target` or `CARGO_BUILD_TARGET`,
//! whose test binaries may need the runner configured for that target. `CARGO_BUILD_TARGET` also
//! applies to the `cargo run` with which `cargo unit` starts the launcher, which then cannot run on
//! the host where it names another target: run `cargo test` for such a build. So does
//! `build.target` in a configuration file, which the launcher doesn't read: where the launcher runs
//! for such a target, cargo runs the test binaries without it, and the run fails as one whose test
//! binaries the launcher did not record. A runner configured for the host's target is not used.
//!
//! The launcher takes every test binary for one of libtest's, which lists its tests with `--list`:
//! a test target with `harness = false` would run its tests to be listed, list none, and not run
//! again. The workspace has none.
//!
//! # Environment
//!
//! - `LORE_TEST_LAUNCHER_THREADS`: the thread budget; else `RUST_TEST_THREADS`; else the
//!   available parallelism.
//! - `LORE_MAX_THREADS`: the Lore thread limit of the run, shared out as the budget is, but never
//!   below 16 per binary (or the limit itself, where lower), so the binaries running at once can
//!   together pass it; unset, empty or zero, which Lore reads as no limit, the binaries get none,
//!   as under `cargo test`.
//! - `LORE_TEST_LAUNCHER_TIMES_DIR`: the directory of the times the target directories share, and
//!   `CI`: set, they share none, unless `LORE_TEST_LAUNCHER_TIMES_DIR` names one
//!   ([`files::shared_times_root`]).
//! - `LORE_CRATE_FLAGS_ROOT`: set, as `scripts/lore-crate-flags/cargo.py` sets it, the summary's
//!   commands that run a failed test again run it through that script
//!   ([`target::unit_command`]).
//!
//! # Files
//!
//! In `<target dir>/<profile>/test-launcher/`, with the target directory `cargo metadata` reports,
//! `<triple>/` before the profile where `--target` or `CARGO_BUILD_TARGET` names one, and the
//! profile's directory, such as `debug` for `dev` and `release` for `--release`: `out/`, the output
//! the launcher captured of each binary of the last run as `<package>__<target>.out`;
//! `durations.tsv`, the wall time of each binary, which orders those without a run profile in the
//! next run, and all of them where it selects tests; `profile.tsv`, its run profile: its threads,
//! wall time, the times of its result lines, listed tests and cap, which order the next run and
//! share out its budget ([`schedule::RunProfile`]); `report.tsv`, each binary's threads, wall time,
//! exit status and counts; `lock`, which a run holds from its first record until it has written
//! these files, so a second run in the same target directory waits for it. A binary run with a name
//! filter, `--skip`, `--exact`, `--ignored`, `--include-ignored`, `--exclude-should-panic`,
//! `--bench`, which runs the benchmarks in place of the tests, or `--fail-fast`, which stops at the
//! first failure, keeps the times of its last run without them in `durations.tsv` and
//! `profile.tsv`. One whose output the launcher did not read, as when it printed to the launcher's
//! own output or a read of its output failed, that printed no test's result line, as with
//! `--quiet`, or no final summary line, as when it crashed, whose summary line counts a different
//! number of tests that passed or failed from the number of tests' result lines the launcher read,
//! as where one was longer than 4,096 bytes or output that did not go through libtest's capture
//! split one, or that ran with `--nocapture`, `--no-capture`, `--show-output` or
//! `RUST_TEST_NOCAPTURE` other than `0`, whose tests' own lines may read as result lines, keeps its
//! last run profile, its cap aged by the run where it listed the profile's number of tests.
//!
//! The target directories share a copy of the times, so that the first run in a new one is
//! scheduled as a later run is: `durations.tsv` and `profile.tsv` in `<root>/<triple>/<profile>/`,
//! with the target the run builds for, the host's where none is named, and the profile's directory.
//! The root is `lore-test-launcher` in the user's cache directory, unless
//! `LORE_TEST_LAUNCHER_TIMES_DIR` names another ([`files::shared_times_root`]). A run takes a
//! binary's wall time and its run profile each from its target directory's files, else from the
//! copy, and writes to the copy what it measured of the binaries it ran, so the copy holds each
//! binary's last measurement in any target directory of any working tree. The wall time of a binary
//! that ended before its final summary line isn't one. A copy that is missing or can't be read gives
//! no times, one that can't be written is reported, and neither fails the run. A run in CI, where
//! `CI` is set, has no copy unless `LORE_TEST_LAUNCHER_TIMES_DIR` names its root: the job restores
//! the times into the target directory.
//!
//! The records of a run, the list of the test binaries cargo built and the standard error of each
//! binary's listing go to a directory of its own in the system's temporary directory, which the
//! launcher removes at the end.
//!
//! # Platforms
//!
//! The launcher uses the standard library alone. It starts every process with
//! `std::process::Command`, never through a shell, so no argument is quoted or split on the way.
//! It takes the test binary's path from cargo as it is, with `.exe` on Windows, and handles
//! paths as `PathBuf`. On Unix, records hold arguments, paths and environment variables as raw
//! bytes; on Windows and other platforms they must be valid Unicode, and a run that meets one
//! that isn't stops with an error naming it. The runner setting gives the launcher's path as a
//! TOML basic string, which holds any path. On Unix, a binary killed by a signal is reported with
//! the signal's number; elsewhere by its exit code.

// The modules are public for the crate's tests, not behind a `test-util` feature: `cargo test`
// would build the library with the feature, and so build again the executable that `cargo unit`
// runs while it runs, which Windows refuses.
pub mod args;
pub mod cargo;
pub mod files;
pub mod json;
pub mod libtest;
pub mod record;
mod run;
pub mod schedule;
pub mod target;

pub use run::RECORD_COMMAND;
pub use run::main;
