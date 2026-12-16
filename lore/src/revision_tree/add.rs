// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_add` — add a batch of nodes in one call. An entry
//! parents onto an existing node or onto an earlier entry in the same batch,
//! so a whole subtree lands in a single atomic call.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use lore_base::cancellation::CancellationCheck;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::Oversized;
use lore_base::error::SlowDown;
use lore_base::lore_spawn;
use lore_base::runtime::processor_count;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeAddCompleteEventData;
use lore_revision::event::revision_tree::LoreRevisionTreeBatchCompleteEventData;
use lore_revision::file::stage::stage_queued_promoted_moves;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::NodeNameError;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::validate_node_name_for_store;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Content;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::state::StateNodeChildrenIterator;
use lore_revision::subtask;
use lore_storage::hash::hash_string;
use tokio::task::JoinSet;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::EntryFailure;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::call::state_failure;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeInternal;
use crate::revision_tree::handle::SharedClaim;

/// One node to add. The parent is `parent_node_id`, or the node created by an
/// earlier entry when `parent_node_id` is the invalid-node sentinel.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    ValidateText,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
pub struct LoreRevisionTreeAddEntry {
    /// Caller-chosen id echoed back as `entry_id` on this entry's `ADD_COMPLETE`
    pub entry_id: u64,
    /// Parent for the new node; the invalid-node sentinel selects `parent_entry_index`
    pub parent_node_id: NodeID,
    /// Index of an earlier entry in this batch whose new node is the parent;
    /// read only when `parent_node_id` is the invalid-node sentinel
    pub parent_entry_index: u32,
    /// UTF-8 name of the new child within its parent
    pub name: LoreString,
    /// `LoreNodeType` encoding: `DIRECTORY = 0`, `FILE = 1`, `LINK = 2`
    pub kind: u32,
    /// Mode of the new node. Bits 0 to 12 hold the caller's mode, such as POSIX permission bits,
    /// of which Lore reads bit 0 as the executable bit. Bits 13 to 15 are reserved for Lore: an
    /// entry setting any of them is rejected with `LORE_ERROR_CODE_INVALID_ARGUMENTS`, and a node
    /// the entry restores keeps its own.
    pub mode: u16,
    /// Content size in bytes (leaf nodes); `0` for a directory
    pub size: u64,
    /// Content address `(hash, file_id context)` of the new node
    pub address: Address,
}

/// Arguments for `lore_revision_tree_add`.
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
#[handler(add_impl)]
pub struct LoreRevisionTreeAddArgs {
    /// Caller-chosen id echoed back as `batch_id` on `BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Nodes to add; each emits its own `ADD_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeAddEntry>,
}

#[error_set]
enum AddError {
    InvalidArguments,
    Oversized,
    SlowDown,
    Cancelled,
}

impl AddError {
    /// A rejection the arguments earned, alongside the generated `internal`
    /// constructor for a failure of ours.
    fn invalid(reason: impl Into<String>) -> Self {
        Self::from(InvalidArguments {
            reason: reason.into(),
        })
    }
}

fn emit_add_complete(entry_id: u64, node_id: NodeID, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeAddComplete(LoreRevisionTreeAddCompleteEventData {
        entry_id,
        node_id,
        error_code,
    })
    .send();
}

/// Emit the `entry_id`-carrying terminal for a failed entry.
fn emit_add_error(entry_id: u64, error_code: LoreErrorCode) {
    emit_add_complete(entry_id, INVALID_NODE, error_code);
}

/// Report every entry of the batch cancelled, for a cancel that came before the checks ended, and
/// fail the call with `Cancelled`, the count on its trace.
fn cancel_entries(entries: &[LoreRevisionTreeAddEntry]) -> AddError {
    for entry in entries {
        emit_add_error(entry.entry_id, EntryFailure::CANCELLED.code());
    }
    AddError::from(Cancelled).forward_with(|| {
        format!(
            "{} node adds stopped by a cancel before any started",
            entries.len()
        )
    })
}

/// Emit the terminal for the call as a whole, carrying its `batch_id`.
fn emit_batch_complete(batch_id: u64, error_code: LoreErrorCode) {
    LoreEvent::RevisionTreeBatchComplete(LoreRevisionTreeBatchCompleteEventData {
        batch_id,
        error_code,
    })
    .send();
}

/// Zero the fields a kind does not carry.
///
/// A directory's size and address are derived when the revision is committed and
/// a link has no content of its own, so a value supplied for either is dropped
/// rather than stored.
fn fields_for_kind(flags: NodeFlags, size: u64, address: Address) -> (u64, Address) {
    if flags.is_directory() {
        return (0, Address::default());
    }
    if flags.contains(NodeFlags::Link) {
        return (0, address);
    }
    (size, address)
}

