// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The causal lock store's periodic work: the reaper, which releases expired locks without
//! concluding them, and the sampler of the store's item count.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use lore_revision::lock::LockError;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use tokio::sync::watch;
use tonic::Status;
use tracing::warn;

use crate::authnz::repository_catalog::list_held_until_error;
use crate::lock::causal::CausalStore;

/// How often the sampler reads the store's item count by default, in milliseconds: 60 seconds.
pub const DEFAULT_SAMPLE_INTERVAL_MS: u64 = 60_000;

/// How often the reaper sweeps by default, in milliseconds: 60 seconds.
pub const DEFAULT_REAP_INTERVAL_MS: u64 = 60_000;

/// Reaps every repository the server's stores hold, in one call to the store, counting what it
/// released in `lock.abandoned` and `lock.expired`, and the repositories whose reap failed in
/// `reap.failed`. Returns what the sweep released, with each lock it released.
///
/// # Errors
///
/// The status of a listing of the repositories that failed, as [`list_held_until_error`] maps it,
/// once the repositories listed before the failure are reaped and counted.
pub async fn reap_all(
    store: &CausalStore,
    immutable_store: &Arc<dyn ImmutableStore>,
    mutable_store: &Arc<dyn MutableStore>,
    metrics: &CausalLockMetrics,
) -> Result<Reaped, Status> {
    let (repositories, error) = list_held_until_error(immutable_store, mutable_store).await;
    let reaped = store.reap(&repositories).await;
    metrics.count_reaped(&reaped);
    error.map_or(Ok(reaped), Err)
}

/// Sets `latest.live_entries` to the store's item count, and returns it.
pub async fn sample_live_entries(
    store: &CausalStore,
    metrics: &CausalLockMetrics,
) -> Result<u64, LockError> {
    let count = store.count().await?;
    metrics.set_live_entries(count);
    Ok(count)
}

/// Runs [`reap_all`] every `interval` until `shutdown` turns true or its sender is dropped. A
/// sweep whose listing fails is logged, and the next one runs on time.
pub async fn reap_every(
    interval: Duration,
    store: &CausalStore,
    immutable_store: &Arc<dyn ImmutableStore>,
    mutable_store: &Arc<dyn MutableStore>,
    metrics: &CausalLockMetrics,
    shutdown: watch::Receiver<bool>,
) {
    every(interval, shutdown, async || {
        if let Err(error) = reap_all(store, immutable_store, mutable_store, metrics).await {
            warn!(?error, "Failed to list the repositories to reap");
        }
    })
    .await;
}

/// Runs [`sample_live_entries`] every `interval` until `shutdown` turns true or its sender is
/// dropped. A failed sample is logged, and the next one runs on time.
pub async fn sample_every(
    interval: Duration,
    store: &CausalStore,
    metrics: &CausalLockMetrics,
    shutdown: watch::Receiver<bool>,
) {
    every(interval, shutdown, async || {
        if let Err(error) = sample_live_entries(store, metrics).await {
            warn!(
                ?error,
                "Failed to sample the causal lock store's item count"
            );
        }
    })
    .await;
}

/// Runs `tick` at once and then every `interval`, skipping the ticks a slow run misses, until
/// `shutdown` turns true or its sender is dropped. A run in progress finishes first.
async fn every<F>(
    interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    mut tick: impl FnMut() -> F,
) where
    F: Future<Output = ()>,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if *shutdown.borrow() {
            return;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
            _ = ticker.tick() => {}
        }
        tick().await;
    }
}
