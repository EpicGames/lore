// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The admission and metrics of a local store's delayed group flushes.
//!
//! A change to a group schedules that group's flush one flush delay later, so an operation that
//! touches every group lines all their flushes up to start together. A cap on the flushes in
//! flight spreads them out instead. Explicit flushes are never capped, because their caller waits
//! for them.

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;

use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Histogram;
use opentelemetry::metrics::UpDownCounter;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

/// The delayed flushes of the local immutable store's index.
pub(crate) static IMMUTABLE: LazyLock<BackgroundFlushInstruments> =
    LazyLock::new(|| BackgroundFlushInstruments::new("lore.store.immutable.local"));

/// The delayed flushes of the local mutable store's index.
pub(crate) static MUTABLE: LazyLock<BackgroundFlushInstruments> =
    LazyLock::new(|| BackgroundFlushInstruments::new("lore.store.mutable.local"));

static STORE_ATTRIBUTES: LazyLock<[KeyValue; 1]> =
    LazyLock::new(|| [KeyValue::new("store", "local")]);

/// One store's admission of its delayed group flushes.
#[derive(Clone)]
pub(crate) struct BackgroundFlushes {
    /// One permit per group flush in flight, or `None` when the store sets no cap. Tokio's
    /// semaphore is fair, so groups start their flushes in the order they asked to.
    permits: Option<Arc<Semaphore>>,
    instruments: &'static BackgroundFlushInstruments,
}

impl BackgroundFlushes {
    /// `max_parallel` of `None` sets no cap. With no cap, no flush is reported as waiting.
    pub(crate) fn new(
        max_parallel: Option<NonZeroUsize>,
        instruments: &'static BackgroundFlushInstruments,
    ) -> Self {
        Self {
            permits: max_parallel
                .map(|max| Arc::new(Semaphore::new(max.get().min(Semaphore::MAX_PERMITS)))),
            instruments,
        }
    }

    /// Waits until the cap leaves room for one more group flush. The flush counts as running
    /// until the returned value drops, which records how long it ran.
    pub(crate) async fn begin(&self, group_index: usize) -> BackgroundFlush {
        let permit = match &self.permits {
            Some(permits) => {
                let waiting = Waiting::new(self.instruments);
                // The semaphore is never closed, so this always returns a permit.
                let permit = permits.clone().acquire_owned().await.ok();
                self.instruments.wait.record(
                    milliseconds(waiting.since.elapsed()),
                    STORE_ATTRIBUTES.as_slice(),
                );
                permit
            }
            None => None,
        };
        self.instruments.running.add(1, STORE_ATTRIBUTES.as_slice());
        BackgroundFlush {
            _permit: permit,
            group_index,
            started: Instant::now(),
            instruments: self.instruments,
        }
    }
}

/// A group flush admitted under the cap, holding its permit while it lives.
pub(crate) struct BackgroundFlush {
    _permit: Option<OwnedSemaphorePermit>,
    group_index: usize,
    started: Instant,
    instruments: &'static BackgroundFlushInstruments,
}

impl Drop for BackgroundFlush {
    fn drop(&mut self) {
        let elapsed = milliseconds(self.started.elapsed());
        let labels = STORE_ATTRIBUTES.as_slice();
        self.instruments.running.add(-1, labels);
        self.instruments.duration.record(elapsed, labels);
        let group_labels = [
            labels[0].clone(),
            KeyValue::new("group", self.group_index.to_string()),
        ];
        self.instruments.group_count.add(1, &group_labels);
        self.instruments
            .group_duration
            .record(elapsed, &group_labels);
    }
}

/// Counts a group flush as waiting for a permit while it lives, so that a flush whose task is
/// aborted mid-wait stops being counted.
struct Waiting {
    since: Instant,
    instruments: &'static BackgroundFlushInstruments,
}

impl Waiting {
    fn new(instruments: &'static BackgroundFlushInstruments) -> Self {
        instruments.waiting.add(1, STORE_ATTRIBUTES.as_slice());
        Self {
            since: Instant::now(),
            instruments,
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.instruments
            .waiting
            .add(-1, STORE_ATTRIBUTES.as_slice());
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

pub(crate) struct BackgroundFlushInstruments {
    /// Group flushes waiting for a permit.
    waiting: UpDownCounter<i64>,
    /// Group flushes admitted and not yet finished. A sweep admitted to write can still find
    /// that an explicit flush has written its buckets meanwhile.
    running: UpDownCounter<i64>,
    /// How long each capped group flush waited for its permit.
    wait: Histogram<f64>,
    /// How long each group flush ran once admitted, including the wait for the store's claim.
    duration: Histogram<f64>,
    /// Group flushes admitted and ended, labelled by group, whether or not they wrote anything.
    group_count: Counter<u64>,
    /// How long the group's last flush ran, in milliseconds, labelled by group.
    group_duration: Gauge<f64>,
}

impl BackgroundFlushInstruments {
    fn new(namespace: &'static str) -> Self {
        let provider = Provider(namespace);
        Self {
            waiting: provider.up_down_counter("background_flush_waiting"),
            running: provider.up_down_counter("background_flush_running"),
            wait: provider.latency_histogram_ms("background_flush_wait"),
            duration: provider.latency_histogram_ms("background_flush_duration"),
            group_count: provider.counter("background_flush_group_count"),
            group_duration: provider.milliseconds_gauge("background_flush_group_duration"),
        }
    }
}

struct Provider(&'static str);

impl Provider {
    fn up_down_counter(&self, name: impl Into<Cow<'static, str>>) -> UpDownCounter<i64> {
        self.meter()
            .i64_up_down_counter(self.scope_name(name))
            .build()
    }

    fn milliseconds_gauge(&self, name: impl Into<Cow<'static, str>>) -> Gauge<f64> {
        self.meter()
            .f64_gauge(self.scope_name(name))
            .with_unit("milliseconds")
            .build()
    }
}

impl InstrumentProvider for Provider {
    fn namespace(&self) -> &'static str {
        self.0
    }
}