/// Give a file arriving without a file id a generated one, so it has a stable
/// identity before commit.
///
/// Only for a node being created. A node being restored already has an identity,
/// and generating one here would leave the restore unable to keep it — the zero
/// context that means "preserve" would never reach [`State::node_restore`].
fn with_generated_file_id(flags: NodeFlags, address: Address) -> Address {
    if flags.is_directory() || flags.contains(NodeFlags::Link) || !address.context.is_zero() {
        return address;
    }
    Address {
        context: uuid::Uuid::now_v7().into(),
        ..address
    }
}

/// Map a `LoreNodeType` `kind` to its node flags; `None` if unsupported.
fn node_flags_for_kind(kind: u32) -> Option<NodeFlags> {
    if kind == LoreNodeType::File as u32 {
        Some(NodeFlags::File)
    } else if kind == LoreNodeType::Link as u32 {
        Some(NodeFlags::Link)
    } else if kind == LoreNodeType::Directory as u32 {
        Some(NodeFlags::NoFlags)
    } else {
        None
    }
}

/// Where a validated entry hangs: an existing node, or a node another entry in
/// the same batch creates.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ParentRef {
    Existing(NodeID),
    Entry(usize),
}

/// A validated entry, ready to apply without further checks. The name is not
/// copied here: `entry_index` indexes the batch arguments, which own it and
/// outlive the apply phase.
#[derive(Clone, Copy)]
struct Planned {
    entry_id: u64,
    entry_index: usize,
    parent: ParentRef,
    /// An existing node staged for deletion that this entry takes back into the
    /// revision instead of creating one. Set only when the name is held by a
    /// deleted child of the same kind.
    restore: Option<NodeID>,
    node: Node,
}

/// The name of a planned entry, borrowed from the batch arguments.
fn entry_name(args: &LoreRevisionTreeAddArgs, entry_index: usize) -> &str {
    args.entries.as_slice()[entry_index].name.as_str()
}

fn resolve_parent(parent: ParentRef, created: &[NodeID]) -> NodeID {
    match parent {
        ParentRef::Existing(node_id) => node_id,
        ParentRef::Entry(index) => created[index],
    }
}

/// Reject the whole batch as a bad argument, attributing it to `entry_id`.
///
/// The batch index goes into the reason as well, because a caller may leave
/// `entry_id` at zero — which any number of entries may share — so the id on its
/// own need not say which entry was at fault.
fn reject(entry_id: u64, entry_index: usize, reason: &str) -> AddError {
    emit_add_error(entry_id, LoreErrorCode::InvalidArguments);
    AddError::invalid(format!("entry {entry_index}: {reason}"))
}

/// Reject the whole batch for an entry whose name the node name table refuses, as [`reject`]
/// does: as `Oversized` where the name is over its length bound, the code a size bound fails
/// with, and as an invalid argument otherwise.
fn reject_name(entry_id: u64, entry_index: usize, error: NodeNameError) -> AddError {
    match error {
        NodeNameError::Oversized(oversized) => {
            emit_add_error(entry_id, LoreErrorCode::Oversized);
            let context = format!("entry {entry_index}: {}", oversized.context);
            AddError::Oversized(
                Oversized { context }.chain_err(oversized, "checking the entry's name"),
            )
        }
        error => reject(entry_id, entry_index, &error.to_string()),
    }
}

/// Reject the whole batch because the tree could not be read, keeping the
/// underlying failure as context: the entry reports the failure's own code, and the
/// call `SLOW_DOWN` for a `SlowDown` of the State, `INTERNAL` otherwise.
fn reject_internal(
    entry_id: u64,
    entry_index: usize,
    error: StateError,
    context: &str,
) -> AddError {
    emit_add_error(entry_id, LoreErrorCode::from_ffi_code(error.ffi_code()));
    state_failure(error, &format!("entry {entry_index}: {context}"))
}

/// A child staged for deletion, which a matching name may restore rather than
/// collide with.
#[derive(Clone, Copy)]
struct DeletedChild {
    name_hash: u64,
    node_id: NodeID,
    /// The node's own type flags, so a restore only happens for the same kind.
    kind: NodeFlags,
}

