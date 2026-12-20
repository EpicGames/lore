// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of what the launcher reads from the forwarded arguments, and the arguments it builds.

use std::ffi::OsString;

use lore_test_launcher::args::ArgError;
use lore_test_launcher::args::declares_test_target;
use lore_test_launcher::args::has_flag;
use lore_test_launcher::args::listing_args;
use lore_test_launcher::args::metadata_args;
use lore_test_launcher::args::parse_host_triple;
use lore_test_launcher::args::passes_through;
use lore_test_launcher::args::profile_dir_name;
use lore_test_launcher::args::rerun_options;
use lore_test_launcher::args::runner_config;
use lore_test_launcher::args::runs_every_test;
use lore_test_launcher::args::split_at_separator;
use lore_test_launcher::args::targets;
use lore_test_launcher::args::test_threads;
use lore_test_launcher::args::with_test_threads;
use lore_test_launcher::args::without_conflicting_release;

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[test]
fn split_at_the_first_separator() {
    let args = os(&[
        "--release",
        "-p",
        "lore-base",
        "name",
        "--",
        "--exact",
        "--",
        "x",
    ]);
    let (cargo, libtest) = split_at_separator(&args);
    assert_eq!(cargo, os(&["--release", "-p", "lore-base", "name"]));
    assert_eq!(libtest, os(&["--exact", "--", "x"]));
}

#[test]
fn split_without_separator_has_no_libtest_args() {
    let args = os(&["--release", "-p", "lore-base"]);
    let (cargo, libtest) = split_at_separator(&args);
    assert_eq!(cargo, args);
    assert!(libtest.is_empty());
}

#[test]
fn pass_through_cases() {
    let none = os(&[]);
    assert!(passes_through(&os(&["--release", "--no-run"]), &none));
    assert!(passes_through(&os(&["--doc"]), &none));
    assert!(passes_through(&os(&["-h"]), &none));
    assert!(passes_through(&os(&["--help"]), &none));
    assert!(passes_through(&none, &os(&["--list"])));
    assert!(passes_through(&none, &os(&["--exact", "--help"])));
    assert!(!passes_through(
        &os(&["--release", "-p", "lore-base", "doc"]),
        &os(&["--nocapture"])
    ));
    assert!(!passes_through(&none, &os(&["--no-run"])));
    assert!(passes_through(&none, &os(&["--format", "json"])));
    assert!(passes_through(&none, &os(&["--format=invalid"])));
    assert!(!passes_through(&none, &os(&["--", "--format=json"])));
    assert!(passes_through(&os(&["--message-format", "short"]), &none));
    assert!(passes_through(&os(&["--message-format=json"]), &none));
    assert!(!passes_through(&os(&["--message-formats"]), &none));
    assert!(!passes_through(&none, &os(&["--message-format=json"])));
}

/// A run with libtest's `--logfile` is a plain `cargo test`, which runs its binaries one at a
/// time, so they don't write over each other's log in the one file it names.
#[test]
fn a_run_with_a_logfile_passes_through_in_both_forms() {
    let none = os(&[]);
    assert!(passes_through(&none, &os(&["--logfile", "unit.log"])));
    assert!(passes_through(
        &none,
        &os(&["--exact", "--logfile=unit.log"])
    ));
    assert!(!passes_through(&none, &os(&["--", "--logfile=unit.log"])));
    assert!(!passes_through(&os(&["--logfile=unit.log"]), &none));
}

#[test]
fn the_profile_directory_is_named_as_cargo_names_it() {
    for (args, dir) in [
        (&[][..], "debug"),
        (&["--release"][..], "release"),
        (&["-r"][..], "release"),
        (&["--profile", "dev"][..], "debug"),
        (&["--profile=test"][..], "debug"),
        (&["--profile", "release"][..], "release"),
        (&["--profile=bench"][..], "release"),
        (&["--profile", "fast-test"][..], "fast-test"),
        (&["--release", "--profile=custom"][..], "custom"),
        (&["--profile", "dev", "--profile", "release"][..], "release"),
    ] {
        assert_eq!(profile_dir_name(&os(args)), dir, "{args:?}");
    }
}

