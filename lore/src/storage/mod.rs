// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Content-addressed storage API.
//!
//! Exposes the `ImmutableStore` / `MutableStore` primitives as a first-class
//! C ABI surface that can be driven without a filesystem working tree.
//!
//! C ABI types referenced by the API live in their original crates:
//! `Partition` in `lore_base::types`, `StoreMatch` in
//! `lore_storage::store_types`, `LoreBytes` and `LoreErrorDetail` in
//! `lore_revision::event`. The handle type [`handle::LoreStore`] is defined
//! here.
//!
//! # Item fan-out
//!
//! The item-taking entry points fan out through `fan_out_items`: one task per item for a batch of
//! several, the calling task for a batch of one. `lore_storage_copy` settles a per-item outcome
//! wider than the item's result, and `lore_storage_get_metadata` routes each item, spawning only
//! the items its local probe missed.
//!
//! Every item-taking entry point takes a cancel. Each checks before it starts an item, and at a
//! cancel starts no more, waits for the items it started, reports each item it did not start as
//! cancelled, and fails with `Cancelled`. A started item runs to its end, except that a file item
//! larger than one fragment stops before its next fragment and reports `Cancelled`. No item
//! stops part way inside a store read or write, so a write or a read that another call shares
//! always lands.
//!
//! # Callback contract
//!
//! Every entry point in this module accepts a `LoreEventCallback` that the runtime invokes
//! synchronously to deliver per-item events, the terminal `Complete`, and the final `End`.
//! The callback **must not re-enter the storage API on the same handle**. Re-entry —
//! invoking another `lore_storage_*` call from inside the callback — risks deadlock against
//! the in-flight counter and the per-handle dispatch path. Callers that need to chain ops
//! should record the result and dispatch from the caller's own thread after `End` fires.
//!
//! Re-entry on a different handle is allowed but discouraged: the second call's events
//! interleave with the first's on the caller's event stream and there is no runtime
//! enforcement that prevents the deadlock if both calls happen to share resources. Treat
//! the callback as a notification sink, not a control point.
//!
//! # Example
//!
//! ```ignore
//! use std::sync::Mutex;
//! use lore_revision::event::LoreEvent;
//! use lore_revision::interface::LoreEventCallback;
//!
//! let captured: std::sync::Arc<Mutex<Vec<LoreEvent>>> = Default::default();
//! let captured_for_cb = captured.clone();
//! let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
//!     // Record the event — DO NOT call back into lore::storage::* here.
//!     captured_for_cb.lock().unwrap().push(event.clone());
//! }));
//! // ... pass `callback` to lore::storage::put / get / etc.
//! ```

#[cfg(not(feature = "test-util"))]
pub(crate) mod call;
#[cfg(feature = "test-util")]
pub mod call;
pub mod close;
pub mod copy;
pub mod flush;
pub mod get;
pub mod get_file;
pub mod get_file_resolved;
pub mod get_metadata;
pub mod get_resolved;
pub mod handle;
#[cfg(not(feature = "test-util"))]
pub(crate) mod lent;
#[cfg(feature = "test-util")]
pub mod lent;
pub mod mutable_compare_and_swap;
pub mod mutable_list;
pub mod mutable_load;
pub mod mutable_store;
pub mod obliterate;
pub mod open;
pub mod put;
pub mod put_file;
pub mod put_file_resolved;
pub mod put_resolved;
#[cfg(not(feature = "test-util"))]
pub(crate) mod store;
#[cfg(feature = "test-util")]
pub mod store;
pub mod upload;

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use lore_base::cancellation::CancellationCheck;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::immutable::send_fragment_stats;
use lore_revision::store::event::LoreStoragePutItemCompleteEventData;
use lore_revision::store::event::LoreStoragePutStatsEventData;
use lore_storage::FragmentWriteCounts;
use lore_storage::StorageError;
use lore_storage::StoreResult;

/// Close every storage handle currently registered with the library.
///
/// Drains the registry atomically (no new ops can find the handles after this call enters)
/// and runs the drain sequence — mark invalid, await in-flight counter, spawn flush — for
/// each one. Per-handle drains run in parallel: with N handles, wall time is the slowest
/// drain rather than the sum. Returns once every handle is invalidated and drained; the
/// per-handle flushes continue in tasks the library shutdown waits for. The library shutdown
/// path calls this before tearing down the runtime.
///
/// Per-handle flushes pass `sync_data = false` (no fsync), so shutdown does not wait on a sync
/// of every store; `lore_storage_close` is the path for callers that want a synced flush.
pub async fn close_all_handles() {
    drain_in_parallel(handle::drain_all()).await;
}

