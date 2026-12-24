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

use lore_base::test_util::TempDir;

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
/// alone, build directory included, and without the build settings of the environment the tests
/// run in, such as a target, a rustc wrapper or flags.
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
        .args(args)
        .current_dir(package.path())
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target);
    command
}

/// How a run in the scratch package ended: its exit code, the number of processes the doc tests
/// ran in, its standard output, and its whole output, for the message of a failed assertion.
struct Ran {
    code: Option<i32>,
    processes: usize,
    stdout: String,
    output: String,
}

/// Runs `program` with `args` in the scratch package, building into `target`, with the variables
/// `env` and with its doc tests recording their processes in a new directory `processes` of the
/// package.
fn run_with(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &str)],
    package: &TempDir,
    target: &Path,
    processes: &str,
) -> Ran {
    let processes = package.child(processes);
    std::fs::create_dir_all(&processes).unwrap();
    let output = command(program, args, package, target)
        .envs(env.iter().copied())
        .env("LAUNCHED_PROCESSES", &processes)
        .output()
        .unwrap();
    Ran {
        code: output.status.code(),
        processes: std::fs::read_dir(&processes).unwrap().count(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        output: format!(
            "{} {args:?} ended with {}; its standard output:\n{}\nits standard error:\n{}",
            program.to_string_lossy(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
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

/// The durations and the work the next run reads.
fn times(target: &Path) -> (String, String) {
    let dir = files_dir(target);
    (
        std::fs::read_to_string(dir.join("durations.tsv")).unwrap(),
        std::fs::read_to_string(dir.join("work.tsv")).unwrap(),
    )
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
/// in the same target directory waits for it rather than empty `out/` under it.
#[test]
fn a_run_holds_the_lock_of_its_files_while_its_binaries_run() {
    let (package, target) = package_of(LIBRARY, &[("tests/gated.rs", GATED)]);
    let gate = package.child("gate");
    let launcher = OsStr::new(env!("CARGO_BIN_EXE_lore-test-launcher"));
    let mut run = command(launcher, &["--test", "gated"], &package, &target)
        .env("LAUNCHED_GATE", &gate)
        .stdout(std::process::Stdio::null())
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
    assert_eq!(
        held,
        Ok(()),
        "the run ended with {status} without holding the lock"
    );
    assert_eq!(status.code(), Some(0));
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

/// A run with a profile of its own builds with that profile, though `cargo unit` passes
/// `--release` before it, and keeps its files in the profile's directory.
#[test]
fn a_run_with_a_profile_builds_with_it_and_keeps_its_files_in_its_directory() {
    let (package, target) = package_of(LIBRARY, &[("tests/passing.rs", PASSING)]);
    let ran = launch(
        &["--release", "--profile", "custom", "--test", "passing"],
        &package,
        &target,
        "processes",
    );
    assert_eq!(ran.code, Some(0), "{}", ran.output);
    let dir = target.join("custom").join("test-launcher");
    assert!(dir.join("report.tsv").is_file(), "{}", ran.output);
}
