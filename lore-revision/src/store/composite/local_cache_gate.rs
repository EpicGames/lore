// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use opentelemetry::metrics::Gauge;

/// The free space read at a local store's path, by the last check of it: the free space of the
/// volume that holds it, or of the quota it is under.
///
/// A monitor writes it and any number of readers load it. It holds no reading before the first
/// check, nor after a check that could not read it.
#[derive(Debug)]
pub struct FreeSpace(AtomicU64);

/// The stored value that stands for no reading.
const NO_READING: u64 = u64::MAX;

impl Default for FreeSpace {
    fn default() -> Self {
        Self(AtomicU64::new(NO_READING))
    }
}

impl FreeSpace {
    /// Records `bytes` as the free space read.
    pub fn record(&self, bytes: u64) {
        self.0.store(bytes.min(NO_READING - 1), Ordering::Relaxed);
    }

    /// Drops the reading, for a check that could not read it.
    pub fn clear(&self) {
        self.0.store(NO_READING, Ordering::Relaxed);
    }

    /// The last reading, if there is one.
    pub fn bytes(&self) -> Option<u64> {
        let bytes = self.0.load(Ordering::Relaxed);
        (bytes != NO_READING).then_some(bytes)
    }
}

/// Cache writes resume once free space reaches the floor plus this fraction of it, so a reading
/// that hovers at the floor does not turn caching off and on at every check.
const RESUME_MARGIN_DIVISOR: u64 = 10;

/// Whether the composite store may start a write to its local store, from the free space read at
/// its path.
#[derive(Debug)]
pub(super) struct LocalCacheGate {
    free_space: Arc<FreeSpace>,
    /// Writes stop while free space is below this many bytes.
    stop_below: u64,
    /// Stopped writes start again once free space reaches this many bytes.
    resume_at: u64,
    open: AtomicBool,
    /// Reports `open` as 1 or 0, as the last write checked it. Racing flips can leave it showing
    /// the earlier state until the next flip.
    enabled: Gauge<u64>,
}

impl LocalCacheGate {
    pub(super) fn new(
        free_space: Arc<FreeSpace>,
        min_free_bytes: u64,
        enabled: Gauge<u64>,
    ) -> Self {
        enabled.record(1, &[]);
        Self {
            free_space,
            stop_below: min_free_bytes,
            resume_at: min_free_bytes.saturating_add(min_free_bytes / RESUME_MARGIN_DIVISOR),
            open: AtomicBool::new(true),
            enabled,
        }
    }

    /// Whether a write may start now. Without a reading, writes go ahead.
    pub(super) fn is_open(&self) -> bool {
        let open = self.open.load(Ordering::Relaxed);
        let next = match self.free_space.bytes() {
            None => true,
            Some(free) if open => free >= self.stop_below,
            Some(free) => free >= self.resume_at,
        };
        if next != open
            && self
                .open
                .compare_exchange(open, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            // Read back rather than record `next`, which a racing flip may already have replaced.
            self.enabled
                .record(u64::from(self.open.load(Ordering::Relaxed)), &[]);
        }
        next
    }
}
