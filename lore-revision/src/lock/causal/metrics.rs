// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The causal lock store's instruments, which every [`CausalLockStore`] records its operations
//! in.
//!
//! [`CausalLockStore`]: super::CausalLockStore

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::ready;
use std::time::Instant;

use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Gauge;
use opentelemetry::metrics::Histogram;

use super::Chain;
use super::Reaped;
use super::ReservationFailure;
use crate::lock::LockError;

/// The namespace of the causal lock store's instruments.
#[derive(Clone, Copy, Debug, Default)]
pub struct CausalLockInstrumentProvider;

impl InstrumentProvider for CausalLockInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "lore.causal_lock"
    }
}

/// The name of the histogram of store operation latency, in milliseconds, by `operation` and
/// `outcome`.
const STORE_LATENCY: &str = "store.latency";

/// The name of the counter of unconfirmed reservations the reaper released.
const LOCK_ABANDONED: &str = "lock.abandoned";

/// The name of the counter of confirmed locks the reaper released past their lease.
const LOCK_EXPIRED: &str = "lock.expired";

/// The name of the histogram of how long a lock was held, in milliseconds, from when it came to
/// its branch until its session ended, by how the session `ended`.
const LOCK_HOLD_DURATION: &str = "lock.hold_duration";

/// The bucket boundaries of `lock.hold_duration`, in milliseconds: a minute, ten minutes, an
/// hour, four hours, then one, three, seven, fourteen and thirty days. A session lasts from one
/// push to days, and the reaper ends one only after the lock lease, seven days by default.
const HOLD_DURATION_BOUNDARIES_MS: [f64; 9] = [
    60_000.,
    600_000.,
    3_600_000.,
    14_400_000.,
    86_400_000.,
    259_200_000.,
    604_800_000.,
    1_209_600_000.,
    2_592_000_000.,
];

/// The name of the counter of repositories whose reap failed and was skipped.
const REAP_FAILED: &str = "reap.failed";

/// The name of the gauge of the store's item count.
const LATEST_LIVE_ENTRIES: &str = "latest.live_entries";

/// The `outcome` of an operation that succeeded.
const OK: &str = "ok";

/// The `outcome` of an operation the store failed.
const ERROR: &str = "error";

/// A store operation, the `operation` of its `store.latency` samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Reserve,
    Confirm,
    Cancel,
    ConfirmMoves,
    Renew,
    Release,
    ReleaseTaken,
    Conclude,
    ForceRelease,
    Holders,
    Held,
    Latest,
    ClearLatest,
    SetIfAbsent,
    MarkPending,
    BackfillState,
    MarkBackfillComplete,
    SetPendingExtensions,
    ScopeEntries,
    Count,
    Reap,
}

impl Operation {
    /// The value of the `operation` attribute: the trait method's name, with `reserve` for
    /// [`super::CausalLockStore::reserve_one`].
    fn name(self) -> &'static str {
        match self {
            Self::Reserve => "reserve",
            Self::Confirm => "confirm",
            Self::Cancel => "cancel",
            Self::ConfirmMoves => "confirm_moves",
            Self::Renew => "renew",
            Self::Release => "release",
            Self::ReleaseTaken => "release_taken",
            Self::Conclude => "conclude",
            Self::ForceRelease => "force_release",
            Self::Holders => "holders",
            Self::Held => "held",
            Self::Latest => "latest",
            Self::ClearLatest => "clear_latest",
            Self::SetIfAbsent => "set_if_absent",
            Self::MarkPending => "mark_pending",
            Self::BackfillState => "backfill_state",
            Self::MarkBackfillComplete => "mark_backfill_complete",
            Self::SetPendingExtensions => "set_pending_extensions",
            Self::ScopeEntries => "scope_entries",
            Self::Count => "count",
            Self::Reap => "reap",
        }
    }
}

/// The causal lock store's instruments, built once in the namespace of a provider.
#[derive(Clone)]
pub struct CausalLockMetrics {
    latency: Histogram<f64>,
    abandoned: Counter<u64>,
    expired: Counter<u64>,
    hold_duration: Histogram<f64>,
    reap_failed: Counter<u64>,
    live_entries: Gauge<u64>,
}

