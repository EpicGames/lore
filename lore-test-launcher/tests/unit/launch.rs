// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of whole runs of the launcher, over a package of its own in a scratch directory: a
//! library with doc tests and the test binaries each test gives it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use lore_base::test_util::TempDir;
use lore_test_launcher::files::TIMES_DIR_VAR;
use lore_test_launcher::files::Times;
use lore_test_launcher::files::format_profiles;

const MANIFEST: &str = r#"[package]
name = "launched"
version = "0.1.0"
edition = "2024"
publish = false

[workspace]

[profile.custom]
inherits = "dev"
"#;

const LIBRARY: &str = r#"//! A library whose doc tests record the process each runs in.

/// ```
/// launched::record_process();
/// ```
pub fn record_process() {
    if let Some(dir) = std::env::var_os("LAUNCHED_PROCESSES") {
        std::fs::write(std::path::Path::new(&dir).join(std::process::id().to_string()), b"")
            .unwrap();
    }
}

/// ```
/// launched::record_process();
/// ```
pub fn two() -> u32 {
    2
}
"#;

const PASSING: &str = r#"
#[test]
fn passes() {
    assert_eq!(launched::two(), 2);
}
"#;

const FAILING: &str = r#"
#[test]
fn fails() {
    assert_eq!(launched::two(), 3);
}

#[test]
fn passes_too() {}
"#;