/// The existing children of one parent, split by whether they still belong to
/// the revision.
struct ChildNames {
    /// Name hashes of the children a name would collide with, sorted for lookup.
    ///
    /// A sorted `Vec` rather than a set: the values are already hashes, so a hash
    /// set would run each of them through the hasher a second time, and would
    /// carry bucket overhead on a collection whose size is the parent's child
    /// count rather than anything the batch chose.
    live: Vec<u64>,
    /// The children staged for deletion. A name matching one of these restores it
    /// instead of creating a node, so this keeps the node id and the kind the
    /// direct lookup would otherwise have to fetch again. Scanned rather than
    /// searched: it is empty unless something in this parent has been deleted.
    deleted: Vec<DeletedChild>,
}

/// What an existing parent already holds under a name.
enum NameLookup {
    /// Nothing holds the name.
    Vacant,
    /// A child that belongs to the revision holds it.
    Live,
    /// Only a child staged for deletion holds it, and it can be restored.
    Deleted(DeletedChild),
}

impl ChildNames {
    /// What this parent holds under `name_hash`, for a node of `kind`.
    ///
    /// A live child wins over a deleted one: the name is genuinely taken, and a
    /// deleted namesake alongside it is the remains of an earlier replacement. A
    /// deleted child of a different kind does not answer the name either — the
    /// caller is replacing the node rather than restoring it.
    fn lookup(&self, name_hash: u64, kind: NodeFlags) -> NameLookup {
        if self.live.binary_search(&name_hash).is_ok() {
            return NameLookup::Live;
        }
        match self
            .deleted
            .iter()
            .find(|child| child.name_hash == name_hash && child.kind == kind)
        {
            Some(child) => NameLookup::Deleted(*child),
            None => NameLookup::Vacant,
        }
    }
}

/// Every existing child of `parent`, collected in one walk of the sibling chain, which stops with
/// `Cancelled` before the next child once `cancellation` is cancelled.
async fn child_names(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    parent: NodeID,
    cancellation: &CancellationCheck,
) -> Result<ChildNames, StateError> {
    let mut children =
        StateNodeChildrenIterator::new(state.clone(), context.clone(), parent).await?;
    let mut live = Vec::new();
    let mut deleted = Vec::new();
    loop {
        cancellation.check()?;
        let Some((node_id, node)) = children.next().await? else {
            break;
        };
        if node.is_staged_delete() {
            deleted.push(DeletedChild {
                name_hash: node.name_hash,
                node_id,
                kind: node_kind_flags(&node),
            });
        } else {
            live.push(node.name_hash);
        }
    }
    live.sort_unstable();
    Ok(ChildNames { live, deleted })
}

/// The type flags of an existing node, with everything else masked off, so two
/// nodes' kinds compare without their staging state getting in the way.
fn node_kind_flags(node: &Node) -> NodeFlags {
    if node.is_file() {
        NodeFlags::File
    } else if node.is_link() {
        NodeFlags::Link
    } else {
        NodeFlags::NoFlags
    }
}

/// Walk one parent's chain looking for a single name, for the first entry to land
/// under that parent — the case where snapshotting every child to check one name
/// would be a loss. The walk stops with `Cancelled` before the next child once
/// `cancellation` is cancelled.
async fn find_name_in_parent(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    parent: NodeID,
    name_hash: u64,
    kind: NodeFlags,
    cancellation: &CancellationCheck,
) -> Result<NameLookup, StateError> {
    let mut children =
        StateNodeChildrenIterator::new(state.clone(), context.clone(), parent).await?;
    let mut restorable = None;
    loop {
        cancellation.check()?;
        let Some((node_id, node)) = children.next().await? else {
            break;
        };
        if node.name_hash != name_hash {
            continue;
        }
        if !node.is_staged_delete() {
            return Ok(NameLookup::Live);
        }
        if restorable.is_none() && node_kind_flags(&node) == kind {
            restorable = Some(DeletedChild {
                name_hash,
                node_id,
                kind,
            });
        }
    }
    Ok(match restorable {
        Some(child) => NameLookup::Deleted(child),
        None => NameLookup::Vacant,
    })
}

/// How far a batch has got with the checks it runs once per existing parent.
#[derive(Clone, Copy, PartialEq)]
enum ParentProgress {
    /// Not seen yet: the parent itself still has to be checked.
    Unchecked,
    /// Checked, and its names are being looked up one at a time.
    Checked,
    /// Its child names have been collected, so later entries check the snapshot.
    Snapshotted,
}

