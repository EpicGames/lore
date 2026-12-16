// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_obliterate` — delete content at `(partition, address)`.
//!
//! Each item drives `ImmutableStore::obliterate` locally and, when the handle has a remote,
//! the transport's `Admin::obliterate` in parallel. The two sides report independently into
//! `local_success` / `remote_success` on `OBLITERATE_ITEM_COMPLETE`; `error` is set when
//! either side fails. With no remote configured, `remote_success=1` reflects "no remote was
//! consulted, treat as no-op success".
//!
//! The op is idempotent on both sides: an address not present on a side reports success for
//! that side — the local store surfaces `AddressNotFound` and the transport surfaces
//! `ProtocolError::NotFound`; both are mapped to success at this layer.

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::Partition;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::store::event::LoreStorageObliterateItemCompleteEventData;
use lore_storage::StorageError;
use lore_storage::store_types::StoreObliterateStats;
use lore_transport::ProtocolError;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::storage::call::storage_call;
use crate::storage::handle::LoreStore;
use crate::storage::invalid_item;
use crate::storage::store::StoreInternal;
use crate::storage::unstarted_item;

/// One obliterate item — the `(partition, address)` to delete.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreStorageObliterateItem {
    /// Caller-chosen id echoed back in `OBLITERATE_ITEM_COMPLETE`
    pub id: u64,
    /// Partition to delete from; the zero/default partition rejects with `INVALID_ARGUMENTS`
    pub partition: Partition,
    /// Content address to delete; absence on a side is idempotent success for that side
    pub address: Address,
}

/// Arguments for `lore_storage_obliterate`.
#[repr(C)]
#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(obliterate_local)]
pub struct LoreStorageObliterateArgs {
    /// Open storage handle
    pub handle: LoreStore,
    /// Addresses to delete; each runs independently and emits its own `OBLITERATE_ITEM_COMPLETE`
    pub items: LoreArray<LoreStorageObliterateItem>,
}

/// Delete one or more `(partition, address)` entries.
pub fn obliterate(
    globals: LoreGlobalArgs,
    args: LoreStorageObliterateArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, obliterate_local)
}

async fn obliterate_local(
    globals: LoreGlobalArgs,
    args: LoreStorageObliterateArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    let per_call = crate::storage::store::PerCallFlags::from_globals(&globals);
    armed(storage_call(
        globals,
        callback,
        handle,
        args,
        obliterate,
        async move |store, args| {
            let items = args.items.as_slice();
            if items.is_empty() {
                return Ok::<(), StorageError>(());
            }
            let effective = store.effective_flags(per_call)?;

            crate::storage::fan_out_items!(
                items,
                "obliterate",
                |item| {
                    let store = store.clone();
                    async move { obliterate_item(store, &item, effective).await }
                },
                unstarted = |item| emit_complete(
                    item,
                    LegOutcome::Failed(unstarted_item()),
                    LegOutcome::Skipped
                ),
            )
        },
    ))
    .await
}

/// Per-leg outcome of an obliterate. `Skipped` means the leg was suppressed by bound or
/// per-call flags before any work ran; the caller distinguishes this from `Success` so the
/// terminal event reports the truth (`local_success=0, local_skipped=1` instead of a
/// misleading `local_success=1`).
enum LegOutcome {
    Success,
    Skipped,
    Failed(StorageError),
}

impl LegOutcome {
    /// The error this leg failed with. A skipped leg reports none: it ran no work to fail.
    fn failure(self) -> Option<StorageError> {
        match self {
            LegOutcome::Failed(err) => Some(err),
            LegOutcome::Success | LegOutcome::Skipped => None,
        }
    }
}