/// A test binary whose first test takes 300 ms where `LAUNCHED_SLOW` is set, and whose second
/// ends the binary after 200 ms where `LAUNCHED_CRASH` is set, after the first test's result line
/// and before the final one.
const CRASHING: &str = r#"
#[test]
fn a_passes() {
    if std::env::var_os("LAUNCHED_SLOW").is_some() {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

#[test]
fn b_crashes_where_asked() {
    if std::env::var_os("LAUNCHED_CRASH").is_some() {
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::process::exit(3);
    }
}
"#;

/// A library whose doc test takes a second, so that cargo runs past the launcher's quiet period.
const LIBRARY_SLOW_DOC_TEST: &str = r#"//! A library with a slow doc test.

/// ```
/// std::thread::sleep(std::time::Duration::from_secs(1));
/// ```
pub fn two() -> u32 {
    2
}
"#;

/// A library whose doc test fails.
const LIBRARY_FAILING_DOC_TEST: &str = r#"//! A library with a failing doc test.

/// ```
/// assert_eq!(launched::two(), 3);
/// ```
pub fn two() -> u32 {
    2
}
"#;

const NOT_COMPILING: &str = r#"
#[test]
fn does_not_compile() {
    let _: u32 = "text";
}
"#;

/// A test that records the process it runs in, as the doc tests do.
const RECORDING: &str = r#"
#[test]
fn records_its_process() {
    launched::record_process();
}
"#;

/// A test that ends once the file `LAUNCHED_GATE` names exists.
const GATED: &str = r#"
#[test]
fn waits_for_the_gate() {
    let gate = std::path::PathBuf::from(std::env::var_os("LAUNCHED_GATE").unwrap());
    let started = std::time::Instant::now();
    while !gate.exists() {
        assert!(started.elapsed() < std::time::Duration::from_secs(120), "the gate stayed shut");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
"#;

/// The scratch package with the library and the test binaries `tests` (path and source), and its
/// target directory. It is in the test's target directory rather than the system's temporary
/// directory, which may not let the package's test binaries run.
fn package_of(library: &str, tests: &[(&str, &str)]) -> (TempDir, PathBuf) {
    let root = TempDir::new_in(
        Path::new(env!("CARGO_TARGET_TMPDIR")),
        "lore-test-launcher-launch-",
    );
    let write = |path: &str, text: &str| {
        let path = root.child(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("Cargo.toml", MANIFEST);
    write("src/lib.rs", library);
    for (path, source) in tests {
        write(path, source);
    }
    let target = root.child("target");
    (root, target)
}

/// The scratch package with the library with two doc tests, a passing and a failing test binary.
fn package() -> (TempDir, PathBuf) {
    package_of(
        LIBRARY,
        &[("tests/passing.rs", PASSING), ("tests/failing.rs", FAILING)],
    )
}

/// The command that runs `program` with `args` in the scratch package, building into `target`
/// alone, build directory included, sharing its times in the package's [`shared_times_root`], and
/// without the build settings of the environment the tests run in, such as a target, a rustc
/// wrapper or flags.
fn command(program: &OsStr, args: &[&str], package: &TempDir, target: &Path) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        if name_text.starts_with("CARGO_BUILD_")
            || name_text.starts_with("CARGO_TARGET_")
            || matches!(
                &*name_text,
                "RUSTC_WRAPPER"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "RUSTFLAGS"
                    | "CARGO_ENCODED_RUSTFLAGS"
            )
        {
            command.env_remove(name);
        }
    }
    command
        .env_remove("RUST_TEST_NOCAPTURE")
        .args(args)
        .current_dir(package.path())
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target)
        .env(TIMES_DIR_VAR, shared_times_root(package));
    command
}

/// The directory of the times the runs in the scratch package share between target directories.
fn shared_times_root(package: &TempDir) -> PathBuf {
    package.child("shared-times")
}

/// The directory of the shared times of runs for the host with the default profile, `dev`.
fn shared_times_dir(package: &TempDir) -> PathBuf {
    shared_times_root(package).join(host_triple()).join("debug")
}

/// How a run in the scratch package ended: its exit code, the number of processes the doc tests
/// ran in, its standard output, and its whole output, for the message of a failed assertion.
struct Ran {
    code: Option<i32>,
    processes: usize,
    stdout: String,
    output: String,
}

/// How long a run in the scratch package may take before the test fails: a launcher that misses
/// the event that would start a waiting binary waits forever.
const RUN_DEADLINE: Duration = Duration::from_secs(300);

/// Runs `program` with `args` in the scratch package, building into `target`, with the variables
/// `env` and with its doc tests recording their processes in a new directory `processes` of the
/// package, and kills it and fails after [`RUN_DEADLINE`]. Its output goes to files beside that
/// directory, so that a full pipe doesn't hold it up while the test waits for it.
fn run_with(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &str)],
    package: &TempDir,
    target: &Path,
    processes: &str,
) -> Ran {
    let stdout_path = package.child(&format!("{processes}.stdout"));
    let stderr_path = package.child(&format!("{processes}.stderr"));
    let processes = package.child(processes);
    std::fs::create_dir_all(&processes).unwrap();
    let mut child = command(program, args, package, target)
        .envs(env.iter().copied())
        .env("LAUNCHED_PROCESSES", &processes)
        .stdout(std::fs::File::create(&stdout_path).unwrap())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > RUN_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{} {args:?} ran past {RUN_DEADLINE:?}; its standard output:\n{}",
                program.to_string_lossy(),
                std::fs::read_to_string(&stdout_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = String::from_utf8_lossy(&std::fs::read(&stdout_path).unwrap()).into_owned();
    let stderr = String::from_utf8_lossy(&std::fs::read(&stderr_path).unwrap()).into_owned();
    Ran {
        code: status.code(),
        processes: std::fs::read_dir(&processes).unwrap().count(),
        output: format!(
            "{} {args:?} ended with {status}; its standard output:\n{stdout}\nits standard error:\n{stderr}",
            program.to_string_lossy(),
        ),
        stdout,
    }
}

/// Runs `program` as [`run_with`] does, with no variables of its own.
fn run(program: &OsStr, args: &[&str], package: &TempDir, target: &Path, processes: &str) -> Ran {
    run_with(program, args, &[], package, target, processes)
}

/// Runs the launcher, as `cargo unit` does with `args`, in the scratch package.
fn launch(args: &[&str], package: &TempDir, target: &Path, processes: &str) -> Ran {
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    run(launcher, args, package, target, processes)
}

fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

/// The launcher's directory of files in the target directory `target`, for a run with the default
/// profile, `dev`, and no target triple.
fn files_dir(target: &Path) -> PathBuf {
    target.join("debug").join("test-launcher")
}

/// The launcher's directory of files in `target`, once a run has made it.
fn find_files_dir(target: &Path) -> Option<PathBuf> {
    Some(files_dir(target)).filter(|dir| dir.is_dir())
}

fn host_triple() -> String {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let version = Command::new(rustc).arg("-vV").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    lore_test_launcher::args::parse_host_triple(&version)
        .unwrap()
        .to_owned()
}

/// The column `column` of the report of the last run, by binary key.
fn report_column(target: &Path, column: usize) -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(files_dir(target).join("report.tsv")).unwrap();
    text.lines()
        .skip(1)
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            (fields[0].to_owned(), fields[column].to_owned())
        })
        .collect()
}