#[test]
fn metadata_takes_the_options_that_decide_the_workspace_and_its_target_directory() {
    let (kept, target_dir) = metadata_args(&os(&[
        "--release",
        "-p",
        "--locked",
        "--manifest-path",
        "w/Cargo.toml",
        "--config=build.target-dir=\"t\"",
        "--config",
        "c.toml",
        "-Z",
        "build-dir-new-layout",
        "-Zunstable-options",
        "--features",
        "--offline",
        "--frozen",
        "--offline",
        "name",
        "--target-dir",
        "out",
    ]));
    assert_eq!(
        kept,
        os(&[
            "--manifest-path",
            "w/Cargo.toml",
            "--config=build.target-dir=\"t\"",
            "--config",
            "c.toml",
            "-Z",
            "build-dir-new-layout",
            "-Zunstable-options",
            "--frozen",
            "--offline",
        ])
    );
    assert_eq!(target_dir, Some(OsString::from("out")));
    let (kept, target_dir) = metadata_args(&os(&["--target-dir=a", "--manifest-path=m"]));
    assert_eq!(kept, os(&["--manifest-path=m"]));
    assert_eq!(target_dir, Some(OsString::from("a")));
    assert_eq!(
        metadata_args(&os(&["--release", "name"])),
        (Vec::new(), None)
    );
}

#[test]
fn has_flag_matches_whole_arguments() {
    assert!(has_flag(
        &os(&["--release", "--no-fail-fast"]),
        "--no-fail-fast"
    ));
    assert!(!has_flag(
        &os(&["--release", "--no-fail-fast-x"]),
        "--no-fail-fast"
    ));
}

