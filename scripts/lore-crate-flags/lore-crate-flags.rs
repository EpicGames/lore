// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! A `RUSTC_WRAPPER` that compiles the Lore repository's own crates with
//! `-Zshare-generics=y -Zthreads=8` on a stable compiler, their libraries also with
//! `-Clink-dead-code`, and every other crate as it is.
//!
//! It uses only `std`, so it builds on Linux, macOS and Windows with
//! `rustc -O --edition 2021 lore-crate-flags.rs`.
//!
//! Cargo runs it as `lore-crate-flags <rustc> <arguments>`. A compile is Lore's when the
//! `CARGO_MANIFEST_DIR` cargo sets for it is the directory of a member that the `members` list of
//! the `[workspace]` table in `$LORE_CRATE_FLAGS_ROOT/Cargo.toml` names. That holds for each of a
//! member's targets: its library, binaries, tests, build script and proc macro. A package of the
//! repository that isn't a member, such as one in `vendor/` that a `[patch]` table names, is a
//! dependency, and so is every package from a registry or a git source. A Lore compile gets the two
//! options after its own, and `RUSTC_BOOTSTRAP` set to its `--crate-name`, which allows unstable
//! options for that crate alone. Only a compile cargo runs counts, one with `-C metadata=`. Every
//! other invocation, a dependency's compile, cargo's `-vV` and `--print` probes and every build
//! script's probes of rustc among them, passes through with its arguments unchanged.
//!
//! A Lore compile whose crate types are all `lib` or `rlib` also gets `-Clink-dead-code`. With it,
//! rustc compiles a function that several of the crate's code generation units use, such as an
//! `#[inline]` function or an async body, once for the crate rather than once in each unit that
//! uses it, which shortens the code generation of Lore's largest crates. Such functions are then
//! no longer inlined across units, so CPU-bound work runs slower in the binaries built this way.
//! A Lore compile of any other target, a binary, test, build script, proc macro or the C library,
//! gets no `-Clink-dead-code`, so its link still drops the code nothing calls.
//!
//! The wrapper then runs `$LORE_CRATE_FLAGS_INNER_WRAPPER <rustc> <arguments>`, such as sccache, so
//! that the inner wrapper sees the options in the arguments it hashes, or `<rustc> <arguments>` when
//! the variable is unset or empty. On Unix it replaces itself with that process. On Windows it waits
//! for it and exits with its exit code. It sets `LORE_CRATE_FLAGS_RUNNING` for that process and
//! fails when it finds the variable set, so an inner wrapper that names the wrapper itself fails
//! rather than running it again without end.
//!
//! The `cc` crate runs its C and assembly compiles through `RUSTC_WRAPPER` only when the file's
//! name, without extension, is `sccache` or another cache it knows. Installed under the name
//! `sccache`, with sccache as the inner wrapper, the wrapper gets `sccache <cc> <arguments>` from
//! `cc` and passes it through unchanged, so sccache caches those objects as it does with sccache
//! as `RUSTC_WRAPPER`.
//!
//! Named also as `RUSTC_WORKSPACE_WRAPPER`, the wrapper gets `<wrapper> <rustc> <arguments>` for
//! each compile of a workspace member, and drops the first when it names the wrapper's own
//! executable. Cargo hashes the workspace wrapper's path into each member's fingerprint and
//! `-C metadata`, so it compiles the members again, and no other crate, when the wrapper is added or
//! removed, and keeps the units of each in files of their own, but for the files in `deps` of a
//! cdylib, and of an executable on Windows, which keep one name. It hashes the path, not the file:
//! a wrapper changed in place goes unnoticed.
//!
//! A compile of any crate fails when `LORE_CRATE_FLAGS_ROOT` is unset or not an absolute path, and
//! a compile of a package under that root when the root's `Cargo.toml` has no plain `members`
//! list, rather than compiling Lore's crates without the options. Cargo runs rustc in different working directories, so a relative path would name a
//! different directory for different crates.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

const LORE_OPTIONS: [&str; 2] = ["-Zshare-generics=y", "-Zthreads=8"];
const LORE_LIBRARY_OPTIONS: [&str; 1] = ["-Clink-dead-code"];
const ROOT_VARIABLE: &str = "LORE_CRATE_FLAGS_ROOT";
const INNER_WRAPPER_VARIABLE: &str = "LORE_CRATE_FLAGS_INNER_WRAPPER";
const RUNNING_VARIABLE: &str = "LORE_CRATE_FLAGS_RUNNING";