/// The status column of the report of the last run, by binary key.
fn report(target: &Path) -> BTreeMap<String, String> {
    report_column(target, 4)
}

/// The durations and the profiles the next run reads.
fn times(target: &Path) -> (String, String) {
    let dir = files_dir(target);
    (
        std::fs::read_to_string(dir.join("durations.tsv")).unwrap(),
        std::fs::read_to_string(dir.join("profile.tsv")).unwrap(),
    )
}

/// The line of the binary `key` in the profiles the next run reads.
fn profile_line(target: &Path, key: &str) -> String {
    times(target)
        .1
        .lines()
        .find(|line| line.split('\t').next() == Some(key))
        .unwrap_or_default()
        .to_owned()
}

/// Writes `profile` as the run profiles the next run in `target` reads.
fn write_profiles(target: &Path, profile: &str) {
    write_profiles_in(&files_dir(target), profile);
}

/// Writes `profile` as the run profiles in the directory `dir`.
fn write_profiles_in(dir: &Path, profile: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("profile.tsv"), profile).unwrap();
}

/// The run profile of `launched/crashing`'s two tests from a run with one thread, whose one long
/// test leaves it one useful thread, with a cap of one thread for `cap_runs` runs, none for 0.
fn crashing_profile(cap_runs: usize) -> String {
    let cap_threads = usize::from(cap_runs > 0);
    format!("launched/crashing\t1\t0.500\t0.300\t0.300\t1\t0.000\t2\t{cap_threads}\t{cap_runs}\n")
}

/// A run with `--include-ignored` lists as many tests as a run of every test but runs others, so
/// it shares by its listed tests, not by the run profile's one useful thread.
#[test]
fn a_run_that_selects_tests_shares_by_its_listed_tests() {
    let (package, target) = package_of(LIBRARY, &[("tests/crashing.rs", CRASHING)]);
    write_profiles(&target, &crashing_profile(0));
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let selected = run_with(
        launcher,
        &["--test", "crashing", "--", "--include-ignored"],
        &[("LORE_TEST_LAUNCHER_THREADS", "4")],
        &package,
        &target,
        "selected",
    );
    assert_eq!(selected.code, Some(0), "{}", selected.output);
    assert_eq!(report_column(&target, 2)["launched/crashing"], "2");
    assert_eq!(times(&target).1, crashing_profile(0));
}

/// A run in a target directory without times starts from those the target directories share for its
/// profile, here one useful thread; a run with another profile doesn't, nor does one whose target
/// directory has a run profile of its own, here two useful threads.
#[test]
fn a_run_without_times_starts_from_the_shared_ones_of_its_profile() {
    let (package, target) = package_of(LIBRARY, &[("tests/crashing.rs", CRASHING)]);
    write_profiles_in(&shared_times_dir(&package), &crashing_profile(0));
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let threads = |args: &[&str], processes: &str, profile_dir: &str| {
        let ran = run_with(
            launcher,
            args,
            &[("LORE_TEST_LAUNCHER_THREADS", "4")],
            &package,
            &target,
            processes,
        );
        assert_eq!(ran.code, Some(0), "{}", ran.output);
        let report = target.join(profile_dir).join("test-launcher/report.tsv");
        let report = std::fs::read_to_string(report).unwrap();
        let line = report
            .lines()
            .find(|line| line.starts_with("launched/crashing\t"))
            .unwrap();
        line.split('\t').nth(2).unwrap().to_owned()
    };
    let crashing = ["--test", "crashing"];
    assert_eq!(threads(&crashing, "shared", "debug"), "1");
    assert_eq!(times(&target).1, crashing_profile(0));

    let other_profile = ["--test", "crashing", "--profile", "custom"];
    assert_eq!(threads(&other_profile, "other-profile", "custom"), "2");

    let two_useful_threads = "launched/crashing\t1\t0.500\t0.300\t0.300\t2\t0.000\t2\t0\t0\n";
    write_profiles(&target, two_useful_threads);
    assert_eq!(threads(&crashing, "own", "debug"), "2");
}