#[test]
fn targets_in_both_forms() {
    let args = os(&[
        "--target",
        "x86_64-pc-windows-msvc",
        "--target-dir",
        "t",
        "--target=aarch64-apple-darwin",
    ]);
    assert_eq!(
        targets(&args).unwrap(),
        ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    );
    assert!(
        targets(&os(&["--target-dir=t", "-p", "x"]))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_threads_in_both_forms() {
    assert_eq!(
        test_threads(&os(&["--test-threads", "3"])).unwrap(),
        Some(3)
    );
    assert_eq!(
        test_threads(&os(&["--exact", "--test-threads=5"])).unwrap(),
        Some(5)
    );
    assert_eq!(
        test_threads(&os(&["--test-threads=2", "--test-threads=7"])).unwrap(),
        Some(7)
    );
    assert_eq!(test_threads(&os(&["--exact"])).unwrap(), None);
}

#[test]
fn test_threads_rejects_what_is_not_a_positive_number() {
    assert_eq!(
        test_threads(&os(&["--test-threads=0"])),
        Err(ArgError::TestThreads(OsString::from("0")))
    );
    assert_eq!(
        test_threads(&os(&["--test-threads", "many"])),
        Err(ArgError::TestThreads(OsString::from("many")))
    );
}

#[test]
fn listing_args_keep_the_filters() {
    let recorded = os(&["name", "--exact", "--skip", "slow", "--nocapture"]);
    assert_eq!(
        listing_args(&recorded),
        os(&[
            "--list",
            "--format",
            "terse",
            "name",
            "--exact",
            "--skip",
            "slow",
            "--nocapture"
        ])
    );
}

/// A recorded option given without its value, as a last `--skip`, takes none of the launcher's
/// options as its value, so libtest refuses it.
#[test]
fn a_recorded_option_without_its_value_comes_after_the_launchers_options() {
    let recorded = os(&["--skip"]);
    assert_eq!(
        listing_args(&recorded),
        os(&["--list", "--format", "terse", "--skip"])
    );
    assert_eq!(
        with_test_threads(&recorded, 3),
        os(&["--test-threads=3", "--skip"])
    );
}

#[test]
fn host_triple_from_rustc_version() {
    let output = "rustc 1.99.1 (abc 2026-08-27)\nbinary: rustc\nhost: x86_64-unknown-linux-gnu\nrelease: 1.99.1\n";
    assert_eq!(parse_host_triple(output), Some("x86_64-unknown-linux-gnu"));
    assert_eq!(
        parse_host_triple("rustc 1.99.1\r\nhost: x86_64-pc-windows-msvc\r\n"),
        Some("x86_64-pc-windows-msvc")
    );
    assert_eq!(parse_host_triple("rustc 1.99.1\n"), None);
}

#[test]
fn runner_config_escapes_windows_backslashes() {
    assert_eq!(
        runner_config(
            "x86_64-pc-windows-msvc",
            r"C:\work\target\release\lore-test-launcher.exe",
            "__record",
        ),
        r#"target."x86_64-pc-windows-msvc".runner=["C:\\work\\target\\release\\lore-test-launcher.exe", "__record"]"#
    );
}

#[test]
fn runner_config_holds_quotes_and_line_breaks() {
    assert_eq!(
        runner_config(
            "x86_64-unknown-linux-gnu",
            "/home/o'brien/\"x\"\n",
            "__record"
        ),
        r#"target."x86_64-unknown-linux-gnu".runner=["/home/o'brien/\"x\"\u000A", "__record"]"#
    );
}

#[test]
fn a_test_target_is_found_in_its_table_only() {
    let manifest = "[package]\nname = \"unit_stage\"\n\n[[bin]]\nname = \"unit_fs\"\n\n[[test]]\nname = \"unit_dirty\"\npath = \"tests/unit/main_dirty.rs\"\n\n[lints]\n";
    assert!(declares_test_target(manifest, "unit_dirty"));
    assert!(!declares_test_target(manifest, "unit_stage"));
    assert!(!declares_test_target(manifest, "unit_fs"));
    assert!(!declares_test_target(manifest, "unit"));
}

#[test]
fn only_a_run_without_selecting_options_runs_every_test() {
    for every in [
        &[][..],
        &["--nocapture"],
        &["--test-threads", "4", "--format", "terse"],
        &[
            "--test-threads=4",
            "--color",
            "never",
            "-Z",
            "unstable-options",
        ],
    ] {
        assert!(runs_every_test(&os(every)), "{every:?}");
    }
    for some in [
        &["path::new"][..],
        &["--nocapture", "path::new"],
        &["--skip", "slow"],
        &["--skip=slow"],
        &["--exact"],
        &["--ignored"],
        &["--include-ignored"],
        &["--test-threads", "4", "name"],
    ] {
        assert!(!runs_every_test(&os(some)), "{some:?}");
    }
}

#[test]
fn a_repeated_release_and_one_beside_a_profile_are_dropped_from_cargo_arguments_only() {
    assert_eq!(
        without_conflicting_release(&os(&[
            "--release",
            "-p",
            "x",
            "--release",
            "-r",
            "--",
            "-r"
        ])),
        os(&["--release", "-p", "x", "--", "-r"])
    );
    assert_eq!(
        without_conflicting_release(&os(&["--release", "name"])),
        os(&["--release", "name"])
    );
    assert_eq!(
        without_conflicting_release(&os(&["--release", "--"])),
        os(&["--release", "--"])
    );
    assert_eq!(
        without_conflicting_release(&os(&["--release", "--profile", "release-lto", "--", "-r"])),
        os(&["--profile", "release-lto", "--", "-r"])
    );
    assert_eq!(
        without_conflicting_release(&os(&["-r", "--profile=custom", "--release"])),
        os(&["--profile=custom"])
    );
}

#[test]
fn the_variables_cargo_run_sets_for_the_launcher_are_recognized_and_no_others() {
    use lore_test_launcher::args::is_cargo_run_variable;
    for name in [
        "CARGO_MANIFEST_DIR",
        "CARGO_MANIFEST_PATH",
        "CARGO_PKG_NAME",
        "CARGO_CRATE_NAME",
        "OUT_DIR",
    ] {
        assert!(is_cargo_run_variable(std::ffi::OsStr::new(name)), "{name}");
    }
    for name in [
        "CARGO",
        "CARGO_HOME",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_JOBS",
        "RUST_TEST_THREADS",
    ] {
        assert!(!is_cargo_run_variable(std::ffi::OsStr::new(name)), "{name}");
    }
}

#[test]
fn rerun_options_drop_the_filter_and_the_selection_and_keep_the_rest() {
    assert_eq!(
        rerun_options(
            &os(&[
                "--release",
                "-p",
                "lore-revision",
                "--package=lore",
                "--features",
                "state-stress",
                "--test",
                "state_scenarios",
                "--workspace",
                "path::new",
                "--target-dir=/tmp/t",
                "-j",
                "4",
            ]),
            &os(&["--nocapture", "--ignored"]),
        ),
        [
            "--features",
            "state-stress",
            "--target-dir=/tmp/t",
            "-j",
            "4",
            "--",
            "--ignored"
        ]
    );
    assert!(rerun_options(&os(&["--release", "name"]), &os(&["--exact"])).is_empty());
}

/// Libtest takes every argument after its own `--` for a test name filter, so the launcher's
/// options go before it, and what follows it filters.
#[test]
fn libtest_options_go_before_its_delimiter_and_what_follows_it_filters() {
    let recorded = os(&["--exact", "--", "--name-like-an-option"]);
    assert_eq!(
        listing_args(&recorded),
        os(&[
            "--list",
            "--format",
            "terse",
            "--exact",
            "--",
            "--name-like-an-option"
        ])
    );
    assert_eq!(
        with_test_threads(&recorded, 3),
        os(&["--test-threads=3", "--exact", "--", "--name-like-an-option"])
    );
    assert_eq!(
        with_test_threads(&os(&["name"]), 3),
        os(&["--test-threads=3", "name"])
    );
    assert!(!runs_every_test(&os(&["--", "--format"])));
    assert!(runs_every_test(&os(&["--nocapture", "--"])));
    assert_eq!(
        test_threads(&os(&["--", "--test-threads=2"])).unwrap(),
        None
    );
    assert!(!passes_through(&[], &os(&["--", "--list"])));
}
