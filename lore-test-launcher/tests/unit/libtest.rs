// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of reading libtest's output.

use std::io::BufReader;
use std::io::Read;

use lore_test_launcher::libtest::Counts;
use lore_test_launcher::libtest::MAX_FAILED_NAMES;
use lore_test_launcher::libtest::MAX_LINE;
use lore_test_launcher::libtest::OUTPUT_READ_PER_WAKE;
use lore_test_launcher::libtest::Outcome;
use lore_test_launcher::libtest::OutputReader;
use lore_test_launcher::libtest::ResultTimes;
use lore_test_launcher::libtest::RunTimes;
use lore_test_launcher::libtest::TimedOutput;
use lore_test_launcher::libtest::copy_output;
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

/// The busy thread-seconds and the tail of `times` for a binary that ran `wall` seconds.
fn busy_and_tail(times: &ResultTimes, wall: f64) -> Option<(f64, f64)> {
    times.run_times(wall).map(|run| (run.busy, run.tail))
}

/// Reads each of `lines`, with its line break, at the time it holds.
fn times_of(threads: usize, lines: &[(&str, f64)]) -> ResultTimes {
    let mut times = ResultTimes::new(threads);
    for (line, at) in lines {
        times.read(format!("{line}\n").as_bytes(), *at);
    }
    times
}