/// Check that an existing node can take children, attributing any failure to
/// `entry_id`. Runs once per parent per batch, for the first entry that names it.
/// Every later lookup under the parent reads it again, with the head of its child
/// chain and the chain's change count (H10).
///
/// A discarded slot and a slot the allocator never handed out both read back as
/// ordinary directories, so each is refused on its own terms: a child hung off a
/// discarded slot is orphaned once the allocator reuses it, and since every
/// non-root node has a non-empty name, a zero name length is what separates an
/// unallocated slot from a real node.
async fn check_existing_parent(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    parent: NodeID,
    entry_id: u64,
    entry_index: usize,
) -> Result<(), AddError> {
    let Ok(parent_node) = state.node(context.clone(), parent).await else {
        return Err(reject(entry_id, entry_index, "parent node id is unknown"));
    };
    if parent_node.is_discarded() {
        return Err(reject(
            entry_id,
            entry_index,
            "parent node has been deleted",
        ));
    }
    if parent_node.is_staged_delete() {
        return Err(reject(
            entry_id,
            entry_index,
            "parent node is staged for deletion, so a child added under it would go with it",
        ));
    }
    if parent_node.is_link() {
        return Err(reject(
            entry_id,
            entry_index,
            "parent node is a link, which addresses a revision this handle does not mutate",
        ));
    }
    if !parent_node.is_directory() {
        return Err(reject(
            entry_id,
            entry_index,
            "parent node is not a directory",
        ));
    }
    if parent != ROOT_NODE && parent_node.name_length == 0 {
        return Err(reject(
            entry_id,
            entry_index,
            "parent node id does not resolve to a named node",
        ));
    }
    Ok(())
}

/// Check every entry against the tree and against the rest of the batch,
/// producing the apply plan. Mutates nothing; the first invalid entry rejects
/// the batch. Names are held to the rules the name table applies on write, so a
/// name it would refuse fails here rather than part-way through the apply phase
/// with earlier nodes already created.
///
/// An existing parent is checked once per batch. Its names are looked up
/// directly for the first entry that lands under it and, from the second entry
/// on, against a snapshot collected in a single chain walk — so a batch filling
/// one directory walks it once instead of once per entry, while a batch touching
/// many parents once each never walks at all.
///
/// Checks `cancellation` before each entry and before each child of a walk, and at
/// a cancel reports every entry cancelled and fails with `Cancelled`.
async fn plan_entries(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    entries: &[LoreRevisionTreeAddEntry],
    cancellation: &CancellationCheck,
) -> Result<Vec<Planned>, AddError> {
    let mut existing: HashMap<NodeID, Option<ChildNames>> = HashMap::new();
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut taken: HashSet<(ParentRef, u64)> = HashSet::with_capacity(entries.len());
    let mut ids: HashSet<u64> = HashSet::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(cancel_entries(entries));
        }
        let entry_id = entry.entry_id;
        if entry_id != 0 && !ids.insert(entry_id) {
            return Err(reject(entry_id, index, "two entries share one caller id"));
        }

        let name = entry.name.as_str();
        if name.is_empty() {
            return Err(reject(entry_id, index, "name must not be empty"));
        }
        if let Err(error) = validate_node_name_for_store(name) {
            return Err(reject_name(entry_id, index, error));
        }

        let Some(flags) = node_flags_for_kind(entry.kind) else {
            return Err(reject(entry_id, index, "kind is not a supported node type"));
        };
        if entry.mode & NodeFileMode::RESERVED != 0 {
            return Err(reject(entry_id, index, "mode sets a bit reserved for Lore"));
        }

        let parent = if entry.parent_node_id == INVALID_NODE {
            let target = entry.parent_entry_index as usize;
            if target >= index {
                return Err(reject(
                    entry_id,
                    index,
                    "parent entry must refer to an earlier entry in the batch",
                ));
            }
            if !planned[target].node.is_directory() {
                return Err(reject(entry_id, index, "parent entry is not a directory"));
            }
            ParentRef::Entry(target)
        } else {
            let parent_node_id = entry.parent_node_id;
            let progress = match existing.get(&parent_node_id) {
                None => ParentProgress::Unchecked,
                Some(None) => ParentProgress::Checked,
                Some(Some(_)) => ParentProgress::Snapshotted,
            };
            match progress {
                ParentProgress::Unchecked => {
                    check_existing_parent(state, context, parent_node_id, entry_id, index).await?;
                    existing.insert(parent_node_id, None);
                }
                ParentProgress::Checked => {
                    match child_names(state, context, parent_node_id, cancellation).await {
                        Ok(names) => {
                            existing.insert(parent_node_id, Some(names));
                        }
                        Err(error) if error.is_cancelled() => {
                            return Err(cancel_entries(entries));
                        }
                        Err(error) => {
                            return Err(reject_internal(
                                entry_id,
                                index,
                                error,
                                "collect existing child names",
                            ));
                        }
                    }
                }
                ParentProgress::Snapshotted => {}
            }
            ParentRef::Existing(parent_node_id)
        };

        let name_hash = hash_string(name);
        if !taken.insert((parent, name_hash)) {
            return Err(reject(
                entry_id,
                index,
                "two entries add the same name under one parent",
            ));
        }
        let mut restore = None;
        if let ParentRef::Existing(parent_node_id) = parent {
            let snapshot_hit = existing
                .get(&parent_node_id)
                .and_then(Option::as_ref)
                .map(|names| names.lookup(name_hash, flags));
            let held = if let Some(held) = snapshot_hit {
                held
            } else {
                match find_name_in_parent(
                    state,
                    context,
                    parent_node_id,
                    name_hash,
                    flags,
                    cancellation,
                )
                .await
                {
                    Ok(held) => held,
                    Err(error) if error.is_cancelled() => {
                        return Err(cancel_entries(entries));
                    }
                    Err(error) => {
                        return Err(reject_internal(
                            entry_id,
                            index,
                            error,
                            "search a parent's children for the name",
                        ));
                    }
                }
            };
            match held {
                NameLookup::Live => {
                    return Err(reject(
                        entry_id,
                        index,
                        "a child with this name already exists",
                    ));
                }
                NameLookup::Deleted(child) => restore = Some(child.node_id),
                NameLookup::Vacant => {}
            }
        }

        let (size, address) = fields_for_kind(flags, entry.size, entry.address);
        let address = if restore.is_some() {
            address
        } else {
            with_generated_file_id(flags, address)
        };

        planned.push(Planned {
            entry_id,
            entry_index: index,
            parent,
            restore,
            node: Node {
                flags: flags.bits(),
                mode: entry.mode,
                size,
                address,
                name_hash,
                ..Default::default()
            },
        });
    }

    Ok(planned)
}

