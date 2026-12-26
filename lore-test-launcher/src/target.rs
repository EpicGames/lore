// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Names of test binaries: the target name, the key the duration file uses, the output file name
//! and the command that runs one of their tests again; and how the runner runs a doc test binary.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The variable that names a doc test binary's own path to it, an internal of rustdoc's rather than
/// a documented interface. Rustdoc merges the doc tests of an edition 2024 crate into one binary,
/// which runs each test in a child copy of itself when the variable names its path, and all of them
/// in its one process when it is unset. Rustdoc sets it when it runs the binary itself, and not
/// when it runs the binary through the runner cargo gives it.
pub const DOC_TEST_BIN_VAR: &str = "RUSTDOC_DOCTEST_BIN_PATH";

/// The name of the target a test binary was built from: its file name without the `.exe` suffix
/// and without the `-<hex hash>` suffix cargo appends, so `unit-0123abcd` and `unit-0123abcd.exe`
/// both name `unit`.
///
/// Takes the file name as text rather than a path, so names of both platforms parse on either.
pub fn target_name(file_name: &str) -> &str {
    let stem = strip_suffix_ignore_case(file_name, ".exe").unwrap_or(file_name);
    match stem.rsplit_once('-') {
        Some((name, hash))
            if !name.is_empty()
                && !hash.is_empty()
                && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            name
        }
        _ => stem,
    }
}

fn strip_suffix_ignore_case<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let split = text.len().checked_sub(suffix.len())?;
    let (head, tail) = (text.get(..split)?, text.get(split..)?);
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

/// The target name of the test binary at `exe`, or its whole file name when that isn't UTF-8.
pub fn target_name_of(exe: &Path) -> String {
    let file_name = exe.file_name().unwrap_or(exe.as_os_str()).to_string_lossy();
    target_name(&file_name).to_owned()
}

/// The key that identifies a test binary across runs: `<package>/<target>`.
pub fn binary_key(package: &str, target: &str) -> String {
    format!("{package}/{target}")
}

/// The name of the file that holds the output of the test binary with the key `key`:
/// `<package>__<target>.out`.
pub fn output_file_name(key: &str) -> String {
    format!("{}.out", key.replace('/', "__"))
}

/// The command that runs `exe`, an executable run through the runner that is not one of cargo's
/// test binaries, such as a doc test binary rustdoc runs there, as rustdoc runs a doc test binary
/// without a runner: with its path in [`DOC_TEST_BIN_VAR`], so each doc test runs in a process of
/// its own, as under `cargo test`.
pub fn doc_test_command(exe: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(exe);
    command.args(args).env(DOC_TEST_BIN_VAR, exe);
    command
}

/// The command that runs the unit suite as the running one does: `cargo unit`, or, where
/// `crate_flags_root` names the repository's root, as `scripts/lore-crate-flags/cargo.py` sets
/// `LORE_CRATE_FLAGS_ROOT` for its commands, that script's `unit`, so the command builds as the run
/// did rather than compiling the workspace's crates again without the compiler wrapper. The
/// script's path is one word of the command ([`shell_word`]).
pub fn unit_command(crate_flags_root: Option<&OsStr>) -> String {
    match crate_flags_root.filter(|root| !root.is_empty()) {
        Some(root) => {
            let script = Path::new(root)
                .join("scripts")
                .join("lore-crate-flags")
                .join("cargo.py");
            format!("python3 {} unit", shell_word(&script.display().to_string()))
        }
        None => "cargo unit".to_owned(),
    }
}

/// `word` as one word of a command a shell reads: as it is where it holds only characters no
/// shell gives a meaning, else in single quotes, which take every other character as it is: on
/// Windows PowerShell's, each single quote in it written `''`, and elsewhere a POSIX shell's,
/// each written `'\''`.
fn shell_word(word: &str) -> String {
    let plain = |c: char| {
        c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c) || (cfg!(windows) && c == '\\')
    };
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else if cfg!(windows) {
        format!("'{}'", word.replace('\'', "''"))
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The command, starting with `unit_command` ([`unit_command`]), that runs only the test `name` of
/// the test binary of `target` in `package`, whose directory is `manifest_dir`, with the run's
/// `options`
/// ([`crate::args::rerun_options`]): with `--lib` for the library's unit tests, with
/// `--test <target>` for a test target, one whose root is `tests/<target>.rs` or
/// `tests/<target>/main.rs` or that the manifest declares as a `[[test]]`, else with neither, so
/// every test binary of the package runs with the filter, which lists no test in the others.
pub fn rerun_command(
    unit_command: &str,
    package: &str,
    target: &str,
    manifest_dir: Option<&Path>,
    options: &[String],
    name: &str,
) -> String {
    let is_test_target = |dir: &Path| {
        let tests = dir.join("tests");
        tests.join(format!("{target}.rs")).is_file()
            || tests.join(target).join("main.rs").is_file()
            || fs::read_to_string(dir.join("Cargo.toml"))
                .is_ok_and(|manifest| crate::args::declares_test_target(&manifest, target))
    };
    let mut command = format!("{unit_command} -p {package}");
    if target == package.replace('-', "_") {
        command.push_str(" --lib");
    } else if manifest_dir.is_some_and(is_test_target) {
        command.push_str(&format!(" --test {target}"));
    }
    let separator = options.iter().position(|option| option == "--");
    let (cargo_options, libtest_options) = match separator {
        Some(separator) => (&options[..separator], &options[separator + 1..]),
        None => (options, &[][..]),
    };
    for option in cargo_options {
        command.push(' ');
        command.push_str(option);
    }
    command.push_str(&format!(" -- {name} --exact"));
    for option in libtest_options {
        command.push(' ');
        command.push_str(option);
    }
    command
}