impl CausalLockMetrics {
    /// The instruments `store.latency`, `lock.abandoned`, `lock.expired`, `lock.hold_duration`,
    /// `reap.failed` and `latest.live_entries` in the namespace of `provider`.
    pub fn new(provider: &impl InstrumentProvider) -> Self {
        Self {
            latency: provider.latency_histogram_ms(STORE_LATENCY),
            abandoned: provider.counter(LOCK_ABANDONED),
            expired: provider.counter(LOCK_EXPIRED),
            hold_duration: provider.latency_histogram_ms_with_boundaries(
                LOCK_HOLD_DURATION,
                HOLD_DURATION_BOUNDARIES_MS.to_vec(),
            ),
            reap_failed: provider.counter(REAP_FAILED),
            live_entries: provider.gauge(LATEST_LIVE_ENTRIES),
        }
    }

    /// Records in `store.latency` one `operation` that ran from `started` until now, with the
    /// outcome `error` where it `failed`. The attributes are static strings in a fixed order, so
    /// once an attribute set has been recorded, recording it again allocates nothing.
    pub fn record(&self, operation: Operation, started: Instant, failed: bool) {
        self.record_elapsed(operation, started.elapsed(), failed);
    }

    /// Records `elapsed`, the store's time for one `operation`, as [`Self::record`] records the
    /// time since its start.
    fn record_elapsed(&self, operation: Operation, elapsed: std::time::Duration, failed: bool) {
        let outcome = if failed { ERROR } else { OK };
        self.latency.record(
            elapsed.as_secs_f64() * 1_000.0,
            &[
                KeyValue::new("operation", operation.name()),
                KeyValue::new("outcome", outcome),
            ],
        );
    }

    /// Wraps `run` in a future that records it as one `operation`, from this call until `run`
    /// completes, failed where it returns an error.
    pub fn timed<F>(&self, operation: Operation, run: F) -> Timed<'_, F> {
        Timed {
            run,
            metrics: self,
            operation,
            started: Instant::now(),
        }
    }

    /// Records one [`super::CausalLockStore::reserve_one`] that ran from `started` until now,
    /// failed only where the store failed: a conflict is an answer.
    pub fn record_reserve(&self, started: Instant, outcome: &Result<Chain, ReservationFailure>) {
        let failed = matches!(outcome, Err(ReservationFailure::Store(_)));
        self.record(Operation::Reserve, started, failed);
    }

    /// Records one [`super::CausalLockStore::reap_into`] of every listed repository that ran from
    /// `started` until now, less `in_sink`, the time its sink took ([`super::hand_reaped`]), failed
    /// where any repository's reap failed.
    pub fn record_reap(&self, started: Instant, in_sink: std::time::Duration, reaped: &Reaped) {
        self.record_elapsed(
            Operation::Reap,
            started.elapsed().saturating_sub(in_sink),
            reaped.failed > 0,
        );
    }

    /// Records in `lock.hold_duration`, as `expired`, how long each confirmed lock of `released`,
    /// locks a reap released, was held: from the time its transaction id carries until `now_ms`, in
    /// Unix milliseconds by the store's clock, or zero where the id is later.
    pub fn record_expired_holds(&self, released: &[super::ReleasedLock], now_ms: u64) {
        for lock in released.iter().filter(|lock| lock.confirmed) {
            let held_ms = now_ms.saturating_sub(lock.transaction.millis());
            self.hold_duration
                .record(held_ms as f64, &[KeyValue::new("ended", "expired")]);
        }
    }

    /// Counts what one sweep of the reaper released, and the repositories it skipped.
    pub fn count_reaped(&self, reaped: &Reaped) {
        self.abandoned.add(reaped.abandoned, &[]);
        self.expired.add(reaped.expired, &[]);
        self.reap_failed.add(reaped.failed, &[]);
    }

    /// Sets the live entry gauge to the store's item count.
    pub fn set_live_entries(&self, count: u64) {
        self.live_entries.record(count, &[]);
    }
}

/// A store operation that records itself in `store.latency` as it completes, holding the
/// operation's future once.
#[pin_project::pin_project]
pub struct Timed<'a, F> {
    #[pin]
    run: F,
    metrics: &'a CausalLockMetrics,
    operation: Operation,
    started: Instant,
}

impl<T, F> Future for Timed<'_, F>
where
    F: Future<Output = Result<T, LockError>>,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let result = ready!(this.run.poll(cx));
        this.metrics
            .record(*this.operation, *this.started, result.is_err());
        Poll::Ready(result)
    }
}