/// Group the entries by their depth in the batch forest: level zero holds every
/// entry hanging off a node that already exists, and each later level hangs off
/// the one before it.
///
/// Parent references only ever point backwards, so one forward pass settles every
/// depth, and the levels partition the batch — each entry appears in exactly one.
fn entry_levels(planned: &[Planned]) -> Vec<Vec<usize>> {
    let mut depths = vec![0usize; planned.len()];
    let mut levels: Vec<Vec<usize>> = Vec::new();
    for (index, item) in planned.iter().enumerate() {
        let depth = match item.parent {
            ParentRef::Existing(_) => 0,
            ParentRef::Entry(parent) => depths[parent] + 1,
        };
        depths[index] = depth;
        if depth == levels.len() {
            levels.push(Vec::new());
        }
        levels[depth].push(index);
    }
    levels
}

/// How the entries of a batch failed, kept per entry only once one has, so a
/// batch that fails nothing allocates nothing for it, and the strongest failure
/// among them, which the call reports.
#[lore_macro::test_pub]
struct Failures {
    total: usize,
    entries: Vec<EntryFailure>,
    strongest: EntryFailure,
}

impl Failures {
    #[lore_macro::test_pub]
    fn new(total: usize) -> Self {
        Self {
            total,
            entries: Vec::new(),
            strongest: EntryFailure::NONE,
        }
    }

    /// Notes that entry `index` failed as `failure`.
    #[lore_macro::test_pub]
    fn note(&mut self, index: usize, failure: EntryFailure) {
        if self.entries.is_empty() {
            self.entries.resize(self.total, EntryFailure::NONE);
        }
        self.entries[index] = failure;
        self.strongest.merge(failure);
    }

    /// Notes that an apply task died without reporting the entries it held.
    #[lore_macro::test_pub]
    fn lost(&mut self) {
        self.strongest.merge(EntryFailure::INTERNAL);
    }

    /// How entry `index`, which created no node, failed: `Internal` where it
    /// reported nothing, as the entries of a task that died.
    #[lore_macro::test_pub]
    fn of(&self, index: usize) -> EntryFailure {
        match self.entries.get(index) {
            Some(&failure) if failure.failed() => failure,
            _ => EntryFailure::INTERNAL,
        }
    }
}

/// Pair each entry in `level` with its resolved parent.
///
/// An entry whose parent entry failed resolves to the invalid node; it is
/// reported here, failing as its parent did, and left out of the wave rather
/// than attempted against a parent that does not exist.
fn take_wave(
    planned: &[Planned],
    created: &[NodeID],
    failures: &mut Failures,
    level: &[usize],
) -> Vec<(usize, NodeID)> {
    let mut wave = Vec::with_capacity(level.len());
    for &index in level {
        let parent = resolve_parent(planned[index].parent, created);
        if parent == INVALID_NODE {
            let failure = match planned[index].parent {
                ParentRef::Entry(parent_index) => failures.of(parent_index),
                ParentRef::Existing(_) => EntryFailure::INTERNAL,
            };
            emit_add_error(planned[index].entry_id, failure.code());
            failures.note(index, failure);
            continue;
        }
        wave.push((index, parent));
    }
    wave
}

