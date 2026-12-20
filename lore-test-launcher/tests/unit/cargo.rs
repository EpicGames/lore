// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the reading of cargo's messages and of `cargo metadata`.

use std::path::PathBuf;

use lore_test_launcher::cargo::Message;
use lore_test_launcher::cargo::parse_message;
use lore_test_launcher::cargo::target_directory;

/// A `compiler-artifact` message, as cargo prints it, of a target of `kind` built with the profile
/// of a test or not, whose executable is `executable`, a JSON value.
fn artifact(kind: &str, test: bool, executable: &str) -> String {
    format!(
        r#"{{"reason":"compiler-artifact","package_id":"path+file:///w/launched#0.1.0","manifest_path":"/w/launched/Cargo.toml","target":{{"kind":["{kind}"],"crate_types":["bin"],"name":"passing","src_path":"/w/launched/tests/passing.rs","edition":"2024","doc":false,"doctest":false,"test":true}},"profile":{{"opt_level":"0","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":{test}}},"features":[],"filenames":[],"executable":{executable},"fresh":true}}"#
    )
}

#[test]
fn a_test_binary_is_the_executable_of_an_artifact_of_a_tests_profile_wherever_it_is() {
    for exe in [
        "/w/target/debug/build/launched/65691c88cafc24a8/out/passing-65691c88cafc24a8",
        "/w/target/release/deps/passing-65691c88cafc24a8",
    ] {
        assert_eq!(
            parse_message(&artifact("test", true, &format!("\"{exe}\""))),
            Some(Message::TestBinary(PathBuf::from(exe)))
        );
    }
    assert_eq!(
        parse_message(&artifact(
            "lib",
            true,
            r#""C:\\w\\target\\debug\\build\\launched\\a7e8\\out\\launched-a7e8.exe""#
        )),
        Some(Message::TestBinary(PathBuf::from(
            r"C:\w\target\debug\build\launched\a7e8\out\launched-a7e8.exe"
        )))
    );
}

#[test]
fn an_artifact_without_a_tests_profile_or_an_executable_is_no_test_binary() {
    assert_eq!(
        parse_message(&artifact("bin", false, r#""/w/target/debug/launched""#)),
        Some(Message::Other)
    );
    assert_eq!(
        parse_message(&artifact("lib", false, "null")),
        Some(Message::Other)
    );
    assert_eq!(
        parse_message(&artifact("test", true, "null")),
        Some(Message::Other)
    );
}

#[test]
fn build_finished_says_whether_the_build_succeeded() {
    assert_eq!(
        parse_message("{\"reason\":\"build-finished\",\"success\":true}\n"),
        Some(Message::BuildFinished { success: true })
    );
    assert_eq!(
        parse_message(r#"{"reason":"build-finished","success":false}"#),
        Some(Message::BuildFinished { success: false })
    );
}

#[test]
fn another_message_is_other_and_a_line_of_output_is_no_message() {
    assert_eq!(
        parse_message(r#"{"reason":"build-script-executed","out_dir":"/w/out"}"#),
        Some(Message::Other)
    );
    for line in [
        "test src/lib.rs - two (line 1) ... ok\n",
        "\n",
        r#"{"success":true}"#,
        r#"{"reason":1}"#,
        "[1, 2]",
    ] {
        assert_eq!(parse_message(line), None, "{line:?}");
    }
}

#[test]
fn the_target_directory_is_that_of_cargo_metadata() {
    let metadata = r#"{"packages":[{"name":"launched","targets":[]}],"workspace_members":[],"target_directory":"/w/target","build_directory":"/w/build","version":1,"workspace_root":"/w"}"#;
    assert_eq!(target_directory(metadata), Some(PathBuf::from("/w/target")));
    assert_eq!(target_directory(r#"{"version":1}"#), None);
    assert_eq!(target_directory("error: could not find `Cargo.toml`"), None);
}
