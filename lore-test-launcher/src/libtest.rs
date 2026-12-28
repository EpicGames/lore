// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Reading what libtest, the standard test harness, prints: the test list, the result line, the
//! list of failed tests and the times of the tests' result lines. A test binary's output is read a
//! line at a time, as it comes, and only what the launcher reports is kept of it, with the times
//! of at most the last `threads + 1` result lines, so the memory the reading takes does not grow
//! with what the binary prints.

use std::collections::VecDeque;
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

/// The times of a test binary's tests' result lines, such as `test <name> ... ok`, read from its
/// output as it comes, in seconds from its start, up to its first `failures:` heading or summary
/// line, after which the output holds the captured output of failed tests. It keeps the times of
/// the last lines a run with `threads` threads needs for its busy thread-seconds and its tail
/// ([`ResultTimes::run_times`]), the number of tests' result lines read, and one line of at most
/// [`MAX_LINE`] bytes.
pub struct ResultTimes {
    threads: usize,
    /// The times of the last `threads + 1` result lines, oldest first.
    ends: VecDeque<f64>,
    /// The number of tests' result lines read.
    completed: u64,
    /// The part of the line read so far, up to [`MAX_LINE`] bytes.
    line: Vec<u8>,
    /// Whether the line read so far is longer than [`MAX_LINE`].
    overlong: bool,
    /// Whether the output has reached its first `failures:` heading or summary line.
    ended: bool,
}

impl ResultTimes {
    /// The times of a binary running with `threads` test threads.
    pub fn new(threads: usize) -> ResultTimes {
        let threads = threads.max(1);
        ResultTimes {
            threads,
            ends: VecDeque::new(),
            completed: 0,
            line: Vec::with_capacity(MAX_LINE),
            overlong: false,
            ended: false,
        }
    }

    /// Reads `bytes`, the next bytes of the output, which came `at` seconds after the start.
    pub fn read(&mut self, bytes: &[u8], at: f64) {
        let mut rest = bytes;
        while !self.ended
            && let Some(end) = rest.iter().position(|&byte| byte == b'\n')
        {
            self.extend(&rest[..end]);
            if !self.overlong {
                self.read_line(at);
            }
            self.line.clear();
            self.overlong = false;
            rest = &rest[end + 1..];
        }
        self.extend(rest);
    }

    /// Reads the whole line held, which came `at` seconds after the start.
    fn read_line(&mut self, at: f64) {
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        if line == b"failures:" || line.starts_with(b"test result: ") {
            self.ended = true;
        } else if is_result_line(line) {
            if self.ends.len() > self.threads {
                self.ends.pop_front();
            }
            self.ends.push_back(at);
            self.completed += 1;
        }
    }

    fn extend(&mut self, bytes: &[u8]) {
        let room = MAX_LINE.saturating_sub(self.line.len());
        self.overlong |= bytes.len() > room;
        self.line.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }

    /// Whether the output has reached its first `failures:` heading or summary line, after which
    /// no line is timed.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// What the result lines read say about a binary that ran `wall` seconds, or `None` where no
    /// result line was read. A line read after the binary ended counts as read at its end.
    /// Libtest starts each test as a thread frees, so the last test to start started at the result
    /// line `threads + 1` from the end, or at the start where it ran no more tests than threads,
    /// and each thread then ran until one of the last `threads` result lines.
    pub fn run_times(&self, wall: f64) -> Option<RunTimes> {
        let end = |at: f64| at.min(wall);
        let last = end(*self.ends.back()?);
        let last_start = if self.ends.len() > self.threads {
            end(self.ends[0])
        } else {
            0.0
        };
        let tail = last - last_start;
        let thread_ends = || {
            self.ends
                .iter()
                .skip(self.ends.len() - self.ends.len().min(self.threads))
                .map(move |&at| end(at))
        };
        let long_tail_parts = || {
            thread_ends()
                .map(move |at| at - last_start)
                .filter(move |&part| tail > 0.0 && part > TAIL_SLACK * tail)
        };
        let busy: f64 = thread_ends().sum();
        let long_tail: f64 = long_tail_parts().sum();
        Some(RunTimes {
            busy,
            tail,
            long: long_tail_parts().count(),
            spread: busy - long_tail,
        })
    }
}

/// The most bytes of a running binary's output the launcher reads each time it wakes, so that a
/// binary that prints much holds up the launcher's other work for no more than that read.
pub const OUTPUT_READ_PER_WAKE: usize = 1 << 20;