/// Two threads and four tests: `c` starts as `a` ends at 1 s and `d` as `b` ends at 2 s, so the
/// threads ran 3 + 9 thread-seconds, the last of them from 2 s, when `d` started, to 9 s.
#[test]
fn busy_thread_seconds_are_the_last_ends_and_the_tail_runs_from_the_last_start() {
    let times = times_of(
        2,
        &[
            ("running 4 tests", 0.0),
            ("test a ... ok", 1.0),
            ("test b ... FAILED", 2.0),
            ("test c ... ok", 3.0),
            ("test d ... ok", 9.0),
            ("", 9.0),
            (
                "test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 9.00s",
                9.0,
            ),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((12.0, 7.0)));
}

#[test]
fn with_no_more_tests_than_threads_every_test_starts_at_once() {
    let times = times_of(8, &[("test a ... ok", 1.0), ("test b ... ok", 5.0)]);
    assert_eq!(busy_and_tail(&times, 100.0), Some((6.0, 5.0)));
}

/// `--test-threads` takes any number, so the times keep room only for the result lines they read.
#[test]
fn a_binary_run_with_the_most_threads_is_timed() {
    let times = times_of(
        usize::MAX,
        &[("test a ... ok", 1.0), ("test b ... ok", 5.0)],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((6.0, 5.0)));
}

/// An ignored test takes no thread, and libtest's note on a test running for over 60 seconds, the
/// result line and a test's output are no result lines.
#[test]
fn only_the_result_lines_of_tests_that_ran_are_timed() {
    let times = times_of(
        1,
        &[
            ("test skipped ... ignored", 0.0),
            ("test skipped_too ... ignored, slow", 0.0),
            ("test a ... ok", 2.0),
            ("test long has been running for over 60 seconds", 62.0),
            ("test long ... ok", 70.0),
            ("---- test b ... ok ----", 70.0),
            (
                "test result: ok. 2 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 70.00s",
                70.0,
            ),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((70.0, 68.0)));
}

#[test]
fn a_result_line_split_across_reads_is_timed_at_its_line_break() {
    let mut times = ResultTimes::new(1);
    times.read(b"test a ... ", 1.0);
    times.read(b"ok\r", 2.0);
    times.read(b"\ntest b", 3.0);
    assert_eq!(busy_and_tail(&times, 100.0), Some((3.0, 3.0)));
}

#[test]
fn a_line_longer_than_the_bound_is_no_result_line() {
    let long_name = "x".repeat(MAX_LINE);
    let times = times_of(
        1,
        &[
            (&format!("test {long_name} ... ok"), 1.0),
            ("test b ... ok", 4.0),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((4.0, 4.0)));
}

#[test]
fn no_result_line_has_no_busy_thread_seconds() {
    let times = times_of(4, &[("running 0 tests", 0.0), ("....", 1.0)]);
    assert_eq!(busy_and_tail(&times, 100.0), None);
}

/// The captured output of a failed test, printed under `failures:` once every test has ended, may
/// hold lines that read as result lines.
#[test]
fn lines_after_the_failures_heading_are_not_timed() {
    let times = times_of(
        1,
        &[
            ("test a ... FAILED", 2.0),
            ("", 2.0),
            ("failures:", 2.0),
            ("test inner ... ok", 2.5),
            (
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2.50s",
                2.5,
            ),
            ("test late ... ok", 3.0),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((2.0, 2.0)));
}

#[test]
fn a_result_line_with_its_report_time_is_timed() {
    let times = times_of(
        1,
        &[
            ("test a ... ok <0.012s>", 1.0),
            ("test b ... FAILED <2.500s>", 4.0),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((4.0, 3.0)));
}

#[test]
fn the_result_line_of_a_test_past_its_time_limit_is_timed() {
    let times = times_of(
        1,
        &[
            ("test a ... FAILED (time limit exceeded) <0.700s>", 1.0),
            ("test b ... FAILED (time limit exceeded)", 4.0),
        ],
    );
    assert_eq!(busy_and_tail(&times, 100.0), Some((4.0, 3.0)));
}

/// A line the launcher reads after the binary ended counts as read at its end.
#[test]
fn a_line_read_after_the_binary_ended_counts_at_its_end() {
    let times = times_of(2, &[("test a ... ok", 1.0), ("test b ... ok", 6.0)]);
    assert_eq!(busy_and_tail(&times, 5.0), Some((6.0, 5.0)));
}

/// Two threads, and tests `a` to `d` ending at 1, 2, 2.5 and 9 s: `d` started at 2 s, so the tail
/// is 7 s, and only the thread that ran `d` was still running more than a tenth of it after.
#[test]
fn a_thread_still_running_past_a_tenth_of_the_tail_ran_a_long_test() {
    let times = times_of(
        2,
        &[
            ("test a ... ok", 1.0),
            ("test b ... ok", 2.0),
            ("test c ... ok", 2.5),
            ("test d ... ok", 9.0),
        ],
    );
    assert_eq!(
        times.run_times(100.0),
        Some(RunTimes {
            busy: 11.5,
            tail: 7.0,
            long: 1,
            spread: 4.5,
        })
    );
}

#[test]
fn the_times_end_at_the_first_failures_heading() {
    let mut times = ResultTimes::new(1);
    assert!(!times.ended());
    times.read(b"test a ... FAILED\n\nfailures:\n", 1.0);
    assert!(times.ended());
}

/// A reader that gives `first` and then fails.
struct FailingAfter {
    first: Option<&'static [u8]>,
}

impl Read for FailingAfter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.first.take() {
            Some(first) => {
                buf[..first.len()].copy_from_slice(first);
                Ok(first.len())
            }
            None => Err(std::io::Error::other("the output cannot be read")),
        }
    }
}

/// The lines after a failed read are not read, so the times of the lines before it would
/// understate the run: a failed read leaves none.
#[test]
fn a_failed_read_of_the_output_leaves_no_times() {
    let mut output = TimedOutput::new(
        FailingAfter {
            first: Some(b"test a ... ok\n"),
        },
        1,
    );
    let counts = Counts {
        passed: 1,
        failed: 0,
        ignored: 0,
    };
    output.read(1.0, usize::MAX);
    assert_eq!(output.run_times(10.0, counts), None);
    output.read(2.0, usize::MAX);
    assert_eq!(output.run_times(10.0, counts), None);
}

/// A read of the output that fails after its summary line leaves the outcome the lines before it
/// give, but no counts for the times, since the lines not read may change them; a read that works
/// gives both, and copies the output whole.
#[test]
fn a_failed_read_of_the_output_as_it_is_copied_leaves_no_counts() {
    let output = b"test a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
    let counts = Counts {
        passed: 1,
        failed: 0,
        ignored: 0,
    };
    let mut copied = Vec::new();
    let (outcome, read_counts, read) = copy_output(&output[..], &mut copied);
    assert!(read.is_ok());
    assert_eq!(outcome.counts, Some(counts));
    assert_eq!(read_counts, Some(counts));
    assert_eq!(copied, output);

    let (outcome, read_counts, read) = copy_output(
        FailingAfter {
            first: Some(output),
        },
        std::io::sink(),
    );
    assert!(read.is_err());
    assert_eq!(outcome.counts, Some(counts));
    assert_eq!(read_counts, None);
}

/// A reader of `inner` that counts the bytes it read in `read`.
struct Counted<'a> {
    inner: std::io::Cursor<Vec<u8>>,
    read: &'a std::cell::Cell<usize>,
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.read.set(self.read.get() + read);
        Ok(read)
    }
}

/// Each wake reads at most [`OUTPUT_READ_PER_WAKE`] bytes, and a result line past it is timed at
/// the wake that reads it; the reading ends at the binary's result line.
#[test]
fn output_past_the_read_bound_is_read_at_the_next_wake() {
    let filler = format!("{}\n", "x".repeat(99)).repeat(OUTPUT_READ_PER_WAKE / 100 + 1);
    let text = format!(
        "running 2 tests\ntest a ... ok\n{filler}test b ... ok\n\n\
         test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n{filler}"
    );
    let result_end = text.find("filtered out\n").unwrap() + "filtered out\n".len();
    let read = std::cell::Cell::new(0);
    let mut output = TimedOutput::new(
        Counted {
            inner: std::io::Cursor::new(text.into_bytes()),
            read: &read,
        },
        1,
    );
    output.read(1.0, OUTPUT_READ_PER_WAKE);
    assert_eq!(read.get(), OUTPUT_READ_PER_WAKE);
    output.read(2.0, OUTPUT_READ_PER_WAKE);
    output.read(3.0, OUTPUT_READ_PER_WAKE);
    let counts = Counts {
        passed: 2,
        failed: 0,
        ignored: 0,
    };
    let times = output.run_times(10.0, counts).unwrap();
    assert_eq!((times.busy, times.tail), (2.0, 1.0));
    assert!(read.get() < result_end + 8192, "{}", read.get());
}

/// A run whose result line counts a test that passed or failed for which no result line was read,
/// here one longer than [`MAX_LINE`], has no times: the line not read would have changed them.
#[test]
fn a_run_with_a_test_result_line_not_read_has_no_times() {
    let long_name = "x".repeat(MAX_LINE);
    let text = format!(
        "running 2 tests\ntest {long_name} ... ok\ntest b ... FAILED\n\nfailures:\n\n\
         test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
    );
    let mut output = TimedOutput::new(std::io::Cursor::new(text.clone().into_bytes()), 1);
    output.read(4.0, usize::MAX);
    let counts = read_output(&text).counts.unwrap();
    assert_eq!(
        counts,
        Counts {
            passed: 1,
            failed: 1,
            ignored: 0,
        }
    );
    assert_eq!(output.run_times(10.0, counts), None);
    let one_fewer = Counts {
        passed: 0,
        ..counts
    };
    assert!(output.run_times(10.0, one_fewer).is_some());
}

/// The count of tests' result lines read is every line, not only those whose times are kept: a run
/// of more tests than threads keeps its times where its result line counts them all.
#[test]
fn a_run_of_more_tests_than_threads_has_times_where_its_result_line_counts_every_test() {
    let text = format!(
        "running 5 tests\n{}\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        (1..=5)
            .map(|test| format!("test t{test} ... ok\n"))
            .collect::<String>()
    );
    let mut output = TimedOutput::new(std::io::Cursor::new(text.into_bytes()), 1);
    output.read(5.0, usize::MAX);
    let five = Counts {
        passed: 5,
        failed: 0,
        ignored: 0,
    };
    assert!(output.run_times(10.0, five).is_some());
    let four = Counts { passed: 4, ..five };
    assert_eq!(output.run_times(10.0, four), None);
}

#[test]
fn counts_too_large_to_add_leave_no_times() {
    let mut output = TimedOutput::new(std::io::Cursor::new(b"test a ... ok\n".to_vec()), 1);
    output.read(1.0, usize::MAX);
    let counts = Counts {
        passed: u64::MAX,
        failed: 1,
        ignored: 0,
    };
    assert_eq!(output.run_times(10.0, counts), None);
}