/// Close every storage handle whose owning IPC connection matches `connection_id`.
///
/// This is the teardown of a server-side connection that drops without a `lore_storage_close`
/// for the handles it opened. The registry walks itself, draining matching entries and running
/// the drain sequence on each. Client-mode handles (no connection id recorded) are unaffected.
/// Per-handle drains run in parallel.
///
/// Buffers across the IPC boundary: the `LoreBytes` a `lore_storage_put` or
/// `lore_storage_put_resolved` item views crosses as its bytes, which the service reads in the
/// message they arrived in. A get item's `data_out` names memory the service cannot write, so it
/// does not cross, and a relayed get answers with `GET_DATA` events instead.
///
/// Revision tree handles loaded against a storage handle the connection opened are closed too,
/// whether that storage handle is still open or was closed, and this is the only path that
/// closes one for its caller: elsewhere a tree outlives its parent by design, but a dropped
/// connection leaves nobody to release it. The trees drain in parallel, before the storage
/// handles. As [`crate::revision_tree::drain_in_parallel`] describes, a tree on a storage
/// handle still open leaves its flush to that handle's, and one on a storage handle closed
/// flushes the stores itself. The trees' drain waits at most 10 seconds for their calls in
/// flight; a tree whose calls end later is flushed once they have. The storage handles' drain
/// waits for their calls without a bound.
pub async fn close_for_connection(connection_id: u64) {
    let entries = handle::drain_for_connection(connection_id);
    crate::revision_tree::close_for_connection(connection_id).await;
    drain_in_parallel(entries).await;
}

/// Run the drain sequence for each entry concurrently: every drain fires its own task so the
/// total wall time is bounded by the slowest drain, not the sum. The flush spawned inside is
/// fire-and-forget; what runs in parallel here is the in-flight-counter await and the join of
/// the claims each flush holds.
///
/// Exposed at `pub(crate)` so the unit tests can exercise the close logic on an explicit
/// entry list rather than the process-global registry — running the test against the live
/// registry would close handles owned by other concurrent tests.
#[lore_macro::test_pub]
pub(crate) async fn drain_in_parallel(entries: Vec<(u64, std::sync::Arc<store::StoreInternal>)>) {
    use tokio::task::JoinSet;
    let mut tasks: JoinSet<()> = JoinSet::new();
    for (_, store) in entries {
        lore_base::lore_spawn!(tasks, async move {
            store.mark_invalid_and_await().await;
            let claims = close::claims_for_flush(&store);
            drop(close::spawn_flush(
                &store,
                claims,
                lore_storage::FlushOptions::default(),
            ));
        });
    }
    while tasks.join_next().await.is_some() {}
}

/// The content range an item asks for, or `None` for the whole content.
///
/// `length == 0` reads to the end of the content, which makes a zeroed pair — what a caller
/// that has never heard of ranges passes, and what `Default` gives — mean the whole content.
/// So the range fields are inert until someone sets them.
///
/// Both fields are `u64` because content is: `Fragment::size_content` is a `u64` and a
/// repository may hold blobs past 4 GiB. Saturating rather than wrapping on the way down to
/// `usize` keeps a 32-bit target reading to the end of what it can address instead of wrapping
/// to a short read; the storage layer clamps to the content that exists either way.
pub(crate) fn item_content_range(offset: u64, length: u64) -> Option<std::ops::Range<usize>> {
    if offset == 0 && length == 0 {
        return None;
    }
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let end = if length == 0 {
        usize::MAX
    } else {
        start.saturating_add(usize::try_from(length).unwrap_or(usize::MAX))
    };
    Some(start..end)
}

/// What writing one item produced, in the shape `PUT_ITEM_COMPLETE` reports it.
///
/// Shared by `put`, `put_file`, `put_resolved` and `put_file_resolved`: each resolves an item to
/// exactly this and then emits one `LoreStoragePutItemCompleteEventData` from it. One type rather
/// than four identical tuples, so a field cannot be read out of position and a new field lands in
/// every op at once.
pub(crate) struct PutItemOutcome {
    /// Address the content is stored under.
    pub(crate) address: Address,
    /// Whether the local store holds the content.
    pub(crate) stored_local: bool,
    /// Whether the content reached the remote, or was already durable there. Named for the event
    /// field it feeds; the write path calls the same thing `stored_durable`.
    pub(crate) stored_remote: bool,
}

