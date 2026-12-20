// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the target name and key, the rerun command and the doc test command.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;

use lore_base::test_util::TempDir;
use lore_test_launcher::target::DOC_TEST_BIN_VAR;
use lore_test_launcher::target::binary_key;
use lore_test_launcher::target::doc_test_command;
use lore_test_launcher::target::output_file_name;
use lore_test_launcher::target::rerun_command;
use lore_test_launcher::target::target_name;

#[test]
fn target_name_strips_the_hash_on_unix() {
    assert_eq!(target_name("unit-0123456789abcdef"), "unit");
    assert_eq!(target_name("lore_base-5f2a9c3e1b7d4a60"), "lore_base");
}

#[test]
fn target_name_strips_the_hash_and_exe_on_windows() {
    assert_eq!(target_name("unit-0123456789abcdef.exe"), "unit");
    assert_eq!(target_name("standalone-0123ABCD.EXE"), "standalone");
}

#[test]
fn target_name_keeps_hyphens_inside_the_name() {
    assert_eq!(target_name("state-scenarios-0123abcd"), "state-scenarios");
    assert_eq!(
        target_name("state-scenarios-0123abcd.exe"),
        "state-scenarios"
    );
}

#[test]
fn target_name_keeps_a_name_without_a_hash() {
    assert_eq!(target_name("unit"), "unit");
    assert_eq!(target_name("unit.exe"), "unit");
    assert_eq!(target_name("race-orders"), "race-orders");
    assert_eq!(target_name("-0123"), "-0123");
    assert_eq!(target_name("unit-"), "unit-");
}

#[test]
fn key_and_output_file_name_name_the_package_and_target() {
    let key = binary_key("lore-base", "standalone");
    assert_eq!(key, "lore-base/standalone");
    assert_eq!(output_file_name(&key), "lore-base__standalone.out");
}

#[test]
fn a_doc_test_binary_runs_with_its_own_path_as_rustdoc_runs_it() {
    let exe = Path::new("/tmp/rustdoctestAb12/rust_out");
    let command = doc_test_command(exe, &[OsString::from("--test-threads=4")]);
    assert_eq!(command.get_program(), exe.as_os_str());
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        [OsStr::new("--test-threads=4")]
    );
    assert_eq!(
        command.get_envs().collect::<Vec<_>>(),
        [(OsStr::new(DOC_TEST_BIN_VAR), Some(exe.as_os_str()))]
    );
}

#[test]
fn rerun_command_selects_the_library_or_the_test_target() {
    let package = TempDir::new("lore-test-launcher-rerun-");
    std::fs::create_dir_all(package.child("tests").join("unit")).unwrap();
    std::fs::write(package.child("tests").join("unit").join("main.rs"), "").unwrap();
    std::fs::write(package.child("tests").join("single.rs"), "").unwrap();
    std::fs::write(
        package.child("Cargo.toml"),
        "[package]\nname = \"lore-x\"\n\n[[test]]\nname = \"unit_stage\"\npath = \"tests/unit/main_stage.rs\"\n",
    )
    .unwrap();
    let dir = Some(package.path());
    let rerun = |target| rerun_command("lore-x", target, dir, &[], "a::b");
    assert_eq!(
        rerun("lore_x"),
        "cargo unit -p lore-x --lib -- a::b --exact"
    );
    assert_eq!(
        rerun("unit"),
        "cargo unit -p lore-x --test unit -- a::b --exact"
    );
    assert_eq!(
        rerun("single"),
        "cargo unit -p lore-x --test single -- a::b --exact"
    );
    assert_eq!(
        rerun("unit_stage"),
        "cargo unit -p lore-x --test unit_stage -- a::b --exact"
    );
    assert_eq!(rerun("lore_tool"), "cargo unit -p lore-x -- a::b --exact");
    assert_eq!(
        rerun_command("lore-x", "unit", None, &[], "a::b"),
        "cargo unit -p lore-x -- a::b --exact"
    );
}

#[test]
fn rerun_command_keeps_the_runs_options() {
    let options = ["--features", "state-stress", "--", "--ignored"].map(String::from);
    assert_eq!(
        rerun_command("lore-x", "lore_tool", None, &options, "a::b"),
        "cargo unit -p lore-x --features state-stress -- a::b --exact --ignored"
    );
}