/// Resolve one obliterate item. With no remote configured the remote side is reported as
/// `Skipped`. With a remote, the local + remote calls run in parallel via `tokio::join!`
/// so neither blocks the other.
///
/// Bound flags suppress one side: `effective.no_remote` reports the remote leg as skipped;
/// `effective.no_local` reports the local leg as skipped. Skipped legs do not count as
/// errors, but they also do not falsely report success.
///
/// The local leg runs to its end. The remote leg stops at a cancel only in the admin client's wait
/// to send its request again after the remote asked it to slow down, where the remote has not
/// applied the request it answered, and fails with `Cancelled`. A reconnect of the admin client
/// runs to its end, and the request is sent again on the channel it makes.
async fn obliterate_item(
    store: Arc<StoreInternal>,
    item: &LoreStorageObliterateItem,
    effective: crate::storage::store::EffectiveFlags,
) -> Result<(), StorageError> {
    if item.partition == Partition::default() {
        return emit_complete(
            item,
            LegOutcome::Failed(invalid_item("item names the default partition")),
            LegOutcome::Skipped,
        );
    }

    let store_for_local = store.clone();
    let local_fut = async move {
        if effective.no_local {
            return LegOutcome::Skipped;
        }
        let stats = Arc::new(StoreObliterateStats::default());
        let obliterated = store_for_local
            .immutable
            .clone()
            .obliterate(item.partition, item.address, stats)
            .await;
        // Idempotent: an absent address is success.
        let obliterated = match obliterated {
            Err(err) if err.is_address_not_found() => Ok(()),
            outcome => outcome,
        };
        match obliterated.forward::<StorageError>("obliterating the local payload") {
            Ok(()) => LegOutcome::Success,
            Err(err) => LegOutcome::Failed(err),
        }
    };

    let remote_fut = async {
        if effective.no_remote {
            return LegOutcome::Skipped;
        }
        let Some(remote) = store.remote.clone() else {
            return LegOutcome::Skipped;
        };
        // The admin obliterate handler authorizes via JWT-scoped `can_obliterate`, not the
        // per-connection session map, so no `ensure_partition_authorized` round-trip needed.
        let admin = match remote.admin(item.partition).await {
            Ok(admin) => admin,
            Err(err) => {
                return LegOutcome::Failed(lore_storage::error::protocol_error_to_storage(
                    err,
                    item.address,
                ));
            }
        };
        match admin.obliterate(item.address).await {
            Ok(()) | Err(ProtocolError::NotFound(_)) => LegOutcome::Success,
            Err(err) => {
                let storage_err = lore_storage::error::protocol_error_to_storage(err, item.address);
                // Idempotent: an absent address is success.
                if storage_err.is_address_not_found() {
                    LegOutcome::Success
                } else {
                    LegOutcome::Failed(storage_err)
                }
            }
        }
    };

    let (local_outcome, remote_outcome) = tokio::join!(local_fut, remote_fut);
    emit_complete(item, local_outcome, remote_outcome)
}

/// Emit the item's terminal event and return the outcome that was sent.
///
/// A remote leg stopped by a cancel makes the item's error `Cancelled`, so the item reports that it
/// did not run to its end, with a failure of the local leg on its trace. Otherwise a local error
/// wins over a remote one, as the more actionable of the two (disk full, lock contention) against a
/// typically transient remote one.
fn emit_complete(
    item: &LoreStorageObliterateItem,
    local: LegOutcome,
    remote: LegOutcome,
) -> Result<(), StorageError> {
    let local_success = u8::from(matches!(local, LegOutcome::Success));
    let local_skipped = u8::from(matches!(local, LegOutcome::Skipped));
    let remote_success = u8::from(matches!(remote, LegOutcome::Success));
    let remote_skipped = u8::from(matches!(remote, LegOutcome::Skipped));
    let result = match (local.failure(), remote.failure()) {
        (local, Some(mut remote)) if remote.is_cancelled() => {
            if let Some(local) = local {
                remote.push_context(format!("obliterating the local payload: {local}"));
            }
            Err(remote)
        }
        (local, remote) => local.or(remote).map_or(Ok(()), Err),
    };
    let address = if result.is_ok() {
        item.address
    } else {
        Address::default()
    };
    LoreEvent::StorageObliterateItemComplete(LoreStorageObliterateItemCompleteEventData {
        id: item.id,
        address,
        local_success,
        remote_success,
        local_skipped,
        remote_skipped,
        error: LoreErrorDetail::from_result(&result),
    })
    .send();
    result
}
