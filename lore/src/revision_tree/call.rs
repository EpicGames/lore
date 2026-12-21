// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Dispatch helper for the low-level memory-based revision control API.
//!
//! `revision_tree_call` mirrors [`crate::storage::call::storage_call`] but
//! looks up a [`crate::revision_tree::handle::RevisionTreeInternal`]
//! instead of a `StoreInternal`. Every revision-tree verb goes through
//! this helper so the in-flight counter protocol and the `Complete` /
//! `End` event lifecycle apply uniformly. The verbs report a failure of the
//! State through [`EntryFailure`] and [`state_failure`], so a `SlowDown`, which
//! a caller can retry, reports `LORE_ERROR_CODE_SLOW_DOWN` on every verb. The verbs that write
//! links share here the rejections of their checks, and the comparison of a linked repository's
//! mounts with what their checks read ([`refuse_changed_mounts`]).

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Instant;

use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::SlowDown;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_error_set::FfiError;
use lore_error_set::Has;
use lore_error_set::HasTrace;
use lore_error_set::internal::SupportsInternalError;
use lore_error_set::prelude::*;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreErrorDetail;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::link::LinkError;
use lore_revision::link::is_stale_row;
use lore_revision::lore::execution_context;
use lore_revision::node::Node;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use lore_revision::stage::StageError;
use lore_revision::state::LinkReference;
use lore_revision::state::State;
use lore_revision::state::StateError;

use crate::call::setup_execution;
use crate::interface::LoreEventCallback;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeGuard;
use crate::revision_tree::handle::RevisionTreeInternal;
use crate::util::log_command_done;
use crate::util::log_command_info;

/// Errors emitted by the dispatch helper itself (not by the verb impl).
#[lore_macro::test_pub]
#[error_set]
enum DispatchError {
    InvalidArguments,
}

/// Run a revision-tree verb behind the in-flight counter protocol.
///
/// The helper:
/// 1. Sets up an `ExecutionContext` and enters its `LORE_CONTEXT` scope.
/// 2. Acquires a [`RevisionTreeGuard`] for the handle. If the handle is
///    unknown or already closed, invokes `on_handle_miss` with the arguments
///    (letting the verb emit its own `*Complete` terminal carrying the caller
///    id, or one per entry for a batch verb), then completes with the
///    handle-miss error detail and returns its error code without invoking the
///    verb impl.
/// 3. Passes a cloned `Arc<RevisionTreeInternal>` to the verb impl
///    (ownership transferred; the impl can fan it out to spawned tasks).
/// 4. Translates the impl's `Result` into a `Complete{status}` event.
/// 5. Drops the `RevisionTreeGuard` only *after* `Complete` fires — so
///    the in-flight counter decrement orders after the last result event.
///
/// # Contract expected of `command`
///
/// All work (including spawned tasks) the verb initiates must complete
/// before the returned future resolves — no background work outlives a
/// data verb. Use `JoinSet` / `join_all` to await spawned futures before
/// returning. A dropped call's `JoinSet` aborts its tasks, which tokio drops only
/// when it next polls them: a close does not wait for those, which only read the
/// store and change the closed tree's in-memory state, and a commit waits for them
/// through the claim's shares they hold, or through the claim the task that spawned
/// them holds until they end.
///
/// The verb reaches the handle's tree through
/// [`access_shared`](crate::revision_tree::handle::RevisionTreeInternal::access_shared),
/// [`claim_shared`](crate::revision_tree::handle::RevisionTreeInternal::claim_shared) or
/// [`access_exclusive`](crate::revision_tree::handle::RevisionTreeInternal::access_exclusive),
/// which is where a call states whether it can share the handle; a verb spawning tasks
/// that work on the tree hands them shares of one claim ([`SharedClaim`]), or spawns them
/// from a task of its own that holds the claim, awaits every one of them, and that a
/// dropped call does not stop, as the delete's batch does. This helper
/// does not take that lock: a verb holds it for as long as it uses the state, and taking
/// it here as well, or a second read in a task, would deadlock, since
/// `tokio::sync::RwLock` is write-preferring and a second read waits behind a queued
/// writer.
///
/// [`SharedClaim`]: crate::revision_tree::handle::SharedClaim
#[lore_macro::test_pub]
pub(crate) async fn revision_tree_call<Arg, T, F, Fut, ResT, ErrT, M>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    handle: LoreRevisionTree,
    args: Arg,
    caller: T,
    on_handle_miss: M,
    command: F,
) -> i32
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    M: FnOnce(&Arg),
    F: FnOnce(Arc<RevisionTreeInternal>, Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    let execution = setup_execution(globals, callback);

    LORE_CONTEXT
        .scope(execution, async move {
            let Some(guard) = RevisionTreeGuard::enter(handle) else {
                on_handle_miss(&args);
                let err = DispatchError::from(InvalidArguments {
                    reason: "revision tree handle is unknown or has been closed".into(),
                });
                return execution_context()
                    .dispatcher
                    .complete(LoreErrorDetail::from_error(&err))
                    .await;
            };

            log_command_info(&caller, &args);
            let time_start = Instant::now();

            let internal = guard.internal_clone();
            let detail = LoreErrorDetail::from_result(&command(internal, args).await);

            log_command_done(&caller, time_start);
            let status = execution_context().dispatcher.complete(detail).await;
            drop(guard);
            status
        })
        .await
}