/// Report each entry of `wave`, which a cancel kept from starting, cancelled.
fn cancel_wave(planned: &[Planned], failures: &mut Failures, wave: &[(usize, NodeID)]) {
    for &(index, _) in wave {
        emit_add_error(planned[index].entry_id, EntryFailure::CANCELLED.code());
        failures.note(index, EntryFailure::CANCELLED);
    }
}

/// Apply one wave of entries, whose parents all exist by now.
///
/// Entries are grouped by resolved parent and the groups spread round-robin over
/// at most one task per processor: one parent's entries run in batch order within
/// their group, because every publish onto a parent contends for the same
/// child-chain head and gains nothing from racing, while separate parents
/// overlap. Capping the tasks keeps a batch touching very many parents from
/// spawning one for each, which would buy nothing — slot allocation is serialized
/// per tree, so the concurrency a wave can use is bounded regardless.
///
/// Records each new node in `created` and each failure in `failures`, and returns
/// how many landed; every entry reports its own outcome either way. Each task holds
/// a share of the call's claim ([`SharedClaim`]), so none outlives it. Each task
/// checks `cancellation` before each entry it starts, and once it is cancelled
/// starts no more and reports the rest of its entries cancelled; an entry it
/// started runs to its end.
async fn apply_wave(
    args: &Arc<LoreRevisionTreeAddArgs>,
    planned: &Arc<Vec<Planned>>,
    claim: &SharedClaim,
    context: &Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
    wave: Vec<(usize, NodeID)>,
    (created, failures): (&mut [NodeID], &mut Failures),
) -> usize {
    let mut groups: HashMap<NodeID, Vec<usize>> = HashMap::new();
    for (index, parent) in wave {
        groups.entry(parent).or_default().push(index);
    }

    let task_count = processor_count().min(groups.len()).max(1);
    let mut buckets: Vec<Vec<(NodeID, Vec<usize>)>> = (0..task_count).map(|_| Vec::new()).collect();
    for (slot, group) in groups.into_iter().enumerate() {
        buckets[slot % task_count].push(group);
    }

    let mut tasks: JoinSet<Vec<(usize, Result<NodeID, EntryFailure>)>> = JoinSet::new();
    for bucket in buckets {
        if bucket.is_empty() {
            continue;
        }
        let capacity = bucket.iter().map(|(_, group)| group.len()).sum();
        let args = args.clone();
        let planned = planned.clone();
        let claim = claim.clone();
        let context = context.clone();
        let cancellation = cancellation.clone();
        lore_spawn!(
            tasks,
            subtask!(async move {
                // Bound first, so a task dropped where it parked drops its change, and the
                // guard noting an unfinished one, before its share of the claim.
                let claim = claim;
                // Read from the claim's cell once, not at each entry.
                let state: &State = claim.state();
                let mut outcomes = Vec::with_capacity(capacity);
                let mut stopped = false;
                for (parent, group) in bucket {
                    for index in group {
                        let item = planned[index];
                        stopped = stopped || cancellation.check().is_err();
                        if stopped {
                            emit_add_error(item.entry_id, EntryFailure::CANCELLED.code());
                            outcomes.push((index, Err(EntryFailure::CANCELLED)));
                            continue;
                        }
                        let name = entry_name(&args, item.entry_index);
                        let outcome = match item.restore {
                            Some(node_id) => {
                                let content = Content {
                                    mode: item.node.mode,
                                    size: item.node.size,
                                    address: item.node.address,
                                };
                                state
                                    .node_restore(&context, node_id, &content)
                                    .await
                                    .map(|()| node_id)
                            }
                            None => {
                                state
                                    .node_add_staged(context.clone(), parent, item.node, name)
                                    .await
                            }
                        };
                        match outcome {
                            Ok(node_id) => {
                                emit_add_complete(item.entry_id, node_id, LoreErrorCode::None);
                                outcomes.push((index, Ok(node_id)));
                            }
                            Err(error) => {
                                let failure = EntryFailure::of(&error);
                                emit_add_error(item.entry_id, failure.code());
                                outcomes.push((index, Err(failure)));
                            }
                        }
                    }
                }
                outcomes
            })
        );
    }

    let mut applied = 0;
    while let Some(result) = tasks.join_next().await {
        let Ok(outcomes) = result else {
            failures.lost();
            continue;
        };
        for (index, outcome) in outcomes {
            match outcome {
                Ok(node_id) => {
                    created[index] = node_id;
                    applied += 1;
                }
                Err(failure) => failures.note(index, failure),
            }
        }
    }
    applied
}