impl PutItemOutcome {
    /// The outcome of a completed write, whichever write function produced it — `write_content`,
    /// `write_from_file` and `write_resolved` all report a `StoreResult`.
    ///
    /// A remote leg that failed is not an error here: the write returns `Ok` as long as the local
    /// store took the content, and `stored_remote` is what tells the two apart.
    pub(crate) fn from_write(written: StoreResult) -> Self {
        Self {
            address: written.address,
            stored_local: written.stored_local,
            stored_remote: written.stored_durable,
        }
    }

    /// Emit the item's `PUT_ITEM_COMPLETE` and return the outcome that was sent. A failed item
    /// reports no address and neither placement flag.
    pub(crate) fn emit(id: u64, result: Result<Self, StorageError>) -> Result<(), StorageError> {
        let placed = result.as_ref().ok();
        LoreEvent::StoragePutItemComplete(LoreStoragePutItemCompleteEventData {
            id,
            address: placed.map_or_else(Address::default, |outcome| outcome.address),
            error: LoreErrorDetail::from_result(&result),
            stored_local: u8::from(placed.is_some_and(|outcome| outcome.stored_local)),
            stored_remote: u8::from(placed.is_some_and(|outcome| outcome.stored_remote)),
        })
        .send();
        result.map(|_| ())
    }
}

/// An item rejected on its own arguments, before any store work. `reason` becomes the item event's
/// error message.
#[lore_macro::test_pub]
pub(crate) fn invalid_item(reason: impl Into<String>) -> StorageError {
    StorageError::from(lore_base::error::InvalidArguments {
        reason: reason.into(),
    })
}

/// The error for a range whose start lies beyond the content it names.
pub(crate) fn offset_past_end(offset: u64, size_content: u64) -> StorageError {
    invalid_item(format!(
        "item offset {offset} starts past the {size_content} byte content"
    ))
}

/// How actionable a failure is, highest first. A rejected argument is the caller's own bug and
/// ranks above everything. An internal failure points at the store or the server. `SlowDown` asks
/// for a retry. A lookup miss is the most expected failure, so it ranks last.
///
/// Every way a lookup can miss has to be named here. A remote miss arrives as `NotFound` or
/// `NoRemote` rather than `AddressNotFound`, and leaving those to the internal fallthrough would
/// let one absent key outrank, and so hide, a `SlowDown` raised by another item of the same batch.
fn severity(err: &StorageError) -> u8 {
    const CALLER_FIXABLE: u8 = 4;
    const INTERNAL: u8 = 3;
    const RETRYABLE: u8 = 2;
    const MISS: u8 = 1;

    if err.is_invalid_arguments() || err.is_oversized() {
        CALLER_FIXABLE
    } else if err.is_slow_down() {
        RETRYABLE
    } else if err.is_address_not_found()
        || err.is_payload_not_found()
        || err.is_not_found()
        || err.is_no_remote()
    {
        MISS
    } else {
        INTERNAL
    }
}