/// What an invocation is, by its arguments and the package cargo compiles.
#[derive(Debug, PartialEq)]
enum Invocation {
    /// A compile cargo runs of a workspace member's library, with its crate name.
    LoreLibrary(String),
    /// A compile cargo runs of a workspace member's other target, with its crate name.
    Lore(String),
    /// Anything else: a compile cargo runs of any other package's target, a probe of rustc, or a
    /// compile of C or assembly that the `cc` crate runs.
    Other,
}

fn main() {
    if std::env::var_os(RUNNING_VARIABLE).is_some() {
        fail(&format!(
            "{INNER_WRAPPER_VARIABLE} runs lore-crate-flags again; name the real inner wrapper"
        ));
    }
    let mut arguments = std::env::args_os().skip(1);
    let mut compiler = arguments.next();
    if compiler.as_deref().is_some_and(is_this_executable) {
        compiler = arguments.next();
    }
    let Some(compiler) = compiler else {
        fail("expected the compiler and its arguments");
    };
    let arguments: Vec<OsString> = arguments.collect();
    let invocation = classify(&arguments);
    let inner = std::env::var_os(INNER_WRAPPER_VARIABLE).filter(|inner| !inner.is_empty());
    let command = compile_command(compiler, arguments, invocation, inner);
    run(command);
}

/// The command that runs the compile: `inner <compiler> <arguments>`, or `<compiler> <arguments>`
/// without an inner wrapper. A Lore compile gets `LORE_OPTIONS` after its arguments, a Lore
/// library's then `LORE_LIBRARY_OPTIONS`, with `RUSTC_BOOTSTRAP` set to its crate name. Every
/// other invocation keeps its arguments. Every invocation gets `LORE_CRATE_FLAGS_RUNNING`.
fn compile_command(
    compiler: OsString,
    mut arguments: Vec<OsString>,
    invocation: Invocation,
    inner: Option<OsString>,
) -> Command {
    let bootstrap = match invocation {
        Invocation::LoreLibrary(crate_name) => {
            arguments.extend(LORE_OPTIONS.map(OsString::from));
            arguments.extend(LORE_LIBRARY_OPTIONS.map(OsString::from));
            Some(crate_name)
        }
        Invocation::Lore(crate_name) => {
            arguments.extend(LORE_OPTIONS.map(OsString::from));
            Some(crate_name)
        }
        Invocation::Other => None,
    };
    let mut command = match inner {
        Some(inner) => {
            let mut command = Command::new(inner);
            command.arg(compiler);
            command
        }
        None => Command::new(compiler),
    };
    command.args(&arguments).env(RUNNING_VARIABLE, "1");
    if let Some(crate_name) = bootstrap {
        command.env("RUSTC_BOOTSTRAP", crate_name);
    }
    command
}

/// Whether `candidate` is a path to the running executable, as cargo passes a workspace wrapper.
/// Where the running executable's path can't be found, it is not: the inner wrapper then runs the
/// wrapper again, which fails.
fn is_this_executable(candidate: &OsStr) -> bool {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .is_ok_and(|this| names_this_executable(candidate, &this))
}

/// Whether `candidate` is a path to the executable `this`, as cargo passes a workspace wrapper.
/// Cargo passes rustc by its name or path, which never names the wrapper.
fn names_this_executable(candidate: &OsStr, this: &Path) -> bool {
    std::fs::canonicalize(candidate).is_ok_and(|candidate| candidate == this)
}

/// What an invocation is. Cargo's `-vV` probe names no crate, its `--print` probes name the crate
/// `___`, and a build script's probe of rustc has no `-C metadata=`, which cargo passes to every
/// compile it runs. The `cc` crate's compiles name no crate either.
fn classify(arguments: &[OsString]) -> Invocation {
    let arguments = expand_argument_files(arguments);
    let Some(crate_name) = crate_name(&arguments) else {
        return Invocation::Other;
    };
    if crate_name == "___" || !has_metadata_option(&arguments) {
        return Invocation::Other;
    }
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        return Invocation::Other;
    };
    let root = std::env::var_os(ROOT_VARIABLE)
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .unwrap_or_else(|| {
            fail(&format!(
                "set {ROOT_VARIABLE} to the absolute path of the Lore repository's root"
            ))
        });
    if !is_member_directory(&root, Path::new(&manifest_dir)) {
        Invocation::Other
    } else if is_library(&arguments) {
        Invocation::LoreLibrary(crate_name)
    } else {
        Invocation::Lore(crate_name)
    }
}