/// A run adds what it measured to the shared times, where a binary it didn't run keeps its own,
/// and writes nothing else there. A run that selects tests measures nothing, and leaves them.
#[test]
fn a_run_adds_the_times_it_measured_to_the_shared_ones() {
    let (package, target) = package();
    let shared = shared_times_dir(&package);
    let filtered = launch(&["passes"], &package, &target, "filtered");
    assert_eq!(filtered.code, Some(0), "{}", filtered.output);
    assert!(!shared.exists(), "{}", filtered.output);

    write_profiles_in(&shared, &crashing_profile(0));
    let full = launch(&[], &package, &target, "full");
    assert_eq!(full.code, Some(101), "{}", full.output);
    let own = Times::read(&files_dir(&target));
    let written = Times::read(&shared);
    assert_eq!(written.durations, own.durations);
    let keys: Vec<&str> = written.profiles.keys().map(String::as_str).collect();
    let expected = ["launched/crashing", "launched/failing", "launched/passing"];
    assert_eq!(keys, expected, "{}", full.output);
    assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 2);
    assert!(!own.profiles.contains_key("launched/crashing"));
}

/// A run adds no run profile that it only kept to the shared times, here one of a binary that
/// printed to the launcher's own output, and no wall time of a binary that crashed.
#[test]
fn a_run_shares_no_kept_profile_and_no_time_of_a_crash() {
    let (package, target) = package_of(
        LIBRARY,
        &[
            ("tests/crashing.rs", CRASHING),
            ("tests/passing.rs", PASSING),
        ],
    );
    let shared = shared_times_dir(&package);
    write_profiles(&target, &crashing_profile(2));
    write_profiles_in(&shared, &crashing_profile(0));
    let kept = launch(&["--test", "crashing"], &package, &target, "kept");
    assert_eq!(kept.code, Some(0), "{}", kept.output);
    assert_eq!(times(&target).1, crashing_profile(1));
    let kept = Times::read(&shared);
    assert_eq!(format_profiles(&kept.profiles), crashing_profile(0));
    assert!(kept.durations.contains_key("launched/crashing"));

    std::fs::write(
        shared.join("durations.tsv"),
        "launched/crashing\t1000.000\n",
    )
    .unwrap();
    let crashed = run_with(
        OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher")),
        &[],
        &[("LAUNCHED_CRASH", "1")],
        &package,
        &target,
        "crashed",
    );
    assert_eq!(crashed.code, Some(101), "{}", crashed.output);
    let shared = Times::read(&shared);
    assert_eq!(shared.durations["launched/crashing"], 1000.0);
    assert!(shared.durations.contains_key("launched/passing"));
}

/// A run in a target directory without times starts the binary the shared times give the longest
/// wall time first, here the one with fewer tests, which would start last without them.
#[test]
fn a_run_without_times_orders_its_binaries_by_the_shared_ones() {
    let (package, target) = package_of(
        LIBRARY,
        &[
            ("tests/crashing.rs", CRASHING),
            ("tests/passing.rs", PASSING),
        ],
    );
    let shared = shared_times_dir(&package);
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        shared.join("durations.tsv"),
        "launched/crashing\t1.000\nlaunched/passing\t2.000\n",
    )
    .unwrap();
    let ran = run_with(
        OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher")),
        &[],
        &[("LORE_TEST_LAUNCHER_THREADS", "1")],
        &package,
        &target,
        "ordered",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    let results: Vec<&str> = ran
        .stdout
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Running launched "))
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(results, ["passing", "crashing"], "{}", ran.output);
}

/// Shared times that can be neither read nor written don't fail a run, whether their files or
/// their directory are at fault.
#[test]
fn a_run_passes_without_usable_shared_times() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let shared = shared_times_dir(&package);
    std::fs::create_dir_all(shared.join("durations.tsv")).unwrap();
    std::fs::write(shared.join("profile.tsv"), b"launched/passing\t\xff\n").unwrap();
    let files = launch(&["--test", "passing"], &package, &target, "files");
    assert_eq!(files.code, Some(0), "{}", files.output);

    std::fs::remove_dir_all(shared_times_root(&package)).unwrap();
    std::fs::write(shared_times_root(&package), b"").unwrap();
    let directory = launch(&["--test", "passing"], &package, &target, "directory");
    assert_eq!(directory.code, Some(0), "{}", directory.output);
}