/// Run one batched op's items and reduce their outcomes to the call-level result.
///
/// A batch of several runs one task per item and awaits them all before returning; a batch of one
/// runs on the calling task. Spawning a single item would hand it to a worker thread and wait to be
/// woken — a thread round trip to do work the calling thread is already blocked waiting for, and one
/// address or key is the shape most calls arrive in. `LORE_CONTEXT` is a task-local and the work
/// stays in the caller's task, so it needs no propagating; `ObservedTask` is skipped because there
/// is no task to report the lifecycle of.
///
/// `$items` names the op's item slice. `$item` binds the item `$future` is to run: borrowed
/// straight out of `$items` for a batch of one, and an owned clone per spawned item, which a
/// `'static` task has to have. `$future` therefore takes it as `&$item`, and the per-item function
/// takes the item by reference — a batch of one then copies nothing, which for an item owning a
/// `LoreString` would otherwise cost an allocation on the path this exists to make cheap. In the
/// `@outcomes` and `@routed` forms, `|&$item|` binds an item of a `Copy` type by value for a batch
/// of one and for a spawned item. For a batch of one, the binding ends once the item's future is
/// built, so the call holds no copy of the item while it awaits the item.
///
/// `$future` is evaluated once for each item the call runs inline or spawns, and must produce a
/// `Send + 'static` future resolving to the item's outcome, its `Result<(), StorageError>` or what
/// `$settle` turns into it; per-item setup that borrows the op's locals — resolving a session out
/// of a `SessionReuse`, cloning the store — belongs inside it, as it runs before the future is
/// spawned. That setup must be infallible: a `?` or `return` part-way through the loop would drop
/// the `JoinSet` and abort the items already in flight.
///
/// Every spawned item is joined before returning, and a task that yields no result counts as an
/// internal failure, so no item's slot is lost.
///
/// The `@outcomes` form answers the [`ItemOutcomes`] of the items, for an op that reduces them
/// itself. It takes `settle = |$out| $settle`, which turns what `$future` resolves to, possibly an
/// outcome wider than the item's result, into that result as each item ends. The `@routed` form
/// takes `$route` in place of `$future`: evaluated on the calling task, it may await, and answers
/// `ControlFlow::Continue` with the item's future to run, or `ControlFlow::Break` with the outcome
/// of an item it settled itself, which costs no task.
///
/// With `stats = $stats` true, the call sends `STORAGE_PUT_STATS` once every item has finished
/// ([`ItemOutcomes::into_put_call_result`]).
///
/// The call checks for a cancel before it spawns or routes each item, with one
/// [`CancellationCheck`] taken before the first, and each spawned item checks again as its task
/// first runs ([`ItemTask`]), so a cancel reaches the items that were spawned and have not run. At
/// a cancel the call spawns no more items, an item whose task has not run yet does not start, and
/// the items that started send their own terminal events. The call evaluates `$cancelled` for each
/// item that did not start, bound by reference to `$unstarted`, as it joins the items, and after
/// the join for those it never spawned. `$cancelled` sends the item's terminal event with
/// [`unstarted_item`] as its error, and returns the outcome it sent. The call fails with
/// `Cancelled` ([`ItemOutcomes::into_call_result`]). No check of the call lies inside an item. An
/// item may stop at a check or a wait of its own that gives way to the cancel, between two store
/// reads or writes and never part way through one, as the write or read of a file larger than one
/// fragment does between its fragments, and as an obliterate does in its wait to send its request
/// to the remote again: it then reports `Cancelled`, which makes the call fail with `Cancelled`
/// too.
///
/// A macro rather than a function because `ObservedTask` records `Location::caller()` and the server
/// labels its task metrics with it: expanding at the op's own line keeps one label per op, where a
/// shared function body would report every op at a single location.
///
/// [`CancellationCheck`]: lore_base::cancellation::CancellationCheck
macro_rules! fan_out_items {
    (@$form:ident $items:ident, |&$item:ident| $($rest:tt)*) => {
        $crate::storage::fan_out_items!(@$form $items, single = &$item, spawned = $item, $($rest)*)
    };
    (@$form:ident $items:ident, |$item:ident| $($rest:tt)*) => {
        $crate::storage::fan_out_items!(@$form $items, single = $item, spawned = $item, $($rest)*)
    };
    (@outcomes $items:ident, single = $single:pat, spawned = $spawned:pat, $future:expr,
        settle = |$out:ident| $settle:expr,
        unstarted = |$unstarted:ident| $cancelled:expr $(,)?) => {
        $crate::storage::fan_out_items!(
            @fan_out $items,
            single = $single,
            spawned = $spawned,
            inline = (direct $future),
            route = ::core::ops::ControlFlow::Continue($future),
            settle = |$out| $settle,
            unstarted = |$unstarted| $cancelled,
        )
    };
    (@routed $items:ident, single = $single:pat, spawned = $spawned:pat, $route:expr,
        settle = |$out:ident| $settle:expr,
        unstarted = |$unstarted:ident| $cancelled:expr $(,)?) => {
        $crate::storage::fan_out_items!(
            @fan_out $items,
            single = $single,
            spawned = $spawned,
            inline = (routed $route),
            route = $route,
            settle = |$out| $settle,
            unstarted = |$unstarted| $cancelled,
        )
    };
    (@inline (direct $future:expr), $source:ident, $single:pat, |$out:ident| $settle:expr) => {{
        let $out = {
            let $single = $source;
            $future
        }
        .await;
        $settle
    }};
    (@inline (routed $route:expr), $source:ident, $single:pat, |$out:ident| $settle:expr) => {
        'item: {
            let future = match {
                let $single = $source;
                $route
            } {
                ::core::ops::ControlFlow::Continue(future) => future,
                ::core::ops::ControlFlow::Break(settled) => break 'item settled,
            };
            let $out = future.await;
            $settle
        }
    };
    (@fan_out $items:ident, single = $single:pat, spawned = $spawned:pat, inline = $inline:tt,
        route = $route:expr,
        settle = |$out:ident| $settle:expr,
        unstarted = |$unstarted:ident| $cancelled:expr $(,)?) => {{
        if let [single] = $items {
            if ::lore_base::cancellation::check_cancelled().is_err() {
                let $unstarted = single;
                let mut outcomes = $crate::storage::ItemOutcomes::default();
                outcomes.push_unstarted($cancelled);
                outcomes
            } else {
                // A borrow of a `|$item|` binding is a re-borrow only here, where the binding is
                // already a reference; the spawned arm needs that borrow to reach its owned clone.
                #[allow(clippy::needless_borrow)]
                let result = $crate::storage::fan_out_items!(
                    @inline $inline, single, $single, |$out| $settle
                );
                let mut outcomes = $crate::storage::ItemOutcomes::default();
                outcomes.push(result);
                outcomes
            }
        } else {
            let cancellation = ::lore_base::cancellation::CancellationCheck::current();
            let mut tasks: ::tokio::task::JoinSet<$crate::storage::ItemTaskOutput<_>> =
                ::tokio::task::JoinSet::new();
            let mut started = 0;
            let mut outcomes = {
                let mut settled_inline = $crate::storage::ItemOutcomes::default();
                for next in $items {
                    if cancellation.check().is_err() {
                        break;
                    }
                    let $spawned = next.clone();
                    match $route {
                        ::core::ops::ControlFlow::Continue(future) => {
                            ::lore_base::lore_spawn!(
                                tasks,
                                $crate::storage::ItemTask::new(
                                    started,
                                    cancellation.clone(),
                                    future
                                )
                            );
                        }
                        ::core::ops::ControlFlow::Break(settled) => settled_inline.push(settled),
                    }
                    started += 1;
                }
                drop(cancellation);
                settled_inline
            }
            .drain(tasks, |$out| $settle, |index| {
                let $unstarted = &$items[index];
                $cancelled
            })
            .await;
            for $unstarted in &$items[started..] {
                outcomes.push_unstarted($cancelled);
            }
            outcomes
        }
    }};
    ($items:expr, $op_name:literal, stats = $stats:expr, |$item:ident| $future:expr,
        unstarted = |$unstarted:ident| $cancelled:expr $(,)?) => {{
        let items = $items;
        let total = items.len();
        $crate::storage::fan_out_items!(
            @outcomes items,
            |$item| $future,
            settle = |result| result,
            unstarted = |$unstarted| $cancelled,
        )
            .into_put_call_result($stats, total, $op_name)
    }};
    ($items:expr, $op_name:literal, |$item:ident| $future:expr,
        unstarted = |$unstarted:ident| $cancelled:expr $(,)?) => {{
        let items = $items;
        let total = items.len();
        $crate::storage::fan_out_items!(
            @outcomes items,
            |$item| $future,
            settle = |result| result,
            unstarted = |$unstarted| $cancelled,
        )
            .into_call_result(total, $op_name)
    }};
}
pub(crate) use fan_out_items;