/// Whether a compile builds a library alone: it names one or more crate types, each `lib` or
/// `rlib`. Cargo names none for a test, which rustc builds with `--test`.
fn is_library(arguments: &[String]) -> bool {
    let crate_types = option_values(arguments, "--crate-type");
    !crate_types.is_empty()
        && crate_types
            .iter()
            .flat_map(|types| types.split(','))
            .all(|crate_type| crate_type == "lib" || crate_type == "rlib")
}

/// Whether `manifest_dir` is the directory of a member of the workspace whose root is `root`,
/// both resolved to their canonical paths. A directory outside the root, as every registry and
/// git package's is, is no member, without a read of the workspace's manifest.
fn is_member_directory(root: &Path, manifest_dir: &Path) -> bool {
    let manifest_dir = std::fs::canonicalize(manifest_dir).unwrap_or_else(|error| {
        fail(&format!(
            "CARGO_MANIFEST_DIR {}: {error}",
            manifest_dir.display()
        ))
    });
    let root = std::fs::canonicalize(root)
        .unwrap_or_else(|error| fail(&format!("{ROOT_VARIABLE} {}: {error}", root.display())));
    manifest_dir.starts_with(&root) && member_directories(&root).contains(&manifest_dir)
}

/// The arguments with each `@path` argument replaced by the lines of its file, as rustc reads them.
/// Cargo passes rustc's arguments in such a file where the command line would be too long.
fn expand_argument_files(arguments: &[OsString]) -> Vec<String> {
    let mut expanded = Vec::with_capacity(arguments.len());
    for argument in arguments {
        let argument = argument.to_string_lossy();
        match argument.strip_prefix('@') {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .unwrap_or_else(|error| fail(&format!("argument file {path}: {error}")));
                expanded.extend(text.lines().map(str::to_owned));
            }
            None => expanded.push(argument.into_owned()),
        }
    }
    expanded
}

fn crate_name(arguments: &[String]) -> Option<String> {
    option_values(arguments, "--crate-name").into_iter().next()
}

/// The value of each `<option> <value>` and `<option>=<value>` among the arguments.
fn option_values(arguments: &[String], option: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if argument == option {
            values.extend(arguments.next().cloned());
        } else if let Some(value) = argument
            .strip_prefix(option)
            .and_then(|rest| rest.strip_prefix('='))
        {
            values.push(value.to_owned());
        }
    }
    values
}

fn has_metadata_option(arguments: &[String]) -> bool {
    arguments.iter().enumerate().any(|(index, argument)| {
        argument.starts_with("-Cmetadata=")
            || (argument.starts_with("metadata=") && index > 0 && arguments[index - 1] == "-C")
    })
}

/// The canonical directory of each member of the workspace whose root is `root`.
fn member_directories(root: &Path) -> Vec<PathBuf> {
    let manifest = root.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", manifest.display())));
    let members = workspace_members(&text).unwrap_or_else(|| {
        fail(&format!(
            "{} has no [workspace] members list of plain paths",
            manifest.display()
        ))
    });
    members
        .iter()
        .map(|member| {
            let directory = root.join(member);
            std::fs::canonicalize(&directory).unwrap_or_else(|error| {
                fail(&format!(
                    "workspace member {}: {error}",
                    directory.display()
                ))
            })
        })
        .collect()
}

/// The paths in the `members` array of a manifest's `[workspace]` table, or `None` where the table
/// has no such array or an entry is a glob, which this reader doesn't expand.
fn workspace_members(manifest: &str) -> Option<Vec<String>> {
    let mut lines = manifest
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim());
    lines.find(|line| *line == "[workspace]")?;
    let mut list = String::new();
    for line in lines.by_ref() {
        if line.starts_with('[') && !line.starts_with("[[") && list.is_empty() {
            return None;
        }
        if list.is_empty() {
            match line.strip_prefix("members") {
                Some(rest) if rest.trim_start().starts_with('=') => {
                    list.push_str(rest.trim_start()[1..].trim());
                }
                _ => continue,
            }
        } else {
            list.push_str(line);
        }
        if list.contains(']') {
            break;
        }
    }
    let list = list.strip_prefix('[')?.split(']').next()?;
    let members: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            entry
                .strip_prefix('"')?
                .strip_suffix('"')
                .map(str::to_owned)
        })
        .collect::<Option<_>>()?;
    if members.is_empty()
        || members
            .iter()
            .any(|member| member.contains(['*', '?', '[']))
    {
        return None;
    }
    Some(members)
}

#[cfg(unix)]
fn run(mut command: Command) -> ! {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    fail(&format!(
        "running {}: {error}",
        Path::new(command.get_program()).display()
    ))
}

#[cfg(not(unix))]
#[allow(clippy::exit)]
fn run(mut command: Command) -> ! {
    match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => fail(&format!(
            "running {}: {error}",
            Path::new(command.get_program()).display()
        )),
    }
}

