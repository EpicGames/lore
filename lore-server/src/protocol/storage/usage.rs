// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Storage usage accounting for the `StorageUsage` hook point.
//!
//! A usage window is one user's access to one repository through one authorization on a
//! `lore-storage/0.4` connection or one `lore.storage.v1` streaming call. It counts the successful
//! gets, puts and copies made through it. While open, it reports the totals counted since its
//! previous report to the `StorageUsage` post-handlers once every report interval. It sends a final
//! report when its last reference drops, after the window has ended and every operation in it has
//! finished. The authorization or call holds the window as an [`OpenUsageWindow`], whose drop ends
//! it.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::lore_spawn_core;
use lore_base::lore_spawn_nocontext;
use lore_base::types::Fragment;
use lore_base::types::FragmentFlags;
use lore_revision::lore::RepositoryId;
use tokio::time::MissedTickBehavior;
use tokio_util::task::AbortOnDropHandle;

use crate::hooks::HookContext;
use crate::hooks::HookDispatcher;
use crate::hooks::HookPoint;
use crate::hooks::context::METADATA_COPY_COUNT;
use crate::hooks::context::METADATA_GET_COUNT;
use crate::hooks::context::METADATA_GET_LEAF_CONTENT_BYTES;
use crate::hooks::context::METADATA_GET_PAYLOAD_BYTES;
use crate::hooks::context::METADATA_LEAF_PUT_COUNT;
use crate::hooks::context::METADATA_PUT_COUNT;
use crate::hooks::context::METADATA_PUT_LEAF_CONTENT_BYTES;
use crate::hooks::context::METADATA_PUT_PAYLOAD_BYTES;
use crate::hooks::context::METADATA_STORAGE_PROTOCOL;

/// Who a usage window counts for, and through which protocol.
pub struct UsageWindowIdentity {
    pub repository: RepositoryId,
    pub user: String,
    /// The user agent the connection or call held when the window started.
    pub user_agent: Option<Arc<str>>,
    pub correlation_id: String,
    /// The [`METADATA_STORAGE_PROTOCOL`] value of the window's reports.
    pub protocol: &'static str,
}

/// One usage window's totals and where it reports them. Exists only while a `StorageUsage` hook
/// is registered ([`UsageWindow::open`]).
///
/// Each operation adds its counts with relaxed atomic adds, so operations in one window never wait
/// on each other, and a report takes each total with a swap, so every count lands in exactly one
/// report.
pub struct UsageWindow {
    identity: UsageWindowIdentity,
    dispatcher: Arc<HookDispatcher>,
    totals: UsageTotals,
}

/// A put's contribution to a usage window, taken from its request before the put consumes it.
#[derive(Clone, Copy)]
pub struct PutCounts {
    /// The bytes of payload the client sent.
    payload_len: usize,
    size_content: u64,
    leaf: bool,
}

impl PutCounts {
    pub fn of(fragment: &Fragment, payload_len: usize) -> Self {
        Self {
            payload_len,
            size_content: fragment.size_content,
            leaf: is_leaf(fragment),
        }
    }
}

/// Holds the usage window for the authorization or call that opened it. Operations take their own
/// reference through [`Self::window`], so the final report includes counts from operations still
/// in flight when this drops.
pub struct OpenUsageWindow {
    window: Arc<UsageWindow>,
    /// Aborts the periodic reports as the authorization or call ends.
    _reporter: AbortOnDropHandle<()>,
}

impl OpenUsageWindow {
    pub fn window(&self) -> &Arc<UsageWindow> {
        &self.window
    }
}

/// The totals a usage window counts between two reports, in the order of [`TOTAL_KEYS`].
#[derive(Default)]
struct UsageTotals([AtomicU64; TOTAL_KEYS.len()]);

/// The metadata key of each total, in the order [`UsageTotals`] holds them.
const TOTAL_KEYS: [&str; 8] = [
    METADATA_GET_COUNT,
    METADATA_GET_PAYLOAD_BYTES,
    METADATA_GET_LEAF_CONTENT_BYTES,
    METADATA_PUT_COUNT,
    METADATA_PUT_PAYLOAD_BYTES,
    METADATA_PUT_LEAF_CONTENT_BYTES,
    METADATA_LEAF_PUT_COUNT,
    METADATA_COPY_COUNT,
];

const GETS: usize = 0;
const GET_PAYLOAD_BYTES: usize = 1;
const GET_LEAF_CONTENT_BYTES: usize = 2;
const PUTS: usize = 3;
const PUT_PAYLOAD_BYTES: usize = 4;
const PUT_LEAF_CONTENT_BYTES: usize = 5;
const LEAF_PUTS: usize = 6;
const COPIES: usize = 7;

/// Whether `fragment` is a leaf: its payload is data rather than a list of other fragments.
fn is_leaf(fragment: &Fragment) -> bool {
    fragment.flags & FragmentFlags::PayloadFragmented == 0
}