/// The error an item a cancelled call did not start reports on its terminal event.
pub(crate) fn unstarted_item() -> StorageError {
    StorageError::from(lore_base::error::Cancelled)
}

/// What a spawned item's task answers: the item's index in its call's items, and `T`, what its
/// future resolves to, or `None` where a cancel reached it before it started.
pub(crate) type ItemTaskOutput<T> = (usize, Option<T>);

/// The task of one item of a batch: polls `item`, the item's own future, only where its call has
/// not been cancelled when the task first runs, and otherwise answers `None` and drops it unpolled,
/// so that the item never starts.
///
/// A wrapper polled in place rather than an `async` block awaiting `item`, which would hold the
/// item's future twice.
#[pin_project::pin_project]
pub(crate) struct ItemTask<F> {
    index: usize,
    /// The call's cancellation, taken at the task's first poll.
    cancellation: CancellationCheck,
    #[pin]
    item: F,
}

impl<F> ItemTask<F> {
    /// The task of the item at `index`, which `cancellation` stops before it starts.
    pub(crate) fn new(index: usize, cancellation: CancellationCheck, item: F) -> Self {
        Self {
            index,
            cancellation,
            item,
        }
    }
}

impl<F: Future> Future for ItemTask<F> {
    type Output = ItemTaskOutput<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if std::mem::take(this.cancellation).check().is_err() {
            return Poll::Ready((*this.index, None));
        }
        this.item.poll(cx).map(|result| (*this.index, Some(result)))
    }
}