/// How an entry of a revision-tree verb failed: the code of its strongest failure, kept as the
/// `u8` exit status the CLI reports it as, `Internal` as 255. Failures rank weakest first: none, a
/// cancel that kept the entry from starting, the State answering `SlowDown`, which a caller can
/// retry, then any other; of two of one rank the first is kept. One byte, so a verb keeping one per
/// entry keeps a byte per entry.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryFailure(u8);

impl EntryFailure {
    /// The entry has not failed.
    #[lore_macro::test_pub]
    pub(crate) const NONE: Self = Self::from_code(0);
    /// The State answered `SlowDown`: it gave up under concurrent changes, or its store asked it
    /// to slow down.
    #[lore_macro::test_pub]
    pub(crate) const SLOWED_DOWN: Self = Self::from_code(SlowDown::FFI_CODE);
    /// A cancel of the call kept the entry from starting.
    #[lore_macro::test_pub]
    pub(crate) const CANCELLED: Self = Self::from_code(Cancelled::FFI_CODE);
    /// A failure whose error is not known, such as that of a task that died.
    #[lore_macro::test_pub]
    pub(crate) const INTERNAL: Self = Self::from_code(lore_error_set::Internal::FFI_CODE);

    /// The failure with the code `code`, which every code fits as its exit status.
    const fn from_code(code: i32) -> Self {
        Self(code as u8)
    }

    /// How `error`, a State failure, fails the entry it met.
    #[lore_macro::test_pub]
    pub(crate) fn of(error: &StateError) -> Self {
        Self::from_code(error.ffi_code())
    }

    /// The failure's rank: 0 for none, 1 for a cancel, 2 for a `SlowDown` and 3 for any other.
    const fn rank(self) -> u8 {
        match self {
            Self::NONE => 0,
            Self::CANCELLED => 1,
            Self::SLOWED_DOWN => 2,
            _ => 3,
        }
    }

    /// Whether this failure ranks above `other`.
    #[lore_macro::test_pub]
    pub(crate) fn outranks(self, other: Self) -> bool {
        self.rank() > other.rank()
    }

    /// Takes in another failure of the same entry, keeping the stronger.
    #[lore_macro::test_pub]
    pub(crate) fn merge(&mut self, other: Self) {
        if other.outranks(*self) {
            *self = other;
        }
    }

    /// Whether the entry failed.
    #[lore_macro::test_pub]
    pub(crate) fn failed(self) -> bool {
        self != Self::NONE
    }

    /// The code the entry's terminal event reports. No type has the code 255, so
    /// [`Self::INTERNAL`] reports `Internal`.
    #[lore_macro::test_pub]
    pub(crate) fn code(self) -> LoreErrorCode {
        LoreErrorCode::from_ffi_code(i32::from(self.0))
    }