#[allow(clippy::exit)]
fn fail(message: &str) -> ! {
    eprintln!("lore-crate-flags: {message}");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_line(command: &Command) -> Vec<String> {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|part| part.to_string_lossy().into_owned())
            .collect()
    }

    fn bootstrap(command: &Command) -> Option<String> {
        command
            .get_envs()
            .find(|(name, _)| *name == "RUSTC_BOOTSTRAP")
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned())
    }

    fn compile(invocation: Invocation, inner: Option<&str>) -> Command {
        compile_command(
            OsString::from("rustc"),
            vec![OsString::from("--crate-name"), OsString::from("a")],
            invocation,
            inner.map(OsString::from),
        )
    }

    #[test]
    fn a_lore_compile_gets_the_options_and_its_own_bootstrap() {
        let command = compile(Invocation::Lore("lore_io".to_owned()), Some("sccache"));
        assert_eq!(
            command_line(&command),
            [
                "sccache",
                "rustc",
                "--crate-name",
                "a",
                "-Zshare-generics=y",
                "-Zthreads=8"
            ]
        );
        assert_eq!(bootstrap(&command).as_deref(), Some("lore_io"));
    }

    #[test]
    fn a_lore_library_compile_also_keeps_the_code_nothing_calls() {
        let command = compile(Invocation::LoreLibrary("lore_io".to_owned()), None);
        assert_eq!(
            command_line(&command),
            [
                "rustc",
                "--crate-name",
                "a",
                "-Zshare-generics=y",
                "-Zthreads=8",
                "-Clink-dead-code"
            ]
        );
        assert_eq!(bootstrap(&command).as_deref(), Some("lore_io"));
    }

    #[test]
    fn only_compiles_of_libraries_alone_are_libraries() {
        let arguments = |arguments: &[&str]| -> Vec<String> {
            arguments
                .iter()
                .map(|argument| argument.to_string())
                .collect()
        };
        assert!(is_library(&arguments(&[
            "--crate-name",
            "lore_io",
            "--crate-type",
            "lib"
        ])));
        assert!(is_library(&arguments(&["--crate-type=rlib"])));
        assert!(is_library(&arguments(&[
            "--crate-type",
            "lib",
            "--crate-type",
            "rlib"
        ])));
        assert!(!is_library(&arguments(&[
            "--crate-name",
            "lore_io",
            "--test"
        ])));
        assert!(!is_library(&arguments(&["--crate-type", "bin"])));
        assert!(!is_library(&arguments(&["--crate-type", "proc-macro"])));
        assert!(!is_library(&arguments(&[
            "--crate-type",
            "cdylib",
            "--crate-type",
            "staticlib"
        ])));
        assert!(!is_library(&arguments(&[
            "--crate-type",
            "lib",
            "--crate-type",
            "cdylib"
        ])));
        assert!(!is_library(&arguments(&["--crate-type=lib,staticlib"])));
    }

    #[test]
    fn other_invocations_pass_through_unchanged() {
        let command = compile_command(
            OsString::from("cc"),
            ["-c", "blake3_sse41.c", "-o", "blake3_sse41.o"]
                .map(OsString::from)
                .into(),
            Invocation::Other,
            Some(OsString::from("sccache")),
        );
        assert_eq!(
            command_line(&command),
            [
                "sccache",
                "cc",
                "-c",
                "blake3_sse41.c",
                "-o",
                "blake3_sse41.o"
            ]
        );
        assert_eq!(bootstrap(&command), None);
        let dependency = compile(Invocation::Other, None);
        assert_eq!(command_line(&dependency), ["rustc", "--crate-name", "a"]);
        assert_eq!(bootstrap(&dependency), None);
    }

    #[test]
    fn reads_members_across_lines_with_comments() {
        let manifest = "[package]\nmembers = [\"not\"]\n[workspace]\nresolver = \"2\"\nmembers = [\n    \"a\", # one\n    \"b/tests\",\n]\nexclude = [\"vendor/c\"]\n";
        assert_eq!(
            workspace_members(manifest),
            Some(vec!["a".to_owned(), "b/tests".to_owned()])
        );
    }

    #[test]
    fn reads_members_on_one_line() {
        assert_eq!(
            workspace_members("[workspace]\nmembers = [\"a\", \"b\"]\n"),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
    }

    #[test]
    fn refuses_globs_and_missing_lists() {
        assert_eq!(
            workspace_members("[workspace]\nmembers = [\"crates/*\"]\n"),
            None
        );
        assert_eq!(
            workspace_members(
                "[workspace]\nresolver = \"2\"\n[workspace.package]\nmembers = [\"a\"]\n"
            ),
            None
        );
        assert_eq!(workspace_members("[package]\nname = \"a\"\n"), None);
        assert_eq!(workspace_members("[workspace]\nmembers = []\n"), None);
    }

    #[test]
    fn only_cargo_compiles_have_the_metadata_option() {
        let cargo = [
            "--crate-name",
            "lore_io",
            "-C",
            "metadata=0123",
            "-C",
            "opt-level=3",
        ]
        .map(String::from);
        assert!(has_metadata_option(&cargo));
        assert!(has_metadata_option(&["-Cmetadata=0123".to_owned()]));
        let probe =
            ["--crate-name=probe", "--emit=metadata", "-C", "opt-level=3"].map(String::from);
        assert!(!has_metadata_option(&probe));
        assert!(!has_metadata_option(&["metadata=0123".to_owned()]));
    }

    #[test]
    fn finds_the_crate_name_in_either_form() {
        let separate: Vec<String> = [
            "--edition=2021",
            "--crate-name",
            "lore_base",
            "--crate-type",
            "lib",
        ]
        .map(String::from)
        .into();
        assert_eq!(crate_name(&separate).as_deref(), Some("lore_base"));
        assert_eq!(
            crate_name(&["--crate-name=lore".to_owned()]).as_deref(),
            Some("lore")
        );
        assert_eq!(crate_name(&["-vV".to_owned()]), None);
    }

    /// A directory of the test's own under the system's temporary directory, removed on drop.
    struct ScratchDirectory(PathBuf);

    impl ScratchDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("lore-crate-flags-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create the scratch directory");
            Self(path)
        }
    }

    impl Drop for ScratchDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn expands_argument_files() {
        let scratch = ScratchDirectory::new("arguments");
        let path = scratch.0.join("arguments");
        std::fs::write(&path, "--crate-name\nlore_io\n--crate-type\nlib\n")
            .expect("write the argument file");
        let expanded = expand_argument_files(&[
            OsString::from("-O"),
            OsString::from(format!("@{}", path.display())),
        ]);
        assert_eq!(
            expanded,
            ["-O", "--crate-name", "lore_io", "--crate-type", "lib"]
        );
    }

    #[test]
    fn recognizes_its_own_executable() {
        let scratch = ScratchDirectory::new("executable");
        let this = scratch.0.join("sccache");
        let other = scratch.0.join("rustc");
        for path in [&this, &other] {
            std::fs::write(path, "").expect("write an executable");
        }
        let this = std::fs::canonicalize(&this).expect("canonicalize");
        assert!(names_this_executable(this.as_os_str(), &this));
        assert!(names_this_executable(
            scratch.0.join(".").join("sccache").as_os_str(),
            &this
        ));
        assert!(!names_this_executable(other.as_os_str(), &this));
        assert!(!names_this_executable(OsStr::new("rustc"), &this));
        #[cfg(unix)]
        {
            let link = scratch.0.join("link");
            std::os::unix::fs::symlink(&this, &link).expect("link to the executable");
            assert!(names_this_executable(link.as_os_str(), &this));
        }
    }

    #[test]
    fn only_members_are_member_directories() {
        let scratch = ScratchDirectory::new("members");
        let root = &scratch.0;
        for directory in ["a", "a/nested", "b/tests", "vendor/c", "outside"] {
            std::fs::create_dir_all(root.join(directory)).expect("create a package directory");
        }
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b/tests\"]\n\n[patch.crates-io]\nc = { path = \"vendor/c\" }\n",
        )
        .expect("write the manifest");
        assert!(is_member_directory(root, &root.join("a")));
        assert!(is_member_directory(root, &root.join("b/tests")));
        assert!(is_member_directory(root, &root.join("a/../a")));
        assert!(!is_member_directory(root, &root.join("vendor/c")));
        assert!(!is_member_directory(root, &root.join("a/nested")));
        assert!(!is_member_directory(root, &root.join("b")));
        assert!(!is_member_directory(root, &root.join("outside")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("a"), root.join("link"))
                .expect("link to a member");
            assert!(is_member_directory(root, &root.join("link")));
        }
    }

    #[test]
    fn a_directory_outside_the_root_is_no_member_without_a_manifest_read() {
        let scratch = ScratchDirectory::new("outside-root");
        let root = scratch.0.join("root");
        let registry = scratch.0.join("registry");
        for directory in [&root, &registry] {
            std::fs::create_dir_all(directory).expect("create a directory");
        }
        assert!(!is_member_directory(&root, &registry));
    }
}
