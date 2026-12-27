// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Waits for child processes up to a bound, so a test whose child hangs fails rather than hanging
//! with it.

use std::io::Read;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

/// How often a wait polls whether the child has ended.
const POLL: Duration = Duration::from_millis(5);

/// How long [`output_within`] reads the output of a child that has ended, or been killed, before
/// it answers with what it has read: the pipes close as the child ends, unless a process the child
/// left running holds them.
pub const OUTPUT_DRAINS_WITHIN: Duration = Duration::from_secs(2);

/// How long [`output_within`] waits for a child it killed to end.
pub const REAPED_WITHIN: Duration = Duration::from_secs(2);

/// The exit status of `child` once it has ended, polled every few milliseconds for up to `bound`;
/// `None` where it is still running then. Never waits on the child in a blocking call.
///
/// # Errors
///
/// Where polling the child fails.
pub async fn exit_within(
    child: &mut Child,
    bound: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// [`exit_within`] for a caller outside a runtime.
///
/// # Errors
///
/// Where polling the child fails.
pub fn blocking_exit_within(
    child: &mut Child,
    bound: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

/// What [`output_within`] read of a child: its exit status, `None` where it was killed at the
/// bound, and the stdout and stderr read by then.
#[derive(Debug)]
pub struct ChildOutput {
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `command` with no stdin and its output piped, and answers what [`ChildOutput`] holds once
/// it ends, killing it where it hasn't ended within `bound` and waiting at most
/// [`REAPED_WITHIN`] for the kill to take. Its output is read as it comes, so a full pipe can't
/// hold it back, and for at most [`OUTPUT_DRAINS_WITHIN`] in all once it has ended or been
/// killed; what was read by then, up to [`CAPTURED_BYTES_AT_MOST`] of each, is answered either
/// way, also where the kill fails or doesn't take in time.
///
/// # Panics
///
/// Where the command can't be started, or polling it fails.
pub fn output_within(command: &mut Command, bound: Duration) -> ChildOutput {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the child process");
    spawned_output_within(child, bound)
}

/// [`output_within`] for a child already started with its stdout and stderr piped, whose `bound`
/// counts from this call rather than from its start.
///
/// # Panics
///
/// Where either pipe has been taken from the child, or polling it fails.
pub fn spawned_output_within(mut child: Child, bound: Duration) -> ChildOutput {
    let stdout = PipeReader::start(child.stdout.take().expect("piped stdout"));
    let stderr = PipeReader::start(child.stderr.take().expect("piped stderr"));
    let status = blocking_exit_within(&mut child, bound).expect("poll the child process");
    if status.is_none() && child.kill().is_ok() {
        let _ = blocking_exit_within(&mut child, REAPED_WITHIN);
    }
    let drained_by = Instant::now() + OUTPUT_DRAINS_WITHIN;
    while !(stdout.ended() && stderr.ended()) && Instant::now() < drained_by {
        std::thread::sleep(POLL);
    }
    ChildOutput {
        status,
        stdout: stdout.take(),
        stderr: stderr.take(),
    }
}

/// The most bytes [`output_within`] keeps of each of a child's stdout and stderr. It reads on past
/// them, so a full pipe can't hold the child back, and drops the rest.
pub const CAPTURED_BYTES_AT_MOST: usize = 1 << 20;

/// What a [`PipeReader`] has kept, and whether it still keeps what it reads.
struct Capture {
    kept: Vec<u8>,
    open: bool,
}

/// A pipe read on a thread of its own, which keeps what it reads as it reads it, up to
/// [`CAPTURED_BYTES_AT_MOST`], until [`PipeReader::take`] ends the capture.
struct PipeReader {
    capture: Arc<Mutex<Capture>>,
    thread: std::thread::JoinHandle<()>,
}

impl PipeReader {
    /// Reads `pipe` to its end on a new thread.
    fn start(mut pipe: impl Read + Send + 'static) -> Self {
        let capture = Arc::new(Mutex::new(Capture {
            kept: Vec::new(),
            open: true,
        }));
        let thread = std::thread::spawn({
            let capture = capture.clone();
            move || {
                let mut chunk = [0u8; 4096];
                while let Ok(count) = pipe.read(&mut chunk) {
                    if count == 0 {
                        break;
                    }
                    let mut capture = capture
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if capture.open {
                        let room = CAPTURED_BYTES_AT_MOST.saturating_sub(capture.kept.len());
                        capture.kept.extend_from_slice(&chunk[..count.min(room)]);
                    }
                }
            }
        });
        Self { capture, thread }
    }

    /// Whether the pipe has reached its end, or failed.
    fn ended(&self) -> bool {
        self.thread.is_finished()
    }

    /// Ends the capture and answers what it kept. What the pipe brings after is read and dropped.
    fn take(&self) -> String {
        let mut capture = self
            .capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        capture.open = false;
        String::from_utf8_lossy(&std::mem::take(&mut capture.kept)).into_owned()
    }
}
