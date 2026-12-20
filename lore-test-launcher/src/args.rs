// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The few things the launcher reads from the arguments it forwards to `cargo test`, and the
//! arguments it gives a test binary to list its tests.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Write;

/// An argument the launcher reads that it cannot use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    /// A `--target` names a triple that is not valid Unicode.
    TargetNotUnicode(OsString),
    /// `--test-threads` takes something other than a positive number.
    TestThreads(OsString),
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgError::TargetNotUnicode(value) => {
                write!(f, "the target {value:?} is not valid Unicode")
            }
            ArgError::TestThreads(value) => {
                write!(f, "--test-threads takes a positive number, not {value:?}")
            }
        }
    }
}

impl std::error::Error for ArgError {}

/// The forwarded arguments split at the first `--`: cargo's arguments before it, libtest's after
/// it, the `--` itself in neither.
pub fn split_at_separator(args: &[OsString]) -> (&[OsString], &[OsString]) {
    match args.iter().position(|arg| arg == "--") {
        Some(separator) => (&args[..separator], &args[separator + 1..]),
        None => (args, &[]),
    }
}

/// Whether the launcher runs plain `cargo test` for these arguments: it has nothing to run in
/// parallel where cargo builds without running (`--no-run`), runs only doc tests (`--doc`) or
/// prints help, or the test binaries only list their tests (`--list`); it reads only cargo's
/// messages in the format it asks for, which `--message-format` replaces, and libtest's default
/// output, which `--format` replaces; and binaries running at once would write over each other's
/// log in the one file `--logfile` names.
pub fn passes_through(cargo_args: &[OsString], libtest_args: &[OsString]) -> bool {
    let any = |args: &[OsString], flags: &[&str]| {
        args.iter().any(|arg| flags.iter().any(|flag| arg == *flag))
    };
    let libtest_options = libtest_options(libtest_args);
    any(cargo_args, &["--no-run", "--doc", "--help", "-h"])
        || !option_values(cargo_args, "--message-format").is_empty()
        || any(libtest_options, &["--list", "--help", "-h"])
        || !option_values(libtest_options, "--format").is_empty()
        || !option_values(libtest_options, "--logfile").is_empty()
}

/// Whether `flag` is among cargo's arguments.
pub fn has_flag(cargo_args: &[OsString], flag: &str) -> bool {
    cargo_args.iter().any(|arg| arg == flag)
}

/// The forwarded arguments with only the first `--release` or `-r` among cargo's arguments, and
/// none where they name a `--profile`, so that `cargo unit --release`, whose alias passes
/// `--release` already, runs as `cargo unit`, and `cargo unit --profile <name>` builds with that
/// profile, which cargo refuses beside `--release`.
pub fn without_conflicting_release(forwarded: &[OsString]) -> Vec<OsString> {
    let (cargo_args, libtest_args) = split_at_separator(forwarded);
    let mut seen = !option_values(cargo_args, "--profile").is_empty();
    let mut kept: Vec<OsString> = cargo_args
        .iter()
        .filter(|arg| {
            let release = *arg == "--release" || *arg == "-r";
            let keep = !(release && seen);
            seen |= release;
            keep
        })
        .cloned()
        .collect();
    if cargo_args.len() < forwarded.len() {
        kept.push(OsString::from("--"));
        kept.extend(libtest_args.iter().cloned());
    }
    kept
}

/// Cargo's options that select packages and targets and take a value.
const CARGO_SELECTING_OPTIONS: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--bin",
    "--test",
    "--example",
    "--bench",
];

/// Cargo's flags that select packages, targets or what `cargo unit` passes itself.
const CARGO_SELECTING_FLAGS: &[&str] = &[
    "--workspace",
    "--all",
    "--lib",
    "--bins",
    "--tests",
    "--examples",
    "--benches",
    "--all-targets",
    "--doc",
    "--release",
    "-r",
    "--no-fail-fast",
];

/// Cargo's other options that take a value as the next argument.
const CARGO_OPTIONS_WITH_VALUE: &[&str] = &[
    "--features",
    "-F",
    "--target",
    "--target-dir",
    "--manifest-path",
    "--profile",
    "--config",
    "-Z",
    "--color",
    "-j",
    "--jobs",
    "--message-format",
    "--lockfile-path",
];

