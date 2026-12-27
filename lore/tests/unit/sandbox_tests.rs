// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
/// Asserted on what the library resolves rather than on the variable, since
/// a name that did not take effect is the failure worth catching.
#[test]
fn the_global_config_resolves_inside_the_sandbox() {
    let configured = std::env::var("LORE_GLOBAL_PATH").expect("the constructor names the sandbox");
    let resolved = lore_revision::global::get_global_config_dir()
        .expect("the global config directory resolves");

    assert!(
        resolved.starts_with(&configured),
        "the library resolved {}, outside the sandbox at {configured}",
        resolved.display()
    );
}

/// On the default name, the round trip in `remote::network` binds the socket
/// a developer's own service answers on.
#[test]
fn the_service_socket_is_this_processs_own() {
    assert_ne!(
        lore::remote::service_socket_name(),
        lore::remote::LORE_SERVICE_SOCKET_NAME,
        "the default socket is the one every service on the machine answers on"
    );
}

/// A new process of this binary removes its sandbox when it exits.
#[test]
fn a_test_process_removes_its_sandbox_when_it_exits() {
    let temp = lore_base::test_util::TempDir::new("lore-sandbox-exit-");
    run_in_a_new_process(temp.path(), None);
    assert_eq!(
        sandboxes_in(temp.path()),
        0,
        "the process removes its sandbox"
    );
}

/// A new process of this binary keeps its sandbox when `LORE_KEEP_TEST_DATA` is set.
#[test]
fn a_test_process_keeps_its_sandbox_when_test_data_is_kept() {
    let temp = lore_base::test_util::TempDir::new("lore-sandbox-keep-");
    run_in_a_new_process(temp.path(), Some("1"));
    assert_eq!(
        sandboxes_in(temp.path()),
        1,
        "the process keeps its sandbox"
    );
}

/// Runs one test of this binary in a new process whose temp directory is `temp`, with
/// `LORE_KEEP_TEST_DATA` set to `keep`, or unset where `keep` is `None`.
fn run_in_a_new_process(temp: &std::path::Path, keep: Option<&str>) {
    let mut command =
        std::process::Command::new(std::env::current_exe().expect("this test binary"));
    command
        .args([
            "sandbox_tests::the_service_socket_is_this_processs_own",
            "--exact",
        ])
        .env("TMPDIR", temp)
        .env("TMP", temp)
        .env("TEMP", temp);
    if let Some(value) = keep {
        command.env(lore_base::test_util::KEEP_TEST_DATA_VAR, value);
    } else {
        command.env_remove(lore_base::test_util::KEEP_TEST_DATA_VAR);
    }
    let output = lore_base::test_util::child::output_within(&mut command, NEW_PROCESS_ENDS_WITHIN);
    let Some(status) = output.status else {
        panic!(
            "the new process of this binary ends within {NEW_PROCESS_ENDS_WITHIN:?}: {}\n{}",
            output.stdout, output.stderr
        );
    };
    assert!(
        status.success() && output.stdout.contains("1 passed"),
        "the new process runs the test: {}\n{}",
        output.stdout,
        output.stderr
    );
}

/// How long a new process of this binary is given to run its one test: far longer than it takes,
/// so one that hasn't ended by then is stuck rather than slow.
const NEW_PROCESS_ENDS_WITHIN: std::time::Duration = std::time::Duration::from_secs(120);

/// How many sandboxes of test processes are left in `temp`.
fn sandboxes_in(temp: &std::path::Path) -> usize {
    std::fs::read_dir(temp)
        .expect("read the temp directory")
        .filter(|entry| {
            entry.as_ref().is_ok_and(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("lore-unit-tests-")
            })
        })
        .count()
}