    /// The error of a call whose entries failed, the strongest of their failures `self`, with
    /// `context`: `Cancelled` where `self` is [`Self::CANCELLED`], which it is where no entry
    /// failed other than by a cancel; `SlowDown` where `self` is [`Self::SLOWED_DOWN`], which it is
    /// where every other failure slowed; `Internal` otherwise.
    #[lore_macro::test_pub]
    #[track_caller]
    pub(crate) fn call_error<E: ErrorSet + SupportsInternalError>(self, context: &str) -> E {
        match self {
            Self::CANCELLED => {
                let Err(error) =
                    Err::<Infallible, _>(StateError::from(Cancelled)).forward_any(context);
                error
            }
            Self::SLOWED_DOWN => state_failure(StateError::from(SlowDown), context),
            _ => E::internal(context),
        }
    }

    /// The outcome of a batch call of `total` entries, `applied` of which applied and the
    /// strongest of whose failures is `self`, once its staging of the moves queued on its tree
    /// answered `staged`: `staged` where every entry applied, the staging's error, as `Internal`,
    /// where it failed and every failure was a cancel, and otherwise [`Self::call_error`] with the
    /// count of `noun` that did not apply.
    #[lore_macro::test_pub]
    #[track_caller]
    pub(crate) fn batch_outcome<E: ErrorSet + SupportsInternalError>(
        self,
        applied: usize,
        total: usize,
        staged: Result<(), StageError>,
        noun: &str,
    ) -> Result<(), E> {
        let staged = match staged {
            Ok(()) => Ok(()),
            Err(error) => Err(E::internal_with_context(
                error,
                &format!("stage the moves of directories the {noun} were in"),
            )),
        };
        if applied == total {
            return staged;
        }
        let ended = if self == Self::CANCELLED {
            staged?;
            "stopped by a cancel"
        } else {
            "failed"
        };
        Err(self.call_error(&format!("{}/{total} {noun} {ended}", total - applied)))
    }
}

/// Emit the terminal for the call as a whole, carrying its `batch_id`.
#[lore_macro::test_pub]
pub(crate) fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

/// Reports each of `entries` cancelled through `report`, for a cancel that came before any of them
/// started, and returns the call's error, `Cancelled`, with the count of `noun` on its trace.
#[track_caller]
pub(crate) fn cancel_entries<Entry, E: ErrorSet + SupportsInternalError>(
    entries: &[Entry],
    report: impl Fn(&Entry, LoreErrorCode),
    noun: &str,
) -> E {
    for entry in entries {
        report(entry, EntryFailure::CANCELLED.code());
    }
    EntryFailure::CANCELLED.call_error(&format!(
        "{} {noun} stopped by a cancel before any started",
        entries.len()
    ))
}

/// A verb's error for `error`, a State failure, with `context`: a `SlowDown` kept as one, for a
/// caller to retry, and every other failure taken as `Internal`.
#[lore_macro::test_pub]
#[track_caller]
pub(crate) fn state_failure<E: ErrorSet + SupportsInternalError>(
    error: StateError,
    context: &str,
) -> E {
    if !error.is_slow_down() {
        return E::internal_with_context(error, context);
    }
    let Err(error) = Err::<Infallible, _>(error).forward_any(context);
    error
}

/// The error of a batch rejected for entry `index`, whose check could not read the tree, `context`
/// naming the read: `report` gives the entry the code of the failure, and the call fails as
/// [`state_failure`] says. A read that answers `Cancelled` reports nothing and answers
/// `Cancelled`, for the caller to report every entry cancelled.
#[lore_macro::test_pub]
#[track_caller]
pub(crate) fn reject_internal<E: ErrorSet + SupportsInternalError + Has<Cancelled>>(
    report: impl FnOnce(LoreErrorCode),
    index: usize,
    error: StateError,
    context: &str,
) -> E {
    if error.is_cancelled() {
        let Err(error) = Err::<Infallible, _>(error).forward_any::<E>(context);
        return error;
    }
    report(LoreErrorCode::from_ffi_code(error.ffi_code()));
    state_failure(error, &format!("entry {index}: {context}"))
}