/// The options of a run that a command running one of its tests again keeps: cargo's options
/// other than the test name filter and the selection of packages and targets, which the command
/// names itself, and libtest's `--ignored` and `--include-ignored`.
pub fn rerun_options(cargo_args: &[OsString], libtest_args: &[OsString]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut args = cargo_args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        let option = arg.split_once('=').map_or(&*arg, |(option, _)| option);
        if CARGO_SELECTING_FLAGS.contains(&option) {
            continue;
        }
        if CARGO_SELECTING_OPTIONS.contains(&option) {
            if option == arg {
                args.next();
            }
            continue;
        }
        if !arg.starts_with('-') {
            continue;
        }
        kept.push(arg.to_string());
        if CARGO_OPTIONS_WITH_VALUE.contains(&&*arg)
            && let Some(value) = args.next()
        {
            kept.push(value.to_string());
        }
    }
    let libtest_kept: Vec<String> = libtest_options(libtest_args)
        .iter()
        .filter(|arg| *arg == "--ignored" || *arg == "--include-ignored")
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if !libtest_kept.is_empty() {
        kept.push("--".to_owned());
        kept.extend(libtest_kept);
    }
    kept
}

/// Libtest's options that take a value as the next argument.
const LIBTEST_OPTIONS_WITH_VALUE: &[&str] = &[
    "--test-threads",
    "--skip",
    "--logfile",
    "--format",
    "--color",
    "--shuffle-seed",
    "-Z",
];

/// Libtest's options that select which tests run.
const LIBTEST_SELECTING_OPTIONS: &[&str] = &["--skip", "--exact", "--ignored", "--include-ignored"];

/// Whether a test binary run with `libtest_args` runs all of its tests that a run without
/// arguments runs, and only those: no name filter, before libtest's `--` or after it, and none of
/// `--skip`, `--exact`, `--ignored` and `--include-ignored`. Only such a run's times describe the
/// binary for the next run.
pub fn runs_every_test(libtest_args: &[OsString]) -> bool {
    let options = libtest_options(libtest_args);
    if options.len() + 1 < libtest_args.len() {
        return false;
    }
    let mut args = options.iter();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str() else {
            return false;
        };
        let option = text.split_once('=').map_or(text, |(option, _)| option);
        if LIBTEST_SELECTING_OPTIONS.contains(&option) || !text.starts_with('-') {
            return false;
        }
        if LIBTEST_OPTIONS_WITH_VALUE.contains(&text) {
            args.next();
        }
    }
    true
}

/// The values of every `--target <triple>` or `--target=<triple>` among cargo's arguments.
pub fn targets(cargo_args: &[OsString]) -> Result<Vec<String>, ArgError> {
    option_values(cargo_args, "--target")
        .into_iter()
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| ArgError::TargetNotUnicode(value.to_owned()))
        })
        .collect()
}

/// The name of the directory cargo builds in for the profile cargo's arguments select, as the
/// Cargo Book's "Profiles" chapter gives it: `debug` for `dev` and `test`, the default, `release`
/// for `release` and `bench`, with `--release` or `-r`, and a custom profile's own name.
pub fn profile_dir_name(cargo_args: &[OsString]) -> String {
    let profile = option_values(cargo_args, "--profile")
        .pop()
        .map(OsStr::to_string_lossy);
    match profile.as_deref() {
        Some("dev" | "test") => "debug".to_owned(),
        Some("bench") => "release".to_owned(),
        Some(profile) => profile.to_owned(),
        None if cargo_args
            .iter()
            .any(|arg| arg == "--release" || arg == "-r") =>
        {
            "release".to_owned()
        }
        None => "debug".to_owned(),
    }
}

/// The options among cargo's arguments that decide which workspace `cargo metadata` reads and
/// where its target directory is, `--manifest-path`, `--config`, `-Z`, `--frozen`, `--locked` and
/// `--offline`, and the value of `--target-dir`, which `cargo metadata` takes only as
/// `CARGO_TARGET_DIR`.
pub fn metadata_args(cargo_args: &[OsString]) -> (Vec<OsString>, Option<OsString>) {
    let mut kept = Vec::new();
    let mut target_dir = None;
    let mut args = cargo_args.iter();
    while let Some(arg) = args.next() {
        // A value that is not Unicode is a path or name, never one of the options read here.
        let Some(text) = arg.to_str() else {
            continue;
        };
        let (option, inline_value) = text
            .split_once('=')
            .map_or((text, None), |(option, value)| (option, Some(value)));
        match option {
            "--target-dir" => {
                target_dir =
                    inline_value.map_or_else(|| args.next().cloned(), |value| Some(value.into()));
            }
            "--manifest-path" | "--config" | "-Z" => {
                kept.push(arg.clone());
                if inline_value.is_none()
                    && let Some(value) = args.next()
                {
                    kept.push(value.clone());
                }
            }
            "--frozen" | "--locked" | "--offline" => kept.push(arg.clone()),
            _ if option.starts_with("-Z") => kept.push(arg.clone()),
            _ if inline_value.is_none()
                && (CARGO_OPTIONS_WITH_VALUE.contains(&option)
                    || CARGO_SELECTING_OPTIONS.contains(&option)) =>
            {
                args.next();
            }
            _ => {}
        }
    }
    (kept, target_dir)
}

