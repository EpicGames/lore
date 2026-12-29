// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Captures what `tracing` writes on the current thread, so a test can assert on log lines.

use std::io;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::format::FmtSpan;

/// A dispatcher that records nothing, registered for the life of the process. With a capture's
/// subscriber it keeps two dispatchers registered, so `tracing` computes each callsite's interest
/// from every registered dispatcher. With one registered, it computes the interest from the
/// default of the thread that first reaches the callsite, and a test on another thread, with no
/// subscriber, can leave a callsite disabled for a capture.
static ALONGSIDE_CAPTURES: LazyLock<tracing::Dispatch> =
    LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));

/// The JSON lines a subscriber wrote, span creations included.
#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    /// Starts capturing on the current thread until the returned guard drops. Events
    /// emitted on another thread, as by a request served through the full HTTP router,
    /// are not captured.
    pub(crate) fn start() -> (Self, DefaultGuard) {
        Self::start_at(tracing::Level::INFO)
    }

    /// As [`Self::start`], capturing events up to `max_level` rather than INFO, beside
    /// [`ALONGSIDE_CAPTURES`].
    pub(crate) fn start_at(max_level: tracing::Level) -> (Self, DefaultGuard) {
        LazyLock::force(&ALONGSIDE_CAPTURES);
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(max_level)
            .with_span_events(FmtSpan::NEW)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    pub(crate) fn lines(&self) -> Vec<serde_json::Value> {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).expect("log line is JSON"))
            .collect()
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The fields of the one INFO event whose message is `message`.
    pub(crate) fn event(&self, message: &str) -> serde_json::Value {
        let mut matching: Vec<_> = self
            .lines()
            .into_iter()
            .filter(|line| line["fields"]["message"] == message)
            .collect();
        assert_eq!(matching.len(), 1, "events named {message:?}: {matching:?}");
        let line = matching.remove(0);
        assert_eq!(line["level"], "INFO");
        line["fields"].clone()
    }
}

impl io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