/// With a budget of one thread, which the doc tests' reserve holds while cargo runs its slow doc
/// test, the first binary starts only once cargo has ended, and the second only once the first has
/// exited.
#[test]
fn binaries_that_wait_for_threads_start_as_cargo_ends_and_binaries_exit() {
    let (package, target) = package_of(
        LIBRARY_SLOW_DOC_TEST,
        &[
            ("tests/crashing.rs", CRASHING),
            ("tests/passing.rs", PASSING),
        ],
    );
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let ran = run_with(
        launcher,
        &[],
        &[("LORE_TEST_LAUNCHER_THREADS", "1")],
        &package,
        &target,
        "one-thread",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    let statuses = report(&target);
    assert_eq!(statuses["launched/crashing"], "ok");
    assert_eq!(statuses["launched/passing"], "ok");
}

/// A run with `--fail-fast` lists every test but stops at its first failure, so it keeps the run
/// profile of the last run of every test. `RUSTC_BOOTSTRAP` lets a stable libtest take the
/// unstable option.
#[test]
fn a_run_that_stops_at_its_first_failure_keeps_the_profile() {
    let (package, target) = package();
    let profile = "launched/failing\t2\t0.500\t0.400\t0.300\t1\t0.100\t2\t0\t0\n";
    write_profiles(&target, profile);
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let stopped = run_with(
        launcher,
        &[
            "--",
            "-Z",
            "unstable-options",
            "--fail-fast",
            "--test-threads=1",
        ],
        &[("RUSTC_BOOTSTRAP", "1")],
        &package,
        &target,
        "stopped",
    );
    assert_eq!(stopped.code, Some(101), "{}", stopped.output);
    assert_eq!(report_column(&target, 5)["launched/failing"], "0");
    assert_eq!(report_column(&target, 6)["launched/failing"], "1");
    assert_eq!(times(&target).1, profile);
}

/// A run of every test that prints to the launcher's own output measures no times: it keeps the
/// run profile, its cap held for one run fewer, and the next such run drops the cap.
#[test]
fn a_run_that_measures_no_times_ages_the_cap() {
    let (package, target) = package_of(LIBRARY, &[("tests/crashing.rs", CRASHING)]);
    write_profiles(&target, &crashing_profile(2));
    let first = launch(&["--test", "crashing"], &package, &target, "first");
    assert_eq!(first.code, Some(0), "{}", first.output);
    assert_eq!(report_column(&target, 2)["launched/crashing"], "1");
    assert_eq!(times(&target).1, crashing_profile(1));

    let second = launch(&["--test", "crashing"], &package, &target, "second");
    assert_eq!(second.code, Some(0), "{}", second.output);
    assert_eq!(times(&target).1, crashing_profile(0));
}

/// A binary that ends before its final result line, and one run with `--nocapture`,
/// `--no-capture` or `RUST_TEST_NOCAPTURE`, whose tests' own lines may read as result lines, keep
/// their run profile, as does `rust_test_nocapture` on Windows, which libtest reads as
/// `RUST_TEST_NOCAPTURE` there; elsewhere `rust_test_nocapture` is another variable, and a run
/// with it measures a new profile, as does a run with `RUST_TEST_NOCAPTURE=0`.
#[test]
fn a_crashed_run_and_a_run_that_shows_test_output_keep_the_profile() {
    let (package, target) = package_of(
        LIBRARY,
        &[
            ("tests/crashing.rs", CRASHING),
            ("tests/passing.rs", PASSING),
        ],
    );
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let full = run_with(
        launcher,
        &["--", "--test-threads=2"],
        &[("LAUNCHED_SLOW", "1")],
        &package,
        &target,
        "full",
    );
    assert_eq!(full.code, Some(0), "{}", full.output);
    let profile = profile_line(&target, "launched/crashing");
    assert!(!profile.is_empty(), "{}", times(&target).1);

    let crashed = run_with(
        launcher,
        &["--", "--test-threads=2"],
        &[("LAUNCHED_CRASH", "1")],
        &package,
        &target,
        "crashed",
    );
    assert_eq!(crashed.code, Some(101), "{}", crashed.output);
    assert_eq!(profile_line(&target, "launched/crashing"), profile);

    let nocapture = launch(&["--", "--nocapture"], &package, &target, "nocapture");
    assert_eq!(nocapture.code, Some(0), "{}", nocapture.output);
    assert_eq!(profile_line(&target, "launched/crashing"), profile);

    let no_capture = launch(&["--", "--no-capture"], &package, &target, "no-capture");
    assert_eq!(no_capture.code, Some(0), "{}", no_capture.output);
    assert_eq!(profile_line(&target, "launched/crashing"), profile);

    let variable = run_with(
        launcher,
        &[],
        &[("RUST_TEST_NOCAPTURE", "1")],
        &package,
        &target,
        "variable",
    );
    assert_eq!(variable.code, Some(0), "{}", variable.output);
    assert_eq!(profile_line(&target, "launched/crashing"), profile);

    let lowercase = run_with(
        launcher,
        &[],
        &[("rust_test_nocapture", "1")],
        &package,
        &target,
        "lowercase",
    );
    assert_eq!(lowercase.code, Some(0), "{}", lowercase.output);
    if cfg!(windows) {
        assert_eq!(profile_line(&target, "launched/crashing"), profile);
    } else {
        assert_ne!(profile_line(&target, "launched/crashing"), profile);
    }

    let variable_off = run_with(
        launcher,
        &[],
        &[("RUST_TEST_NOCAPTURE", "0")],
        &package,
        &target,
        "variable-off",
    );
    assert_eq!(variable_off.code, Some(0), "{}", variable_off.output);
    assert_ne!(profile_line(&target, "launched/crashing"), profile);
}

/// A run with a failing test fails as `cargo test` does, runs every binary and the doc tests in as
/// many processes as `cargo test` runs them in, and keeps the times of a filtered run out of the
/// next run's ordering.
#[test]
fn a_run_fails_with_a_failing_test_and_a_filtered_run_keeps_the_times() {
    let (package, target) = package();
    let doc = run(&cargo(), &["test", "--doc"], &package, &target, "doc");
    assert_eq!(doc.code, Some(0), "{}", doc.output);

    let full = launch(&[], &package, &target, "full");
    assert_eq!(full.code, Some(101), "{}", full.output);
    assert_eq!(full.processes, doc.processes, "{}", full.output);
    assert!(find_files_dir(&target).is_some(), "{}", full.output);
    let statuses = report(&target);
    assert_eq!(statuses["launched/passing"], "ok");
    assert_ne!(statuses["launched/failing"], "ok");
    assert_eq!(statuses["launched/launched"], "skipped");
    let full_run = times(&target);
    assert_eq!(full_run.0.lines().count(), 2);
    assert_eq!(full_run.1.lines().count(), 2, "{}", full_run.1);

    let filtered = launch(&["passes"], &package, &target, "filtered");
    assert_eq!(filtered.code, Some(0), "{}", filtered.output);
    let statuses = report(&target);
    assert_eq!(statuses["launched/passing"], "ok");
    assert_eq!(statuses["launched/failing"], "ok");
    assert_eq!(times(&target), full_run);
}

/// A run of one test binary passes, and prints the binary's output as it comes rather than to a
/// file of the launcher's.
#[test]
fn a_run_of_one_binary_passes_and_prints_its_output_as_it_comes() {
    let (package, target) = package();
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let ran = run(
        launcher,
        &["--test", "passing"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    assert!(ran.output.contains("test passes ... ok"), "{}", ran.output);
    assert!(find_files_dir(&target).is_some(), "{}", ran.output);
    assert_eq!(report(&target)["launched/passing"], "ok");
    assert!(
        !files_dir(&target)
            .join("out")
            .join("launched__passing.out")
            .exists()
    );
}

/// A run whose test binaries pass fails when a doc test fails.
#[test]
fn a_failing_doc_test_fails_the_run() {
    let (package, target) = package_of(LIBRARY_FAILING_DOC_TEST, &[("tests/passing.rs", PASSING)]);
    let ran = launch(&[], &package, &target, "processes");
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    assert!(find_files_dir(&target).is_some(), "{}", ran.output);
    assert_eq!(report(&target)["launched/passing"], "ok");
}

/// A run fails when a test target does not compile.
#[test]
fn a_test_target_that_does_not_compile_fails_the_run() {
    let (package, target) = package_of(
        LIBRARY,
        &[
            ("tests/passing.rs", PASSING),
            ("tests/not_compiling.rs", NOT_COMPILING),
        ],
    );
    let ran = launch(&[], &package, &target, "processes");
    assert_eq!(ran.code, Some(101), "{}", ran.output);
}

/// A run holds the lock of the launcher's directory while its test binaries run, so a second run
/// in the same target directory waits for it rather than empty `out/` under it. The run's standard
/// error goes to a file: output that isn't captured splits this test's result line, and the
/// launcher that runs this binary then records no profile of it.
#[test]
fn a_run_holds_the_lock_of_its_files_while_its_binaries_run() {
    let (package, target) = package_of(LIBRARY, &[("tests/gated.rs", GATED)]);
    let gate = package.child("gate");
    let stderr_path = package.child("gated.stderr");
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let mut run = command(launcher, &["--test", "gated"], &package, &target)
        .env("LAUNCHED_GATE", &gate)
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let held = loop {
        if let Some(status) = run.try_wait().unwrap() {
            break Err(status);
        }
        let lock = find_files_dir(&target).and_then(|dir| {
            std::fs::File::options()
                .write(true)
                .open(dir.join("lock"))
                .ok()
        });
        if let Some(lock) = lock
            && let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock()
        {
            break Ok(());
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(300),
            "the run never held the lock"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    std::fs::write(&gate, b"").unwrap();
    let status = run.wait().unwrap();
    let stderr = String::from_utf8_lossy(&std::fs::read(&stderr_path).unwrap()).into_owned();
    assert_eq!(
        held,
        Ok(()),
        "the run ended with {status} without holding the lock; its standard error:\n{stderr}"
    );
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// A test name filter after libtest's own `--` selects the test the binary runs, once, and the
/// launcher's options go before that `--` rather than become filters.
#[test]
fn a_filter_after_libtests_delimiter_runs_its_test_once() {
    let (package, target) = package();
    let ran = launch(
        &["--test", "passing", "--", "--", "passes"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    assert!(find_files_dir(&target).is_some(), "{}", ran.output);
    assert_eq!(report(&target)["launched/passing"], "ok", "{}", ran.output);
    assert_eq!(
        ran.output.matches("test passes ... ok").count(),
        1,
        "{}",
        ran.output
    );
}

/// A run with libtest's `--format` runs as plain `cargo test` does, so an invalid format fails it
/// even where the filter selects no test.
#[test]
fn a_run_with_an_invalid_format_fails() {
    let (package, target) = package();
    let ran = launch(
        &[
            "--test",
            "passing",
            "no_such_test",
            "--",
            "--format=invalid",
        ],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(101), "{}", ran.output);
}

/// A run whose last libtest option lacks its value fails, as under `cargo test`, and runs no test:
/// the option takes none of the launcher's options as its value.
#[test]
fn a_libtest_option_without_its_value_fails_the_run_and_runs_no_test() {
    let (package, target) = package_of(LIBRARY, &[("tests/recording.rs", RECORDING)]);
    let ran = launch(
        &["--test", "recording", "--", "--skip"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    assert_eq!(ran.processes, 0, "{}", ran.output);
}

/// A run with `LORE_MAX_THREADS=0`, which Lore reads as no limit, runs as `cargo test` does.
#[test]
fn a_run_with_a_lore_thread_limit_of_zero_runs() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let ran = run_with(
        OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher")),
        &["--test", "passing"],
        &[("LORE_MAX_THREADS", "0")],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    assert_eq!(report(&target)["launched/passing"], "ok", "{}", ran.output);
}

/// A run takes its test binaries from cargo's messages, wherever cargo builds them: here in the
/// build directory's layout of cargo 1.100, `<profile>/build/<package>/<hash>/out/`, which
/// `-Zbuild-dir-new-layout` gives an older cargo.
#[test]
fn a_run_takes_the_test_binaries_cargo_reports_outside_a_deps_directory() {
    let (package, target) = package();
    // Lets a cargo older than 1.100 take the unstable flag, which cargo 1.100 takes as stable.
    let ran = run_with(
        OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher")),
        &["-Zbuild-dir-new-layout"],
        &[("RUSTC_BOOTSTRAP", "1")],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    assert!(find_files_dir(&target).is_some(), "{}", ran.output);
    let statuses = report(&target);
    assert_eq!(statuses["launched/passing"], "ok", "{}", ran.output);
    assert_ne!(statuses["launched/failing"], "ok", "{}", ran.output);
    for exe in report_column(&target, 1).values() {
        let dir = Path::new(exe).parent().and_then(Path::file_name);
        assert_ne!(dir, Some(OsStr::new("deps")), "{}", ran.output);
    }
}

/// A run fails when the launcher records none of the test binaries cargo built, as when a runner
/// given on the command line takes the place of the launcher's, so cargo runs each binary through
/// it, here `rustc --version`, under which plain `cargo test` passes.
#[test]
fn a_run_that_records_none_of_the_test_binaries_cargo_built_fails() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let host = host_triple();
    let runner = format!("target.{host}.runner=[\"rustc\", \"--version\"]");
    let plain = run(
        &cargo(),
        &["test", "--config", &runner],
        &package,
        &target,
        "plain",
    );
    assert_eq!(plain.code, Some(0), "{}", plain.output);

    let ran = launch(&["--config", &runner], &package, &target, "launched");
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    let named = |prefix: &str| {
        ran.stdout.lines().any(|line| {
            Path::new(line.trim())
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
        })
    };
    assert!(named("passing-"), "{}", ran.output);
    assert!(named("launched-"), "{}", ran.output);
}

/// A run given a `--config` option of its own records and runs every test binary: the launcher's
/// runner setting stays beside it.
#[test]
fn a_run_with_a_config_option_records_and_runs_its_test_binaries() {
    let (package, target) = package();
    let ran = launch(
        &["--config", "profile.dev.package.launched.codegen-units=8"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    assert!(find_files_dir(&target).is_some(), "{}", ran.output);
    let statuses = report(&target);
    assert_eq!(statuses["launched/passing"], "ok", "{}", ran.output);
    assert_ne!(statuses["launched/failing"], "ok", "{}", ran.output);
}

/// A run fails before the build when a runner given on the command line as a string conflicts with
/// the launcher's, which is an array: cargo refuses to merge the two, so no test binary is built.
#[test]
fn a_run_with_a_runner_given_as_a_string_fails_before_the_build() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let runner = format!("target.{}.runner=\"rustc --version\"", host_triple());
    let plain = run(
        &cargo(),
        &["test", "--config", &runner],
        &package,
        &target,
        "plain",
    );
    assert_eq!(plain.code, Some(0), "{}", plain.output);

    let launched_target = package.child("launched-target");
    let ran = launch(
        &["--config", &runner],
        &package,
        &launched_target,
        "launched",
    );
    assert_eq!(ran.code, Some(101), "{}", ran.output);
    assert!(!launched_target.exists(), "{}", ran.output);
}

/// A run for the host's target triple, named with `--target`, keeps its files in that triple's
/// directory of the target directory, as cargo keeps the build.
#[test]
fn a_run_for_a_named_target_keeps_its_files_in_the_targets_directory() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let host = host_triple();
    let ran = launch(
        &["--test", "passing", "--target", &host],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    let dir = target.join(&host).join("debug").join("test-launcher");
    assert!(dir.join("report.tsv").is_file(), "{}", ran.output);
    assert_eq!(find_files_dir(&target), None, "{}", ran.output);
}

/// A run with a profile of its own builds with that profile, and keeps its files in the profile's
/// directory.
#[test]
fn a_run_with_a_profile_builds_with_it_and_keeps_its_files_in_its_directory() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let ran = launch(
        &["--profile", "custom", "--test", "passing"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    let dir = target.join("custom").join("test-launcher");
    assert!(dir.join("report.tsv").is_file(), "{}", ran.output);
}
