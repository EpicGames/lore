// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The causal lock store's periodic work: the reaper, which releases expired locks without
//! concluding them and announces the confirmed locks it released, as [`notify_unlocked`] does, and
//! the sampler of the store's item count.
//!
//! Every server that has a causal lock store runs both, outside maintenance mode. Each lock the
//! reaper releases is released by a write conditional on the lock still carrying the transaction
//! the sweep read and still being expired at the sweep's time, so of several servers sweeping one
//! store, one releases and reports each lock and the others' writes are refused.

use std::future::Future;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lore_revision::lock::LockError;
use lore_revision::lock::causal::ReapSink;
use lore_revision::lock::causal::Reaped;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::notification::NotificationSender;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use tokio::sync::watch;
use tonic::Status;
use tracing::warn;

use crate::authnz::repository_catalog::list_held_until_error;
use crate::grpc::causal_lock::unlocked::UnlockNaming;
use crate::grpc::causal_lock::unlocked::notify_unlocked;
use crate::lock::causal::CausalStore;

/// How often the sampler reads the store's item count by default, in milliseconds: 60 seconds.
pub const DEFAULT_SAMPLE_INTERVAL_MS: NonZeroU64 = NonZeroU64::new(60_000).unwrap();

/// How often the reaper sweeps by default, in milliseconds: ten minutes. An expired lock blocks
/// no acquisition, so the interval bounds only how long after its expiry a lock no acquisition
/// took over is released and announced, besides the time a sweep takes. On `DynamoDB`, each sweep
/// lists every shard of the `held` index for every repository, on every server, so a shorter
/// interval costs that listing more often, mostly for nothing to release.
pub const DEFAULT_REAP_INTERVAL_MS: NonZeroU64 = NonZeroU64::new(600_000).unwrap();

/// The stores a sweep reads and the sender it announces released locks through.
pub struct SweepStores<'a> {
    /// The server's immutable store, which holds the repositories' revisions.
    pub immutable: &'a Arc<dyn ImmutableStore>,
    /// The server's mutable store, which lists the repositories and holds each branch's latest.
    pub mutable: &'a Arc<dyn MutableStore>,
    /// Where each released lock's `resource_unlocked` goes: the server's own subscribers only with
    /// `local` notifications, every server's through a notification plugin.
    pub notifications: &'a dyn NotificationSender,
}

/// Reaps every repository that can hold a lock in `store`, in one call to the store, announcing
/// the confirmed locks it released, as [`notify_unlocked`] does, a batch at a time as the store
/// hands them over ([`reap_into`]), so the sweep holds at most one batch of released locks, then
/// counts what it released in `lock.abandoned` and `lock.expired`, and the repositories whose reap
/// failed in `reap.failed`. Returns those counts, with [`Reaped::released`] empty.
///
/// [`reap_into`]: lore_revision::lock::causal::CausalLockStore::reap_into
///
/// The in-memory store reaps the repositories its index lists, as
/// [`LocalCausalLockStore::reap_indexed_into`](crate::lock::causal::LocalCausalLockStore::reap_indexed_into)
/// does; a plugin's store reaps every repository the server's stores list.
///
/// # Errors
///
/// The status of a plugin store's listing of the repositories that failed, as
/// [`list_held_until_error`] maps it, once the repositories listed before the failure are reaped,
/// counted and announced.
pub async fn reap_all(
    store: &CausalStore,
    stores: &SweepStores<'_>,
    metrics: &CausalLockMetrics,
) -> Result<Reaped, Status> {
    let mut reaped = Reaped::default();
    let mut announce = Announce {
        notifications: stores.notifications,
        naming: UnlockNaming::new(stores.immutable.clone(), stores.mutable.clone()),
    };
    let error = match store {
        CausalStore::Local(local) => {
            local.reap_indexed_into(&mut reaped, &mut announce).await;
            None
        }
        CausalStore::Plugin(_) => {
            let (repositories, error) =
                list_held_until_error(stores.immutable, stores.mutable).await;
            store
                .reap_into(&repositories, &mut reaped, &mut announce)
                .await;
            error
        }
    };
    metrics.count_reaped(&reaped);
    error.map_or(Ok(reaped), Err)
}

/// Announces each batch of locks a reap hands over, as [`notify_unlocked`] does.
struct Announce<'a> {
    notifications: &'a dyn NotificationSender,
    naming: UnlockNaming,
}

#[async_trait]
impl ReapSink for Announce<'_> {
    async fn take(&mut self, released: &mut Vec<ReleasedLock>) {
        notify_unlocked(self.notifications, &mut self.naming, released).await;
        released.clear();
    }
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
    stores: &SweepStores<'_>,
    metrics: &CausalLockMetrics,
    shutdown: watch::Receiver<bool>,
) {
    every(interval, shutdown, async || {
        if let Err(error) = reap_all(store, stores, metrics).await {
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

/// Runs the reaper every `reap_interval` and the sampler every `sample_interval` over `store`,
/// both starting at once, until `shutdown` turns true or its sender is dropped, and returns once
/// both have stopped. Their metrics are the instruments of the `lore.causal_lock` namespace.
pub async fn sweep_until_shutdown(
    store: CausalStore,
    immutable: Arc<dyn ImmutableStore>,
    mutable: Arc<dyn MutableStore>,
    notifications: Arc<dyn NotificationSender>,
    reap_interval: Duration,
    sample_interval: Duration,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let metrics = CausalLockMetrics::new(&CausalLockInstrumentProvider);
    let stores = SweepStores {
        immutable: &immutable,
        mutable: &mutable,
        notifications: notifications.as_ref(),
    };
    tokio::join!(
        reap_every(reap_interval, &store, &stores, &metrics, shutdown.clone()),
        sample_every(sample_interval, &store, &metrics, shutdown),
    );
    Ok(())
}
