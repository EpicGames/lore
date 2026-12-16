// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_modify` — rewrite a batch of file nodes' `mode`, `size`
//! and `address` in place. Entries name nodes that already exist and touch no
//! parent or sibling chain, so the whole batch applies concurrently with no
//! sequential phase.

use std::collections::HashSet;
use std::sync::Arc;

use lore_base::cancellation::CancellationCheck;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::SlowDown;
use lore_base::lore_spawn;
use lore_base::runtime::processor_count;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeModifyCompleteEventData;
use lore_revision::file::stage::stage_queued_promoted_moves;
use lore_revision::interface::LoreArray;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Content;
use lore_revision::state::State;
use lore_revision::subtask;
use tokio::task::JoinSet;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::EntryFailure;
use crate::revision_tree::call::cancel_entries;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;
use crate::revision_tree::handle::SharedClaim;

/// One node to rewrite. The node must already exist and be a file.
#[repr(C)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreRevisionTreeModifyEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's `MODIFY_COMPLETE`
    pub entry_id: u64,
    /// Leaf node to rewrite; non-leaf targets are rejected
    pub node_id: NodeID,
    /// New mode. Bits 0 to 12 hold the caller's mode, such as POSIX permission bits, of which Lore
    /// reads bit 0 as the executable bit. Bits 13 to 15 are reserved for Lore, and the node keeps
    /// its own: an entry setting any of them is rejected with `LORE_ERROR_CODE_INVALID_ARGUMENTS`.
    pub mode: u16,
    /// New content size in bytes
    pub size: u64,
    /// New content address; a zero `context` preserves the node's file id
    pub address: Address,
}

/// Arguments for `lore_revision_tree_modify`.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(modify_impl)]
pub struct LoreRevisionTreeModifyArgs {
    /// Caller-chosen id echoed back as `batch_id` on `BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Nodes to rewrite; each emits its own `MODIFY_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeModifyEntry>,
}

#[lore_macro::test_pub]
#[error_set]
enum ModifyError {
    InvalidArguments,
    SlowDown,
    Cancelled,
}

impl ModifyError {
    /// A rejection the arguments earned, alongside the generated `internal`
    /// constructor for a failure of ours.
    fn invalid(reason: impl Into<String>) -> Self {
        Self::from(InvalidArguments {
            reason: reason.into(),
        })
    }
}

fn emit_modify_complete(entry_id: u64, node_id: NodeID, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeModifyComplete(LoreRevisionTreeModifyCompleteEventData {
        entry_id,
        node_id,
        error_code,
    })
    .send();
}

/// Emit the `entry_id`-carrying terminal for a failed entry.
fn emit_modify_error(entry_id: u64, error_code: LoreErrorCode) {
    emit_modify_complete(entry_id, INVALID_NODE, error_code);
}

/// Report every entry of the batch cancelled, for a cancel that came before the checks ended, and
/// fail the call with `Cancelled`, the count on its trace.
#[track_caller]
fn cancel_modifies(entries: &[LoreRevisionTreeModifyEntry]) -> ModifyError {
    cancel_entries(
        entries,
        |entry, code| emit_modify_error(entry.entry_id, code),
        "node modifies",
    )
}

/// Emit the terminal for the call as a whole, carrying its `batch_id`.
#[lore_macro::test_pub]
fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

/// Reject the whole batch as a bad argument, attributing it to `entry_id`.
///
/// The batch index goes into the reason as well, because a caller may leave
/// `entry_id` at zero — which any number of entries may share — so the id on its
/// own need not say which entry was at fault.
fn reject(entry_id: u64, entry_index: usize, reason: &str) -> ModifyError {
    emit_modify_error(entry_id, LoreErrorCode::InvalidArguments);
    ModifyError::invalid(format!("entry {entry_index}: {reason}"))
}

/// A validated entry, ready to apply without further checks.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
struct Planned {
    entry_id: u64,
    node_id: NodeID,
    content: Content,
}