impl UsageTotals {
    fn add(&self, total: usize, amount: u64) {
        self.0[total].fetch_add(amount, Ordering::Relaxed);
    }

    /// Takes every total, leaving zero, or `None` when all of them were zero.
    fn take(&self) -> Option<[u64; TOTAL_KEYS.len()]> {
        let taken = std::array::from_fn(|total| self.0[total].swap(0, Ordering::Relaxed));
        taken.iter().any(|&amount| amount != 0).then_some(taken)
    }
}

impl UsageWindow {
    /// Opens a usage window for the identity `identity` gives, which reports through `dispatcher`
    /// once every [`HookDispatcher::storage_usage_report_interval`] from now while it is open.
    /// `None` when no hook is registered for `StorageUsage`: the caller then counts nothing, and
    /// `identity` isn't called.
    pub fn open(
        dispatcher: &Arc<HookDispatcher>,
        identity: impl FnOnce() -> UsageWindowIdentity,
    ) -> Option<OpenUsageWindow> {
        if !dispatcher.has_hooks(HookPoint::StorageUsage) {
            return None;
        }
        let window = Arc::new(UsageWindow {
            identity: identity(),
            dispatcher: dispatcher.clone(),
            totals: UsageTotals::default(),
        });
        let reporter = report_periodically(
            Arc::downgrade(&window),
            dispatcher.storage_usage_report_interval(),
        );
        Some(OpenUsageWindow {
            window,
            _reporter: reporter,
        })
    }

    /// Counts a fragment served by a get or a resolved get, whose payload of `payload_len` bytes
    /// the server sent the client.
    pub fn record_get(&self, fragment: &Fragment, payload_len: usize) {
        self.totals.add(GETS, 1);
        self.totals.add(GET_PAYLOAD_BYTES, payload_len as u64);
        if is_leaf(fragment) {
            self.totals
                .add(GET_LEAF_CONTENT_BYTES, fragment.size_content);
        }
    }

    /// Counts a fragment stored by a put or a resolved put.
    pub fn record_put(&self, put: PutCounts) {
        self.totals.add(PUTS, 1);
        self.totals.add(PUT_PAYLOAD_BYTES, put.payload_len as u64);
        if put.leaf {
            self.totals.add(LEAF_PUTS, 1);
            self.totals.add(PUT_LEAF_CONTENT_BYTES, put.size_content);
        }
    }

    /// Counts a fragment copied.
    pub fn record_copy(&self) {
        self.totals.add(COPIES, 1);
    }

    /// Dispatches the totals counted since the previous report to the `StorageUsage`
    /// post-handlers, unless all of them are zero.
    fn report(&self) {
        if let Some(ctx) = self.take_report() {
            self.dispatcher.spawn_post(HookPoint::StorageUsage, ctx);
        }
    }

    /// The context of a report of the totals counted since the previous report, which it takes,
    /// or `None` when all of them are zero.
    fn take_report(&self) -> Option<HookContext> {
        let totals = self.totals.take()?;
        let identity = &self.identity;
        let mut builder = HookContext::builder()
            .correlation_id(identity.correlation_id.as_str())
            .hook_point(HookPoint::StorageUsage)
            .repository(identity.repository)
            .user(identity.user.as_str())
            .user_agent(identity.user_agent.as_deref())
            .metadata(METADATA_STORAGE_PROTOCOL, identity.protocol);
        for (key, amount) in TOTAL_KEYS.into_iter().zip(totals) {
            builder = builder.metadata(key, amount.to_string());
        }
        Some(builder.build())
    }
}

impl Drop for UsageWindow {
    /// The final report: the window has ended and no operation in it holds it any longer.
    ///
    /// The post-handlers are spawned from the core runtime: a connection ends, and drops its
    /// windows, on a transport task of the net runtime.
    fn drop(&mut self) {
        let Some(ctx) = self.take_report() else {
            return;
        };
        let dispatcher = self.dispatcher.clone();
        lore_spawn_core!(async move {
            dispatcher.spawn_post(HookPoint::StorageUsage, ctx);
        });
    }
}

/// Spawns a task that reports for `window` once every `interval`, starting one `interval` from
/// now. The task holds a weak reference to the window, so it never delays the final report. It
/// stops once the window has dropped. A zero interval, or one too long for the clock to reach,
/// produces no periodic reports.
fn report_periodically(window: Weak<UsageWindow>, interval: Duration) -> AbortOnDropHandle<()> {
    // The task reads no context: the reports belong to the window, not to the request that
    // opened it, and `spawn_post` gives each its own.
    AbortOnDropHandle::new(lore_spawn_nocontext!(async move {
        let Some(first) = tokio::time::Instant::now()
            .checked_add(interval)
            .filter(|_| !interval.is_zero())
        else {
            return;
        };
        let mut ticks = tokio::time::interval_at(first, interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(window) = window.upgrade() else {
                return;
            };
            window.report();
        }
    }))
}