/// Create the planned nodes, one depth level at a time.
///
/// Everything at a level is independent of everything else at that level — an
/// entry names either a node that already exists or an entry exactly one level
/// up — so a level runs as a single wave, and the barrier between levels keeps a
/// child from running before the parent it names exists. A batch that parents
/// entirely onto existing nodes is one wave. An entry whose parent failed is
/// reported with its parent's code and skipped rather than attempted against a
/// parent that was never created. A call with an entry that failed other than by
/// a cancel reports `SLOW_DOWN` where every such failure was a `SlowDown` of the
/// State, `INTERNAL` otherwise.
///
/// The plan is shared with the wave tasks rather than handed out piecewise, so
/// nothing an entry carries is moved or copied per wave: a wave is a list of
/// indices.
///
/// Checks `cancellation` before each level, and the wave tasks before each entry.
/// At a cancel no further entry starts: each entry that did not start is reported
/// cancelled, as is each entry below one. The call then stages the moves queued on
/// the tree, by its entries' climbs or another call's. This takes no cancel and is
/// bounded by the wait for the moves permit, the directories queued and the nodes
/// below them. The call fails with `Cancelled`, with `Internal` where the staging
/// failed and no entry failed otherwise, or with the call's error for an entry that
/// failed otherwise, `SlowDown` or `Internal`.
async fn apply_plan(
    args: Arc<LoreRevisionTreeAddArgs>,
    claim: SharedClaim,
    context: Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
    planned: Vec<Planned>,
) -> Result<(), AddError> {
    let total = planned.len();
    let levels = entry_levels(&planned);
    let planned = Arc::new(planned);
    let mut created = vec![INVALID_NODE; total];
    let mut failures = Failures::new(total);
    let mut applied = 0usize;

    for (depth, level) in levels.iter().enumerate() {
        if cancellation.check().is_err() {
            for level in &levels[depth..] {
                let wave = take_wave(&planned, &created, &mut failures, level);
                cancel_wave(&planned, &mut failures, &wave);
            }
            break;
        }
        let wave = take_wave(&planned, &created, &mut failures, level);
        if !wave.is_empty() {
            applied += apply_wave(
                &args,
                &planned,
                &claim,
                &context,
                cancellation,
                wave,
                (&mut created, &mut failures),
            )
            .await;
        }
    }
    let drained = {
        let _no_cancel = no_cancel();
        stage_queued_promoted_moves(&context, claim.state()).await
    }
    .map_err(|error| {
        AddError::internal_with_context(error, "stage the moves of directories the adds were in")
    });
    if applied < total {
        let failed = total - applied;
        if failures.strongest == EntryFailure::CANCELLED {
            drained?;
            return Err(AddError::from(Cancelled))
                .forward_with(|| format!("{failed}/{total} node adds stopped by a cancel"));
        }
        return Err(failures
            .strongest
            .call_error(&format!("{failed}/{total} node adds failed")));
    }
    drained
}