/// Check every entry against the tree and against the rest of the batch,
/// producing the apply plan. Mutates nothing; the first invalid entry rejects
/// the batch.
///
/// A discarded slot and a slot the allocator never handed out both read back as
/// ordinary directories, so each is refused on its own terms rather than left to
/// the kind check, which would report the wrong reason. Since every allocated
/// node has a name, a zero name length is what separates the second from a real
/// node.
///
/// Checks `cancellation` before each entry, and at a cancel reports every entry cancelled and fails
/// with `Cancelled`. A read of the tree takes no cancel, and a node it cannot read is refused as
/// unknown.
#[lore_macro::test_pub]
async fn plan_entries(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    entries: &[LoreRevisionTreeModifyEntry],
    cancellation: &CancellationCheck,
) -> Result<Vec<Planned>, ModifyError> {
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut targets: HashSet<NodeID> = HashSet::with_capacity(entries.len());
    let mut ids: HashSet<u64> = HashSet::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(cancel_modifies(entries));
        }
        let entry_id = entry.entry_id;
        if entry_id != 0 && !ids.insert(entry_id) {
            return Err(reject(entry_id, index, "two entries share one caller id"));
        }
        if !targets.insert(entry.node_id) {
            return Err(reject(
                entry_id,
                index,
                "two entries modify one node; send the intended final value once",
            ));
        }

        if entry.mode & NodeFileMode::RESERVED != 0 {
            return Err(reject(entry_id, index, "mode sets a bit reserved for Lore"));
        }

        let Ok(node) = state.node(context.clone(), entry.node_id).await else {
            return Err(reject(entry_id, index, "node id is unknown"));
        };
        if node.is_discarded() {
            return Err(reject(entry_id, index, "node has been deleted"));
        }
        if node.is_staged_delete() {
            return Err(reject(entry_id, index, "node is staged for deletion"));
        }
        if entry.node_id != ROOT_NODE && node.name_length == 0 {
            return Err(reject(
                entry_id,
                index,
                "node id does not resolve to a named node",
            ));
        }
        if !node.is_file() {
            return Err(reject(
                entry_id,
                index,
                "only a file carries content to modify: a directory's is derived at commit, and a link's address is its target",
            ));
        }

        planned.push(Planned {
            entry_id,
            node_id: entry.node_id,
            content: Content {
                mode: entry.mode,
                size: entry.size,
                address: entry.address,
            },
        });
    }

    Ok(planned)
}

/// Rewrite every planned node.
///
/// Entries are independent — each rewrites fields on a slot that already exists
/// and touches no parent or sibling chain — so they run over at most one task per
/// processor with no barrier between them. Capping the tasks keeps a large batch
/// from spawning one per entry for work that is a short critical section under a
/// block lock.
///
/// The plan is shared with the tasks rather than handed out piecewise, and a task
/// takes a contiguous range of it, so dividing the work moves no entry data and
/// allocates nothing per entry. Each task holds a share of the call's claim
/// ([`SharedClaim`]), so none outlives it. A call with an entry that failed other
/// than by a cancel reports `SLOW_DOWN` where every such failure was a `SlowDown`
/// of the State, `INTERNAL` otherwise, as it does where a task died.
///
/// Each task checks `cancellation` before each entry it starts, and once it is
/// cancelled starts no more and reports the rest of its entries cancelled; an entry
/// it started runs to its end. The call then stages the moves queued on the tree,
/// by its entries' climbs or another call's. This takes no cancel and is bounded by
/// the wait for the moves permit, the directories queued and the nodes below them.
/// The call fails with `Cancelled`, with `Internal` where the staging failed and no
/// entry failed otherwise, or with the call's error for an entry that failed
/// otherwise.
#[lore_macro::test_pub]
async fn apply_plan(
    claim: SharedClaim,
    context: Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
    planned: Vec<Planned>,
) -> Result<(), ModifyError> {
    let total = planned.len();
    let task_count = processor_count().min(total).max(1);
    let chunk = total.div_ceil(task_count);
    let planned = Arc::new(planned);

    let mut tasks: JoinSet<(usize, EntryFailure)> = JoinSet::new();
    for start in (0..total).step_by(chunk) {
        let end = (start + chunk).min(total);
        let planned = planned.clone();
        let claim = claim.clone();
        let context = context.clone();
        let cancellation = cancellation.clone();
        lore_spawn!(
            tasks,
            subtask!(async move {
                // Bound first, so a task dropped where it parked drops its rewrite, and the
                // guard noting an unfinished change, before its share of the claim.
                let claim = claim;
                // Read from the claim's cell once, not at each entry.
                let state: &State = claim.state();
                let mut applied = 0;
                let mut strongest = EntryFailure::NONE;
                let mut stopped = false;
                for item in &planned[start..end] {
                    stopped = stopped || cancellation.check().is_err();
                    if stopped {
                        emit_modify_error(item.entry_id, EntryFailure::CANCELLED.code());
                        strongest.merge(EntryFailure::CANCELLED);
                        continue;
                    }
                    let outcome = state
                        .node_modify_staged(&context, item.node_id, &item.content)
                        .await;
                    match outcome {
                        Ok(()) => {
                            emit_modify_complete(item.entry_id, item.node_id, LoreErrorCode::None);
                            applied += 1;
                        }
                        Err(error) => {
                            let failure = EntryFailure::of(&error);
                            emit_modify_error(item.entry_id, failure.code());
                            strongest.merge(failure);
                        }
                    }
                }
                (applied, strongest)
            })
        );
    }

    let mut applied = 0usize;
    let mut strongest = EntryFailure::NONE;
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((count, failure)) => {
                applied += count;
                strongest.merge(failure);
            }
            Err(_) => strongest.merge(EntryFailure::INTERNAL),
        }
    }
    let staged = {
        let _no_cancel = no_cancel();
        stage_queued_promoted_moves(&context, claim.state()).await
    };
    strongest.batch_outcome(applied, total, staged, "node modifies")
}