/// Reduces the per-item outcomes to the call-level result as they arrive.
///
/// Only the dominant failure, the failure count and the count of items a cancel stopped are kept,
/// not every item's result. A `StorageError` carries its own trace, so holding one per item
/// would make the call's peak memory follow the item count.
#[lore_macro::test_pub]
#[derive(Default)]
pub(crate) struct ItemOutcomes {
    failed: usize,
    /// The items a cancel kept from starting, or stopped at a check or wait of their own.
    stopped: usize,
    dominant: Option<StorageError>,
}

impl ItemOutcomes {
    /// Fold one item's outcome in. An item that failed with `Cancelled` stopped at a cancel, and
    /// makes the call fail with `Cancelled`.
    #[lore_macro::test_pub]
    pub(crate) fn push(&mut self, result: Result<(), StorageError>) {
        if let Err(err) = result {
            self.failed += 1;
            self.stopped += usize::from(err.is_cancelled());
            self.consider(err);
        }
    }

    /// Fold in an item a cancel left unstarted, with `reported`, the outcome its terminal event
    /// carried, which counts as failed where it is an error, as [`unstarted_item`] is. The item
    /// makes the call fail with `Cancelled`.
    #[lore_macro::test_pub]
    pub(crate) fn push_unstarted(&mut self, reported: Result<(), StorageError>) {
        self.failed += usize::from(reported.is_err());
        self.stopped += 1;
    }

    /// Keep `err` as the call's failure when it outranks what is held, by [`severity`]. A later
    /// failure of equal rank replaces the earlier one, so ties report the most recent.
    fn consider(&mut self, err: StorageError) {
        let outranks = self
            .dominant
            .as_ref()
            .is_none_or(|held| severity(&err) >= severity(held));
        if outranks {
            self.dominant = Some(err);
        }
    }

    /// Fold in every per-item task, turning a `JoinError` (task panic or cancellation) into an
    /// internal failure so no item's slot is lost. A started item's task answers `T`, which
    /// `settle` turns into the item's outcome. An item a cancel reached before it started is
    /// reported with `unstarted`, called with its index, as [`Self::push_unstarted`] folds it.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn drain<T: 'static>(
        mut self,
        mut tasks: tokio::task::JoinSet<ItemTaskOutput<T>>,
        mut settle: impl FnMut(T) -> Result<(), StorageError>,
        mut unstarted: impl FnMut(usize) -> Result<(), StorageError>,
    ) -> impl Future<Output = Self> {
        async move {
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((_, Some(output))) => self.push(settle(output)),
                    Ok((index, None)) => self.push_unstarted(unstarted(index)),
                    Err(err) => self.push(Err(StorageError::internal_with_context(
                        err,
                        "joining item task",
                    ))),
                }
            }
            self
        }
    }

    /// [`Self::into_call_result`] of a put or upload call, after sending its `STORAGE_PUT_STATS`
    /// for the `total` items where `stats` is set.
    ///
    /// The call's execution context is its own, so its fragment counters cover exactly the writes
    /// of these items and need no baseline.
    pub(crate) fn into_put_call_result(
        self,
        stats: bool,
        total: usize,
        op_name: &str,
    ) -> Result<(), StorageError> {
        if stats {
            send_fragment_stats(&FragmentWriteCounts::default(), |fragments| {
                LoreEvent::StoragePutStats(LoreStoragePutStatsEventData {
                    items: total as u64,
                    items_failed: self.failed as u64,
                    fragments,
                })
            });
        }
        self.into_call_result(total, op_name)
    }

    /// The call-level result: `Cancelled` where a cancel stopped an item, and otherwise the dominant
    /// failure, reported with its own code and message. How many items failed, or were stopped,
    /// belongs to no single error, so it lands on the trace as context.
    #[lore_macro::test_pub]
    pub(crate) fn into_call_result(self, total: usize, op_name: &str) -> Result<(), StorageError> {
        let (failed, stopped) = (self.failed, self.stopped);
        if stopped > 0 {
            return Err(unstarted_item()).forward_with::<StorageError, _>(|| {
                format!("{stopped}/{total} {op_name} items stopped by a cancel")
            });
        }
        match self.dominant {
            None => Ok(()),
            Some(dominant) => Err(dominant).forward_with::<StorageError, _>(|| {
                format!("{failed}/{total} {op_name} items failed")
            }),
        }
    }
}
