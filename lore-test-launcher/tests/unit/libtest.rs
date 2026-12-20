// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of reading libtest's output.

use std::io::BufReader;
use std::io::Read;

use lore_test_launcher::libtest::Counts;
use lore_test_launcher::libtest::MAX_FAILED_NAMES;
use lore_test_launcher::libtest::MAX_LINE;
use lore_test_launcher::libtest::Outcome;
use lore_test_launcher::libtest::OutputReader;
use lore_test_launcher::libtest::count_listed_tests;
use lore_test_launcher::libtest::parse_result_line;

const FAILED_OUTPUT: &str = "
running 4 tests
test a ... ok
test b ... ok
test c ... ignored
test mod_d::d ... FAILED
test mod_d::e ... FAILED

failures:

---- mod_d::d stdout ----

thread 'mod_d::d' panicked at t.rs:4:18:
boom

---- mod_d::e stdout ----
the child's output:
failures:
    not::this::one

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s


failures:
    mod_d::d
    mod_d::e

test result: FAILED. 2 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

";

/// The outcome the reader takes from `output`.
fn read_output(output: &str) -> Outcome {
    let mut reader = OutputReader::default();
    reader.read(output.as_bytes()).unwrap();
    reader.finish()
}

/// The listing counts benchmarks with the tests, since `cargo test` runs each once as a test, so
/// a binary that lists only benchmarks runs.
#[test]
fn listed_tests_count_tests_and_benchmarks() {
    let listing = "a: test\nmod_b::b: test\r\nbench_c: benchmark\n\n";
    assert_eq!(count_listed_tests(listing.as_bytes()).unwrap(), 3);
    let benchmarks_only = "bench_c: benchmark\nbench_d: benchmark\n";
    assert_eq!(count_listed_tests(benchmarks_only.as_bytes()).unwrap(), 2);
    assert_eq!(count_listed_tests(&b""[..]).unwrap(), 0);
}

#[test]
fn result_line_counts() {
    let line = "test result: ok. 141 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    assert_eq!(
        parse_result_line(line),
        Some(Counts {
            passed: 141,
            failed: 0,
            ignored: 1
        })
    );
    assert_eq!(parse_result_line("running 4 tests"), None);
}

#[test]
fn human_output_names_the_failed_tests_of_the_last_list() {
    let outcome = read_output(FAILED_OUTPUT);
    assert_eq!(
        outcome.counts,
        Some(Counts {
            passed: 2,
            failed: 2,
            ignored: 1
        })
    );
    assert_eq!(outcome.failed, ["mod_d::d", "mod_d::e"]);
    assert_eq!(outcome.failed_not_kept, 0);
}

#[test]
fn human_output_of_a_passing_run_has_no_failures() {
    let outcome = read_output(
        "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    );
    assert_eq!(outcome.counts.map(|counts| counts.passed), Some(1));
    assert!(outcome.failed.is_empty());
}

#[test]
fn output_without_a_result_line_has_no_counts() {
    let outcome = read_output("");
    assert_eq!(outcome.counts, None);
    assert!(outcome.failed.is_empty());
    let outcome = read_output("thread 'main' panicked\nfailures:\n    a\n");
    assert_eq!(outcome.counts, None);
    assert!(outcome.failed.is_empty());
}

/// Copying the output writes every byte of it, a line longer than the reader reads included,
/// and reads the outcome as it goes.
#[test]
fn copying_the_output_writes_it_whole_and_reads_its_outcome() {
    let output = format!("{}\r\n{FAILED_OUTPUT}", "x".repeat(3 * MAX_LINE));
    let mut copy = Vec::new();
    let mut reader = OutputReader::default();
    reader.copy(output.as_bytes(), &mut copy).unwrap();
    assert_eq!(copy, output.as_bytes());
    assert_eq!(reader.finish().failed, ["mod_d::d", "mod_d::e"]);
}

/// Output far larger than the reader keeps, with a line of 16 MiB in a captured output's list of
/// failures and more failed tests than the reader names, is read right, and the reader holds
/// a bounded number of bytes. Its buffers never shrink, so what it holds once done bounds what
/// it held while reading.
#[test]
fn output_far_larger_than_the_reader_keeps_is_read_in_bounded_memory() {
    let failing = MAX_FAILED_NAMES + 10;
    let mut list = String::from("\nfailures:\n");
    for test in 0..failing {
        list.push_str(&format!("    mod_t::test_{test}\n"));
    }
    list.push_str(&format!(
        "\ntest result: FAILED. 3 passed; {failing} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
    ));
    let captured: &[u8] =
        b"running many tests\n\nfailures:\n\n---- mod_t::test_0 stdout ----\nfailures:\n    ";
    let output = captured
        .chain(std::io::repeat(b'x').take(16 << 20))
        .chain(std::io::repeat(b'\n').take(1 << 18))
        .chain(list.as_bytes());
    let mut reader = OutputReader::default();
    reader.read(BufReader::new(output)).unwrap();
    let retained = reader.retained_bytes();
    assert!(retained < 1 << 20, "the reader holds {retained} bytes");
    let outcome = reader.finish();
    assert_eq!(
        outcome.counts,
        Some(Counts {
            passed: 3,
            failed: u64::try_from(failing).unwrap(),
            ignored: 0
        })
    );
    assert_eq!(outcome.failed.len(), MAX_FAILED_NAMES);
    assert_eq!(outcome.failed[0], "mod_t::test_0");
    assert_eq!(
        outcome.failed[MAX_FAILED_NAMES - 1],
        format!("mod_t::test_{}", MAX_FAILED_NAMES - 1)
    );
    assert_eq!(outcome.failed_not_kept, 10);
}