/// The thread count of `--test-threads <n>` or `--test-threads=<n>` among libtest's arguments,
/// the last one when given more than once.
pub fn test_threads(libtest_args: &[OsString]) -> Result<Option<usize>, ArgError> {
    let Some(value) = option_values(libtest_options(libtest_args), "--test-threads").pop() else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|&threads| threads > 0)
        .map(Some)
        .ok_or_else(|| ArgError::TestThreads(value.to_owned()))
}

fn option_values<'a>(args: &'a [OsString], option: &str) -> Vec<&'a OsStr> {
    let mut values = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == option {
            if let Some(value) = args.next() {
                values.push(value.as_os_str());
            }
        } else if let Some(value) = arg
            .to_str()
            .and_then(|text| text.strip_prefix(option)?.strip_prefix('='))
        {
            values.push(OsStr::new(value));
        }
    }
    values
}

/// The arguments that list the tests a binary run with `recorded_args` would run, one per line
/// as `<name>: test`. Libtest accepts every option it runs tests with alongside `--list`, so the
/// filters and `--exact`, `--ignored` and `--skip` all apply; a run with `--format` passes
/// through ([`passes_through`]). The listing's options come first, so a recorded option given
/// without its value, such as a last `--skip`, takes none of them as its value, and libtest
/// refuses it as it does under `cargo test`.
pub fn listing_args(recorded_args: &[OsString]) -> Vec<OsString> {
    let mut args = Vec::with_capacity(recorded_args.len() + 3);
    args.extend(["--list", "--format", "terse"].map(OsString::from));
    args.extend_from_slice(recorded_args);
    args
}

/// The arguments that run a binary run with `recorded_args` with `--test-threads=<threads>`, which
/// comes first, as the listing's options do ([`listing_args`]).
pub fn with_test_threads(recorded_args: &[OsString], threads: usize) -> Vec<OsString> {
    let mut args = Vec::with_capacity(recorded_args.len() + 1);
    args.push(OsString::from(format!("--test-threads={threads}")));
    args.extend_from_slice(recorded_args);
    args
}

/// Libtest's options among its arguments `args`: those before its `--`, after which every argument
/// is a test name filter.
fn libtest_options(args: &[OsString]) -> &[OsString] {
    &args[..args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len())]
}

/// The host triple in the output of `rustc -vV`, from its line `host: <triple>`.
pub fn parse_host_triple(rustc_version: &str) -> Option<&str> {
    rustc_version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::trim)
}

/// The `--config` value that makes cargo run each test binary built for `triple` through
/// `launcher` as `<launcher> <command> <test binary> <arguments>`, with the launcher's path and
/// the command as TOML basic strings, which hold any text.
pub fn runner_config(triple: &str, launcher: &str, command: &str) -> String {
    format!(
        "target.{}.runner=[{}, {}]",
        toml_string(triple),
        toml_string(launcher),
        toml_string(command)
    )
}

/// `text` as a TOML basic string: in double quotes, with `"`, `\` and control characters
/// escaped.
pub fn toml_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if character.is_control() => {
                let _ = write!(quoted, "\\u{:04X}", u32::from(character));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Whether the manifest text `manifest` declares a `[[test]]` target named `target`, in a line
/// `name = "<target>"` of the table.
pub fn declares_test_target(manifest: &str, target: &str) -> bool {
    let name_line = format!("name = {}", toml_string(target));
    let mut in_test = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_test = line == "[[test]]";
        } else if in_test && line == name_line {
            return true;
        }
    }
    false
}

/// Whether `name` is a variable `cargo run` sets for the launcher's own package, which the launcher
/// takes out of the environment of the `cargo test` it runs. Cargo reads a variable it tracks for a
/// unit from its own environment where one is set: `ring`'s `CARGO_MANIFEST_DIR` would then differ
/// from the build's, and `ring` and everything above it would rebuild on each switch between
/// `cargo unit` and a plain `cargo test`.
pub fn is_cargo_run_variable(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name.starts_with("CARGO_PKG_")
        || name.starts_with("CARGO_MANIFEST_")
        || matches!(
            name,
            "CARGO_CRATE_NAME"
                | "CARGO_BIN_NAME"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_TARGET_TMPDIR"
                | "CARGO_RUSTC_CURRENT_DIR"
                | "OUT_DIR"
        )
}