/// Add a batch of nodes to the tree.
///
/// Each added entry emits `RevisionTreeAddComplete` carrying its own `entry_id`
/// and the new `node_id`, before the call's `Complete`. An entry parents onto
/// `parent_node_id`, or onto the node created by an earlier entry when
/// `parent_node_id` is the invalid-node sentinel and `parent_entry_index` is
/// that entry's position in the batch — so one call builds a subtree. Forward
/// references only, which keeps the batch acyclic. `kind` is a `LoreNodeType`
/// (`DIRECTORY = 0`, `FILE = 1`, `LINK = 2`); a `LINK` entry's `address` is its target
/// `(revision, repository)` and resolves to that revision's root. A file with a
/// zero `address.context` is assigned a generated file id, readable via
/// `node_info`. An empty batch succeeds.
///
/// The call as a whole reports on `RevisionTreeBatchComplete`, carrying the
/// call's own `batch_id` and firing exactly once — after any per-entry
/// terminals and before `Complete`. A failure that belongs to the call rather
/// than to one entry is reported only there: an unknown or closed handle, and an
/// apply task that died without reporting the entries it still held.
///
/// Every entry is checked before any node is created, and a single bad entry
/// rejects the whole call with `INVALID_ARGUMENTS` on that entry's `entry_id`,
/// leaving the tree untouched. The reason names the entry's batch index, since
/// `entry_id` may be `0` on several entries at once. Rejected are a name that is
/// empty or that the node name table would refuse — one holding `/` or `\`,
/// exactly `..`, a NUL, or over a thousand bytes; an unsupported `kind`;
/// a parent that is unknown, deleted, a link, not a directory, or not an earlier
/// entry; a name already taken under the parent, whether by an existing child or
/// another entry (case-insensitive); and a non-zero `entry_id` used by another
/// entry — `0` means "not correlating this entry" and may repeat. Fields a kind
/// does not carry are normalised rather than rejected: a directory stores no size
/// and no address, and a link stores no size. A link's target is not resolved
/// here, so an entry naming a revision that cannot be read is accepted and only
/// fails when something later reads through it.
///
/// A name that is not valid UTF-8 never reaches the verb: the entry point checks
/// every string the call carries and rejects the call before dispatching it, so
/// no per-entry terminal fires for it.
///
/// Atomicity covers the rules checked here, which is every rule a caller can break
/// through the arguments. A failure after the checks pass — a block that cannot be
/// read, a tree at its block limit, or a parent, or a node to restore, that a
/// concurrent `delete` took between its check and its write — fails its entry with
/// the State's own code and the call with `INTERNAL`. An entry the tree gave up on
/// under load, heavy concurrent change or a store asking it to slow down, reports
/// `SLOW_DOWN`, in its checks or after, which a caller can retry, and so does the
/// batch where nothing failed otherwise, cancelled entries aside. An entry
/// parented onto a failed entry reports that entry's code. Either may leave part
/// of the batch created: nothing is rolled back, the handle stays usable, and no
/// revision is published until `commit`.
///
/// Entries are created a depth level at a time — everything parented onto a node
/// that already exists, then everything parented onto those, and so on — and
/// within a level they are grouped by parent and the groups run concurrently, so
/// per-entry events are not ordered by entry index.
///
/// Concurrent calls are not serialized against each other. Two calls that add
/// the same name under the same parent each validate before either applies, so
/// both can succeed and leave duplicate siblings that commit later rejects.
/// Batch adds that may collide into one call, which does reject the duplicate.
///
/// Concurrency across parents covers initializing and publishing a node, not
/// allocating its slot: slot allocation is serialized per loaded tree, so a
/// large batch allocates one node at a time however its parents are spread.
///
/// A cancel stops the call while it waits for a commit on the handle, before it checks the next
/// entry or the next child of a parent it reads, and before the next level or entry it would start.
/// Stopped while it waits for the commit or checks the entries, it reports every entry cancelled
/// and leaves the tree untouched. Stopped after the checks, it waits for the entries it started,
/// which run to their end and report their own outcome, reports each other entry cancelled, or
/// failed as its parent entry where that failed, and stages the moves queued on the tree, which
/// takes no cancel. It fails with `Cancelled`, with `Internal` where that staging failed and no
/// entry failed otherwise, or with the call's error for an entry that failed otherwise, `SlowDown`
/// or `Internal`.
pub fn add(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeAddArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, add_impl)
}

/// Plan and apply one batch. Split out of the dispatcher closure so the batch
/// terminal fires on every path the batch can take, including an early return.
async fn add_batch(
    internal: Arc<RevisionTreeInternal>,
    args: LoreRevisionTreeAddArgs,
) -> Result<(), AddError> {
    let args = Arc::new(args);
    if args.entries.is_empty() {
        return Ok(());
    }
    let context = internal.repository_context.clone();
    let Ok(claim) = unless_cancelled(internal.claim_shared()).await else {
        return Err(cancel_entries(args.entries.as_slice()));
    };
    let cancellation = CancellationCheck::current();
    let planned = plan_entries(
        claim.state(),
        &context,
        args.entries.as_slice(),
        &cancellation,
    )
    .await?;
    apply_plan(args.clone(), claim, context, &cancellation, planned).await
}

async fn add_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeAddArgs,
    callback: LoreEventCallback,
) -> i32 {
    let handle = args.handle;
    armed(revision_tree_call(
        globals,
        callback,
        handle,
        args,
        add,
        |args: &LoreRevisionTreeAddArgs| {
            emit_batch_complete(args.batch_id, LoreErrorCode::InvalidArguments);
        },
        async move |internal: Arc<RevisionTreeInternal>, args: LoreRevisionTreeAddArgs| {
            let call_id = args.batch_id;
            let result = add_batch(internal, args).await;
            emit_batch_complete(call_id, LoreErrorCode::of(&result));
            result
        },
    ))
    .await
}
