// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Reading what libtest, the standard test harness, prints: the test list, the result line and
//! the list of failed tests. A test binary's output is read a line at a time, as it comes, and
//! only what the launcher reports is kept of it, so the memory the reading takes does not grow
//! with what the binary prints.

use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;

/// The longest line, in bytes without its line break, read from a test binary's output. A longer
/// line is none of the lines of libtest that the launcher reads, and is read no further than
/// that; where the launcher prints the output, it still copies the line whole.
pub const MAX_LINE: usize = 4096;

/// The most names of failed tests kept of one binary's run; the others are counted
/// ([`Outcome::failed_not_kept`]).
pub const MAX_FAILED_NAMES: usize = 1000;

/// The counts of a test binary's run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
}

impl Counts {
    /// Adds the counts of `other` to these.
    pub fn add(&mut self, other: Counts) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.ignored += other.ignored;
    }
}

/// What a test binary's output says about its run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    /// The counts of the result line, when the output holds one.
    pub counts: Option<Counts>,
    /// The names of the failed tests, at most [`MAX_FAILED_NAMES`] of them.
    pub failed: Vec<String>,
    /// The number of failed tests the output names past those in `failed`.
    pub failed_not_kept: usize,
}

/// The number of tests and benchmarks in the output of `--list --format terse`, `listing`, read a
/// line at a time: the lines `<name>: test` and `<name>: benchmark`. Libtest runs each benchmark
/// once as a test where it runs without `--bench`, as under `cargo test`.
pub fn count_listed_tests(listing: impl BufRead) -> io::Result<usize> {
    let mut count = 0;
    let mut line = Vec::with_capacity(MAX_LINE + 1);
    for_each_line(listing, &mut line, |line| {
        if line.is_some_and(|line| line.ends_with(b": test") || line.ends_with(b": benchmark")) {
            count += 1;
        }
    })?;
    Ok(count)
}

/// The counts of libtest's result line, `test result: ok. 3 passed; 1 failed; 2 ignored; ...`.
pub fn parse_result_line(line: &str) -> Option<Counts> {
    let rest = line.trim().strip_prefix("test result: ")?;
    let (_status, counts) = rest.split_once(". ")?;
    let mut result = Counts::default();
    for part in counts.split(';') {
        let mut words = part.split_whitespace();
        let (Some(number), Some(label)) = (words.next(), words.next()) else {
            continue;
        };
        let Ok(number) = number.parse() else { continue };
        match label {
            "passed" => result.passed = number,
            "failed" => result.failed = number,
            "ignored" => result.ignored = number,
            _ => {}
        }
    }
    Some(result)
}

/// The names of failed tests that one `failures:` heading lists.
#[derive(Default)]
struct FailedList {
    names: Vec<String>,
    not_kept: usize,
}

impl FailedList {
    fn push(&mut self, name: &str) {
        if self.names.len() < MAX_FAILED_NAMES {
            self.names.push(name.to_owned());
        } else {
            self.not_kept += 1;
        }
    }

    fn retained_bytes(&self) -> usize {
        self.names.capacity() * std::mem::size_of::<String>()
            + self.names.iter().map(String::capacity).sum::<usize>()
    }
}

/// Reads libtest's human-readable output a line at a time: the counts of its last result line,
/// `test result: ok. 3 passed; 1 failed; 2 ignored; ...`, and the failed tests that the last
/// `failures:` heading before that line lists, one per line indented by four spaces right below
/// the heading.
///
/// Libtest prints the `failures:` heading twice: first over each failed test's captured output,
/// then over the list of their names. A test's captured output may itself hold such a heading or
/// a result line, which a later heading or result line replaces. The reader holds one line of at
/// most [`MAX_LINE`] bytes and at most [`MAX_FAILED_NAMES`] names of each of two lists, whatever
/// the size of the output.
pub struct OutputReader {
    /// The buffer each line is read into.
    line: Vec<u8>,
    counts: Option<Counts>,
    /// The names listed below the last heading.
    list: FailedList,
    /// Whether the lines read extend `list`: each line since its heading is a name.
    listing: bool,
    /// Whether a result line follows the heading of `list`, which then names the failed tests.
    list_has_result: bool,
    /// The list of the last heading that a result line follows, once a later heading has begun
    /// `list`.
    failed: FailedList,
}