/// The error of a batch rejected for entry `index`, whose link pins or reaches a revision that
/// cannot be read: `InvalidArguments` on the entry and the call where the store does not hold it,
/// and as [`reject_internal`] rejects otherwise.
#[lore_macro::test_pub]
#[track_caller]
pub(crate) fn reject_unreadable<
    E: ErrorSet + SupportsInternalError + Has<InvalidArguments> + Has<Cancelled>,
>(
    report: impl FnOnce(LoreErrorCode),
    index: usize,
    error: StateError,
    context: &str,
) -> E {
    if !error.is_not_found() {
        return reject_internal(report, index, error, context);
    }
    report(LoreErrorCode::InvalidArguments);
    let reason = format!("entry {index}: {context}: the store does not hold it");
    let refused = InvalidArguments { reason }.chain_err_from(error, context);
    let Err(error) =
        Err::<Infallible, _>(StateError::InvalidArguments(refused)).forward_any::<E>(context);
    error
}

/// The error of a batch rejected for entry `index`, whose link the link checks refused:
/// `InvalidArguments` on the entry and the call where the link would link a repository into
/// itself, and as [`reject_unreadable`] rejects a revision the checks could not read.
#[lore_macro::test_pub]
#[track_caller]
pub(crate) fn reject_link<
    E: ErrorSet + SupportsInternalError + Has<InvalidArguments> + Has<Cancelled>,
>(
    report: impl FnOnce(LoreErrorCode),
    index: usize,
    error: LinkError,
) -> E {
    let error = match error {
        LinkError::InvalidArguments(invalid) => {
            report(LoreErrorCode::InvalidArguments);
            let reason = format!("entry {index}: {}", invalid.reason);
            let refused = InvalidArguments { reason }.chain_err(invalid, "check the link");
            let Err(error) = Err::<Infallible, _>(StateError::InvalidArguments(refused))
                .forward_any::<E>("check the link");
            return error;
        }
        error => error,
    };
    let Err(error) = Err::<Infallible, _>(error).forward_any::<StateError>("check the link");
    reject_unreadable(report, index, error, "read a revision the link reaches")
}

/// A mount of a linked repository as the checks of a call read it: its row in the link list, and
/// the revision its link node pins with the node id of the folder it exposes.
#[derive(Clone, Copy)]
pub(crate) struct SettledMount {
    pub(crate) row: LinkReference,
    pinned: (Hash, NodeID),
}

impl SettledMount {
    /// The mount `row`, a row of the link list, and `node`, its link node, hold.
    pub(crate) fn new(row: &LinkReference, node: &Node) -> Self {
        Self {
            row: *row,
            pinned: (node.address.hash, node.child),
        }
    }

    /// Whether `row`, a row of the link list, and `node`, its link node, hold this mount.
    fn holds(&self, row: &LinkReference, node: &Node) -> bool {
        self.row.local_node() == row.local_node()
            && self.row.stores_same(row)
            && self.pinned == (node.address.hash, node.child)
    }
}

/// Compares the live links of `repository` among `listed`, the link list read under the moves
/// permit, with `settled`, the mounts a call's checks read, in list order, each with the row and
/// the pin it had then. Fails with `SlowDown`, as the State answers where it gave up under
/// concurrent changes, where they differ, as after another call added, deleted or restored a mount
/// or changed its pin or row, and with the read's error where a link node cannot be read. A row
/// whose node is not a live link of its repository ([`is_stale_row`]) is no mount. The link list
/// keeps the order of its rows and appends a row it adds. For a caller holding the permit.
pub(crate) async fn refuse_changed_mounts<'a>(
    state: &State,
    context: &Arc<RepositoryContext>,
    repository: RepositoryId,
    mut settled: impl Iterator<Item = &'a SettledMount>,
    listed: &[LinkReference],
) -> Result<(), StateError> {
    for row in listed.iter().filter(|row| row.repository() == repository) {
        let node = state.node(context.clone(), row.local_node()).await?;
        if is_stale_row(row, &node) {
            continue;
        }
        if !settled.next().is_some_and(|mount| mount.holds(row, &node)) {
            return Err(StateError::from(SlowDown));
        }
    }
    if settled.next().is_some() {
        return Err(StateError::from(SlowDown));
    }
    Ok(())
}