/// Rewrite a batch of file nodes' content fields.
///
/// Each entry emits `RevisionTreeModifyComplete` carrying its own `entry_id` and
/// the node it names, before the call's `Complete`; on failure the reported node is
/// the invalid-node sentinel. `mode`, `size` and `address` take the values the
/// entry supplies. Only a file is modifiable: a directory's size and address are
/// derived at commit and a link's address is its target, so neither holds
/// content to rewrite. A zero `address.context` preserves the node's existing
/// file id — unlike `add`, which generates one — because the node already
/// carries an identity and replacing it would record the edit as a move. A file
/// added or moved through this handle stays an addition or a move, which the
/// commit records with the new content. An empty batch succeeds.
///
/// The call as a whole reports on `RevisionTreeBatchComplete`, carrying the
/// call's own `batch_id` and firing exactly once — after any per-entry
/// terminals and before `Complete`. A failure that belongs to the call rather
/// than to one entry is reported only there: an unknown or closed handle, and an
/// apply task that died without reporting the entries it still held.
///
/// Every entry is checked before any node is rewritten, and a single bad entry
/// rejects the whole call with `INVALID_ARGUMENTS` on that entry's `entry_id`,
/// leaving every target untouched. The reason names the entry's batch index, since
/// `entry_id` may be `0` on several entries at once. Rejected are a node id
/// that is
/// unknown, that addresses a slot holding no node, that has been deleted, or
/// that names a directory or a link; a node id another entry in the same batch
/// also names; and a non-zero `entry_id` used by another entry — `0` means
/// "not correlating this entry" and may repeat. A deleted node and an
/// unallocated slot both read back as an ordinary directory, so each is refused
/// under its own reason rather than as the wrong kind.
///
/// Atomicity covers the rules checked here, which is every rule a caller can break
/// through the arguments. A failure after the checks pass — a block that cannot be
/// read, or a target deleted between its check and its write — fails its entry with
/// the State's own code and the call with `INTERNAL`. An entry the tree gave up on
/// under load, a store asking it to slow down, reports `SLOW_DOWN`, which a caller
/// can retry, and so does the batch where nothing failed otherwise. Either may
/// leave part of the batch rewritten: nothing is rolled back, the handle stays
/// usable, and no revision is published until `commit`.
///
/// Entries are independent, since a rewrite touches no parent or sibling chain,
/// so the batch is split into contiguous ranges over at most one task per
/// processor and runs with no barrier between them: per-entry events are not
/// ordered by entry index.
///
/// Concurrent calls are not serialized against each other. Two calls rewriting
/// one node race and it keeps whichever wrote last; batch edits that may collide
/// into one call, which rejects the duplicate.
///
/// Concurrency covers entries in different node blocks: each rewrite takes its
/// target's block write lock for the field write, so entries sharing a block —
/// which sequentially allocated node ids usually do — serialize on it.
///
/// A cancel stops the call while it waits for a commit on the handle, before it checks the next
/// entry, and before the next entry an apply task would start. Stopped while it waits for the
/// commit or checks the entries, it reports every entry cancelled and leaves the tree untouched.
/// Stopped after the checks, it waits for the entries it started, which run to their end and
/// report their own outcome, reports each other entry cancelled, and stages the moves queued on
/// the tree, which takes no cancel. It fails with `Cancelled`, with `Internal` where that staging
/// failed and no entry failed otherwise, or with the call's error for an entry that failed
/// otherwise, `SlowDown` or `Internal`.
pub fn modify(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeModifyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, modify_impl)
}

/// Plan and apply one batch. Split out of the dispatcher closure so the batch
/// terminal fires on every path the batch can take, including an early return.
async fn modify_batch(
    internal: Arc<RevisionTreeInternal>,
    args: LoreRevisionTreeModifyArgs,
) -> Result<(), ModifyError> {
    if args.entries.is_empty() {
        return Ok(());
    }
    let context = internal.repository_context.clone();
    let Ok(claim) = unless_cancelled(internal.claim_shared()).await else {
        return Err(cancel_modifies(args.entries.as_slice()));
    };
    let cancellation = CancellationCheck::current();
    let planned = plan_entries(
        claim.state(),
        &context,
        args.entries.as_slice(),
        &cancellation,
    )
    .await?;
    apply_plan(claim, context, &cancellation, planned).await
}

async fn modify_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeModifyArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        modify,
        |args: &LoreRevisionTreeModifyArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeModifyArgs| {
            let call_id = args.batch_id;
            let result = modify_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    ))
    .await
}