impl Default for OutputReader {
    fn default() -> OutputReader {
        OutputReader {
            line: Vec::with_capacity(MAX_LINE + 1),
            counts: None,
            list: FailedList::default(),
            listing: false,
            list_has_result: false,
            failed: FailedList::default(),
        }
    }
}

impl OutputReader {
    /// Reads the output `input` to its end.
    pub fn read(&mut self, input: impl BufRead) -> io::Result<()> {
        let mut line = std::mem::take(&mut self.line);
        let read = for_each_line(input, &mut line, |line| self.read_line(line));
        self.line = line;
        read
    }

    /// Copies the output `input` to `output`, each byte once and in order, through a buffer of
    /// fixed size, and reads it ([`OutputReader::read`]) as it goes. A write to `output` that
    /// fails ends the copy, not the reading.
    pub fn copy(&mut self, input: impl Read, output: impl Write) -> io::Result<()> {
        self.read(BufReader::new(Tee {
            input,
            output,
            writing: true,
        }))
    }

    /// The bytes the reader holds: its line buffer and the names it keeps.
    pub fn retained_bytes(&self) -> usize {
        self.line.capacity() + self.list.retained_bytes() + self.failed.retained_bytes()
    }

    /// What the output read says about the run.
    pub fn finish(self) -> Outcome {
        let failed = if self.list_has_result {
            self.list
        } else {
            self.failed
        };
        Outcome {
            counts: self.counts,
            failed: failed.names,
            failed_not_kept: failed.not_kept,
        }
    }

    /// Reads one line, `None` for a line longer than [`MAX_LINE`].
    fn read_line(&mut self, line: Option<&[u8]>) {
        let Some(line) = line else {
            self.listing = false;
            return;
        };
        if line == b"failures:" {
            let list = std::mem::take(&mut self.list);
            if self.list_has_result {
                self.failed = list;
            }
            self.listing = true;
            self.list_has_result = false;
        } else if line.starts_with(b"test result: ") {
            self.counts = std::str::from_utf8(line).ok().and_then(parse_result_line);
            self.listing = false;
            self.list_has_result = true;
        } else if self.listing
            && let Some(name) = line.strip_prefix(b"    ")
            && let Ok(name) = std::str::from_utf8(name)
        {
            self.list.push(name);
        } else {
            self.listing = false;
        }
    }
}

/// A reader that writes to `output` what it reads from `input`. A write that fails ends the
/// writing, not the reading.
struct Tee<R, W> {
    input: R,
    output: W,
    writing: bool,
}

impl<R: Read, W: Write> Read for Tee<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.input.read(buf)?;
        if self.writing && self.output.write_all(&buf[..read]).is_err() {
            self.writing = false;
        }
        Ok(read)
    }
}

/// Calls `each` with each line of `input` in turn, without its line break (`\n` or `\r\n`): with
/// the line where it holds at most [`MAX_LINE`] bytes, else with `None`. Reads each line into
/// `line`, and no more than that bound of it.
fn for_each_line(
    mut input: impl BufRead,
    line: &mut Vec<u8>,
    mut each: impl FnMut(Option<&[u8]>),
) -> io::Result<()> {
    loop {
        line.clear();
        let read = (&mut input)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', line)?;
        if read == 0 {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            each(Some(&line[..]));
        } else if read <= MAX_LINE {
            each(Some(&line[..]));
        } else {
            input.skip_until(b'\n')?;
            each(None);
        }
    }
}