/// A running binary's output, read as it comes for the times of its result lines
/// ([`ResultTimes`]).
pub struct TimedOutput<R> {
    /// The output, until the reading ends.
    output: Option<R>,
    /// The times, or `None` once a read has failed.
    times: Option<ResultTimes>,
}

impl<R: Read> TimedOutput<R> {
    /// The output `output` of a binary running with `threads` test threads.
    pub fn new(output: R, threads: usize) -> TimedOutput<R> {
        TimedOutput {
            output: Some(output),
            times: Some(ResultTimes::new(threads)),
        }
    }

    /// Reads up to `limit` bytes of what the binary has written since the last read, at `at`
    /// seconds from its start. The reading ends at the end of the lines the times take
    /// ([`ResultTimes::ended`]), and at a read that fails, which leaves no times, since the lines
    /// not read would have changed them.
    pub fn read(&mut self, at: f64, limit: usize) {
        let (Some(output), Some(times)) = (&mut self.output, &mut self.times) else {
            return;
        };
        let mut buffer = [0; 8192];
        let mut left = limit;
        while left > 0 {
            let want = buffer.len().min(left);
            match output.read(&mut buffer[..want]) {
                Ok(0) => return,
                Ok(read) => {
                    times.read(&buffer[..read], at);
                    if times.ended() {
                        self.output = None;
                        return;
                    }
                    left -= read;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.output = None;
                    self.times = None;
                    return;
                }
            }
        }
    }

    /// The times of a binary that ran `wall` seconds ([`ResultTimes::run_times`]), where `counts`,
    /// the counts of its summary line, has as many tests that passed or failed as tests' result
    /// lines read. Else `None`, as where a read failed, a test's result line was longer than
    /// [`MAX_LINE`], output that did not go through libtest's capture split one, or another process
    /// wrote lines that read as tests' result lines, since the times would not be those of the
    /// run's tests.
    pub fn run_times(&self, wall: f64, counts: Counts) -> Option<RunTimes> {
        let times = self.times.as_ref()?;
        if counts.passed.checked_add(counts.failed) != Some(times.completed) {
            return None;
        }
        times.run_times(wall)
    }
}

/// The part of its tail by which a binary's other tests may lengthen its wall
/// ([`RunTimes::long`]).
pub const TAIL_SLACK: f64 = 0.1;

/// What the times of a binary's result lines say about its run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunTimes {
    /// The thread-seconds its tests ran.
    pub busy: f64,
    /// The seconds from the start of the last test to start to the end of the last to end: at
    /// most its longest test.
    pub tail: f64,
    /// The threads still running a test more than [`TAIL_SLACK`] of the tail after the last test
    /// started: those that ran its long tests.
    pub long: usize,
    /// The thread-seconds of its tests other than the long tests' part of the tail, which other
    /// threads could take.
    pub spread: f64,
}

/// Copies the output `input` to `output` and reads it as it goes ([`OutputReader::copy`]): what it
/// says about the run, the counts of its summary line where every read of it worked, since after
/// a read that failed they may not be the run's, and the error of a read that failed.
pub fn copy_output(
    input: impl Read,
    output: impl Write,
) -> (Outcome, Option<Counts>, io::Result<()>) {
    let mut reader = OutputReader::default();
    let read = reader.copy(input, output);
    let outcome = reader.finish();
    let counts = read.as_ref().ok().and(outcome.counts);
    (outcome, counts, read)
}

/// Whether `line` is the result line of a test that ran: `test <name> ... ok`,
/// `test <name> ... FAILED` or, under `--ensure-time`, `test <name> ... FAILED (time limit
/// exceeded)`, with the time `--report-time` adds, as in ` <0.012s>`, or without. An ignored test
/// takes no thread.
fn is_result_line(line: &[u8]) -> bool {
    let line = match line.strip_suffix(b"s>") {
        Some(timed) => match timed.iter().rposition(|&byte| byte == b'<') {
            Some(open) if open > 0 && timed[open - 1] == b' ' => &timed[..open - 1],
            _ => line,
        },
        None => line,
    };
    line.starts_with(b"test ")
        && (line.ends_with(b" ... ok")
            || line.ends_with(b" ... FAILED")
            || line.ends_with(b" ... FAILED (time limit exceeded)"))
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
